/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::num::NonZeroUsize;
use std::time::Duration;

use async_trait::async_trait;
use reverie::Errno;
use reverie::Error;
use reverie::Guest;
use reverie::MaskChangeRefused;
use reverie::Stack;
use reverie::syscalls;
use reverie::syscalls::Addr;
use reverie::syscalls::AddrMut;
use reverie::syscalls::Displayable;
use reverie::syscalls::FcntlCmd;
use reverie::syscalls::MapFlags;
use reverie::syscalls::MemoryAccess;
use reverie::syscalls::ProtFlags;
use reverie::syscalls::Syscall;
use reverie::syscalls::SyscallInfo;
use reverie::syscalls::Sysno;
use reverie::syscalls::Timespec;
use reverie::syscalls::WaitPidFlag;

use crate::fd::FdType;
use crate::fd::ReceiveTimeout;
use crate::resources::ExternalOpId;
use crate::resources::Permission;
use crate::resources::ResourceID;
use crate::resources::Resources;
use crate::resources::SignalWakeContract;
use crate::run_mode::RunMode;
use crate::syscalls::entry_import::Displaced;
use crate::syscalls::entry_import::EntryImport;
use crate::syscalls::threads::BlockedWaitSignalError;
use crate::syscalls::threads::KERNEL_SIGSET_SIZE;
use crate::syscalls::threads::KernelSigaction;
use crate::syscalls::threads::KernelSignalState;
use crate::syscalls::threads::KernelSigset;
use crate::syscalls::threads::SignalQueue;
use crate::syscalls::threads::WaitSignalDisposition;
use crate::syscalls::threads::block_signals_for_disposition;
use crate::syscalls::threads::blocked_signal_mask;
use crate::syscalls::threads::kernel_sigset_bit;
#[cfg(test)]
use crate::syscalls::threads::read_wait_signal_state;
use crate::syscalls::threads::restore_signals_after_disposition;
use crate::syscalls::threads::wait_signal_disposition;
use crate::tool_global::ResumeStatus;
use crate::tool_global::host_timed_signals;
use crate::tool_global::resource_request;
use crate::tool_global::thread_observe_time;
use crate::tool_global::trace_schedevent;
use crate::tool_local::Detcore;
use crate::tool_local::finish_partial_record_or_replay_write;
use crate::types::DetTid;
use crate::types::LogicalTime;
use crate::types::OpenFileId;
use crate::types::SchedEvent;
use crate::types::SyscallPhase;
use crate::r#unsafe::GuestCopies;

impl<T: RunMode> Detcore<T> {
    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(#2373)
    /// Apply the established unsupported-syscall refusal policy to a *supported*
    /// syscall whose particular operation Detcore cannot serve deterministically.
    ///
    /// This exists so such a refusal cannot invent its own policy. Three separate
    /// config knobs govern how a fail-closed run dies -- `shutdown_on_unsupported_syscall`
    /// (hard `exit(1)` through `unrecoverable_shutdown`), `exit_on_unsupported_syscall`
    /// (a typed `UnsupportedSyscallError` the backend terminates on without
    /// unwinding), and the `panic!` fallback -- and `Detcore::handle_unsupported_syscall`
    /// consults all three in that order. The normal `hermit run` CLI happens to set
    /// `shutdown_on_unsupported_syscall = panic_on_unsupported_syscalls`, so reading
    /// only the latter looks equivalent, but that coupling is a CLI default, not an
    /// invariant: an embedder that sets just `exit_on_unsupported_syscall` would get a
    /// process-wide `exit(1)` from a bespoke call site where the standard path returns
    /// a catchable error.
    ///
    /// When the run is *not* fail-closed, the caller's `fallback` errno is returned,
    /// because the operation itself is legal and the guest is entitled to a normal
    /// failure code (`handle_unsupported_syscall` passes the call through instead,
    /// which is not available here -- passing through is precisely the thing the
    /// caller has determined it cannot do).
    pub(crate) async fn refuse_unserviceable_operation<G: Guest<Self>>(
        &self,
        guest: &mut G,
        sysno: reverie::syscalls::Sysno,
        fallback: Errno,
    ) -> Result<i64, Error> {
        refuse_unserviceable_operation_with(
            guest,
            self.cfg.panic_on_unsupported_syscalls,
            sysno,
            fallback,
            None,
        )
        .await
    }

    /// [`Self::refuse_unserviceable_operation`], with the backend's own
    /// description of why it cannot perform the operation, which a
    /// fail-closed refusal reports as its reason.
    pub(crate) async fn refuse_unserviceable_operation_because<G: Guest<Self>>(
        &self,
        guest: &mut G,
        sysno: reverie::syscalls::Sysno,
        fallback: Errno,
        reason: &str,
    ) -> Result<i64, Error> {
        refuse_unserviceable_operation_with(
            guest,
            self.cfg.panic_on_unsupported_syscalls,
            sysno,
            fallback,
            Some(reason),
        )
        .await
    }

    /// The end of a call whose lookup of `fd` failed though the guest holds
    /// `fd` open: one Detcore lists without a model of it, such as an eventfd
    /// or a signalfd received over `SCM_RIGHTS` from a process whose table it
    /// cannot see (`FileMetadata::present_unmodelled`). Linux would have served
    /// the call, so `EBADF` is a wrong answer, and the program that believed
    /// it would go on from there. Every such call comes here from the one
    /// place its result is known, whichever handler looked `fd` up; a call
    /// the kernel serves without that lookup (a close, a `dup`, a `poll`)
    /// never does.
    ///
    /// Under record and replay the `EBADF` stands, as before: the recording
    /// holds it, and both phases give the guest the same one.
    pub(crate) async fn refuse_unmodelled_descriptor<G: Guest<Self>>(
        &self,
        guest: &mut G,
        sysno: Sysno,
        fd: std::os::fd::RawFd,
    ) -> Result<i64, Error> {
        if self.cfg.recordreplay_modes {
            return Err(Errno::EBADF.into());
        }
        self.refuse_unserviceable_operation_because(
            guest,
            sysno,
            Errno::EBADF,
            &format!(
                "descriptor {fd} is open, but Hermit has no model of it: it was received from \
                 another process (SCM_RIGHTS), as an eventfd or signalfd whose state this \
                 process cannot learn, for example"
            ),
        )
        .await
    }

    /// A backend that does not implement a guest's call declines it with an
    /// errno and the typed refusal `operation` (`reverie::UnsupportedRefusal`),
    /// as for `flock` and for a signal it cannot deliver. Report that refusal
    /// by name ([`report_refusal_reason`]), and route it through the
    /// unsupported-operation policy
    /// ([`Self::refuse_unserviceable_operation_because`]), instead of handing
    /// the guest the backend's errno as if Linux had answered the call: a
    /// fail-closed run ends as a policy refusal, and a run that allows
    /// unsupported operations gives the guest the refusal's errno. Callers
    /// pass the handler's result right after the injection that may have been
    /// refused, since the next injection replaces the backend's record. A
    /// result that is not the refusal's errno, and a backend that records no
    /// refusal, pass through unchanged; a refusal of another operation passes
    /// the result through with a warning. No backend is named here: the policy
    /// is keyed on the backend's refusal alone.
    pub(crate) async fn report_backend_refusal<G: Guest<Self>>(
        &self,
        guest: &mut G,
        sysno: Sysno,
        operation: reverie::UnsupportedOperation,
        result: Result<i64, Error>,
    ) -> Result<i64, Error> {
        let errno = match &result {
            Err(Error::Errno(errno)) => *errno,
            _ => return result,
        };
        let Some(refusal) = guest.take_unsupported_refusal() else {
            return result;
        };
        let dettid = guest.thread_state().dettid;
        if refusal.operation != operation || refusal.errno != errno {
            tracing::warn!(
                "[dtid {dettid}] {sysno}: the backend's refusal ({:?}, {}) is not the one this \
                 call can be refused with ({operation:?}, {errno}): {}",
                refusal.operation,
                refusal.errno,
                refusal.diagnostic
            );
            // Judged as any other last refusal of an event is, as it would
            // have been had this call not taken it.
            judge_backend_refusal::<T, G>(guest, Some(refusal), sysno);
            return result;
        }
        report_refusal_reason(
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

    /// Record or replay a BLOCKING syscall without stalling the current thread (and thus
    /// deadlocking).  This uses a protocol of an extra resource request before/after the
    /// syscall to inform the scheduler that the thread is leaving/rejoining the runnable
    /// threads pool.
    ///
    /// This is only valid to use (1) in hermit record/replay modes, or (2)
    /// when we're in "hermit run", but we're NOT sequentializing threads, because in
    /// that case it's ok to use the blocking versions of system calls.
    pub async fn record_or_replay_blocking<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: Syscall,
    ) -> Result<i64, Error> {
        self.record_or_replay_blocking_with_mask(guest, call, None)
            .await
    }

    /// `record_or_replay_blocking`, running `after_grant` once the
    /// scheduler has granted the blocking request and before the call
    /// runs natively — the same mask and input-lease semantics, with a
    /// post-grant receipt point for callers that must prove admission
    /// happened (a receipt emitted before this point would only prove
    /// the route was chosen).
    pub async fn record_or_replay_blocking_then<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: Syscall,
        after_grant: impl FnOnce(&mut G),
    ) -> Result<i64, Error> {
        let dettid = guest.thread_state().dettid;
        let op_id = ExternalOpId::new(dettid, guest.thread_state().stats.syscall_count);
        self.record_or_replay_blocking_resource_then(
            guest,
            (call, call),
            ResourceID::BlockingExternalIO(op_id),
            None,
            false,
            after_grant,
        )
        .await
    }

    /// `record_or_replay_blocking`, with `run` the call that runs for `call`,
    /// or that replay serves: the scheduler, the checks and the continuation
    /// mask all see `call`. A kernel-run poll's restart is the one such pair:
    /// the guest's own `restart_syscall` runs for the poll
    /// (`Detcore::resume_kernel_poll`). Only x86_64 has `poll`.
    #[cfg(target_arch = "x86_64")]
    pub(crate) async fn record_or_replay_blocking_as<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: Syscall,
        run: Syscall,
    ) -> Result<i64, Error> {
        let dettid = guest.thread_state().dettid;
        let op_id = ExternalOpId::new(dettid, guest.thread_state().stats.syscall_count);
        self.record_or_replay_blocking_resource_then(
            guest,
            (call, run),
            ResourceID::BlockingExternalIO(op_id),
            None,
            false,
            |_| {},
        )
        .await
    }

    /// `record_or_replay_blocking` for a call that sleeps under its own
    /// temporary signal mask (`ppoll`, `pselect6`, or an `rt_sigsuspend` that
    /// finds a signal already pending): `blocked_signal_mask` is the mask the
    /// kernel installs for the call, read in this thread's turn
    /// (`Resources::blocked_signal_mask`). `None` means the call sleeps under
    /// the thread's own mask.
    pub async fn record_or_replay_blocking_with_mask<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: Syscall,
        blocked_signal_mask: Option<u64>,
    ) -> Result<i64, Error> {
        let dettid = guest.thread_state().dettid;
        let op_id = ExternalOpId::new(dettid, guest.thread_state().stats.syscall_count);
        self.record_or_replay_blocking_resource(
            guest,
            call,
            ResourceID::BlockingExternalIO(op_id),
            blocked_signal_mask,
            false,
        )
        .await
    }

    /// `record_or_replay_blocking` for a call that sleeps under a temporary
    /// mask its turn cannot vouch for (`Resources::blocked_signal_mask_unknown`):
    /// the scheduler records no sleeping mask for it.
    pub async fn record_or_replay_blocking_with_unknown_mask<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: Syscall,
    ) -> Result<i64, Error> {
        self.record_or_replay_blocking_with_unknown_mask_then(guest, call, |_| {})
            .await
    }

    /// `record_or_replay_blocking_with_unknown_mask`, running `after_grant` once
    /// the scheduler has granted the call and before it runs: after any
    /// sibling that ran while the request waited. In replay nothing else runs
    /// until the served call finishes; in recording a sibling turn may still
    /// run before the call enters the kernel.
    pub async fn record_or_replay_blocking_with_unknown_mask_then<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: Syscall,
        after_grant: impl FnOnce(&mut G),
    ) -> Result<i64, Error> {
        let dettid = guest.thread_state().dettid;
        let op_id = ExternalOpId::new(dettid, guest.thread_state().stats.syscall_count);
        self.record_or_replay_blocking_resource_then(
            guest,
            (call, call),
            ResourceID::BlockingExternalIO(op_id),
            None,
            true,
            after_grant,
        )
        .await
    }

    /// Execute the real `rt_sigsuspend` outside the runnable set while preserving
    /// its signal-only completion condition for the scheduler. `temporary_mask`
    /// is the mask the call sleeps under, as `Resources::blocked_signal_mask`
    /// describes.
    pub async fn record_or_replay_rt_sigsuspend<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::RtSigsuspend,
        temporary_mask: u64,
    ) -> Result<i64, Error> {
        let dettid = guest.thread_state().dettid;
        let op_id = ExternalOpId::new(dettid, guest.thread_state().stats.syscall_count);
        let result = self
            .record_or_replay_blocking_resource(
                guest,
                call.into(),
                ResourceID::BlockingRtSigsuspend(op_id),
                Some(temporary_mask),
                false,
            )
            .await;
        // Linux's rt_sigsuspend ends only with ERESTARTNOHAND, which a handler
        // turns into EINTR and never restarts. The host call reports
        // ERESTARTSYS instead when the signal reached the thread before the
        // call ran, which depends on host timing; under SA_RESTART the guest
        // then slept again where Linux returns
        // (https://github.com/rrnewton/hermit/issues/4320). This fixes the
        // result and the restart only: in that case the call never ran, so
        // the kernel never installed its temporary mask, and the handler runs
        // under the thread's pre-call mask, still a host-timed difference when
        // the two masks differ (https://github.com/rrnewton/hermit/issues/4338).
        // Whether the kernel ran the call, before that normalization hides it
        // (`signal_shadow::kernel_ran_the_wait`). A replayed result is not
        // taken as evidence, so under replay the wait never counts as run.
        if !self.cfg.replaying {
            let ran = !matches!(result, Err(Error::Errno(Errno::ERESTARTSYS)));
            super::signal_shadow::note_wait_ran(guest, ran);
        }
        match result {
            Err(Error::Errno(Errno::ERESTARTSYS)) => Err(Errno::ERESTARTNOHAND.into()),
            other => other,
        }
    }

    async fn record_or_replay_blocking_resource<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: Syscall,
        blocking_resource: ResourceID,
        blocked_signal_mask: Option<u64>,
        blocked_signal_mask_unknown: bool,
    ) -> Result<i64, Error> {
        self.record_or_replay_blocking_resource_then(
            guest,
            (call, call),
            blocking_resource,
            blocked_signal_mask,
            blocked_signal_mask_unknown,
            |_| {},
        )
        .await
    }

    /// `record_or_replay_blocking_resource`, running `after_grant` between the
    /// grant and the call, and running `run` for `call`
    /// (`record_or_replay_blocking_as`).
    async fn record_or_replay_blocking_resource_then<G: Guest<Self>>(
        &self,
        guest: &mut G,
        (call, run): (Syscall, Syscall),
        blocking_resource: ResourceID,
        blocked_signal_mask: Option<u64>,
        blocked_signal_mask_unknown: bool,
        after_grant: impl FnOnce(&mut G),
    ) -> Result<i64, Error> {
        // D41 (A5 step 3c.1c): the first statement of every background
        // external call and `rt_sigsuspend`, the two kernel-run families
        // filed here, before anything below refuses, files or runs it.
        if let Some(refused) = kernel_run_entry_refusal(guest)? {
            return Err(refused);
        }
        // A host wait on descriptors that may include a timerfd on virtual
        // time would never see it readable (`crate::syscalls::timerfd`).
        crate::syscalls::timerfd::refuse_host_wait_for(guest, call);
        let dettid = guest.thread_state().dettid;
        let op_id = match &blocking_resource {
            ResourceID::BlockingExternalIO(op_id) | ResourceID::BlockingRtSigsuspend(op_id) => {
                *op_id
            }
            _ => unreachable!("blocking syscall helper requires a blocking resource"),
        };
        // Replay serves some of these calls from the recording, so they cannot block.
        // They still run in the background, as they did during recording, so that the
        // schedule matches the recording's. The flag makes the scheduler commit no
        // other turn until they finish. Otherwise a stand-in descriptor that replay
        // creates for an accepted connection could take its slot before or after
        // another thread's open or close, and which of these calls had finished, and
        // so the order in which they rejoin, would depend on host timing
        // (https://github.com/rrnewton/hermit/pull/3871).
        let replay_served_from_log = self.cfg.replaying
            && (replay_serves_blocking_call_from_log(call)
                || replay_serves_socket_call_from_log(guest, call));
        // Internal-vs-external fd classification happens at the call sites that hold the
        // typed, nonblockize-able syscall (see execute_nonblockable_fd_syscall):
        // container-internal pipes are routed to the InternalIOPolling nonblockize-retry
        // path and must NOT reach this external-blocking protocol. BlockingExternalIO
        // deschedules the thread to run in the background and rejoin nondeterministically,
        // which is unsafe for a pipe whose reader and writer are interdependent -- doing
        // so is the root cause of the record/replay pipe deadlock. The remaining callers
        // (external poll, wait4) are external by construction (their fd is not a single
        // extractable internal pipe). Guard the invariant in debug builds while the
        // deterministic scheduler is active. With thread sequentialization disabled,
        // resource requests are no-ops and internal pipes intentionally use a blocking
        // host syscall, as documented by this method.
        debug_assert!(
            !self.cfg.sequentialize_threads || !syscall_targets_internal_fd(guest, call),
            "record_or_replay_blocking (BlockingExternalIO) reached for an internal fd \
             (pipe or socketpair endpoint) on syscall {}; internal fds must use the \
             InternalIOPolling path",
            call.name()
        );
        // Classify the actual substituted native buffers before releasing
        // the turn. EntryImport snapshots alone do not make indirect kernel
        // inputs immutable. The lease survives native return and decoder
        // copyout until the matching continuation really admits this task.
        let input_access = crate::reserved_input::BackgroundAccess::acquire(guest, run)?;
        crate::reserved_input::before_native_call(guest, run)?;
        {
            let mut rsrcs = Resources::new(dettid);
            // With sequentialization enabled, only truly EXTERNAL endpoints reach here.
            // Without it, resource_request is a no-op and internal fds may block directly.
            rsrcs.reads_signalfd = matches!(blocking_resource, ResourceID::BlockingExternalIO(_))
                && call_reads_signalfd(guest, call);
            if matches!(blocking_resource, ResourceID::BlockingExternalIO(_)) {
                rsrcs.read_fd =
                    read_family_fd(call).map(|fd| (guest.thread_state().files_id(), fd));
            }
            rsrcs.insert(blocking_resource, Permission::RW);
            rsrcs.fyi(call.name());
            rsrcs.blocked_signal_mask = blocked_signal_mask;
            rsrcs.blocked_signal_mask_unknown = blocked_signal_mask_unknown;
            rsrcs.replay_served_from_log = replay_served_from_log;
            // A send leaving the turn reports a possible pass-out with this
            // request (`Detcore::passes_descriptors_out_outside_the_turn`).
            Detcore::<T>::passes_descriptors_out_outside_the_turn(guest, call);
            resource_request(guest, rsrcs).await;
        }
        // The grant took this thread out of the run's sequence: until its
        // continuation's grant below it holds no turn, and a controlled run
        // refuses a scheduling choice it asks for by name.
        crate::choice::SchedulingChoices::leave_turn(
            &mut guest.thread_state_mut().choices,
            crate::choice::OffTurn::BackgroundedCall,
        );
        after_grant(guest);
        // Race probes (docs/RACE_PROBES.md) may delay the call or its rejoin;
        // both are host timing this protocol already treats as nondeterministic.
        crate::race_probe::delay(crate::race_probe::BG_PRE_CALL).await;
        tracing::trace!(
            "Guest proceeding to execute potentially blocking call {}...",
            call.name()
        );
        let res = {
            // This explicit child owner was created before grant release and
            // owns these exact background leases. It replaces the enclosing
            // callback's observation binding only for this native operation.
            let mut native_guest = reverie::NativeOperationGuest::<_, Self>::optional(
                guest,
                input_access
                    .as_ref()
                    .map(|access| access.native_operation()),
            )?;
            self.record_or_replay_preserving_tool_errors(&mut native_guest, run)
                .await
        };
        let native_returned = res.is_ok() || matches!(&res, Err(Error::Errno(_)));
        if native_returned && let Some(access) = &input_access {
            access.returned()?;
        }
        crate::race_probe::delay(crate::race_probe::BG_POST_CALL).await;
        // N.B. BlockingExternalIO is a "oneshot" resource, so no need to release
        // explicitly here:
        {
            let mut rsrcs = Resources::new(dettid);
            rsrcs.insert(ResourceID::BlockedExternalContinue(op_id), Permission::RW);
            rsrcs.fyi(call.name());
            // The mask the thread is stopped under here, as the scheduler may
            // decide from it before this turn (`BlockedPool::continuation_masks`).
            match continuation_mask(call, &res) {
                ContinuationMask::Temporary => {
                    rsrcs.blocked_signal_mask = blocked_signal_mask;
                    rsrcs.blocked_signal_mask_unknown = blocked_signal_mask_unknown;
                }
                ContinuationMask::Unknown => rsrcs.blocked_signal_mask_unknown = true,
                ContinuationMask::Restored => {}
            }
            resource_request(guest, rsrcs).await;
        }
        crate::choice::SchedulingChoices::rejoin_turn(&mut guest.thread_state_mut().choices);
        if native_returned && let Some(access) = input_access {
            // Synchronous retirement, before any subsequent yield or RPC.
            access.readmitted()?;
        }
        res
    }

    /// Whether [`Self::execute_nonblockable_fd_syscall`] runs `call` as a
    /// blocking call outside this thread's turn
    /// ([`Self::record_or_replay_blocking`]), where other threads may run
    /// before the kernel reads the call's arguments: without sequentialized
    /// threads, for an external descriptor under record and replay, for a
    /// descriptor that is blocking in the kernel as well, and where the
    /// descriptor cannot be classified. Decided as that function decides it.
    pub(crate) fn nonblockable_call_runs_outside_turn<G, C>(&self, guest: &mut G, call: C) -> bool
    where
        G: Guest<Self>,
        C: NonblockableSyscall + Into<Syscall> + Copy,
    {
        let wrapped: Syscall = call.into();
        if inherited_read_must_announce_blocking(guest, wrapped) {
            return true;
        }
        match ioaction_based_on_fd_status(guest, call) {
            Err(_) => true,
            Ok(action) => {
                !self.cfg.sequentialize_threads
                    || (self.cfg.recordreplay_modes && !syscall_targets_internal_fd(guest, wrapped))
                    || action == IOAction::Blocking
            }
        }
    }

    /// Executes a nonblockable syscall according to the following strategy:
    /// - Record mode: Execute possibly blocking syscall
    /// - Run mode: Transform the syscall to nonblocking if required before executing
    ///
    /// These are fd-oriented syscalls in the sense that whether they block or not depends
    /// on whether NONBLOCK was set on the corresponding file descriptor.
    pub async fn execute_nonblockable_fd_syscall<
        G: Guest<Self>,
        C: SyscallInfo + NonblockableSyscall + Into<Syscall>,
    >(
        &self,
        guest: &mut G,
        call: C,
    ) -> Result<i64, Error> {
        let wrapped: Syscall = call.into();

        // Inherited external input (a discovered terminal or controller
        // pipe) announces one blocking kernel read whatever descriptor
        // type classification gave it and whatever Detcore's cached flags
        // say: another holder of the shared open file description may
        // have cleared the kernel's `O_NONBLOCK` since (`fs/fcntl.c`
        // `setfl`), so a `PassThru` chosen from stale cached flags could
        // wait in the kernel holding the scheduler turn. The handlers'
        // inherited arms take this route directly; this keeps it for
        // every other caller (`inherited_read_must_announce_blocking`).
        if inherited_read_must_announce_blocking(guest, wrapped) {
            return self.record_or_replay_blocking(guest, wrapped).await;
        }

        let action = match ioaction_based_on_fd_status(guest, call) {
            Ok(action) => action,
            Err(errno) => {
                // Descriptor metadata is advisory for choosing an execution strategy. If the
                // descriptor is invalid or cannot be classified, execute through the
                // scheduler-safe blocking path and let the kernel provide the syscall errno.
                // Returning the metadata error (or panicking on it) can change Linux error
                // precedence, for example connect(-1, invalid_sockaddr, ...).
                tracing::trace!(
                    "NonblockableSyscall: fd classification failed with {}; executing kernel-authoritatively: {}",
                    errno,
                    call.name()
                );
                return self.record_or_replay_blocking(guest, wrapped).await;
            }
        };

        // Is this operation on a container-INTERNAL fd (a pipe, a socketpair
        // endpoint, or a socket whose peer is a guest)? Internal fds are made
        // physically nonblocking even in record/replay (see handle_pipe2,
        // handle_socketpair and classify_socket_peer), so they can take the
        // deterministic InternalIOPolling nonblockize-and-retry path. They must NOT be
        // forced onto the BlockingExternalIO path in R/R: a reader and its paired
        // writer are not independent, so descheduling the reader as "external
        // blocking IO" deadlocks the sequentialized scheduler (the documented R/R pipe
        // hang), and a one-shot read on the physically nonblocking fd returns EAGAIN.
        // Truly external endpoints (host fds, network sockets, sockets whose peer
        // is a host process) still use BlockingExternalIO.
        let internal_fd = syscall_targets_internal_fd(guest, wrapped);

        if !self.cfg.sequentialize_threads
            || (self.cfg.recordreplay_modes && !internal_fd)
            || action == IOAction::Blocking
        {
            tracing::trace!(
                "NonblockableSyscall: executing in blocking mode after all: {}",
                call.name()
            );
            // We let these have nondeterminstic timing in record mode:
            Ok(self.record_or_replay_blocking(guest, wrapped).await?)
            // If in the future we want to record EXTERNAL network traffic only, we have a
            // challenge to overcome.  We don't know if we need to record until after the
            // accept completes, so we need an API for *post-facto* recording.
        } else if action == IOAction::NonblockizeRetry {
            tracing::trace!(
                "NonblockableSyscall: converting to nonblocking syscall (internal polling): {}",
                call.name()
            );
            let mut rsrc = Resources::new(guest.thread_state().dettid);
            rsrc.insert(ResourceID::InternalIOPolling, Permission::W);
            rsrc.fyi(call.name());
            // A later part of a call run in parts files this fresh request
            // without the guest having resumed since the previous part,
            // which transferred bytes: on the wire it is retry number 1
            // after progress, not a new call's first attempt, so the
            // scheduler does not count its grant as guest progress for
            // the SIGCHLD fence (`Scheduler::unblock_guest`).
            if guest
                .thread_state()
                .call_parts
                .as_ref()
                .is_some_and(|parts| parts.progress)
            {
                rsrc.upgraded_from_attempt = 1;
                rsrc.previous_attempt_made_progress = true;
            }
            // Binary record/replay keeps the internal-FD authority captured at
            // entry, as its existing FIFO-open policy requires. Plain runs
            // instead need revocable proof of closed guest membership.
            if self.cfg.recordreplay_modes {
                rsrc.polls_guest_state_only = internal_fd;
                refresh_guest_poll_state(guest, wrapped, &mut rsrc);
            } else {
                (rsrc.polls_guest_state_only, rsrc.relies_on_guest_held_marks) =
                    single_fd_poll_readiness(guest, wrapped, internal_fd);
            }
            // A named FIFO may also be held by a process outside the guest.
            rsrc.polls_a_named_fifo =
                internal_fd && get_fd(wrapped).is_some_and(|fd| is_named_fifo(guest, fd));
            // A pipe read: a recorded private `SIGCHLD` ends it as on Linux.
            rsrc.private_sigchld_decides = reads_a_pipe(guest, wrapped);
            // ... and names the read it polls for, which binds a SIGALRM
            // reserved for one of its probes (`Scheduler::reserve_sigalrm_poll`).
            if rsrc.private_sigchld_decides {
                rsrc.read_fd =
                    read_family_fd(wrapped).map(|fd| (guest.thread_state().files_id(), fd));
            }
            // A read waits for data, a write for room (`--pipe-wake-latency`).
            rsrc.polls_channel = crate::pipe_wake::poll_of(&wrapped).and_then(|(fd, wants)| {
                self.pipe_channel_end(guest, fd)
                    .map(|end| Box::new((end.channel, wants)))
            });
            // In record/replay mode, route an internal-fd (pipe or socketpair) read/write through the
            // record/replay subtool so its data is captured on record and reproduced on
            // replay (see retry_nonblocking_syscall). In plain `hermit run` there is no
            // recorder, so execute directly (subtool = None).
            let subtool = (self.cfg.recordreplay_modes && internal_fd).then_some(self);
            // A logically blocking read of a pseudoterminal end waits by
            // its line discipline's rules, which the physical
            // `O_NONBLOCK` Detcore forced at the open switches off in
            // the kernel: outside canonical mode `VMIN`/`VTIME` decide
            // when the read completes (`n_tty_read`, drivers/tty/n_tty.c
            // in Linux v6.12: `VMIN=0, VTIME>0` is a timed read that
            // returns 0, `VMIN>0` waits for that many bytes with `VTIME`
            // as the inter-byte timer once one arrives, and `VMIN=0,
            // VTIME=0` polls). The settings are the kernel's, through
            // whichever alias set them (`pty_end`), read here and again
            // when the read takes the terminal's reader lock after waiting
            // for it, as `n_tty_read` reads them once it holds the lock;
            // the timed forms become a virtual-clock deadline from that
            // moment. The read's attempts are made by `pty_read_attempt`
            // (`ThreadState::pty_read`): readiness is only ever what a
            // nonblocking attempt in this turn answers, never a queued
            // count. A master reads as the raw stream its discipline
            // always holds: whatever is there, at least one byte; in
            // packet mode, one attempt per turn (`PtyEnd::completion`).
            // A read whose handler future ended without returning
            // (`end_pty_read`) must not leave its state to a later call on
            // a reused descriptor number, nor the terminal's reader lock it
            // held: `end_pty_read` releases that lock as it forgets the
            // read. Dropping the state alone would leave the terminal's
            // other readers waiting until this thread deregisters.
            end_pty_read(guest).await;
            let pty = pty_read_fd(wrapped)
                .filter(|_| !call.flags_forbid_waiting())
                .and_then(|fd| {
                    guest
                        .thread_state()
                        .with_detfd(fd, |detfd| {
                            (detfd.ty() == FdType::Pty)
                                .then(|| (fd, detfd.status_flags(), detfd.open_file_id()))
                        })
                        .ok()
                        .flatten()
                });
            if let Some((fd, status_flags, open_file)) = pty {
                let entry = thread_observe_time(guest).await;
                let end = self.pty_end(guest, fd).await;
                if let Some(completion) = end.completion() {
                    // A minimum read may wait with nothing attempted while
                    // another reader holds the terminal, so the checks
                    // Linux makes before waiting run now, in its order
                    // (`pty_validate_before_wait`), which also gives the
                    // capped count.
                    let call_total = pty_validate_before_wait(guest, status_flags, wrapped)?;
                    if call_total > 0 {
                        guest.thread_state_mut().pty_read = Some(PtyRead {
                            fd,
                            completion,
                            key: end.key(open_file),
                            holds: false,
                            lock_waited: false,
                            entry: Some(entry),
                            started: None,
                            call_total,
                            total: pty_completion_total(completion, call_total),
                            taken: 0,
                            last_progress: None,
                            pieces: pty_read_pieces(guest, wrapped),
                        });
                    }
                }
            }
            // A logically blocking socket call waits only as long as the
            // socket's timeout allows: `SO_RCVTIMEO` for a receive or an
            // accept, `SO_SNDTIMEO` for a send or a connect
            // (`socket_timeout_fd`). The socket is physically nonblocking,
            // so no kernel timeout can fire; without a deadline the retry
            // below would poll forever instead of giving Linux's answer
            // for a wait that outlasts the timeout: EAGAIN for a send
            // (`sock_alloc_send_pskb`, net/core/sock.c:2936,2951-2956),
            // a receive (`__unix_dgram_recvmsg`,
            // net/unix/af_unix.c:2611-2615), an accept and an AF_UNIX
            // connect (net/unix/af_unix.c:1720-1733) -- but EINPROGRESS
            // for a TCP connect, which is already in progress when it
            // gives up waiting and continues in the background
            // (`inet_stream_connect`, net/ipv4/af_inet.c:690-703), all at
            // v6.17. The timeout and the connect's family are read once
            // here and the entry time below, as Linux reads the timeout
            // once when the call begins; the interrupt class the retry
            // loop uses derives from this same snapshot (passed to the
            // retry loop), not from a second read after the entry time's
            // yield, across which a setsockopt through an alias could
            // have changed it. An `Unknown` model (a setsockopt whose
            // value Detcore could not read) keeps the unbounded wait, as
            // it does for the interrupt errno.
            let socket_timeout = socket_timeout_fd(wrapped).and_then(|(fd, direction)| {
                guest
                    .thread_state()
                    .with_detfd(fd, |detfd| {
                        matches!(detfd.ty(), FdType::Socket).then(|| match direction {
                            SocketTimeoutDirection::Receive => detfd.receive_timeout(),
                            SocketTimeoutDirection::Send => detfd.send_timeout(),
                        })
                    })
                    .ok()
                    .flatten()
            });
            let entry_interrupt_errno = socket_timeout.map(|timeout| {
                socket_timeout_interrupt_errno(call.signal_interrupt_errno(), Some(timeout))
            });
            let connect_family = match wrapped {
                Syscall::Connect(connect) => connect
                    .uservaddr()
                    .and_then(|addr| guest.memory().read_value(addr.cast::<u16>()).ok()),
                _ => None,
            };
            let expiry = socket_timeout_expiry(wrapped, connect_family);
            // A pty read's deadlines are its own attempts' (`pty_read_attempt`),
            // started when it takes the terminal's reader lock, not here; a
            // signal ends its wait with the restart errno as `n_tty_read`
            // ends it.
            let immediate_expiry = matches!(socket_timeout, Some(ReceiveTimeout::Immediate));
            let maybe_timeout = match socket_timeout {
                Some(ReceiveTimeout::After(duration)) => {
                    Some((thread_observe_time(guest).await + duration, Err(expiry)))
                }
                Some(ReceiveTimeout::Immediate) => {
                    Some((thread_observe_time(guest).await, Err(expiry)))
                }
                _ => None,
            };
            // Under `hermit record` with real time, a socket timeout also
            // carries a host deadline on every attempt's request, made once
            // here from one recorded read; an immediate timeout ends inline
            // and files none. The sequence counts this thread's polling
            // waits, on both sides alike, so replay checks the same wait. A
            // signal that stops the read ends the call as an interrupted
            // arming read maps the wait's own interrupt errno, Linux's
            // `sock_intr_errno` of the timeout (`socket_timeout_interrupt_errno`).
            if let Some(ReceiveTimeout::After(duration)) = socket_timeout
                && self.timed_waits_on_host_clock()
                && let Some((virtual_deadline, _)) = maybe_timeout
            {
                let thread_state = guest.thread_state_mut();
                thread_state.host_poll_seq += 1;
                let seq = thread_state.host_poll_seq;
                let restart =
                    socket_timeout_interrupt_errno(call.signal_interrupt_errno(), socket_timeout);
                rsrc.host_deadline = Some(
                    self.recorded_host_monotonic_ns_arming(
                        guest,
                        crate::scheduler::expiry_log::ExpiryKind::Socket,
                        restart,
                    )
                    .await?
                    .saturating_add(u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)),
                );
                rsrc.host_poll = Some(crate::resources::HostPollSpec {
                    kind: crate::scheduler::expiry_log::ExpiryKind::Socket,
                    seq,
                    virtual_deadline,
                });
            }
            let result = retry_nonblocking_syscall_helper(
                guest,
                call,
                rsrc,
                maybe_timeout,
                subtool,
                entry_interrupt_errno,
                immediate_expiry,
            )
            .await;
            end_pty_read(guest).await;
            Ok(result?)
        } else {
            assert!(action == IOAction::PassThru);
            tracing::trace!(
                "NonblockableSyscall: just passing it through: {}",
                call.name()
            );
            if let Some(result) = self.pty_nonblocking_read(guest, wrapped).await {
                return result;
            }
            // Otherwise, the socket was already nonblocking, so we can safely execute it just once.
            self.record_or_replay_preserving_tool_errors(guest, wrapped)
                .await
        }
    }

    /// A read of a pseudoterminal end the guest made nonblocking: one turn,
    /// under the terminal's reader lock, never a wait. Linux's checks come
    /// first (`pty_validate_before_wait`): a call they refuse, or one with
    /// a zero count, takes the guest's own attempt, which answers with the
    /// kernel's error (`EBADF`, `EFAULT`, `EINVAL`, `EOPNOTSUPP`) or its 0.
    /// Then `EAGAIN` while another live reader holds the lock, as
    /// `n_tty_read`'s `mutex_trylock` answers it (drivers/tty/n_tty.c:2207-2209
    /// in Linux v6.12), canonical or not. Otherwise a canonical read (and a
    /// packet-mode master) makes its one attempt; every other read drains,
    /// and answers the bytes it takes, or the drain's own last answer when
    /// it takes none (`EAGAIN`, or the `VMIN=0, VTIME=0` form's or a lone
    /// `VEOF`'s 0, n_tty.c:2265-2269, 1984-1987). A single attempt would
    /// answer only what the line discipline had been handed by then, which
    /// the kernel's flip-buffer worker decides; the drain's last attempt
    /// answers after the kernel flushed it. `None` for every other call.
    async fn pty_nonblocking_read<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: Syscall,
    ) -> Option<Result<i64, Error>> {
        let fd = pty_read_fd(call)?;
        let (open_file, status_flags) = guest
            .thread_state()
            .with_detfd(fd, |detfd| {
                (detfd.ty() == FdType::Pty).then(|| (detfd.open_file_id(), detfd.status_flags()))
            })
            .ok()
            .flatten()?;
        let end = self.pty_end(guest, fd).await;
        let completion = end.completion()?;
        let call_total = pty_validate_before_wait(guest, status_flags, call).ok()?;
        if call_total == 0 {
            return None;
        }
        let key = end.key(open_file);
        if let Some(key) = key {
            let acquire = crate::tool_global::PtyReaderControl::Acquire(key);
            if !crate::tool_global::pty_reader(guest, acquire).await {
                return Some(Err(Errno::EAGAIN.into()));
            }
        }
        let result = if completion == PtyReadCompletion::Stream {
            guest.inject_with_retry(call).await.map_err(Error::from)
        } else {
            let read = PtyRead {
                fd,
                completion,
                key,
                holds: true,
                lock_waited: false,
                entry: None,
                started: None,
                call_total,
                total: pty_completion_total(completion, call_total),
                taken: 0,
                last_progress: None,
                pieces: pty_read_pieces(guest, call),
            };
            let (taken, end) = pty_drain(guest, &read, call).await;
            match end {
                _ if taken > 0 => Ok(taken as i64),
                PtyDrainEnd::Full | PtyDrainEnd::Zero => Ok(0),
                PtyDrainEnd::Empty => Err(Errno::EAGAIN.into()),
                PtyDrainEnd::Error(errno) => Err(errno.into()),
            }
        };
        if let Some(key) = key {
            let release = crate::tool_global::PtyReaderControl::Release(key);
            crate::tool_global::pty_reader(guest, release).await;
        }
        Some(result)
    }

    /// Which pseudoterminal end `fd` names (`pty_read_fd`'s callers have
    /// typed it `Pty`), by an injected `fstat`. For a slave, also the
    /// kernel's own termios (`pty_termios`), so a `tcsetattr` through any
    /// alias -- another descriptor, another open of the same terminal, the
    /// master -- is the copy the read completes by, as it is for the
    /// kernel; and its reader-lock key, its devpts instance and device
    /// number, which every open of that terminal shares. For a master,
    /// whether it is in packet mode (`pty_packet_mode`). `Unknown` for a
    /// discipline other than `N_TTY`, and where a slave's query fails (a
    /// hung-up slave's `TCGETS` fails): the read then keeps the plain
    /// stream route, and the kernel's attempt answers.
    async fn pty_end<G: Guest<Self>>(&self, guest: &mut G, fd: i32) -> PtyEnd {
        let Ok(stat) = self.inject_fstat(guest, fd).await else {
            return PtyEnd::Unknown;
        };
        if !crate::fd::is_pty_slave_device(stat.st_mode, stat.st_rdev) {
            return if crate::fd::is_pty_device(stat.st_mode, stat.st_rdev) {
                PtyEnd::Master {
                    packet: pty_packet_mode(guest, fd).await,
                }
            } else {
                PtyEnd::Unknown
            };
        }
        match pty_termios(guest, fd).await {
            Some(termios) => PtyEnd::Slave {
                termios,
                key: Some(crate::tool_global::PtyReaderKey::Slave {
                    dev: stat.st_dev,
                    rdev: stat.st_rdev,
                }),
            },
            None => PtyEnd::Unknown,
        }
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(#547)
    /// Complete a logically blocking pipe writev after Hermit has made the pipe physically
    /// nonblocking. A positive short write is an implementation artifact here: without
    /// O_NONBLOCK, Linux blocks until the full vector is written unless a signal or error
    /// interrupts it. Atomic vectors retain a private iovec snapshot for every retry; larger
    /// vectors advance a positive short-write remainder through scalar writes.
    pub async fn execute_blocking_pipe_writev<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::Writev,
        expected_open_file: OpenFileId,
    ) -> Result<i64, Error> {
        const MAX_IOVECS: usize = 1024;
        // Linux limits a single vectored transfer to INT_MAX rounded down to a page.
        let max_rw_count = crate::page::max_rw_count();
        // Linux guarantees pipe writes through this size are atomic.
        const PIPE_BUF: usize = 4096;
        // Every backend provides at least 512 bytes of tool scratch. Linux's
        // own fast-iovec path is smaller; this covers common vectors.
        const STACK_IOVECS: usize = 32;

        let Some(iov_addr) = call.iov() else {
            return self.execute_nonblockable_fd_syscall(guest, call).await;
        };
        if call.len() == 0 || call.len() > MAX_IOVECS {
            return self.execute_nonblockable_fd_syscall(guest, call).await;
        }

        let iovecs: Vec<(usize, usize)> = {
            let mut raw_iovecs = vec![
                libc::iovec {
                    iov_base: std::ptr::null_mut(),
                    iov_len: 0,
                };
                call.len()
            ];
            guest
                .memory()
                .read_plain_values(iov_addr, &mut raw_iovecs)?;
            raw_iovecs
                .into_iter()
                .map(|iovec| (iovec.iov_base as usize, iovec.iov_len))
                .collect()
        };
        // The array as the call began, in the form the guest's own `writev`
        // copies it: that attempt may come after another thread has run
        // (`EntryImport`), unlike the later ones, which write from `iovecs`.
        // Boxed, so the call's future stays small (`hot_path_futures_stay_small`).
        let entry_import =
            EntryImport::capture(&guest.memory(), &Syscall::Writev(call)).map(Box::new);
        let requested = iovecs.iter().try_fold(0usize, |total, (_, length)| {
            total.checked_add(*length).ok_or(Errno::EINVAL)
        })?;
        if requested > isize::MAX as usize {
            return Err(Errno::EINVAL.into());
        }
        let target = requested.min(max_rw_count);
        if target == 0 {
            return self.execute_nonblockable_fd_syscall(guest, call).await;
        }

        let atomic_pipe_write = target <= PIPE_BUF;

        tracing::trace!(
            "NonblockableSyscall: converting to nonblocking syscall (internal polling): writev"
        );
        let guest_held = syscall_targets_guest_held_fd(guest, call.into());
        let mut resources = pipe_writev_resources(guest.thread_state().dettid, call, guest_held);
        resources.polls_a_named_fifo = is_named_fifo(guest, call.fd());
        resources.polls_guest_state_only = self.cfg.recordreplay_modes
            || resources.polls_guest_state_only
            || resources.polls_a_named_fifo;
        resources.polls_channel = self
            .pipe_channel_end(guest, call.fd())
            .map(|end| Box::new((end.channel, crate::pipe_wake::Wants::Space)));
        let subtool = self.cfg.recordreplay_modes.then_some(self);
        let mut current = Syscall::Writev(call);
        let mut written_total = 0usize;

        // Keep ordinary signals pending while the scheduler and the target-side
        // disposition check decide whether a wakeup interrupts this write. The
        // ptrace-owned backends need the explicit mask while inspecting the
        // target's current disposition.
        let blocked_mask = blocked_signal_mask();
        let mut stack = guest.stack().await;
        let atomic_scratch_iov = if atomic_pipe_write && iovecs.len() <= STACK_IOVECS {
            let mut raw_iovecs = [libc::iovec {
                iov_base: std::ptr::null_mut(),
                iov_len: 0,
            }; STACK_IOVECS];
            for (raw, (base, length)) in raw_iovecs.iter_mut().zip(&iovecs) {
                raw.iov_base = *base as *mut libc::c_void;
                raw.iov_len = *length;
            }
            let scratch_iov: Addr<libc::iovec> = stack.push(raw_iovecs).cast();
            Some(scratch_iov.as_raw())
        } else {
            None
        };
        let blocked_mask_addr = stack.push(blocked_mask);
        let old_mask_addr = stack.reserve::<KernelSigset>();
        let turn_mask_cell = stack.reserve::<KernelSigset>();
        let action_addr = stack.reserve::<KernelSigaction>();
        let _mask_guard = stack.commit()?;
        // A parked pipe write under the in-guest delivery gate (A5 step 3c.1c,
        // D50 reader 1) installs no private mask: once an attempt would wait
        // for room, the design's deliverable set under the thread's published
        // mask decides (`gated_wait_ends`).
        let gated = guest.config().in_guest_signal_delivery;
        let checks_at_turn =
            !gated && decides_interruption_at_turn(guest, guest_signal_state_task(guest));
        // Where the turn decides (`read_turn_signals`), the state is read, and
        // the first attempt made, in the slice of the call's own entry, as the
        // scalar writer's first attempt is, under the guest's own mask: that
        // attempt is the guest's own `writev`, which the backend runs as plain
        // ptrace runs it, with every pending signal left queued in the kernel,
        // and a copy pending at entry ends the call after it (rules 5 and 6).
        // No other thread runs between Detcore's snapshot of the iovec array,
        // taken as it handles the call, and that attempt, so the kernel imports
        // the array Detcore copied, which every later attempt writes from. A
        // rewrite that lands before the snapshot (while the call waits at a
        // checkpoint before its handler runs) is one Linux could also see,
        // before the call imports the array.
        // Requesting a turn first let another thread rewrite the array before
        // the import, and an atomic write to a full pipe then wrote its bytes
        // (writev_determinism's atomic full-pipe case, which reverted the
        // first landing of R2b-1). Only a call that goes on polling installs the
        // private mask, through `KernelSignalWait::block`, in the same turn
        // (`install_turn_mask`); no copy that ends the call is pending then,
        // and one Linux discarded at send is held until the call returns.
        // Installing it first let two such copies stop the installation, and
        // the backend's single held slot kept only the second (the Claude
        // implementation review of R2b-1, F2;
        // https://github.com/rrnewton/reverie/issues/1012).
        let mut first_turn = if checks_at_turn {
            let turn = read_turn_signals(guest, None, 0, NamedRealTime::ByDisposition).await?;
            Some((ResumeStatus::Normal, turn))
        } else {
            None
        };
        let mut turn_wait = checks_at_turn
            .then(|| KernelSignalWait::new(guest, 0, false, call.signal_interrupt_errno()));
        let mut turn_mask: Option<KernelSigset> = None;
        let guest_signal_mask = if checks_at_turn || gated {
            0
        } else {
            block_signals_for_disposition(guest, blocked_mask_addr, old_mask_addr).await?
        };

        let result: Result<i64, Error> = loop {
            let written_before = written_total;
            // A cross-task signal can replace the initial scheduler request,
            // before the first physical attempt, as well as a later retry.
            let (status, turn) = match first_turn.take() {
                Some((status, turn)) => (status, Some(turn)),
                None => {
                    if let Some(wait) = turn_wait.as_mut()
                        && turn_mask.is_none()
                    {
                        match install_turn_mask(guest, wait, turn_mask_cell).await {
                            Ok(mask) => turn_mask = Some(mask),
                            Err(Error::Errno(errno)) => {
                                break if written_total > 0 {
                                    Ok(written_total as i64)
                                } else {
                                    Err(errno.into())
                                };
                            }
                            Err(error) => break Err(error),
                        }
                    }
                    refresh_guest_poll_state(guest, call.into(), &mut resources);
                    let status = resource_request(guest, resources.clone()).await;
                    let turn = if checks_at_turn {
                        // A named signal counts if the guest's own mask leaves
                        // it unblocked; the private mask keeps every such
                        // signal pending until this read.
                        match read_turn_signals(
                            guest,
                            turn_mask,
                            committed_signals(&status),
                            NamedRealTime::ByDisposition,
                        )
                        .await
                        {
                            Ok(turn) => Some(turn),
                            Err(error) => break Err(error),
                        }
                    } else {
                        None
                    };
                    (status, turn)
                }
            };
            if turn.is_none() && !gated {
                let disposition = match wait_signal_disposition(
                    guest,
                    status.clone(),
                    &guest_signal_mask,
                    action_addr,
                    true,
                )
                .await
                {
                    Ok(disposition) => disposition,
                    Err(error) => break Err(error),
                };
                if matches!(status, ResumeStatus::Signaled(_))
                    && let Some(result) =
                        interrupted_write_result(&call, written_total, disposition)
                {
                    break result;
                }
            }

            if resources.poll_attempt > 0
                && !guest
                    .thread_state()
                    .with_detfd(call.fd(), |detfd| {
                        detfd.open_file_id() == expected_open_file
                    })
                    .unwrap_or(false)
            {
                break if written_total > 0 {
                    Ok(written_total as i64)
                } else {
                    self.refuse_unserviceable_operation(guest, Sysno::writev, Errno::EOPNOTSUPP)
                        .await
                };
            }

            // The first attempt of a call that decides at its turn runs under
            // the guest's own mask, where a pending signal would stop a
            // private injection and the backend's single held slot keeps only
            // the last of two. So it is always the guest's own `writev`, which
            // the backend runs with every pending signal left queued in the
            // kernel (the Claude re-check of R2b-1, N2).
            let own_first_attempt = turn_wait.is_some() && turn_mask.is_none();
            let result = if atomic_pipe_write && !own_first_attempt {
                self.execute_atomic_pipe_writev_attempt(guest, call, &iovecs, atomic_scratch_iov)
                    .await
            } else {
                // The guest's own `writev` copies the guest's array again; a
                // segment `write` names Hermit's copy.
                let displaced = matches!(current, Syscall::Writev(_))
                    .then(|| entry_import.as_ref())
                    .flatten()
                    .map(|entry| entry.reinstate(&mut guest.memory()));
                let result = match subtool {
                    Some(detcore) => {
                        detcore
                            .record_or_replay_preserving_tool_errors(guest, current)
                            .await
                    }
                    None => guest.inject_with_retry(current).await.map_err(Error::from),
                };
                if let Err(error) =
                    put_back_entry_import(guest, &entry_import, displaced, result.is_ok())
                {
                    break Err(error);
                }
                result
            };
            match result {
                Ok(written) if written > 0 => {
                    let written = match usize::try_from(written) {
                        Ok(written) => written,
                        Err(_) => break Err(Errno::EIO.into()),
                    };
                    written_total = match written_total.checked_add(written) {
                        Some(written_total) => written_total,
                        None => break Err(Errno::EIO.into()),
                    };
                    if written_total >= target {
                        break Ok(written_total as i64);
                    }
                    if atomic_pipe_write {
                        break Ok(written_total as i64);
                    }
                    // A short attempt filled the pipe, so the write would wait:
                    // a wake ends it with the bytes written, decided after the
                    // attempt, as Linux tests for room first (R2b-1 rule 6).
                    if turn.is_some_and(|turn| turn.ends(true)) {
                        break Ok(written_total as i64);
                    }
                    if gated {
                        match gated_wait_ends(guest, None) {
                            Ok(true) => break Ok(written_total as i64),
                            Ok(false) => {}
                            Err(error) => break Err(error),
                        }
                    }
                    current = match remaining_writev_segment(
                        call.fd(),
                        &iovecs,
                        written_total,
                        target - written_total,
                    ) {
                        Ok(Some(write)) => Syscall::Write(write),
                        Ok(None) => break Ok(written_total as i64),
                        Err(_) => break Ok(written_total as i64),
                    };
                }
                Ok(0) => break Ok(written_total as i64),
                Err(Error::Errno(Errno::EAGAIN))
                    if turn.is_some_and(|turn| turn.ends(written_total > 0)) =>
                {
                    break if written_total > 0 {
                        Ok(written_total as i64)
                    } else {
                        Err(call.signal_interrupt_errno().into())
                    };
                }
                Err(Error::Errno(Errno::EAGAIN)) => {
                    if gated {
                        match gated_wait_ends(guest, None) {
                            Ok(true) => {
                                break if written_total > 0 {
                                    Ok(written_total as i64)
                                } else {
                                    Err(call.signal_interrupt_errno().into())
                                };
                            }
                            Ok(false) => {}
                            Err(error) => break Err(error),
                        }
                    }
                    if !atomic_pipe_write && matches!(current, Syscall::Writev(_)) {
                        current = match remaining_writev_segment(call.fd(), &iovecs, 0, target) {
                            Ok(Some(write)) => Syscall::Write(write),
                            Ok(None) => break Ok(0),
                            Err(error) => break Err(error.into()),
                        };
                    }
                }
                Err(error) => {
                    break finish_partial_record_or_replay_write(written_total as i64, error);
                }
                Ok(_) => break Err(Errno::EIO.into()),
            }

            resources.previous_attempt_made_progress = written_total > written_before;
            // Bytes this attempt wrote ready the readers before this thread
            // polls for room (`--pipe-wake-latency`).
            if resources.previous_attempt_made_progress {
                self.note_fd_readied(guest, call.fd(), crate::pipe_wake::Wants::Data)
                    .await;
            }
            resources.poll_attempt += 1;
            tracing::trace!(
                "Retry #{} for {}blocking pipe writev after EAGAIN: {}",
                resources.poll_attempt,
                if atomic_pipe_write { "atomic " } else { "" },
                call.display(&guest.memory())
            );
            record_retry_event(guest, call).await;
        };
        keep_entry_view(guest, entry_import);

        match turn_wait {
            Some(mut wait) => {
                let restored = wait.restore(guest, Some(turn_mask_cell)).await;
                if turn_mask.is_some() {
                    crate::tool_global::withdraw_wait_mask(guest).await;
                }
                match result_after_restore(restored, result) {
                    Ok(result) => refuse_held_signal_loss(guest, Sysno::writev, result).await,
                    Err(error) => Err(error),
                }
            }
            None if gated => result,
            None => {
                // A write has no guest output for the restore to avoid,
                // and the saved value still goes back from Detcore rather
                // than from the scratch word.
                restore_signals_after_disposition(
                    guest,
                    guest_signal_mask,
                    (old_mask_addr.as_raw(), old_mask_addr.as_raw() + 8),
                    &[],
                )
                .await?;
                result
            }
        }
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(#2176): Review scalar blocking-pipe write completion and
    // the fail-closed descriptor-replacement boundary.
    /// Complete a logically blocking scalar pipe write after Hermit has made the pipe
    /// physically nonblocking.
    ///
    /// Linux may return a positive short write for a request larger than `PIPE_BUF`, then
    /// continue blocking for the remainder. Hermit's physical `O_NONBLOCK` is an internal
    /// scheduler mechanism, so exposing that first short write changes guest behavior. Retry
    /// the unconsumed suffix until the logical write completes, a signal arrives, or a real
    /// error occurs. A signal or error after progress returns the partial byte count, matching
    /// Linux.
    ///
    /// A concurrent close/dup2 can replace the numeric fd while this helper is yielded. Linux
    /// keeps the original open-file description alive inside a blocking syscall, but Reverie
    /// does not yet expose a backend-neutral retained-fd handle. Detect replacement before a
    /// retry and fail closed rather than writing the suffix into an unrelated object.
    pub async fn execute_blocking_pipe_write<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::Write,
        expected_open_file: OpenFileId,
    ) -> Result<i64, Error> {
        let max_rw_count = crate::page::max_rw_count();

        let target = call.len().min(max_rw_count);
        if target == 0 {
            return self.execute_nonblockable_fd_syscall(guest, call).await;
        }

        tracing::trace!(
            "NonblockableSyscall: converting to nonblocking syscall (internal polling): write"
        );
        let mut resources = Resources::new(guest.thread_state().dettid);
        resources.insert(ResourceID::InternalIOPolling, Permission::W);
        resources.fyi(call.name());
        // Interruptible by a cross-task signal the kernel would deliver, as a
        // polled read is (`retry_nonblocking_syscall_helper`): the scheduler
        // answers the next request `Signaled`, and the write returns the
        // bytes it wrote, or ERESTARTSYS before any
        // (<https://github.com/rrnewton/hermit/issues/4187>).
        resources.set_signal_interrupt_errno(call.signal_interrupt_errno());
        resources.signal_state_task = guest_signal_state_task(guest);
        // A pipe write: a recorded private `SIGCHLD` ends it as on Linux
        // (`Resources::private_sigchld_decides`).
        resources.private_sigchld_decides = true;
        resources.polls_a_named_fifo = is_named_fifo(guest, call.fd());
        resources.relies_on_guest_held_marks = syscall_targets_guest_held_fd(guest, call.into());
        resources.polls_guest_state_only = self.cfg.recordreplay_modes
            || resources.relies_on_guest_held_marks
            || resources.polls_a_named_fifo;
        resources.polls_channel = self
            .pipe_channel_end(guest, call.fd())
            .map(|end| Box::new((end.channel, crate::pipe_wake::Wants::Space)));
        // Without a thread whose signal state the scheduler can filter by
        // (`guest_signal_state_task`: KVM without sequentialized threads),
        // the scheduler keeps every signal and the write checks after the
        // wake, as `execute_blocking_pipe_writev` does, whether one would be
        // delivered: a blocked or ignored signal must not end a write that
        // has made progress, which would return a short count where Linux
        // keeps waiting. Wherever a reader answers, the drain has already
        // filtered by that state, so a `Signaled` wake is one Linux would
        // deliver.
        let disposition_scratch = if resources.signal_state_task.is_none() {
            resources.decides_signal_interruption_itself = true;
            let mut stack = guest.stack().await;
            let mask_addr = stack.reserve::<KernelSigset>();
            let action_addr = stack.reserve::<KernelSigaction>();
            let guard = stack.commit()?;
            Some((mask_addr, action_addr, guard))
        } else {
            None
        };
        let subtool = self.cfg.recordreplay_modes.then_some(self);
        let mut current = call;
        let mut written_total = 0usize;
        // Under the in-guest delivery gate (A5 step 3c.1c, D50 reader 1), as
        // for a pipe `writev`: no private mask, and the design's deliverable
        // set decides once an attempt would wait for room.
        let gated = guest.config().in_guest_signal_delivery;
        let checks_at_turn =
            !gated && decides_interruption_at_turn(guest, resources.signal_state_task);
        // The write owns the guest's mask while it blocks every blockable
        // signal, as the generic poll does (`retry_nonblocking_syscall_helper`):
        // an attempt after the first is a private injection of the
        // unwritten suffix, which a pending signal could stop and move into
        // the backend's single held slot, where a second one replaces it
        // (https://github.com/rrnewton/hermit/issues/4273, stage 2).
        let mut turn_wait = checks_at_turn
            .then(|| KernelSignalWait::new(guest, 0, false, call.signal_interrupt_errno()));
        let mut published = PublishedWaitMask::default();

        let result: Result<i64, Error> = loop {
            let written_before = written_total;
            // A signal ends the write only if it would still wait for room:
            // the attempt below runs first, as Linux's `pipe_write` checks
            // for a pending signal only when it must wait. After the signal,
            // the bytes written so far are returned, or the restart errno if
            // there are none.
            let status = if resources.poll_attempt > 0 {
                refresh_guest_poll_state(guest, call.into(), &mut resources);
                Some(resource_request(guest, resources.clone()).await)
            } else {
                None
            };
            // Read before every attempt, the turnless first one included
            // (`read_turn_signals`): a copy pending at the write's own entry
            // is decided in this slice, before the writer can yield, so a later
            // `SIG_IGN` and a new handler cannot take it
            // (https://github.com/rrnewton/hermit/issues/4273, R2b-1 rule 4).
            // Once the write blocks, the turn decides under the guest's own
            // mask, which the write owns (Codex review of the R2b-2 design
            // rev3, P2-1).
            let turn = if checks_at_turn {
                let committed = status.as_ref().map_or(0, committed_signals);
                // The first attempt is the guest's own write, which the
                // backend runs with every pending signal left queued, so only
                // a later attempt needs the block.
                match turn_signals_with_block(
                    guest,
                    &mut turn_wait,
                    if resources.poll_attempt > 0 {
                        ProbeMaskPolicy::PendingSignals
                    } else {
                        ProbeMaskPolicy::Guest
                    },
                    committed,
                    resources.private_sigchld_decides,
                    &mut published,
                )
                .await
                {
                    Ok(turn) => Some(turn),
                    Err(error) => break Err(error),
                }
            } else {
                None
            };
            let signaled = if turn.is_some() || gated {
                false
            } else {
                match (&status, &disposition_scratch) {
                    (Some(ResumeStatus::Signaled(_)), None) => true,
                    (
                        Some(status @ ResumeStatus::Signaled(_)),
                        Some((mask_addr, action_addr, _)),
                    ) => {
                        match own_disposition_interrupts(
                            guest,
                            status.clone(),
                            *mask_addr,
                            *action_addr,
                        )
                        .await
                        {
                            Ok(interrupts) => interrupts,
                            Err(error) => break Err(error),
                        }
                    }
                    _ => false,
                }
            };

            if resources.poll_attempt > 0
                && !guest
                    .thread_state()
                    .with_detfd(call.fd(), |detfd| {
                        detfd.open_file_id() == expected_open_file
                    })
                    .unwrap_or(false)
            {
                break if written_total > 0 {
                    Ok(written_total as i64)
                } else {
                    self.refuse_unserviceable_operation(guest, Sysno::write, Errno::EOPNOTSUPP)
                        .await
                };
            }

            let result = match subtool {
                Some(detcore) => {
                    detcore
                        .record_or_replay_preserving_tool_errors(guest, current)
                        .await
                }
                None => guest.inject_with_retry(current).await.map_err(Error::from),
            };
            // As in `retry_nonblocking_syscall_helper`, an attempt that the
            // pending signal stopped under record and replay is not made again.
            match result {
                Ok(written) if written > 0 => {
                    let Ok(written) = usize::try_from(written) else {
                        break Err(Errno::EIO.into());
                    };
                    let Some(remaining) = target.checked_sub(written_total) else {
                        break Err(Errno::EIO.into());
                    };
                    if written > remaining {
                        break Err(Errno::EIO.into());
                    }
                    let Some(total) = written_total.checked_add(written) else {
                        break Err(Errno::EIO.into());
                    };
                    written_total = total;
                    // A short attempt filled the pipe, so the write would wait:
                    // a wake ends it with the bytes written (`TurnSignals::ends`).
                    if written_total == target || turn.map_or(signaled, |turn| turn.ends(true)) {
                        break Ok(written_total as i64);
                    }
                    if gated {
                        match gated_wait_ends(guest, None) {
                            Ok(true) => break Ok(written_total as i64),
                            Ok(false) => {}
                            Err(error) => break Err(error),
                        }
                    }
                    let Some(buffer) = call.buf() else {
                        break Err(Errno::EFAULT.into());
                    };
                    let Some(next_buffer) = buffer
                        .as_raw()
                        .checked_add(written_total)
                        .and_then(Addr::<u8>::from_raw)
                    else {
                        break finish_partial_record_or_replay_write(
                            written_total as i64,
                            Errno::EFAULT.into(),
                        );
                    };
                    current = call
                        .with_buf(Some(next_buffer))
                        .with_len(target - written_total);
                }
                Ok(0) => break Ok(written_total as i64),
                Err(Error::Errno(Errno::EAGAIN))
                    if turn.map_or(signaled, |turn| turn.ends(written_total > 0)) =>
                {
                    break if written_total > 0 {
                        Ok(written_total as i64)
                    } else {
                        Err(call.signal_interrupt_errno().into())
                    };
                }
                Err(Error::Errno(Errno::EAGAIN)) => {
                    if gated {
                        match gated_wait_ends(guest, None) {
                            Ok(true) => {
                                break if written_total > 0 {
                                    Ok(written_total as i64)
                                } else {
                                    Err(call.signal_interrupt_errno().into())
                                };
                            }
                            Ok(false) => {}
                            Err(error) => break Err(error),
                        }
                    }
                }
                Err(error) => {
                    break finish_partial_record_or_replay_write(written_total as i64, error);
                }
                Ok(_) => break Err(Errno::EIO.into()),
            }

            resources.previous_attempt_made_progress = written_total > written_before;
            // Bytes this attempt wrote ready the readers before this thread
            // polls for room (`--pipe-wake-latency`).
            if resources.previous_attempt_made_progress {
                self.note_fd_readied(guest, call.fd(), crate::pipe_wake::Wants::Data)
                    .await;
            }
            resources.poll_attempt += 1;
            tracing::trace!(
                "Retry #{} for blocking pipe write: {}",
                resources.poll_attempt,
                call.display(&guest.memory())
            );
            record_retry_event(guest, call).await;
        };

        // The single exit, as in `retry_nonblocking_syscall_helper`: the
        // guest's mask goes back, through `Guest::set_blocked_signals` with no
        // scratch memory, before the result is returned.
        match turn_wait {
            Some(mut wait) if wait.effective_mask().is_some() => {
                let restored = wait.restore(guest, None).await;
                publish_wait_mask(guest, None, &mut published).await;
                match result_after_restore(restored, result) {
                    Ok(result) => refuse_held_signal_loss(guest, Sysno::write, result).await,
                    Err(error) => Err(error),
                }
            }
            _ => result,
        }
    }

    async fn execute_atomic_pipe_writev_attempt<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::Writev,
        iovecs: &[(usize, usize)],
        stack_iov: Option<usize>,
    ) -> Result<i64, Error> {
        if let Some(stack_iov) = stack_iov {
            let scratch_call = call.with_iov(Addr::from_raw(stack_iov));
            return if self.cfg.recordreplay_modes {
                self.record_or_replay_preserving_tool_errors(guest, scratch_call)
                    .await
            } else {
                guest
                    .inject_with_retry(scratch_call)
                    .await
                    .map_err(Error::from)
            };
        }

        let mapping_len = iovecs
            .len()
            .checked_mul(std::mem::size_of::<libc::iovec>())
            .expect("validated iovec count cannot overflow scratch length");
        let mapped = guest
            .inject_with_retry(Syscall::Mmap(
                syscalls::Mmap::new()
                    .with_addr(None)
                    .with_len(mapping_len)
                    .with_prot(ProtFlags::PROT_READ | ProtFlags::PROT_WRITE)
                    .with_flags(MapFlags::MAP_PRIVATE | MapFlags::MAP_ANONYMOUS)
                    .with_fd(-1)
                    .with_offset(0),
            ))
            .await
            .unwrap_or_else(|error| panic!("failed to map atomic writev scratch: {error}"));
        let mapped = usize::try_from(mapped)
            .unwrap_or_else(|_| panic!("atomic writev scratch mmap returned {mapped}"));
        // The scratch page is this tool's own private anonymous mapping, writable from the
        // start, so its address is built as `AddrMut` rather than converted with `into_mut`.
        let scratch_iov_mut = AddrMut::<libc::iovec>::from_raw(mapped)
            .unwrap_or_else(|| panic!("atomic writev scratch mmap returned a null address"));
        let scratch_iov: Addr<libc::iovec> = scratch_iov_mut.into();
        let mapping_addr: Addr<libc::c_void> = scratch_iov.cast();
        let write_result = {
            let raw_iovecs: Vec<libc::iovec> = iovecs
                .iter()
                .map(|(base, length)| libc::iovec {
                    iov_base: *base as *mut libc::c_void,
                    iov_len: *length,
                })
                .collect();
            guest
                .memory()
                .write_plain_values(scratch_iov_mut, &raw_iovecs)
        };
        if let Err(write_error) = write_result {
            guest
                .inject_with_retry(Syscall::Munmap(
                    syscalls::Munmap::new()
                        .with_addr(Some(mapping_addr))
                        .with_len(mapping_len),
                ))
                .await
                .unwrap_or_else(|cleanup_error| {
                    panic!(
                        "failed to populate atomic writev scratch ({write_error}); cleanup failed ({cleanup_error})"
                    )
                });
            panic!("failed to populate atomic writev scratch: {write_error}");
        }

        let scratch_call = call.with_iov(Some(scratch_iov));
        let result = if self.cfg.recordreplay_modes {
            self.record_or_replay_preserving_tool_errors(guest, scratch_call)
                .await
        } else {
            guest
                .inject_with_retry(scratch_call)
                .await
                .map_err(Error::from)
        };
        guest
            .inject_with_retry(Syscall::Munmap(
                syscalls::Munmap::new()
                    .with_addr(Some(mapping_addr))
                    .with_len(mapping_len),
            ))
            .await
            .unwrap_or_else(|error| panic!("failed to unmap atomic writev scratch: {error}"));
        result
    }

    /// Override physically_nonblocking to true for the file descriptor, if appropriate.
    pub fn maybe_set_nonblocking_fd<G: Guest<Self>>(&self, guest: &G, fd: i32) {
        if self.cfg.sequentialize_threads && !self.cfg.debug_externalize_sockets {
            guest
                .thread_state()
                .with_detfd(fd, |detfd| {
                    detfd.set_physically_nonblocking();
                })
                .unwrap();
        }
    }
}

fn remaining_writev_segment(
    fd: i32,
    iovecs: &[(usize, usize)],
    mut consumed: usize,
    remaining_limit: usize,
) -> Result<Option<syscalls::Write>, Errno> {
    for (base, length) in iovecs {
        if consumed >= *length {
            consumed -= *length;
            continue;
        }
        let base = base.checked_add(consumed).ok_or(Errno::EFAULT)?;
        let buffer = Addr::<u8>::from_raw(base).ok_or(Errno::EFAULT)?;
        return Ok(Some(
            syscalls::Write::new()
                .with_fd(fd)
                .with_buf(Some(buffer))
                .with_len((*length - consumed).min(remaining_limit)),
        ));
    }
    Ok(None)
}

/// A blocking syscall that involves a fail descriptor may be handled in these three ways:
#[derive(PartialEq, Eq, Debug)]
pub enum IOAction {
    /// It may physically block and we can't change that.  Treat it as ExternalBlockingIO.
    Blocking,
    /// We can nonblockize and retry the call.
    NonblockizeRetry,
    /// The call is nonblocking already, and safe to execute.
    PassThru,
}

/// Returns the strategy for an FD-based call that may block when executed.
///
/// Failure means descriptor metadata could not classify the call; the caller must preserve the
/// kernel's authority over the syscall result rather than exposing this advisory lookup error.
pub fn ioaction_based_on_fd_status<
    G: Guest<Detcore<T>>,
    T: RunMode,
    C: NonblockableSyscall + Into<Syscall>,
>(
    guest: &mut G,
    call: C,
) -> Result<IOAction, Errno> {
    let wrapped: Syscall = call.into();
    let fd = get_fd(wrapped).unwrap_or_else(|| panic!("Failed to get fd for {}", call.name()));
    let (phys, virt, error_queue_never_waits) = guest.thread_state().with_detfd(fd, |detfd| {
        (
            detfd.physically_nonblocking(),
            detfd.is_nonblocking(),
            detfd.error_queue_never_waits(),
        )
    })?;
    tracing::trace!(
        "Checking FD {} for nonblocking: physical {} / virtual {}",
        fd,
        phys,
        virt
    );
    let action = ioaction_for_fd_status(fd, virt, phys, call.flags_forbid_waiting());
    // A receive with MSG_ERRQUEUE on a socket whose protocol reads that
    // queue without waiting also runs once, as Linux does.
    if action == IOAction::NonblockizeRetry && error_queue_never_waits && call.reads_error_queue() {
        Ok(IOAction::PassThru)
    } else {
        Ok(action)
    }
}

/// [`ioaction_based_on_fd_status`] for the descriptor `fd` alone, before any
/// flag of the call itself, for a caller whose call does not implement
/// [`NonblockableSyscall`].
pub(crate) fn ioaction_based_on_fd<G: Guest<Detcore<T>>, T: RunMode>(
    guest: &mut G,
    fd: i32,
) -> Result<IOAction, Errno> {
    let (phys, virt) = guest.thread_state().with_detfd(fd, |detfd| {
        (detfd.physically_nonblocking(), detfd.is_nonblocking())
    })?;
    Ok(ioaction_for_fd_status(fd, virt, phys, false))
}

/// The decision of [`ioaction_based_on_fd_status`] from the descriptor's
/// virtual and physical nonblocking state and the call's own no-wait flags,
/// split out so the decision itself is unit-testable without a guest.
fn ioaction_for_fd_status(fd: i32, virt: bool, phys: bool, flags_forbid_waiting: bool) -> IOAction {
    if virt && !phys {
        // TF: simulate nonblocking on top of physically blocking? How?
        panic!(
            "Invariant violation, fd {fd}: we cannot simulate nonblocking behavior when set to blocking mode in the kernel."
        );
    } else if !virt && !phys {
        // FF: logically blocking, physically blocking, this could only work with BlockingExternalIO.
        IOAction::Blocking
    } else if virt && phys {
        // TT: both nonblocking, so firing once is sufficient
        IOAction::PassThru
    } else if flags_forbid_waiting {
        // FT, but the call itself does not wait (MSG_DONTWAIT), so firing once
        // is what Linux does.
        IOAction::PassThru
    } else {
        // FT: Need to simulate blocking on top of nonblocking.
        IOAction::NonblockizeRetry
    }
}

/// Whether `call` reads an inherited external descriptor
/// (`DetFd::inherited_external_read`), whose kernel read must be
/// announced as blocking outside the turn even where Detcore's cached
/// flags say nonblocking: the flags belong to the shared open file
/// description, which another holder can change behind the cache
/// (`setfl`, fs/fcntl.c in Linux v6.12), so the kernel copy decides
/// and it may wait. Provenance decides, never `FdType`: a discovered
/// terminal typed `Pty` keeps the route its `Regular` typing had, as
/// `handle_readv_with_output`'s inherited arm already gives it. Only
/// the read family waits for outside input this way; a positioned
/// `preadv2` of a pty end still announces and then fails with the
/// kernel's `ESPIPE` without waiting.
pub(crate) fn inherited_read_must_announce_blocking<G: Guest<Detcore<T>>, T: RunMode>(
    guest: &G,
    call: Syscall,
) -> bool {
    let fd = match call {
        Syscall::Read(call) => call.fd(),
        Syscall::Readv(call) => call.fd(),
        Syscall::Preadv2(call) => call.fd(),
        _ => return false,
    };
    guest
        .thread_state()
        .with_detfd(fd, |detfd| detfd.inherited_external_read().is_some())
        .unwrap_or(false)
}

/// Does this single-fd syscall operate on a container-INTERNAL file descriptor?
///
/// This is an execution-routing classification, not proof that only guests can
/// change readiness. It recognizes pipes and `socketpair(2)` endpoints. Internal
/// fds are made physically
/// nonblocking (see `handle_pipe2` and `handle_socketpair`) so a potentially-blocking
/// op on them can use the deterministic `InternalIOPolling` nonblockize-and-retry
/// strategy instead of `BlockingExternalIO`. Treating an internal fd as external
/// blocking IO deadlocks the sequentialized scheduler in record/replay, because a
/// reader and its paired writer are not independent.
///
/// Socketpair origin is known at creation time, and remains useful for routing
/// even after an endpoint is exported or a datagram endpoint changes its peer.
/// Under record and replay a connected socket whose peer is a guest, which
/// `Detcore::classify_socket_peer` finds from the peer's credentials after
/// `connect`, `accept` or an `SCM_RIGHTS` receive, is internal too. Every other
/// socket, including every loopback IP socket, conservatively remains external.
///
/// Readiness needs a separate decision: a socketpair endpoint can leave the guest
/// through `SCM_RIGHTS`, and a bound, disconnected datagram endpoint can receive
/// from an outside sender. See `single_fd_poll_readiness`.
///
/// A descriptor a guest RECEIVES over `SCM_RIGHTS` is recorded
/// (`Detcore::record_received_descriptors`) or discovered. One that names an open
/// file the table models joins it as an alias and keeps that file's marks. Any
/// other is recorded from the kernel's facts: a received pipe is a pipe here, and
/// under record and replay a received socket is internal when its peer is a guest
/// (`Detcore::classify_socket_peer`). A received socketpair end from another process
/// outside record and replay is not recognized as internal: its open file
/// description is still physically nonblocking, and the kernel's `O_NONBLOCK` is all
/// the receiver's record knows, so a blocking read through it can return EAGAIN
/// where Linux would wait.
///
/// Syscalls whose fd is not directly extractable (e.g. poll/ppoll, which carry a
/// pointer to an fd array) return false and keep their existing handling.
pub fn syscall_targets_internal_fd<G: Guest<Detcore<T>>, T: RunMode>(
    guest: &mut G,
    call: Syscall,
) -> bool {
    // An epoll wait's descriptor is the epoll set it waits on, never a pipe it
    // reads; a guest that passes a pipe gets EINVAL from the kernel.
    match call {
        Syscall::EpollPwait(_) => return false,
        #[cfg(target_arch = "x86_64")]
        Syscall::EpollWait(_) => return false,
        _ => {}
    }
    match get_fd(call) {
        Some(fd) => guest
            .thread_state()
            .with_detfd(fd, |detfd| {
                // This is read-end provenance, not a blanket external-fd
                // classification: writes and socketpairs retain the guard.
                if matches!(call, Syscall::Read(_) | Syscall::Readv(_))
                    && detfd.inherited_external_read().is_some()
                {
                    return false;
                }
                matches!(detfd.ty(), FdType::Pipe) || detfd.is_internal_socket()
            })
            .unwrap_or(false),
        None => false,
    }
}

/// Whether `call`'s one descriptor is guest-held (`DetFd::is_guest_held`):
/// only guests hold its other end, so only a guest can make the call ready.
/// It feeds only `Resources::polls_guest_state_only`, never the record/replay
/// routing `syscall_targets_internal_fd` decides. An epoll wait's descriptor
/// is its set, which this does not track.
fn syscall_targets_guest_held_fd<G: Guest<Detcore<T>>, T: RunMode>(
    guest: &mut G,
    call: Syscall,
) -> bool {
    // x86_64 has both epoll_wait and epoll_pwait; aarch64 has
    // epoll_pwait (and epoll_pwait2) alone.
    #[cfg(target_arch = "x86_64")]
    if matches!(call, Syscall::EpollWait(_) | Syscall::EpollPwait(_)) {
        return false;
    }
    #[cfg(not(target_arch = "x86_64"))]
    if matches!(call, Syscall::EpollPwait(_)) {
        return false;
    }
    get_fd(call).is_some_and(|fd| {
        guest
            .thread_state()
            .with_detfd(fd, |detfd| detfd.is_guest_held())
            .unwrap_or(false)
    })
}

/// The generic single-fd poll's guest-only claim and whether it rests on
/// revocable guest-held marks. Socketpair origin selects live internal routing,
/// but only its current guest-held mark can establish guest-only readiness.
/// Mark-dependent requests remain subject to the scheduler's export revocation,
/// including requests that were already published when the export was reported.
/// Other internal descriptors retain their existing readiness classification.
/// In particular, this does not repair guest-only claims for pipes exported
/// through SCM_RIGHTS or received from outside the guest.
fn single_fd_poll_readiness<G: Guest<Detcore<T>>, T: RunMode>(
    guest: &mut G,
    call: Syscall,
    internal_fd: bool,
) -> (bool, bool) {
    let socketpair = get_fd(call).is_some_and(|fd| {
        guest
            .thread_state()
            .with_detfd(fd, |detfd| detfd.is_socketpair_endpoint())
            .unwrap_or(false)
    });
    let relies_on_guest_held_marks =
        (!internal_fd || socketpair) && syscall_targets_guest_held_fd(guest, call);
    let polls_guest_state_only = (internal_fd && !socketpair) || relies_on_guest_held_marks;
    (polls_guest_state_only, relies_on_guest_held_marks)
}

/// The most entries a `poll` or `ppoll` may have for
/// `poll_targets_guest_held` to read them.
const GUEST_HELD_POLL_MAX_FDS: usize = 1024;

/// Whether only guests can make a `poll` or `ppoll` of the `nfds` entries at
/// `fds` ready: every entry Linux polls (a non-negative descriptor) names a
/// guest-held descriptor (`DetFd::is_guest_held`) in the caller's table.
/// Linux ignores an entry with a negative descriptor. An empty array, one
/// larger than `GUEST_HELD_POLL_MAX_FDS` or one Detcore cannot read counts as
/// not guest-held, which keeps the call's classification as it was. It feeds
/// only `Resources::polls_guest_state_only`. Record/replay retains its prior
/// classification and does not use these new guest-held marks.
pub(crate) fn poll_targets_guest_held<G: Guest<Detcore<T>>, T: RunMode>(
    guest: &mut G,
    fds: Option<usize>,
    nfds: usize,
) -> bool {
    if guest.config().recordreplay_modes || nfds == 0 || nfds > GUEST_HELD_POLL_MAX_FDS {
        return false;
    }
    let Some(address) = fds.and_then(Addr::<u8>::from_raw) else {
        return false;
    };
    let mut bytes = vec![0u8; nfds * std::mem::size_of::<libc::pollfd>()];
    if guest.memory().read_exact(address, &mut bytes).is_err() {
        return false;
    }
    let polled = pollfd_descriptors(&bytes);
    !polled.is_empty()
        && polled.into_iter().all(|fd| {
            guest
                .thread_state()
                .with_detfd(fd, |detfd| detfd.is_guest_held())
                .unwrap_or(false)
        })
}

/// Whether `call` still names the zero-descriptor poll operands B0 may
/// preserve on a refresh: a `poll` or unmasked `ppoll` whose normalized
/// descriptor count is zero. This decides operands only; eligibility's
/// timeout and record/replay terms belong to the dispatcher below.
fn no_descriptor_poll_operands(call: Syscall) -> bool {
    match call {
        #[cfg(target_arch = "x86_64")]
        Syscall::Poll(call) => poll_nfds(call.nfds()) == 0,
        Syscall::Ppoll(call) => call.sigmask().is_none() && poll_nfds(call.nfds()) == 0,
        _ => false,
    }
}

/// B0 classification: whether `call` is a finite `poll` or unmasked
/// `ppoll` whose normalized descriptor count is zero, so no descriptor
/// readiness can change between its attempts and only its deadline or a
/// signal can end the wait. The dispatcher
/// (`retry_nonblocking_syscall_with_timeout`) is the single authority
/// for the B0 tag (`poll_has_no_descriptors`, with
/// `polls_guest_state_only` and never `relies_on_guest_held_marks`),
/// from the handler's original absolute timeout. It revokes only
/// authority an earlier B0 classification owned: a request whose tag is
/// already false keeps any independently supplied guest-held authority
/// when this call is ineligible. A later timerfd republication of the
/// stamped `poll_deadline` is never an input, so an infinite or
/// saturated syscall timeout cannot become eligible because a timerfd
/// made the scheduling deadline finite.
pub(crate) fn classify_no_descriptor_poll(
    call: Syscall,
    resources: &mut Resources,
    maybe_timeout: Option<LogicalTime>,
    recordreplay_modes: bool,
) {
    if resources.poll_has_no_descriptors {
        resources.poll_has_no_descriptors = false;
        resources.polls_guest_state_only = false;
        resources.relies_on_guest_held_marks = false;
    }
    let eligible = !recordreplay_modes
        && maybe_timeout.is_some_and(|deadline| !deadline.is_indefinite())
        && resources.blocked_signal_mask.is_none()
        && no_descriptor_poll_operands(call);
    resources.poll_has_no_descriptors = eligible;
    if eligible {
        resources.polls_guest_state_only = true;
        resources.relies_on_guest_held_marks = false;
    }
}

/// Refresh only descriptor-based idle-poll authority, independently of the
/// syscall's record/replay routing. In plain runs, pipes and socketpairs also
/// rely on the guest-held mark: SCM export revokes that authority for queued
/// requests. Record/replay retains the internal-FD classification captured by
/// its handler at entry, including across descriptor replacement during a
/// retry, for its existing FIFO-open decisions. It does not enable the new
/// idle-poller jumps.
/// Non-FD primitives retain the proof supplied by their own handlers.
pub(crate) fn refresh_guest_poll_state<G: Guest<Detcore<T>>, T: RunMode>(
    guest: &mut G,
    call: Syscall,
    resources: &mut Resources,
) {
    // A no-descriptor poll's classification was decided once, by the
    // dispatcher, from the call's original timeout
    // (`classify_no_descriptor_poll`). Preserve it only while this call
    // still names those operands, with the exact B0 triple and no
    // blocked-mask staging: re-deriving from the stamped deadline here
    // would let a timerfd republication create or revoke eligibility
    // the dispatcher never granted. Any other tagged request is stale
    // reuse, so its complete B0-derived authority is revoked before the
    // descriptor classification below runs. Record/replay never grants
    // the tag, so a tagged request there is stale in the same way.
    if resources.poll_has_no_descriptors {
        let still_classified = !guest.config().recordreplay_modes
            && resources.polls_guest_state_only
            && !resources.relies_on_guest_held_marks
            && resources.blocked_signal_mask.is_none()
            && no_descriptor_poll_operands(call);
        if still_classified {
            return;
        }
        resources.poll_has_no_descriptors = false;
        resources.polls_guest_state_only = false;
        resources.relies_on_guest_held_marks = false;
        if guest.config().recordreplay_modes {
            return;
        }
    }
    if guest.config().recordreplay_modes {
        resources.relies_on_guest_held_marks = false;
        return;
    }
    // A flock waiting in Detcore's flock model waits on guest state alone,
    // which no descriptor's mark decides (`flock_model`): the caller's
    // classification stands.
    if matches!(call, Syscall::Flock(_)) {
        return;
    }
    let held = match call {
        #[cfg(target_arch = "x86_64")]
        Syscall::Poll(call) => poll_targets_guest_held(
            guest,
            call.fds().map(|fds| fds.as_raw()),
            call.nfds() as usize,
        ),
        Syscall::Ppoll(call) => poll_targets_guest_held(
            guest,
            call.fds().map(|fds| fds.as_raw()),
            call.nfds() as usize,
        ),
        _ if get_fd(call).is_some() => syscall_targets_guest_held_fd(guest, call),
        _ => return,
    };
    resources.relies_on_guest_held_marks = held;
    resources.polls_guest_state_only = held;
}

/// The descriptors Linux polls in a `pollfd` array's bytes: each entry's
/// `fd` when it is not negative.
fn pollfd_descriptors(bytes: &[u8]) -> Vec<i32> {
    let (entries, _) = bytes.as_chunks::<{ std::mem::size_of::<libc::pollfd>() }>();
    entries
        .iter()
        .map(|entry| i32::from_ne_bytes([entry[0], entry[1], entry[2], entry[3]]))
        .filter(|fd| *fd >= 0)
        .collect()
}

/// The descriptors an in-flight call's guest-held proof actually describes.
/// A scheduled sibling can replace a descriptor or a pollfd operand while a
/// request waits. `Scheduler::latest_progress` and `note_committed_turn` make
/// the poller retry after such a turn before it can prove terminal deadlock;
/// each granted retry must therefore validate this capture before probing.
/// Once lost, the proof stays lost for this call, even if the old slot returns.
///
/// This does not retain the original Linux open file description across
/// private probes. Linux's `do_readv` retains its `fd_pos` reference through
/// `vfs_readv` (fs/read_write.c, v7.1.3), whereas each injected call looks up
/// the slot again. Likewise `do_sys_poll` copies its pollfd array per syscall
/// (fs/select.c). This guard only prevents a stale terminal-deadlock proof.
pub(crate) struct GuestHeldPollProof {
    call: Syscall,
    targets: Option<GuestHeldPollTargets>,
    /// Whether the call claimed a proof at capture: a claimed proof, once
    /// lost, stays lost for this call.
    claimed: bool,
}

#[derive(PartialEq, Eq)]
enum GuestHeldPollTargets {
    Single(i32, OpenFileId),
    Poll {
        address: usize,
        entries: Vec<(i32, Option<OpenFileId>)>,
    },
}

impl GuestHeldPollProof {
    pub(crate) fn capture<T, G>(guest: &mut G, call: Syscall, resources: &mut Resources) -> Self
    where
        T: RunMode,
        G: Guest<Detcore<T>>,
    {
        let targets = resources
            .relies_on_guest_held_marks
            .then(|| Self::read_targets(guest, call))
            .flatten();
        // No proof needed (for example a named FIFO) differs from a failed
        // capture of a proof the caller claimed. Unknown must clear the latter
        // before its very first request is published.
        if resources.relies_on_guest_held_marks && targets.is_none() {
            Self::clear(resources);
        }
        Self {
            claimed: resources.relies_on_guest_held_marks,
            call,
            targets,
        }
    }

    pub(crate) fn revalidate<T, G>(&mut self, guest: &mut G, resources: &mut Resources)
    where
        T: RunMode,
        G: Guest<Detcore<T>>,
    {
        if self.targets.is_some() && Self::read_targets(guest, self.call) != self.targets {
            self.targets = None;
            Self::clear(resources);
        } else if self.targets.is_none() && (self.claimed || resources.relies_on_guest_held_marks) {
            // A proof once lost (or never captured for a call that claimed
            // one) cannot be reacquired by a later refresh of the same
            // call's classification: restored operands do not restore it.
            // Nor can a refresh manufacture mark-dependent authority for
            // a call that never captured an identity. Non-mark authority,
            // such as binary record/replay's internal-FD routing, is separate.
            Self::clear(resources);
        }
    }

    fn clear(resources: &mut Resources) {
        resources.polls_guest_state_only = false;
        resources.relies_on_guest_held_marks = false;
        resources.poll_has_no_descriptors = false;
    }

    fn identity<T, G>(guest: &mut G, fd: i32) -> Option<OpenFileId>
    where
        T: RunMode,
        G: Guest<Detcore<T>>,
    {
        guest
            .thread_state()
            .with_detfd(fd, |entry| {
                entry.is_guest_held().then(|| entry.open_file_id())
            })
            .ok()
            .flatten()
    }

    fn read_targets<T, G>(guest: &mut G, call: Syscall) -> Option<GuestHeldPollTargets>
    where
        T: RunMode,
        G: Guest<Detcore<T>>,
    {
        let (address, nfds) = match call {
            // x86_64 only: aarch64 has ppoll alone.
            #[cfg(target_arch = "x86_64")]
            Syscall::Poll(call) => (call.fds()?.as_raw(), call.nfds() as usize),
            Syscall::Ppoll(call) => (call.fds()?.as_raw(), call.nfds() as usize),
            _ => {
                let fd = get_fd(call)?;
                return Some(GuestHeldPollTargets::Single(fd, Self::identity(guest, fd)?));
            }
        };
        if nfds == 0 || nfds > GUEST_HELD_POLL_MAX_FDS {
            return None;
        }
        let mut bytes = vec![0; nfds * std::mem::size_of::<libc::pollfd>()];
        guest
            .memory()
            .read_exact(Addr::from_raw(address)?, &mut bytes)
            .ok()?;
        let mut entries = Vec::with_capacity(nfds);
        for entry in bytes
            .as_chunks::<{ std::mem::size_of::<libc::pollfd>() }>()
            .0
        {
            let fd = i32::from_ne_bytes([entry[0], entry[1], entry[2], entry[3]]);
            entries.push((
                fd,
                if fd < 0 {
                    None
                } else {
                    Some(Self::identity(guest, fd)?)
                },
            ));
        }
        // Keep negative operands too: changing one into a live descriptor
        // changes the target set. Ignore revents, which the kernel writes,
        // and events: interest bits do not change who can ready these OFDs.
        entries
            .iter()
            .any(|(fd, _)| *fd >= 0)
            .then_some(GuestHeldPollTargets::Poll { address, entries })
    }
}

/// Whether descriptor `fd` is a named FIFO that joined internal polling
/// (`Resources::polls_a_named_fifo`).
fn is_named_fifo<G: Guest<Detcore<T>>, T: RunMode>(guest: &mut G, fd: i32) -> bool {
    guest
        .thread_state()
        .with_detfd(fd, |detfd| detfd.is_named_fifo())
        .unwrap_or(false)
}

/// Whether `call` is a `read` or `readv` of a descriptor Detcore records as
/// a pipe (`FdType::Pipe`: a pipe, or a FIFO that joined internal polling),
/// the restartable reads a recorded private `SIGCHLD` ends
/// (`Resources::private_sigchld_decides`; R2b-2 stage 3,
/// https://github.com/rrnewton/hermit/issues/4273). A socket read keeps
/// holding it (rev4 1e).
fn reads_a_pipe<G: Guest<Detcore<T>>, T: RunMode>(guest: &mut G, call: Syscall) -> bool {
    matches!(call, Syscall::Read(_) | Syscall::Readv(_))
        && get_fd(call).is_some_and(|fd| {
            guest
                .thread_state()
                .with_detfd(fd, |detfd| matches!(detfd.ty(), FdType::Pipe))
                .unwrap_or(false)
        })
}

/// Does `call` read a descriptor Detcore records as a signalfd
/// (`Resources::reads_signalfd`)? Only `read`, `readv` and `preadv2` at the
/// current offset can: a positioned read of a signalfd fails with ESPIPE.
fn call_reads_signalfd<G: Guest<Detcore<T>>, T: RunMode>(guest: &mut G, call: Syscall) -> bool {
    let fd = match call {
        Syscall::Read(c) => c.fd(),
        Syscall::Readv(c) => c.fd(),
        Syscall::Preadv2(c) => c.fd(),
        _ => return false,
    };
    guest
        .thread_state()
        .with_detfd(fd, |detfd| detfd.ty() == crate::fd::FdType::Signalfd)
        .unwrap_or(false)
}

/// The descriptor a `read`, `readv` or `preadv2` reads (`Resources::read_fd`).
fn read_family_fd(call: Syscall) -> Option<i32> {
    match call {
        Syscall::Read(c) => Some(c.fd()),
        Syscall::Readv(c) => Some(c.fd()),
        Syscall::Preadv2(c) => Some(c.fd()),
        _ => None,
    }
}

/// Does replay answer this call from the recording rather than by running it?
///
/// This follows the replayer's dispatch. It serves `accept`, `accept4`, `connect`,
/// `sendto`, `sendmsg`, `recvfrom` and `recvmsg` from its log whatever the descriptor
/// is, so they count on any descriptor, a listener received over `SCM_RIGHTS` (an
/// exported alias, or a new description another process sent) included; an
/// untagged accept there would let its stand-in take a slot at a host-timed point.
/// `read`, `readv`, `write` and `writev` count only on a
/// socket Detcore created with `socket(2)` or `accept(2)`: on other descriptors,
/// replay may run them for real as eventfd operations, which can block, so an unknown
/// descriptor is not assumed to be served from the log. `recvmmsg` and `sendmmsg` are
/// recorded by neither recorder nor replayer (on an accepted connection record/replay
/// refuses them, see `refuse_log_served_mmsg`).
fn replay_serves_socket_call_from_log<G: Guest<Detcore<T>>, T: RunMode>(
    guest: &mut G,
    call: Syscall,
) -> bool {
    let fd = match call {
        Syscall::Accept(_)
        | Syscall::Accept4(_)
        | Syscall::Connect(_)
        | Syscall::Sendto(_)
        | Syscall::Sendmsg(_)
        | Syscall::Recvfrom(_)
        | Syscall::Recvmsg(_) => return true,
        Syscall::Read(s) => s.fd(),
        Syscall::Readv(s) => s.fd(),
        Syscall::Write(s) => s.fd(),
        Syscall::Writev(s) => s.fd(),
        _ => return false,
    };
    is_log_served_socket(guest, fd)
}

/// Does replay answer this otherwise blocking call from the recording alone?
///
/// The replayer serves `poll`, `ppoll`, `select` and `pselect6` from the log
/// without running them. `epoll_wait` is excluded because replay reapplies its
/// side effects on live descriptors, which may block.
fn replay_serves_blocking_call_from_log(call: Syscall) -> bool {
    match call {
        Syscall::Ppoll(_) | Syscall::Pselect6(_) => true,
        #[cfg(target_arch = "x86_64")]
        Syscall::Poll(_) | Syscall::Select(_) => true,
        _ => false,
    }
}

/// Is `fd` a socket whose connection record and replay keep only in the log?
///
/// That is a socket Detcore created with `socket(2)` or `accept(2)`, but not a
/// socketpair endpoint: replay recreates a socketpair, and its operations run
/// live.
fn is_log_served_socket<G: Guest<Detcore<T>>, T: RunMode>(guest: &mut G, fd: i32) -> bool {
    guest
        .thread_state()
        .with_detfd(fd, |detfd| {
            matches!(detfd.ty(), FdType::Socket) && !detfd.is_socketpair_endpoint()
        })
        .unwrap_or(false)
}

/// Is `fd` a connection that `accept(2)` or `accept4(2)` returned? Record and
/// replay keep such a connection only in the log, and replay stands in an
/// eventfd for it, so an operation that runs live during replay meets that
/// eventfd rather than a connected socket.
pub(crate) fn is_accepted_connection<G: Guest<Detcore<T>>, T: RunMode>(
    guest: &mut G,
    fd: i32,
) -> bool {
    guest
        .thread_state()
        .with_detfd(fd, |detfd| detfd.is_accepted_connection())
        .unwrap_or(false)
}

/// A large subset of system calls have a single, unique file descriptor argument.  This
/// is a convenience function for grabbing that argument.
///
/// It does not cover system calls with multiple fd arguments, with pointers to heap
/// structures that contain fds.
pub(crate) fn get_fd(s: Syscall) -> Option<i32> {
    match s {
        Syscall::Recvfrom(s) => Some(s.fd()),
        Syscall::Recvmsg(s) => Some(s.sockfd()),
        Syscall::Recvmmsg(s) => Some(s.fd()),
        Syscall::Sendto(s) => Some(s.fd()),
        Syscall::Sendmsg(s) => Some(s.fd()),
        Syscall::Sendmmsg(s) => Some(s.sockfd()),
        Syscall::Accept(s) => Some(s.sockfd()),
        Syscall::Accept4(s) => Some(s.sockfd()),
        Syscall::Connect(s) => Some(s.fd()),
        Syscall::Bind(s) => Some(s.fd()),
        Syscall::Listen(s) => Some(s.fd()),
        Syscall::Getsockname(s) => Some(s.fd()),
        Syscall::Getpeername(s) => Some(s.fd()),
        Syscall::Setsockopt(s) => Some(s.fd()),
        Syscall::Getsockopt(s) => Some(s.fd()),

        Syscall::Read(s) => Some(s.fd()),
        Syscall::Write(s) => Some(s.fd()),
        Syscall::Close(s) => Some(s.fd()),
        Syscall::Fstat(s) => Some(s.fd()),
        Syscall::Lseek(s) => Some(s.fd()),
        Syscall::Mmap(s) => Some(s.fd()),
        Syscall::Ioctl(s) => Some(s.fd()),
        Syscall::Pread64(s) => Some(s.fd()),
        Syscall::Pwrite64(s) => Some(s.fd()),
        Syscall::Readv(s) => Some(s.fd()),
        Syscall::Writev(s) => Some(s.fd()),

        Syscall::Shutdown(s) => Some(s.fd()),
        Syscall::Fcntl(s) => Some(s.fd()),
        Syscall::Flock(s) => Some(s.fd()),
        Syscall::Fsync(s) => Some(s.fd()),
        Syscall::Fdatasync(s) => Some(s.fd()),
        Syscall::Ftruncate(s) => Some(s.fd()),
        Syscall::Fchdir(s) => Some(s.fd()),
        Syscall::Fchmod(s) => Some(s.fd()),
        Syscall::Fchown(s) => Some(s.fd()),
        Syscall::Fstatfs(s) => Some(s.fd()),
        Syscall::Readahead(s) => Some(s.fd()),
        Syscall::Fsetxattr(s) => Some(s.fd()),
        Syscall::Fgetxattr(s) => Some(s.fd()),
        Syscall::Flistxattr(s) => Some(s.fd()),
        Syscall::Fremovexattr(s) => Some(s.fd()),
        Syscall::Fadvise64(s) => Some(s.fd()),
        Syscall::InotifyAddWatch(s) => Some(s.fd()),
        Syscall::InotifyRmWatch(s) => Some(s.fd()),
        #[cfg(target_arch = "x86_64")]
        Syscall::SyncFileRange(s) => Some(s.fd()),
        Syscall::Vmsplice(s) => Some(s.fd()),
        Syscall::Utimensat(s) => Some(s.dirfd()),
        #[cfg(target_arch = "x86_64")]
        Syscall::Signalfd(s) => Some(s.fd()),
        Syscall::Fallocate(s) => Some(s.fd()),
        Syscall::TimerfdSettime(s) => Some(s.fd()),
        Syscall::TimerfdGettime(s) => Some(s.fd()),
        Syscall::Signalfd4(s) => Some(s.fd()),
        Syscall::Preadv(s) => Some(s.fd()),
        Syscall::Pwritev(s) => Some(s.fd()),
        Syscall::Syncfs(s) => Some(s.fd()),
        Syscall::Setns(s) => Some(s.fd()),
        Syscall::FinitModule(s) => Some(s.fd()),
        Syscall::Preadv2(s) => Some(s.fd()),
        Syscall::Pwritev2(s) => Some(s.fd()),

        Syscall::Openat(s) => Some(s.dirfd()),
        Syscall::Mkdirat(s) => Some(s.dirfd()),
        Syscall::Mknodat(s) => Some(s.dirfd()),
        Syscall::Fchownat(s) => Some(s.dirfd()),
        #[cfg(target_arch = "x86_64")]
        Syscall::Futimesat(s) => Some(s.dirfd()),
        #[cfg(target_arch = "x86_64")]
        Syscall::Newfstatat(s) => Some(s.dirfd()),
        #[cfg(target_arch = "aarch64")]
        Syscall::Fstatat(s) => Some(s.dirfd()),
        Syscall::Unlinkat(s) => Some(s.dirfd()),
        Syscall::Readlinkat(s) => Some(s.dirfd()),
        Syscall::Fchmodat(s) => Some(s.dirfd()),
        Syscall::Faccessat(s) => Some(s.dirfd()),
        Syscall::NameToHandleAt(s) => Some(s.dirfd()),
        Syscall::Execveat(s) => Some(s.dirfd()),
        Syscall::Statx(s) => Some(s.dirfd()),
        Syscall::Symlinkat(s) => Some(s.newdirfd()),
        Syscall::PerfEventOpen(s) => Some(s.group_fd()),
        Syscall::OpenByHandleAt(s) => Some(s.mount_fd()),

        Syscall::EpollCtl(s) => Some(s.epfd()),
        #[cfg(target_arch = "x86_64")]
        Syscall::EpollWait(s) => Some(s.epfd()),
        Syscall::EpollPwait(s) => Some(s.epfd()),

        // Ambiguous, 2 fds, no answer:
        #[cfg(target_arch = "x86_64")]
        Syscall::Dup2(_) => None,
        // Ambiguous, 2 fds, no answer:
        Syscall::Sendfile(_) => None,
        // Ambiguous, 2 fds, no answer:
        Syscall::Renameat(_) => None,
        // Ambiguous, 2 fds, no answer:
        Syscall::Linkat(_) => None,
        // Ambiguous, 2 fds, no answer:
        Syscall::FanotifyMark(_) => None,
        // Ambiguous, 2 fds, no answer:
        Syscall::Renameat2(_) => None,
        // Ambiguous, 2 fds, no answer:
        Syscall::Dup3(_) => None,
        // Ambiguous, 2 fds, no answer:
        Syscall::KexecLoad(_) => None,

        // Takes a pointer to fd, not directly accessible:
        #[cfg(target_arch = "x86_64")]
        Syscall::Poll(_) => None,
        // Takes a pointer to fd, not directly accessible:
        Syscall::Ppoll(_) => None,

        _ => None,
    }
}

/// A system call which may or may not block, but which can be MADE nonblocking.
// `async_trait` rewrites `into_nonblocking` to return a boxed future and marks it
// `#[must_use]`; the future is already `#[must_use]` in its own right, so clippy sees a double
// annotation. Both are generated, so the lint's own suggestion -- give the `must_use` an explicit
// reason -- cannot be applied at this source. Allowed at the item rather than crate-wide so any
// hand-written double `must_use` elsewhere still fails `#![deny(clippy::all)]` (detcore/src/lib.rs:35).
// Appeared with nightly-2026-08-08 (rustc 1.99.0-nightly 1a98b1e13) against an unchanged tree.
#[allow(clippy::double_must_use)]
#[async_trait]
pub trait NonblockableSyscall: SyscallInfo {
    /// Convert the system call to a nonblocking version of itself.  Sometimes this means
    /// setting a zero timeout, and sometimes it means something else.
    ///
    /// This may need to stack allocate, so it returns a StackGuard.
    async fn into_nonblocking<T: RunMode, G: Guest<Detcore<T>>>(
        self,
        guest: &mut G,
    ) -> (Self, Option<<G::Stack as Stack>::StackGuard>);

    /// Check if the result (in nonblocking mode) is analogous to blocking in blocking mode.
    /// I.e. the result means "try again".
    fn syscall_would_have_blocked(&self, res: Result<i64, Errno>) -> bool {
        res == Ok(0)
    }

    /// Whether the call's own flags keep it from waiting on a file the guest
    /// left blocking: `MSG_DONTWAIT` on a socket send or receive, which Linux
    /// turns into a zero timeout (`sock_rcvtimeo`, `sock_sndtimeo`), so the
    /// call returns at once, failing with `EAGAIN` where it would wait. Linux
    /// adds the same flag to every call on an `O_NONBLOCK` socket, so such a
    /// call runs once, as on a nonblocking file (`IOAction::PassThru`), instead
    /// of being retried until it stops failing with `EAGAIN`.
    fn flags_forbid_waiting(&self) -> bool {
        false
    }

    /// Whether the call is a receive with `MSG_ERRQUEUE`, which reads the
    /// socket's error queue. Whether that waits depends on the socket's
    /// protocol (`crate::fd::error_queue_read_never_waits`): a UDP or TCP socket
    /// fails with `EAGAIN` at once when the queue is empty, while AF_UNIX
    /// ignores the flag and receives as usual.
    fn reads_error_queue(&self) -> bool {
        false
    }

    /// Return the errno used when a signal interrupts this internally polled syscall.
    /// Most blocking I/O is restartable when its handler uses `SA_RESTART`.
    fn signal_interrupt_errno(&self) -> Errno {
        Errno::ERESTARTSYS
    }

    /// Return the errno for an interrupting signal that ends this wait after it began,
    /// on a backend that decides interruption from the kernel's signal state
    /// (`supports_blocked_wait_signal_interruption`). The kernel applies the
    /// guest's disposition to it on resume, so it must be the restart code Linux uses
    /// for this call: a handler then turns it into `EINTR` or a restart, and a signal
    /// with no handler restarts the call.
    fn kernel_restart_errno(&self) -> Errno {
        self.signal_interrupt_errno()
    }

    /// Whether Linux restarts this call, after [`kernel_restart_errno`](Self::kernel_restart_errno)
    /// with no handler, through a restart block that keeps its absolute deadline: a
    /// `poll` with a positive timeout (`do_restart_poll`) and a timed `FUTEX_WAIT` or
    /// `FUTEX_WAIT_BITSET` (`futex_wait_restart`). Its restart code is then
    /// `ERESTART_RESTARTBLOCK`, and
    /// Detcore keeps the deadline in a [`RestartBlock`] for the `restart_syscall` that
    /// the kernel runs next (<https://github.com/rrnewton/hermit/issues/3358>).
    ///
    /// Such a wait is also not ended by a default job-control stop signal
    /// (`KernelSignalState::interrupting_wait`), so that a stop Linux discards in an
    /// orphaned process group does not end the call before its deadline.
    fn restart_keeps_deadline(&self) -> bool {
        false
    }

    /// Signals the wait itself accepts rather than being interrupted by, read from
    /// guest memory. Only `rt_sigtimedwait` has any.
    fn signals_consumed_by_wait<M: MemoryAccess>(&self, _memory: &M) -> KernelSigset {
        0
    }

    /// Whether this call is a receive that Linux ends without waiting once
    /// its socket's read side is shut down (`finish_after_read_shutdown`).
    fn ends_at_read_shutdown(&self) -> bool {
        false
    }

    /// Convert a physical nonblocking completion into the result expected by the guest.
    /// `retried` is true after a prior result was classified as blocked.
    fn normalize_nonblocking_result(
        &self,
        res: Result<i64, Errno>,
        _retried: bool,
    ) -> Result<i64, Errno> {
        res
    }
}

/// A system call which can logically timeout and then would return a given value
/// indicating that timeout.
pub trait TimeoutableSyscall: SyscallInfo {
    /// What would the syscall return IF it timed out?
    fn timeout_return_val(&self) -> Result<i64, Errno>;
}

fn interrupted_write_result<C: NonblockableSyscall>(
    call: &C,
    written_total: usize,
    disposition: Option<WaitSignalDisposition>,
) -> Option<Result<i64, Error>> {
    match disposition {
        None => None,
        Some(_) if written_total > 0 => Some(Ok(written_total as i64)),
        Some(_) => Some(Err(call.signal_interrupt_errno().into())),
    }
}

fn pipe_writev_resources(
    dettid: DetTid,
    call: reverie::syscalls::Writev,
    guest_held: bool,
) -> Resources {
    let mut resources = Resources::new(dettid);
    resources.insert(ResourceID::InternalIOPolling, Permission::W);
    resources.fyi(call.name());
    resources.set_signal_interrupt_errno(call.signal_interrupt_errno());
    resources.set_signal_wake_contract(SignalWakeContract::Restartable);
    // Polls with every ordinary signal blocked and checks the target's
    // disposition itself after a `Signaled` wake, so the scheduler's drain
    // must not filter by the kernel mask (`execute_blocking_pipe_writev`).
    resources.decides_signal_interruption_itself = true;
    resources.polls_guest_state_only = guest_held;
    resources.relies_on_guest_held_marks = guest_held;
    resources
}

#[cfg(target_arch = "x86_64")]
#[async_trait]
impl NonblockableSyscall for reverie::syscalls::Poll {
    async fn into_nonblocking<T: RunMode, G: Guest<Detcore<T>>>(
        self,
        _guest: &mut G,
    ) -> (Self, Option<<G::Stack as Stack>::StackGuard>) {
        (self.with_timeout(0), None)
    }

    fn signal_interrupt_errno(&self) -> Errno {
        Errno::EINTR
    }

    /// Linux ends an interrupted `poll` with a restart code that a handler turns into
    /// `EINTR` and that restarts the call when no handler runs.
    ///
    /// With a positive timeout that code is Linux's own, `ERESTART_RESTARTBLOCK`: the
    /// kernel then runs `restart_syscall`, which Detcore resumes with the deadline it
    /// kept ([`RestartBlock`]), as `do_restart_poll` does
    /// (https://github.com/rrnewton/hermit/issues/3358). An infinite timeout has no
    /// deadline to keep, so it returns `ERESTARTNOHAND`, and running `poll` again with
    /// its original arguments is the same restart.
    fn kernel_restart_errno(&self) -> Errno {
        if self.restart_keeps_deadline() {
            Errno::ERESTART_RESTARTBLOCK
        } else {
            Errno::ERESTARTNOHAND
        }
    }

    /// A zero timeout never blocks, and a negative one never expires.
    fn restart_keeps_deadline(&self) -> bool {
        self.timeout() > 0
    }
}

#[cfg(target_arch = "x86_64")]
impl TimeoutableSyscall for reverie::syscalls::Poll {
    fn timeout_return_val(&self) -> Result<i64, Errno> {
        Ok(0)
    }
}

#[async_trait]
impl NonblockableSyscall for reverie::syscalls::Ppoll {
    async fn into_nonblocking<T: RunMode, G: Guest<Detcore<T>>>(
        self,
        guest: &mut G,
    ) -> (Self, Option<<G::Stack as Stack>::StackGuard>) {
        let (tp, guard) = zero_timespec(guest).await;
        // SAFETY: `tp` points to exclusively owned scratch storage kept alive by `guard`.
        let tp = unsafe { tp.into_mut() };
        (self.with_timeout(Some(tp)), Some(guard))
    }

    fn signal_interrupt_errno(&self) -> Errno {
        Errno::EINTR
    }

    /// Linux ends an interrupted `ppoll` with a restart code that a handler turns into
    /// `EINTR` and that restarts the call when no handler runs.
    fn kernel_restart_errno(&self) -> Errno {
        Errno::ERESTARTNOHAND
    }
}

impl TimeoutableSyscall for reverie::syscalls::Ppoll {
    fn timeout_return_val(&self) -> Result<i64, Errno> {
        Ok(0)
    }
}

#[cfg(target_arch = "x86_64")]
#[async_trait]
impl NonblockableSyscall for reverie::syscalls::EpollWait {
    async fn into_nonblocking<T: RunMode, G: Guest<Detcore<T>>>(
        self,
        _guest: &mut G,
    ) -> (Self, Option<<G::Stack as Stack>::StackGuard>) {
        (self.with_timeout(0), None)
    }

    fn signal_interrupt_errno(&self) -> Errno {
        Errno::EINTR
    }
}

#[cfg(target_arch = "x86_64")]
impl TimeoutableSyscall for reverie::syscalls::EpollWait {
    fn timeout_return_val(&self) -> Result<i64, Errno> {
        Ok(0)
    }
}

// `epoll_pwait` was the one member of the
// poll/epoll family with no nonblocking form, even though `Ppoll` -- the
// sigmask variant of `poll` -- has had one all along. Programs that issue
// `epoll_pwait` DIRECTLY (libuv does, which is how the `cmake` hang surfaced)
// therefore reached an unhandled path while the `EpollWait` impl above went
// unused by them. Note this is NOT glibc's `epoll_wait(2)` on x86_64: glibc
// only spells it `epoll_pwait` where `__NR_epoll_wait` is absent, which x86_64
// is not. With a NULL sigmask the two calls are semantically identical, so the
// nonblocking form is the same: timeout 0, EINTR, and a 0 (no events) timeout
// return.
#[async_trait]
impl NonblockableSyscall for reverie::syscalls::EpollPwait {
    async fn into_nonblocking<T: RunMode, G: Guest<Detcore<T>>>(
        self,
        _guest: &mut G,
    ) -> (Self, Option<<G::Stack as Stack>::StackGuard>) {
        (self.with_timeout(0), None)
    }

    fn signal_interrupt_errno(&self) -> Errno {
        Errno::EINTR
    }
}

impl TimeoutableSyscall for reverie::syscalls::EpollPwait {
    fn timeout_return_val(&self) -> Result<i64, Errno> {
        Ok(0)
    }
}

/// What to do with the copy of the standard `signal` this thread just took
/// (`rt_sigtimedwait`, a signalfd record), after which its queues held
/// `after` (when read): drop it, as a copy Linux discarded when it was sent
/// or a stale POSIX timer entry, or return it with another siginfo
/// (`DiscardedSignalControl::Take`). The scheduler pops and promotes either
/// way.
pub(crate) async fn take_outcome<T, G>(
    guest: &mut G,
    signal: i32,
    after: Option<(u64, u64)>,
) -> crate::scheduler::posix_timer_coalesce::TakeOutcome
where
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    use crate::scheduler::discarded_at_send::DiscardedSignalAnswer;
    use crate::scheduler::discarded_at_send::DiscardedSignalControl;
    use crate::scheduler::posix_timer_coalesce::TakeOutcome;
    let at = guest.thread_state().thread_logical_time.as_nanos();
    match crate::tool_global::discarded_signal(
        guest,
        DiscardedSignalControl::Take { signal, at, after },
    )
    .await
    {
        DiscardedSignalAnswer::Taken(outcome) => outcome,
        _ => TakeOutcome {
            skip: false,
            rewrite: None,
        },
    }
}

async fn zero_timespec<'stack, T: RunMode, G: Guest<Detcore<T>>>(
    guest: &mut G,
) -> (Addr<'stack, Timespec>, <G::Stack as Stack>::StackGuard) {
    let mut stack = guest.stack().await;
    let tp_val = Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    let tp = stack.push(tp_val);
    let guard = stack.commit().expect("stack.commit to succeed");
    (tp, guard)
}

#[async_trait]
impl NonblockableSyscall for reverie::syscalls::Wait4 {
    async fn into_nonblocking<T: RunMode, G: Guest<Detcore<T>>>(
        self,
        _guest: &mut G,
    ) -> (Self, Option<<G::Stack as Stack>::StackGuard>) {
        let call2 = self.with_options(self.options() | WaitPidFlag::WNOHANG);
        (call2, None)
    }

    // Child has not changed state yet, so we go to the scheduler and wait to poll again.
    // In scenarios with lots of outstanding waits, this polling strategy can change the asymptotic
    // complexity of the program. Ideally, we would model the blocking `wait4` (and process state
    // transitions) directly in the scheduler, and execute it only when we know it will complete.
    //
    // The polling backoff strategy mitigates this problem however.
    fn syscall_would_have_blocked(&self, res: Result<i64, Errno>) -> bool {
        res == Ok(0)
    }
}

#[async_trait]
/// Used only for FUTEX_WAIT
impl NonblockableSyscall for reverie::syscalls::Futex {
    async fn into_nonblocking<T: RunMode, G: Guest<Detcore<T>>>(
        self,
        guest: &mut G,
    ) -> (Self, Option<<G::Stack as Stack>::StackGuard>) {
        let (tp, guard) = zero_timespec(guest).await;
        (self.with_timeout(Some(tp)), Some(guard))
    }

    fn syscall_would_have_blocked(&self, res: Result<i64, Errno>) -> bool {
        // EAGAIN can mean the futex wait's compare-and-block failed and we should return that to
        // the guest.  With timeout=0, the timeout is what shows that it would have blocked.
        res == Err(Errno::ETIMEDOUT)
    }

    /// Linux restarts an untimed `FUTEX_WAIT` under `SA_RESTART` (`-ERESTARTSYS`), but a
    /// timed wait returns `-ERESTART_RESTARTBLOCK`, which a handler always turns into
    /// `EINTR` (https://github.com/rrnewton/hermit/issues/3146).
    ///
    /// A timed `FUTEX_WAIT` or `FUTEX_WAIT_BITSET` returns Linux's code: with no
    /// handler the kernel then runs `restart_syscall`, which Detcore resumes with the
    /// deadline it kept ([`RestartBlock`]), as `futex_wait_restart` does
    /// (https://github.com/rrnewton/hermit/issues/3358). Linux's `futex_wait` keeps
    /// the absolute deadline of every timed wait in the restart block, so a
    /// `FUTEX_WAIT_BITSET` deadline the guest moves in memory after the wait began
    /// does not change when the restarted wait ends. `FUTEX_WAIT_BITSET` used to
    /// return `ERESTARTNOHAND`, which ran the call again with its original
    /// arguments and so read the deadline again (round-10 finding Medium 4 on
    /// https://github.com/rrnewton/hermit/pull/3361).
    ///
    /// FUTEX_LOCK_PI and FUTEX_LOCK_PI2 return `-ERESTARTNOINTR`, which the
    /// kernel restarts whatever the handler (`futex_lock_pi`,
    /// kernel/futex/pi.c:1124 at v6.16).
    fn kernel_restart_errno(&self) -> Errno {
        if matches!(
            self.futex_op() & libc::FUTEX_CMD_MASK,
            libc::FUTEX_LOCK_PI | libc::FUTEX_LOCK_PI2
        ) {
            Errno::ERESTARTNOINTR
        } else if self.restart_keeps_deadline() {
            Errno::ERESTART_RESTARTBLOCK
        } else if self.timeout().is_some() {
            Errno::ERESTARTNOHAND
        } else {
            Errno::ERESTARTSYS
        }
    }

    /// Every timed wait: `FUTEX_WAIT`'s relative timeout and `FUTEX_WAIT_BITSET`'s
    /// absolute deadline both become the absolute deadline Linux's restart keeps.
    fn restart_keeps_deadline(&self) -> bool {
        matches!(
            self.futex_op() & libc::FUTEX_CMD_MASK,
            libc::FUTEX_WAIT | libc::FUTEX_WAIT_BITSET
        ) && self.timeout().is_some()
    }
}

impl TimeoutableSyscall for reverie::syscalls::Futex {
    fn timeout_return_val(&self) -> Result<i64, Errno> {
        Err(Errno::ETIMEDOUT)
    }
}

#[async_trait]
impl NonblockableSyscall for reverie::syscalls::RtSigtimedwait {
    async fn into_nonblocking<T: RunMode, G: Guest<Detcore<T>>>(
        self,
        guest: &mut G,
    ) -> (Self, Option<<G::Stack as Stack>::StackGuard>) {
        // This is a bit more complicated because we need a new timespec to point to in
        // the guest memory.
        let (tp, guard) = zero_timespec(guest).await;
        (self.with_timeout(Some(tp)), Some(guard))
    }

    fn syscall_would_have_blocked(&self, res: Result<i64, Errno>) -> bool {
        res == Err(Errno::EAGAIN)
    }

    fn signal_interrupt_errno(&self) -> Errno {
        Errno::EINTR
    }

    /// Signals in the wait's own set are accepted by it, not interrupting. A set
    /// that cannot be read counts as empty, which nothing observes: the wait's
    /// first probe runs before any pending signal is considered
    /// (`KernelSignalWait::inject_first_probe`) and fails with `EFAULT`, as Linux
    /// fails the call when it cannot copy the set.
    fn signals_consumed_by_wait<M: MemoryAccess>(&self, memory: &M) -> KernelSigset {
        self.set()
            .and_then(|set| memory.read_value(set.cast::<KernelSigset>()).ok())
            .unwrap_or(0)
    }
}

impl TimeoutableSyscall for reverie::syscalls::RtSigtimedwait {
    fn timeout_return_val(&self) -> Result<i64, Errno> {
        Err(Errno::EAGAIN)
    }
}

/// While the read syscall is quite general, this nonblocking capacity is used
/// ONLY for sockets and pipes.
#[async_trait]
impl NonblockableSyscall for reverie::syscalls::Read {
    async fn into_nonblocking<T: RunMode, G: Guest<Detcore<T>>>(
        self,
        guest: &mut G,
    ) -> (Self, Option<<G::Stack as Stack>::StackGuard>) {
        network_comm_syscall(self, guest)
    }

    fn syscall_would_have_blocked(&self, res: Result<i64, Errno>) -> bool {
        // A return value of Ok(0) indicates end of file.
        // Note that we've ruled out 0-count reads before this point.
        res == Err(Errno::EAGAIN) || res == Err(Errno::EWOULDBLOCK)
    }

    fn ends_at_read_shutdown(&self) -> bool {
        true
    }
}

/// While the read syscall is quite general, this nonblocking capacity is used
/// ONLY for sockets and pipes.
#[async_trait]
impl NonblockableSyscall for reverie::syscalls::Write {
    async fn into_nonblocking<T: RunMode, G: Guest<Detcore<T>>>(
        self,
        guest: &mut G,
    ) -> (Self, Option<<G::Stack as Stack>::StackGuard>) {
        network_comm_syscall(self, guest)
    }

    fn syscall_would_have_blocked(&self, res: Result<i64, Errno>) -> bool {
        // A return value of Ok(0) indicates end of file.
        // Note that we've ruled out 0-count reads before this point.
        res == Err(Errno::EAGAIN) || res == Err(Errno::EWOULDBLOCK)
    }
}

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(#794)
/// Vectored reads have the same blocking behavior as scalar reads on pipes and sockets.
#[async_trait]
impl NonblockableSyscall for reverie::syscalls::Readv {
    async fn into_nonblocking<T: RunMode, G: Guest<Detcore<T>>>(
        self,
        guest: &mut G,
    ) -> (Self, Option<<G::Stack as Stack>::StackGuard>) {
        network_comm_syscall(self, guest)
    }

    fn syscall_would_have_blocked(&self, res: Result<i64, Errno>) -> bool {
        res == Err(Errno::EAGAIN) || res == Err(Errno::EWOULDBLOCK)
    }

    fn ends_at_read_shutdown(&self) -> bool {
        true
    }
}

/// Positioned vectored reads have the same blocking behavior as vectored
/// reads on pipes and sockets, and `RWF_NOWAIT` keeps the call itself from
/// waiting on a file the guest left blocking.
#[async_trait]
impl NonblockableSyscall for reverie::syscalls::Preadv2 {
    async fn into_nonblocking<T: RunMode, G: Guest<Detcore<T>>>(
        self,
        guest: &mut G,
    ) -> (Self, Option<<G::Stack as Stack>::StackGuard>) {
        network_comm_syscall(self, guest)
    }

    fn syscall_would_have_blocked(&self, res: Result<i64, Errno>) -> bool {
        res == Err(Errno::EAGAIN) || res == Err(Errno::EWOULDBLOCK)
    }

    fn flags_forbid_waiting(&self) -> bool {
        self.flags() & libc::RWF_NOWAIT != 0
    }
}

/// Positioned vectored writes have the same blocking behavior as
/// vectored writes on pipes and sockets, and `RWF_NOWAIT` keeps the
/// call itself from waiting on a file the guest left blocking.
#[async_trait]
impl NonblockableSyscall for reverie::syscalls::Pwritev2 {
    async fn into_nonblocking<T: RunMode, G: Guest<Detcore<T>>>(
        self,
        guest: &mut G,
    ) -> (Self, Option<<G::Stack as Stack>::StackGuard>) {
        network_comm_syscall(self, guest)
    }

    fn syscall_would_have_blocked(&self, res: Result<i64, Errno>) -> bool {
        res == Err(Errno::EAGAIN) || res == Err(Errno::EWOULDBLOCK)
    }

    fn flags_forbid_waiting(&self) -> bool {
        self.flags() & libc::RWF_NOWAIT != 0
    }
}

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(#547)
/// Vectored writes have the same blocking behavior as scalar writes on pipes and sockets.
#[async_trait]
impl NonblockableSyscall for reverie::syscalls::Writev {
    async fn into_nonblocking<T: RunMode, G: Guest<Detcore<T>>>(
        self,
        guest: &mut G,
    ) -> (Self, Option<<G::Stack as Stack>::StackGuard>) {
        network_comm_syscall(self, guest)
    }

    fn syscall_would_have_blocked(&self, res: Result<i64, Errno>) -> bool {
        res == Err(Errno::EAGAIN) || res == Err(Errno::EWOULDBLOCK)
    }
}

/// Whether socket call flags, which Linux reads as an `unsigned int`, carry
/// `MSG_DONTWAIT`.
fn has_msg_dontwait(flags: u32) -> bool {
    flags & libc::MSG_DONTWAIT as u32 != 0
}

/// A common helper shared among several network syscalls.
/// We can't actually CONVERT these syscalls into nonblocking, but we can assert that they are by
/// checking the status of their file descriptor.
fn network_comm_syscall<T: RunMode, G: Guest<Detcore<T>>, C: SyscallInfo + Into<Syscall>>(
    call: C,
    guest: &mut G,
) -> (C, Option<<G::Stack as Stack>::StackGuard>) {
    // Already nonblocking because we've assured the socket is.
    let fd = get_fd(call.into()).unwrap_or_else(|| {
        panic!(
            "network_comm_syscall called on invalid syscall / unknown fd: {}",
            call.name()
        );
    });
    guest
        .thread_state()
        .with_detfd(fd, |detfd| {
            assert!(
                detfd.physically_nonblocking(),
                "expecting sockets/pipes to be physically nonblocking"
            );
        })
        .unwrap();
    (call, None)
}

#[async_trait]
impl NonblockableSyscall for reverie::syscalls::Accept4 {
    async fn into_nonblocking<T: RunMode, G: Guest<Detcore<T>>>(
        self,
        guest: &mut G,
    ) -> (Self, Option<<G::Stack as Stack>::StackGuard>) {
        network_comm_syscall(self, guest)
    }

    fn syscall_would_have_blocked(&self, res: Result<i64, Errno>) -> bool {
        res == Err(Errno::EAGAIN) || res == Err(Errno::EWOULDBLOCK)
    }
}

impl TimeoutableSyscall for reverie::syscalls::Accept4 {
    /// A blocking accept whose wait outlasts the listening socket's
    /// `SO_RCVTIMEO` fails with `EAGAIN`, as a timed receive does
    /// (net/core/sock.c at v6.17) -- not EINPROGRESS, which is only a
    /// TCP connect's answer (`socket_timeout_expiry`).
    fn timeout_return_val(&self) -> Result<i64, Errno> {
        Err(Errno::EAGAIN)
    }
}

#[async_trait]
impl NonblockableSyscall for reverie::syscalls::Recvfrom {
    async fn into_nonblocking<T: RunMode, G: Guest<Detcore<T>>>(
        self,
        guest: &mut G,
    ) -> (Self, Option<<G::Stack as Stack>::StackGuard>) {
        network_comm_syscall(self, guest)
    }

    fn syscall_would_have_blocked(&self, res: Result<i64, Errno>) -> bool {
        res == Err(Errno::EAGAIN) || res == Err(Errno::EWOULDBLOCK)
    }

    fn ends_at_read_shutdown(&self) -> bool {
        true
    }

    fn flags_forbid_waiting(&self) -> bool {
        has_msg_dontwait(self.flags() as u32)
    }

    fn reads_error_queue(&self) -> bool {
        self.flags() & libc::MSG_ERRQUEUE != 0
    }
}

#[async_trait]
impl NonblockableSyscall for reverie::syscalls::Recvmsg {
    async fn into_nonblocking<T: RunMode, G: Guest<Detcore<T>>>(
        self,
        guest: &mut G,
    ) -> (Self, Option<<G::Stack as Stack>::StackGuard>) {
        network_comm_syscall(self, guest)
    }

    fn syscall_would_have_blocked(&self, res: Result<i64, Errno>) -> bool {
        res == Err(Errno::EAGAIN) || res == Err(Errno::EWOULDBLOCK)
    }

    fn ends_at_read_shutdown(&self) -> bool {
        true
    }

    fn flags_forbid_waiting(&self) -> bool {
        has_msg_dontwait(self.flags() as u32)
    }

    fn reads_error_queue(&self) -> bool {
        self.flags() & libc::MSG_ERRQUEUE != 0
    }
}

#[async_trait]
impl NonblockableSyscall for reverie::syscalls::Recvmmsg {
    // This system call has a timeout argument. `handle_recvmmsg` checks it
    // the way Linux does before the call reaches here. A valid one is
    // forwarded untouched to each attempt, which is not quite what Linux
    // does with it: the host kernel treats it as a real-time budget for
    // the datagrams after the first inside that one attempt, writes the
    // remaining host time back when it delivered any (`__sys_recvmmsg`'s
    // `put_timespec64`, net/socket.c at v6.17), and a tiny budget can cut
    // an attempt's count at a host-chosen point; the retry then returns
    // that partial count at once where blocking Linux without
    // MSG_WAITFORONE keeps waiting for the rest of the batch. The first
    // datagram's wait is the part the virtual deadline bounds, by
    // `SO_RCVTIMEO` through `execute_nonblockable_fd_syscall`. The
    // writeback and partial-count differences predate the socket
    // deadlines and are tracked separately (see the diff that added
    // this comment).
    async fn into_nonblocking<T: RunMode, G: Guest<Detcore<T>>>(
        self,
        guest: &mut G,
    ) -> (Self, Option<<G::Stack as Stack>::StackGuard>) {
        network_comm_syscall(self, guest)
    }

    fn syscall_would_have_blocked(&self, res: Result<i64, Errno>) -> bool {
        res == Err(Errno::EAGAIN) || res == Err(Errno::EWOULDBLOCK)
    }

    fn ends_at_read_shutdown(&self) -> bool {
        true
    }

    /// `MSG_WAITFORONE` does not count: Linux waits for the first datagram and
    /// adds `MSG_DONTWAIT` only after it (`do_recvmmsg`), which is what a
    /// polled attempt that returns at least one datagram gives.
    fn flags_forbid_waiting(&self) -> bool {
        has_msg_dontwait(self.flags())
    }

    fn reads_error_queue(&self) -> bool {
        self.flags() & libc::MSG_ERRQUEUE as u32 != 0
    }
}

#[async_trait]
impl NonblockableSyscall for reverie::syscalls::Sendto {
    async fn into_nonblocking<T: RunMode, G: Guest<Detcore<T>>>(
        self,
        guest: &mut G,
    ) -> (Self, Option<<G::Stack as Stack>::StackGuard>) {
        network_comm_syscall(self, guest)
    }

    fn syscall_would_have_blocked(&self, res: Result<i64, Errno>) -> bool {
        res == Err(Errno::EAGAIN) || res == Err(Errno::EWOULDBLOCK)
    }

    fn flags_forbid_waiting(&self) -> bool {
        has_msg_dontwait(self.flags())
    }
}

#[async_trait]
impl NonblockableSyscall for reverie::syscalls::Sendmmsg {
    async fn into_nonblocking<T: RunMode, G: Guest<Detcore<T>>>(
        self,
        guest: &mut G,
    ) -> (Self, Option<<G::Stack as Stack>::StackGuard>) {
        network_comm_syscall(self, guest)
    }

    fn syscall_would_have_blocked(&self, res: Result<i64, Errno>) -> bool {
        res == Err(Errno::EAGAIN) || res == Err(Errno::EWOULDBLOCK)
    }

    fn flags_forbid_waiting(&self) -> bool {
        has_msg_dontwait(self.flags() as u32)
    }
}

#[async_trait]
impl NonblockableSyscall for reverie::syscalls::Sendmsg {
    async fn into_nonblocking<T: RunMode, G: Guest<Detcore<T>>>(
        self,
        guest: &mut G,
    ) -> (Self, Option<<G::Stack as Stack>::StackGuard>) {
        network_comm_syscall(self, guest)
    }

    fn syscall_would_have_blocked(&self, res: Result<i64, Errno>) -> bool {
        res == Err(Errno::EAGAIN) || res == Err(Errno::EWOULDBLOCK)
    }

    fn flags_forbid_waiting(&self) -> bool {
        has_msg_dontwait(self.flags() as u32)
    }
}

#[async_trait]
impl NonblockableSyscall for reverie::syscalls::Connect {
    async fn into_nonblocking<T: RunMode, G: Guest<Detcore<T>>>(
        self,
        guest: &mut G,
    ) -> (Self, Option<<G::Stack as Stack>::StackGuard>) {
        network_comm_syscall(self, guest)
    }

    fn syscall_would_have_blocked(&self, res: Result<i64, Errno>) -> bool {
        res == Err(Errno::EAGAIN)
            || res == Err(Errno::EWOULDBLOCK)
            || res == Err(Errno::EINPROGRESS)
            || res == Err(Errno::EALREADY)
    }

    fn normalize_nonblocking_result(
        &self,
        res: Result<i64, Errno>,
        retried: bool,
    ) -> Result<i64, Errno> {
        match (retried, res) {
            (true, Err(Errno::EISCONN)) => Ok(0),
            (_, res) => res,
        }
    }
}

/// Transform a syscall to nonblocking, then retry it until it returns a successful result.
/// Retry a nonblockizable syscall (e.g. a pipe/socket read or write) until it succeeds.
///
/// `subtool` selects how each poll iteration executes the underlying syscall. Pass
/// `Some(detcore)` in record/replay mode for a container-INTERNAL fd (currently pipes):
/// each iteration is then routed through `Detcore::record_or_replay`, so the read's
/// bytes (and every intervening `EAGAIN`) are captured in the recording and reproduced
/// verbatim on replay. Without this, an internal-pipe read on the InternalIOPolling path
/// bypasses the recorder and replay reads live from a pipe whose cross-process writer
/// schedule is not reproduced -- the reader sees EOF instead of the recorded data and
/// replay desyncs. Pass `None` for plain `hermit run` (no recording) or for external fds.
pub async fn retry_nonblocking_syscall<T, G, C>(
    guest: &mut G,
    call: C,
    rsrc: Resources,
    subtool: Option<&Detcore<T>>,
) -> Result<i64, Error>
where
    C: NonblockableSyscall + Into<Syscall>,
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    // Bogus 99 return value is dead code below:
    retry_nonblocking_syscall_helper(guest, call, rsrc, None, subtool, None, false).await
}

/// What a wait that ended with `ERESTART_RESTARTBLOCK` keeps for the
/// `restart_syscall` that Linux runs next when no handler runs
/// (`NonblockableSyscall::restart_keeps_deadline`). Linux keeps the call and its
/// absolute deadline in the thread's restart block (`do_restart_poll`,
/// `futex_wait_restart`). Detcore emulates the wait, so the kernel's restart block
/// does not describe it, and Detcore keeps its own
/// (https://github.com/rrnewton/hermit/issues/3358). A `poll` with a positive
/// timeout that Detcore runs in the kernel keeps one too: the kernel's restart
/// block describes that poll, but Detcore runs the restart through its
/// recorder (`RestartCall::KernelPoll`).
///
/// The record lives until the thread's next syscall, which takes it
/// (`Detcore::handle_syscall_event`). Other first syscalls, sigreturn and exec
/// discard the record; separate threads and newly initialized children have
/// independent records. A caught handler does not discard it: Linux resets its
/// restart block at sigreturn (`restore_sigcontext`), not when it sets up the
/// handler, so a handler whose first syscall is `restart_syscall` resumes the
/// interrupted wait with the copied arguments and deadline. Detcore does the
/// same when that call stops at the interrupted call's address, as it does
/// through libc's `syscall()` (the `restartfirst` mode of the
/// `external_signal_interrupt` guest). Linux also keeps its restart block across
/// the handler's other syscalls and resumes it from any address; Detcore does
/// not, so a `restart_syscall` after another syscall or at another address takes
/// the unsupported-syscall policy.
///
/// A wait that Detcore ran in the kernel as the guest made it keeps a record
/// too, holding no deadline: its `restart_syscall` then goes to the kernel,
/// whose restart block describes the wait (`RestartCall::InKernel`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct RestartBlock {
    /// The instruction pointer at the interrupted call's syscall stop: the address
    /// after its `syscall` instruction. The kernel's restart moves the instruction
    /// pointer back onto that instruction with `restart_syscall` in `rax`, so the
    /// restart stops at the same address.
    pub(crate) rip: u64,
    /// The wait's absolute deadline, or `None` for a wait without one and for a
    /// kernel-run poll, which keeps its own (`RestartCall::KernelPoll`).
    pub(crate) deadline: Option<LogicalTime>,
    /// Under `hermit record` with real time, and its replay: the wait's host
    /// deadline (`Resources::host_deadline`), so that the restart keeps the
    /// original one rather than start a new wait. `None` otherwise.
    pub(crate) host_deadline: Option<u64>,
    /// The interrupted call.
    pub(crate) call: RestartCall,
}

/// Guest scratch for one injected `poll` probe, reserved with the rest of a
/// caller's scratch before it commits the stack ([`PollProbe::reserve`]).
///
/// aarch64 has no `poll` syscall. Its `ppoll` runs the same `do_sys_poll`
/// (`fs/select.c`) but takes the timeout by pointer, so a probe there needs a
/// slot of guest memory for the timeout. x86_64 injects `poll` itself and
/// reserves nothing.
#[derive(Clone, Copy)]
pub(crate) struct PollProbe {
    #[cfg(not(target_arch = "x86_64"))]
    timeout: AddrMut<'static, Timespec>,
}

impl PollProbe {
    /// Reserve the probe's scratch on `stack`, before the caller commits it.
    pub(crate) fn reserve<S: Stack>(stack: &mut S) -> Self {
        #[cfg(target_arch = "x86_64")]
        return {
            let _ = stack;
            Self {}
        };
        #[cfg(not(target_arch = "x86_64"))]
        return Self {
            timeout: stack.reserve(),
        };
    }

    /// The probe of the `nfds` entries at `fds`, waiting at most
    /// `timeout_millis` (forever when negative), as `poll` takes them.
    #[cfg(target_arch = "x86_64")]
    pub(crate) fn call<M: MemoryAccess>(
        self,
        _memory: M,
        fds: AddrMut<'_, libc::pollfd>,
        nfds: libc::nfds_t,
        timeout_millis: libc::c_int,
    ) -> Result<syscalls::Poll, Errno> {
        Ok(syscalls::Poll::new()
            .with_fds(Some(fds.cast()))
            .with_nfds(nfds)
            .with_timeout(timeout_millis))
    }

    /// The probe of the `nfds` entries at `fds`, waiting at most
    /// `timeout_millis` (forever when negative), as `poll` takes them: a
    /// `ppoll` with no signal mask, whose timeout this stages first.
    #[cfg(not(target_arch = "x86_64"))]
    pub(crate) fn call<M: MemoryAccess>(
        self,
        mut memory: M,
        fds: AddrMut<'_, libc::pollfd>,
        nfds: libc::nfds_t,
        timeout_millis: libc::c_int,
    ) -> Result<syscalls::Ppoll, Errno> {
        let timeout = if timeout_millis < 0 {
            None
        } else {
            let timeout = Timespec {
                tv_sec: libc::time_t::from(timeout_millis / 1000),
                tv_nsec: libc::c_long::from(timeout_millis % 1000) * 1_000_000,
            };
            memory.write_value(self.timeout, &timeout)?;
            Some(self.timeout)
        };
        Ok(syscalls::Ppoll::new()
            .with_fds(Some(fds.cast()))
            .with_nfds(nfds)
            .with_timeout(timeout)
            .with_sigmask(None)
            .with_sigsetsize(KERNEL_SIGSET_SIZE))
    }
}

/// A call whose restart keeps its deadline.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RestartCall {
    /// Only x86_64 has `poll`; aarch64's `ppoll` restarts with
    /// `ERESTARTNOHAND`, not a restart block.
    #[cfg(target_arch = "x86_64")]
    Poll(syscalls::Poll),
    /// A `poll` with a positive timeout that Detcore ran in the kernel
    /// (`Detcore::handle_external_poll`: record and replay, and
    /// `--no-sequentialize-threads`), with the end of its timeout. Its restart
    /// runs the poll again in the kernel, through the recorder, with the time
    /// left (`Detcore::resume_kernel_poll`). Only x86_64 has `poll`.
    #[cfg(target_arch = "x86_64")]
    KernelPoll(syscalls::Poll, KernelPollDeadline),
    /// A woken `poll` that ended with `ERESTARTSYS` on a backend that restarts
    /// it by running the guest's own `poll` again (KVM,
    /// `Detcore::keep_deadline_for_rerun`). Only that rerun takes the record,
    /// the same call at the same address ([`RestartBlock::rerun_deadline`]);
    /// `restart_syscall` never does. Only x86_64 has `poll`.
    #[cfg(target_arch = "x86_64")]
    PollRerun(syscalls::Poll),
    Futex(syscalls::Futex),
    /// A relative `nanosleep` or `clock_nanosleep` that ended for a claimed
    /// `SIGCHLD` (`syscalls::signal::SleepSignal::Claimed`).
    Nanosleep(reverie::syscalls::family::NanosleepFamily),
    /// A timed wait that Detcore ran in the kernel as the guest made it, which
    /// the kernel's own restart block describes (`inject_keeping_kernel_restart`):
    /// a sleep or futex wait without sequentialized threads. Its
    /// `restart_syscall` goes to the kernel, which resumes the wait until the
    /// end it kept.
    InKernel(Sysno),
}

/// Where the timeout of a `poll` Detcore runs in the kernel ends
/// (`RestartCall::KernelPoll`), on the host's monotonic clock. That clock is
/// the one the kernel wait runs on and the one Linux's restart keeps its end
/// time on (`poll_select_set_timeout`, `do_restart_poll`), while the thread's
/// logical time stands still as long as it blocks in the kernel, so an end on
/// logical time would let every restart wait the whole timeout again.
///
/// `None` under record and replay: there the restart reruns the poll with the
/// timeout it was issued with. The recording holds each poll's arguments and
/// replay checks them, and no clock that replay reproduces moves while the
/// poll blocks, so a time left is not replayed today.
#[cfg(target_arch = "x86_64")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct KernelPollDeadline(pub(crate) Option<std::time::Instant>);

/// The result of an injected `restart_syscall` (`resume_kernel_wait`).
fn resumed_kernel_wait_result(result: Result<i64, Errno>) -> Result<i64, Errno> {
    match result {
        Err(Errno::ERESTARTSYS) => Err(Errno::ERESTART_RESTARTBLOCK),
        other => other,
    }
}

impl RestartBlock {
    /// The record, if a `restart_syscall` that stopped at `rip` is the kernel's
    /// restart of the interrupted call. At any other address the guest made the
    /// call itself.
    pub(crate) fn resumed_at(self, rip: u64) -> Option<Self> {
        (self.rip == rip).then_some(self)
    }

    /// The deadline a woken `poll` kept for its rerun
    /// ([`RestartCall::PollRerun`]), if `call`, stopped at `rip`, is that rerun:
    /// the same call at the same address. No other record is taken here, so
    /// a record kept for the kernel's `restart_syscall` serves only that
    /// restart: a program's own `poll` after `EINTR` waits its whole timeout
    /// again, from its own call (`do_sys_poll`), and only `restart_syscall`
    /// resumes the old end time (`do_restart_poll`).
    #[cfg(target_arch = "x86_64")]
    pub(crate) fn rerun_deadline(
        self,
        rip: u64,
        call: syscalls::Poll,
    ) -> Option<Option<LogicalTime>> {
        self.resumed_at(rip)
            .filter(|block| block.call == RestartCall::PollRerun(call))
            .map(|block| block.deadline)
    }
}

/// Injects `call`, which the kernel runs as the guest made it, and keeps a
/// record for the kernel's restart when a signal ends it with
/// `ERESTART_RESTARTBLOCK` (`RestartCall::InKernel`). Linux then restarts the
/// wait through `restart_syscall` with the end time it stored in the thread's
/// restart block (`hrtimer_nanosleep_restart`, `futex_wait_restart`), and that
/// block is the one this call left: nothing else Detcore runs for the thread
/// before the restart sets or resets it.
pub(crate) async fn inject_keeping_kernel_restart<T, G, S>(
    guest: &mut G,
    call: S,
) -> Result<i64, Error>
where
    T: RunMode,
    G: Guest<Detcore<T>>,
    S: SyscallInfo,
{
    let sysno = call.number();
    let result = guest.inject(call).await.map_err(Error::from);
    keep_restart_block(guest, &result, RestartCall::InKernel(sysno), None).await;
    result
}

/// The kernel's restart of a wait Detcore ran in the kernel
/// (`RestartCall::InKernel`): `restart_syscall` itself, which resumes the wait
/// from the thread's restart block. A signal that ends the resumed wait
/// leaves `ERESTART_RESTARTBLOCK` and the block again, so the record is kept
/// again. A signal that stops the injected call before it runs leaves the
/// block unused; the result is then the same `ERESTART_RESTARTBLOCK`, never
/// the `ERESTARTSYS` the backend reports, which would make the kernel rerun
/// `restart_syscall` without a record (`resumed_kernel_wait_result`).
pub(crate) async fn resume_kernel_wait<T, G>(
    guest: &mut G,
    restart: Syscall,
    sysno: Sysno,
) -> Result<i64, Error>
where
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    let result = resumed_kernel_wait_result(guest.inject(restart).await).map_err(Error::from);
    keep_restart_block(guest, &result, RestartCall::InKernel(sysno), None).await;
    result
}

/// Keeps `deadline` for the kernel's restart of `call` when the wait ended with
/// `ERESTART_RESTARTBLOCK` (`RestartBlock`).
pub(crate) async fn keep_restart_block<T, G>(
    guest: &mut G,
    result: &Result<i64, Error>,
    call: RestartCall,
    deadline: Option<LogicalTime>,
) where
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    keep_restart_block_with_host(guest, result, call, deadline, None).await
}

/// [`keep_restart_block`] for a wait that also has a host deadline
/// (`RestartBlock::host_deadline`), which its restart keeps.
pub(crate) async fn keep_restart_block_with_host<T, G>(
    guest: &mut G,
    result: &Result<i64, Error>,
    call: RestartCall,
    deadline: Option<LogicalTime>,
    host_deadline: Option<u64>,
) where
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    if matches!(result, Err(Error::Errno(errno)) if *errno == Errno::ERESTART_RESTARTBLOCK) {
        let rip = crate::arch::instruction_pointer(&guest.regs().await);
        let block = RestartBlock {
            rip,
            deadline,
            host_deadline,
            call,
        };
        tracing::trace!(
            "[tid {}] the wait keeps {:?} for its restart",
            guest.tid(),
            block
        );
        guest.thread_state_mut().restart_block = Some(block);
    }
}

/// The restart code that ends a wait for a signal the backend holds and delivers
/// when the guest resumes. The backend passes a held signal on without reporting it
/// to the tool when the call returns `ERESTART_RESTARTBLOCK`, so for any signal but
/// `SIGSTOP`, which it never reports, the wait returns `ERESTARTNOHAND` instead. A
/// handler turns either code into `EINTR`, and a signal that kills the process
/// leaves no restart. The difference is a stop, which `SIGSTOP` alone can be here:
/// a default job-control stop does not end a wait whose restart keeps its deadline
/// (`KernelSignalState::interrupting_wait`).
///
/// A claimed relative `nanosleep` makes the opposite choice on purpose
/// (`syscalls::time`, `RestartCall::Nanosleep`): it returns
/// `ERESTART_RESTARTBLOCK`, so the held `SIGCHLD` is passed on unreported, and
/// the kernel's `restart_syscall` alone says no handler ran
/// (https://github.com/rrnewton/hermit/issues/4346).
fn held_signal_restart_errno(restart_errno: Errno, signal: i32) -> Errno {
    if restart_errno == Errno::ERESTART_RESTARTBLOCK && signal != libc::SIGSTOP {
        Errno::ERESTARTNOHAND
    } else {
        restart_errno
    }
}

/// The deadline a polling request carries so the scheduler can restore a
/// backed-off poller once committed virtual time passes it
/// (`Resources::poll_deadline`, <https://github.com/rrnewton/hermit/issues/3952>).
/// `None` under record/replay, whose schedule must not change.
pub(crate) fn poll_deadline_for<T, G>(
    guest: &G,
    deadline: Option<LogicalTime>,
) -> Option<LogicalTime>
where
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    if guest.config().recordreplay_modes {
        None
    } else {
        deadline
    }
}

/// Retry a non-blocking syscall until it succeeds. Set the timeout to zero for the actual
/// syscalls (retries), while monitoring the clock to see if/when the logical timeout
/// should trigger.  Timeout is passed as an ABSOLUTE TIME (not duration).
pub async fn retry_nonblocking_syscall_with_timeout<T, G, C>(
    guest: &mut G,
    call: C,
    mut rsrc: Resources,
    // Logical timeout:
    maybe_timeout: Option<LogicalTime>,
) -> Result<i64, Error>
where
    C: NonblockableSyscall + TimeoutableSyscall + Into<Syscall>,
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    // The one place no-descriptor poll classification is decided, before
    // either retry loop captures its guest-held proof, so a B0 poll never
    // claims a mark on either branch (`classify_no_descriptor_poll`).
    classify_no_descriptor_poll(
        call.into(),
        &mut rsrc,
        maybe_timeout,
        guest.config().recordreplay_modes,
    );
    let maybe_tup = maybe_timeout.map(|t| (t, call.timeout_return_val()));
    // Under the in-guest delivery gate the private-mask machinery is never
    // taken (A5 step 3c.1c, D50): the helper below decides by the published
    // mask instead (`gated_wait_ends`).
    if guest
        .config()
        .backend
        .supports_blocked_wait_signal_interruption
        && !guest.config().in_guest_signal_delivery
    {
        return retry_blocking_wait_with_kernel_signal_state(guest, call, rsrc, maybe_tup).await;
    }
    // poll/epoll_wait/futex/rt_sigtimedwait keep their existing execution (raw
    // inject_with_retry): their record/replay handling is out of scope for the internal
    // pipe data-ordering fix, and their fds are not necessarily internal pipes.
    retry_nonblocking_syscall_helper(guest, call, rsrc, maybe_tup, None, None, false).await
}

/// The task whose signal state the scheduler may read to decide which signal
/// ends an internal IO poll: the guest thread itself wherever a reader
/// answers for it. Where guest thread IDs name host tasks that is the
/// kernel's `/proc` state; where they do not (KVM), the state its backend
/// reports (`Scheduler::backend_signal_state`, SIGSHARE S2), which the
/// scheduler reads through the run-scoped signal control installed only for
/// sequentialized threads. `None` for KVM without sequentialized threads,
/// where no reader answers and `/proc/<pid>/task/<tid>` would describe an
/// unrelated host task.
pub(crate) fn guest_signal_state_task<T, G>(guest: &G) -> Option<(i32, i32)>
where
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    let config = guest.config();
    let reader_answers = crate::procfs_inode::guest_tids_name_host_tasks(&config.backend, None)
        || (crate::syscalls::reads_signal_state_from_backend(&config.backend)
            && config.sequentialize_threads);
    reader_answers.then(|| (guest.pid().as_raw(), guest.tid().as_raw()))
}

/// Whether a signal that woke a poll would be delivered to this thread now,
/// read from the backend's own state of the thread: its current mask (the
/// old set of a query-only `rt_sigprocmask`) and each signal's disposition
/// (`wait_signal_disposition`). A blocked or ignored signal, or one whose
/// default action ignores it, does not.
async fn own_disposition_interrupts<T, G>(
    guest: &mut G,
    status: ResumeStatus,
    mask_addr: AddrMut<'_, KernelSigset>,
    action_addr: AddrMut<'_, KernelSigaction>,
) -> Result<bool, Error>
where
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    let query = syscalls::RtSigprocmask::new()
        .with_how(libc::SIG_BLOCK)
        .with_set(None)
        .with_oldset(Some(mask_addr.cast()))
        .with_sigsetsize(KERNEL_SIGSET_SIZE);
    guest.inject_with_retry(query).await?;
    let mask: KernelSigset = guest.memory().read_value(mask_addr)?;
    Ok(
        wait_signal_disposition(guest, status, &mask, action_addr, true)
            .await?
            .is_some(),
    )
}

/// Whether the signal that woke a part of a call that made progress
/// (`CallParts::progress`), or a read of an inotify instance that is
/// nonblocking for the guest by now (`interrupted_wait_errno`), on a backend
/// whose turn does not decide interruption, would be delivered to the caller
/// now, by its own mask and dispositions (`own_disposition_interrupts`): a
/// blocked or ignored signal leaves the read waiting, as it leaves Linux's
/// read waiting.
async fn progress_signal_interrupts<T, G>(
    guest: &mut G,
    status: ResumeStatus,
) -> Result<bool, Error>
where
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    let mut stack = guest.stack().await;
    let mask_addr = stack.reserve::<KernelSigset>();
    let action_addr = stack.reserve::<KernelSigaction>();
    let _guard = stack.commit()?;
    own_disposition_interrupts(guest, status, mask_addr, action_addr).await
}

/// The open file description of the inotify instance a read began on, if
/// `call` is a read of one: Linux's read keeps that file through
/// `ksys_read` whatever another thread later puts at its number
/// (<https://github.com/torvalds/linux/blob/v6.17/fs/read_write.c#L704-L720>),
/// so the errno a signal wake returns is that description's to decide
/// (`interrupted_wait_errno`). A clone shares the description with every
/// alias, so a later F_SETFL or FIONBIO through any of them shows here.
fn inotify_description_of<T, G, C>(guest: &G, call: C) -> Option<crate::fd::DetFd>
where
    T: RunMode,
    G: Guest<Detcore<T>>,
    C: NonblockableSyscall + Into<Syscall>,
{
    let fd = get_fd(call.into())?;
    guest
        .thread_state()
        .with_detfd(fd, |detfd| {
            (detfd.ty() == FdType::Inotify).then(|| detfd.clone())
        })
        .ok()
        .flatten()
}

/// The errno a polled call that would still wait returns when a signal ends
/// the wait: the call's interrupt errno, read at its entry (`interrupt_errno`,
/// `interrupt_errno_at_entry`: its restart code,
/// `NonblockableSyscall::signal_interrupt_errno`, or EINTR for a receive with a
/// finite receive timeout), except for a read that began on an inotify
/// instance (`began_on`, `inotify_description_of`) that is nonblocking for the
/// guest by now, which another thread's F_SETFL or FIONBIO made it while the
/// read waited.
/// `inotify_read` tests the file's current O_NONBLOCK before it looks for a
/// pending signal, so Linux returns EAGAIN there
/// (<https://github.com/torvalds/linux/blob/v6.17/fs/notify/inotify/inotify_user.c#L249-L299>).
/// A mode change alone ends no wait: Linux's reader sleeps on until an event
/// or a signal it would deliver wakes it, and this applies only at such a
/// wake (where the turn does not decide, the woken read asks,
/// `progress_signal_interrupts`). What another thread puts at the
/// descriptor's number while the read waits changes nothing: the
/// description the read began on decides.
fn interrupted_wait_errno(began_on: Option<&crate::fd::DetFd>, interrupt_errno: Errno) -> Errno {
    if began_on.is_some_and(crate::fd::DetFd::is_nonblocking) {
        Errno::EAGAIN
    } else {
        interrupt_errno
    }
}

/// A call Detcore runs in parts, one after another (a readv reading on into a
/// later iovec, `Detcore::readv_inotify`; `ThreadState::call_parts`).
#[derive(Clone, Debug, Default)]
pub(crate) struct CallParts {
    /// Whether an earlier part transferred bytes. A wake that would deliver
    /// a signal then ends the part now running with those bytes, and any
    /// other wake leaves it waiting (`retry_nonblocking_syscall_helper`).
    pub(crate) progress: bool,
    /// A signal an earlier part completed with pending. It ends the first
    /// later part that would wait: Linux's next `->read` finds it with
    /// `signal_pending()` before it sleeps, so `do_loop_readv_writev` returns
    /// the bytes read so far
    /// (<https://github.com/torvalds/linux/blob/v6.17/fs/read_write.c#L835-L866>).
    pub(crate) carried: Option<CarriedSignal>,
}

/// What the turn on which a part of a call run in parts completed knew of a
/// signal that would end a later part (`CallParts::carried`).
#[derive(Clone, Debug)]
pub(crate) enum CarriedSignal {
    /// The turn decided it (`TurnSignals::ends`: a named wake or a pending
    /// copy that the call's mask and the signal's disposition deliver).
    Decided,
    /// A wake the turn did not decide: on a backend whose guest threads are
    /// not host tasks (KVM), the later part decides from the guest's own mask
    /// and dispositions (`progress_signal_interrupts`); a backend's own
    /// observation of a signal (`ResumeStatus::Signaled(None)`) is trusted, as
    /// a turn trusts it.
    Wake(ResumeStatus),
}

/// The signal a part completing on this turn carries to the parts after it
/// (`CallParts::carried`): one the turn found that would end a part after
/// progress (`turn`, read where the turn decides), or the turn's signal wake
/// where it does not. Under the in-guest delivery gate none is carried: each
/// part decides at its own turns (`gated_wait_ends`).
fn carried_signal(
    turn: Option<TurnSignals>,
    resumed: &ResumeStatus,
    gated: bool,
) -> Option<CarriedSignal> {
    match turn {
        Some(turn) => turn.ends(true).then_some(CarriedSignal::Decided),
        None if gated => None,
        None => matches!(resumed, ResumeStatus::Signaled(_))
            .then(|| CarriedSignal::Wake(resumed.clone())),
    }
}

/// Whether the signal an earlier part of a call run in parts completed with
/// (`CallParts::carried`) ends the part now running, which would wait. Taken
/// once: one that would not be delivered leaves the part waiting, and its
/// later wakes decide. `decides_itself`: the backend's turn does not decide
/// interruption (KVM), so the guest's own mask and dispositions decide
/// (`progress_signal_interrupts`).
async fn carried_signal_ends<T, G>(
    guest: &mut G,
    decides_itself: bool,
    gated: bool,
) -> Result<bool, Error>
where
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    let carried = guest
        .thread_state_mut()
        .call_parts
        .as_mut()
        .and_then(|parts| parts.carried.take());
    match carried {
        None => Ok(false),
        Some(CarriedSignal::Decided) => Ok(true),
        Some(CarriedSignal::Wake(status)) if decides_itself => {
            progress_signal_interrupts(guest, status).await
        }
        Some(CarriedSignal::Wake(_)) => Ok(!gated),
    }
}

/// The errno a signal that ends `call` after it began returns, given the one
/// its kind returns (`default`, its `signal_interrupt_errno` or
/// `kernel_restart_errno`), read once, at the call's entry, and kept for the
/// whole call however long it polls: a later `setsockopt` through an alias
/// does not change it, as Linux reads the timeout once, when the call begins
/// (`sock_rcvtimeo`: net/unix/af_unix.c:2951, net/ipv4/tcp.c:2635,
/// net/core/datagram.c:294 and net/ipv4/inet_connection_sock.c:678 at
/// v6.17).
///
/// A receive (`recvfrom`, `recvmsg`, `recvmmsg`, or `read` or `readv` on a
/// socket) and an `accept` wait by the socket's receive timeout, and a
/// send and a connect by its send timeout (`socket_timeout_fd`). Linux
/// ends one that a signal interrupts with `sock_intr_errno(timeo)`
/// (include/net/sock.h:2627-2630; af_unix.c:3012-3013, tcp.c:2743-2744,
/// datagram.c:127-128, which AF_UNIX's accept reaches through
/// `skb_recv_datagram`, af_unix.c:1880, and inet_connection_sock.c:645):
/// ERESTARTSYS for an untimed wait, which a handler with `SA_RESTART`
/// restarts, but EINTR for a finite timeout, whatever the handler's
/// flags. So such a call returns EINTR here
/// (<https://github.com/rrnewton/hermit/issues/4929>, the Codex review of
/// slice 2, round 2). The timeout is Detcore's model of the description's
/// `SO_RCVTIMEO` or `SO_SNDTIMEO` (`DetFd::receive_timeout`,
/// `DetFd::send_timeout`), which every alias Detcore tracks shares; every
/// other call keeps `default` (`socket_timeout_interrupt_errno`).
fn interrupt_errno_at_entry<T, G, C>(guest: &G, call: &C, default: Errno) -> Errno
where
    C: NonblockableSyscall + Into<Syscall>,
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    let timeout = socket_timeout_fd((*call).into()).and_then(|(fd, direction)| {
        guest
            .thread_state()
            .with_detfd(fd, |detfd| {
                matches!(detfd.ty(), FdType::Socket).then(|| match direction {
                    SocketTimeoutDirection::Receive => detfd.receive_timeout(),
                    SocketTimeoutDirection::Send => detfd.send_timeout(),
                })
            })
            .ok()
            .flatten()
    });
    socket_timeout_interrupt_errno(default, timeout)
}

/// The size of the kernel `struct termios` a `TCGETS` writes: four
/// flag words, the line discipline and nineteen control characters
/// (`syscalls::ioctl::Termios`, include/uapi/asm-generic/termbits.h).
const KERNEL_TERMIOS_BYTES: usize = std::mem::size_of::<syscalls::ioctl::Termios>();

/// The parts of a pseudoterminal end's termios that complete its reads,
/// as its kernel copy stood when the read took the terminal's reader lock
/// (`pty_termios`), where `n_tty_read` reads them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PtyTermios {
    canonical: bool,
    /// `EXTPROC`, which sends a canonical read down the non-canonical
    /// copy path (n_tty.c:2285-2314 in Linux v6.12).
    extproc: bool,
    vmin: u8,
    vtime: u8,
    /// `VEOF`, whose lone copy an `EXTPROC` canonical read turns into a
    /// zero-length read (`copy_from_read_buf`, n_tty.c:1984-1987).
    veof: u8,
}

impl PtyTermios {
    /// The read-completion settings in the `KERNEL_TERMIOS_BYTES` a
    /// `TCGETS` wrote, or `None` under a line discipline other than
    /// `N_TTY` (discipline 0), whose completion rules these fields do
    /// not give.
    fn from_kernel_bytes(bytes: &[u8; KERNEL_TERMIOS_BYTES]) -> Option<Self> {
        if bytes[16] != 0 {
            return None;
        }
        let lflag = u32::from_le_bytes(bytes[12..16].try_into().ok()?);
        Some(Self {
            canonical: lflag & libc::ICANON != 0,
            extproc: lflag & libc::EXTPROC != 0,
            vtime: bytes[17 + libc::VTIME],
            vmin: bytes[17 + libc::VMIN],
            veof: bytes[17 + libc::VEOF],
        })
    }
}

/// The pseudoterminal end a read's descriptor names (`Detcore::pty_end`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PtyEnd {
    /// A slave: the kernel's termios as the read began, and its
    /// reader-lock key.
    Slave {
        termios: PtyTermios,
        key: Option<crate::tool_global::PtyReaderKey>,
    },
    /// A master, and whether it is in packet mode (`TIOCGPKT`). Its own
    /// line discipline is always raw with `VMIN=1`: the termios ioctls on
    /// a master act on its slave (`tty_mode_ioctl`'s `real_tty =
    /// tty->link`, drivers/tty/tty_ioctl.c; measured, a master's `TCSETS`
    /// sets the slave's `ICANON` and `VMIN`).
    Master { packet: bool },
    /// Neither, or a query failed.
    Unknown,
}

impl PtyEnd {
    /// How a read of this end completes; `None` for `Unknown`.
    ///
    /// A master in packet mode keeps one attempt per turn: every
    /// `n_tty_read` call there starts with its own `TIOCPKT_DATA` header
    /// or is a lone status byte (n_tty.c:2232-2246, 2290-2292), so a drain's
    /// continuation reads would put headers inside the data, which Linux
    /// never returns. Any other master drains as raw `VMIN=1`.
    fn completion(&self) -> Option<PtyReadCompletion> {
        match self {
            PtyEnd::Slave { termios, .. } => Some(pty_read_completion(termios)),
            PtyEnd::Master { packet: true } => Some(PtyReadCompletion::Stream),
            PtyEnd::Master { packet: false } => Some(PtyReadCompletion::AtLeast {
                vmin: 1,
                interbyte: None,
            }),
            PtyEnd::Unknown => None,
        }
    }

    /// The end's reader-lock key: a slave's terminal, or a master's open
    /// file description `open_file`.
    fn key(&self, open_file: crate::types::OpenFileId) -> Option<crate::tool_global::PtyReaderKey> {
        match self {
            PtyEnd::Slave { key, .. } => *key,
            PtyEnd::Master { .. } => Some(crate::tool_global::PtyReaderKey::Master(open_file)),
            PtyEnd::Unknown => None,
        }
    }
}

/// The bytes one `n_tty_read` call can copy: `iterate_tty_read` hands it a
/// 64-byte `kernel_buf` (drivers/tty/tty_io.c:851 in Linux v6.12), and
/// `VMIN` is compared with the bytes copied into that buffer
/// (n_tty.c:2304, 2314). So a `VMIN` above 64 completes at 64 bytes and
/// returns exactly that many (measured on this host's kernel: `VMIN=100`
/// with 130 queued and a count of 200 returns 64, `VMIN=65` with 64 queued
/// returns 64, while `VMIN=64` with 130 queued returns 130).
const PTY_READ_CHUNK: usize = 64;

/// The count `completion`'s read can take of the call's capped count
/// `total` (`PTY_READ_CHUNK`).
fn pty_completion_total(completion: PtyReadCompletion, total: usize) -> usize {
    match completion {
        PtyReadCompletion::AtLeast { vmin, .. } if vmin > PTY_READ_CHUNK => {
            total.min(PTY_READ_CHUNK)
        }
        _ => total,
    }
}

/// A read's buffer in order (`PtyRead::pieces`): the one range of a `read`,
/// capped as Linux caps one transfer, or the vector a `readv` or
/// `preadv2` names, as the kernel imports it. Empty where the vector cannot
/// be imported: the call's own first attempt then answers with the
/// kernel's error.
fn pty_read_pieces<T, G>(guest: &G, call: Syscall) -> Vec<crate::iovecs::ImportedIovec>
where
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    let vector = |address: usize, count: usize| {
        crate::iovecs::import_read_iovecs(&guest.memory(), address, count, || {
            crate::iovecs::UserAddressLimit::from_query(guest.user_address_limit())
        })
        .unwrap_or_default()
    };
    match call {
        Syscall::Read(call) => vec![crate::iovecs::ImportedIovec {
            base: call.buf().map_or(0, |address| address.as_raw()),
            len: call.len().min(crate::page::max_rw_count()),
        }],
        Syscall::Readv(call) => {
            vector(call.iov().map_or(0, |address| address.as_raw()), call.len())
        }
        Syscall::Preadv2(call) => vector(
            call.iov().map_or(0, |address| address.as_raw()),
            call.iov_len() as usize,
        ),
        _ => Vec::new(),
    }
}

/// How a logically blocking read of a pseudoterminal end completes
/// once Detcore's physical `O_NONBLOCK` is taken away from the kernel
/// (`pty_read_completion`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PtyReadCompletion {
    /// Canonical mode: any available line completes the read, as it
    /// completes an ordinary stream read's retry. Also a master in packet
    /// mode (`PtyEnd::completion`).
    Stream,
    /// Canonical mode with `EXTPROC`: whatever is queued, at least one
    /// byte, by the non-canonical copy path with `minimum = 0`
    /// (n_tty.c:2217-2226, 2285-2314); a lone `veof` is a zero-length read
    /// (`copy_from_read_buf`, n_tty.c:1984-1987).
    Extproc { veof: u8 },
    /// `VMIN=0, VTIME=0`: one attempt, answering 0 with nothing ready.
    Polling,
    /// `VMIN=0, VTIME>0`: the bytes that arrive within the duration,
    /// or 0 when it passes with none.
    Timed(Duration),
    /// `VMIN>0`: nothing until `vmin` bytes (or the call's count)
    /// arrive; with `VTIME>0` the wait after each byte is bounded by
    /// `interbyte`, answering what arrived when it passes.
    AtLeast {
        vmin: usize,
        interbyte: Option<Duration>,
    },
}

/// One logically blocking pseudoterminal read in the polling loop
/// (`ThreadState::pty_read`), between its entry and its return: how it
/// completes, and the bytes it has taken so far into the guest's own
/// buffer. Readiness is only ever the result of nonblocking read attempts
/// made in this reader's own turn (`pty_read_attempt`); no queued count is
/// consulted. A drain's last attempt either fills the count or ends in the
/// kernel's `EAGAIN`, which `n_tty_read` reaches only after it has flushed
/// the port's pending flip buffer (`tty_buffer_flush_work`,
/// drivers/tty/n_tty.c:2248-2251 in Linux v6.12), so the bytes a drain
/// takes are fixed by the writes that completed in earlier turns, never by
/// when the kernel's worker moved them into the line discipline.
#[derive(Clone, Debug)]
pub(crate) struct PtyRead {
    fd: i32,
    completion: PtyReadCompletion,
    /// The terminal's reader lock (`GlobalRequest::PtyReader`), which a
    /// read holds from its first attempt to its return, as `n_tty_read`
    /// holds `atomic_read_lock` (n_tty.c:2207-2213): bytes a minimum read
    /// keeps in the guest's buffer between turns are never joined by a
    /// second reader's. `None` where no key exists (the read then holds
    /// nothing, as before).
    key: Option<crate::tool_global::PtyReaderKey>,
    /// Whether this read holds `key`'s lock.
    holds: bool,
    /// Whether an earlier turn found the lock held by another reader, so the
    /// read takes its termios again when it gets the lock
    /// (`pty_read_attempt`).
    lock_waited: bool,
    /// The virtual time the call began; `None` for a guest-nonblocking read.
    entry: Option<LogicalTime>,
    /// The virtual time the read took the lock (its entry, when it never
    /// waited for it), where `n_tty_read` reads `VMIN`/`VTIME` and starts
    /// a timed read's timeout (n_tty.c:2207-2226).
    started: Option<LogicalTime>,
    /// The call's count, capped as Linux caps one transfer.
    call_total: usize,
    /// The count this read can take: `call_total`, and at most
    /// `PTY_READ_CHUNK` where `VMIN` exceeds it (`pty_completion_total`).
    total: usize,
    /// The bytes taken so far: the first `taken` bytes of the call's
    /// buffer, in stream order.
    taken: usize,
    /// The virtual time of the last turn whose drain took bytes, where
    /// `VTIME`'s inter-byte timer starts again (`if (time) timeout =
    /// time;`, n_tty.c:2316-2317).
    last_progress: Option<LogicalTime>,
    /// The call's buffer in order: one piece for a `read`, the imported
    /// vector for a `readv` or `preadv2`. Attempts after the first read
    /// into the next untaken byte.
    pieces: Vec<crate::iovecs::ImportedIovec>,
}

impl PtyRead {
    /// The guest address of byte `taken` of the call's buffer; `None` past
    /// its end.
    fn byte_address(&self, taken: usize) -> Option<usize> {
        let mut skip = taken;
        for piece in &self.pieces {
            if skip < piece.len {
                return Some(piece.base + skip);
            }
            skip -= piece.len;
        }
        None
    }

    /// The plain `read` that takes the bytes after the first `taken` of the
    /// call's buffer, into the piece that holds the next untaken byte, and
    /// no more than the read can still take: its `total`, which for a `VMIN`
    /// above 64 is the 64 bytes one `n_tty_read` call completes at
    /// (`pty_completion_total`). Unbounded, a turn that resumes a read with
    /// some bytes taken could take a further chunk and return more than
    /// Linux's 64 (automated review, finding 3). `None`
    /// once the buffer or the total is full.
    fn continuation(&self, taken: usize) -> Option<syscalls::Read> {
        let room = self.total.checked_sub(taken).filter(|&room| room > 0)?;
        let mut skip = taken;
        for piece in &self.pieces {
            if skip < piece.len {
                return Some(
                    syscalls::Read::new()
                        .with_fd(self.fd)
                        .with_buf(AddrMut::from_raw(piece.base + skip))
                        .with_len((piece.len - skip).min(room)),
                );
            }
            skip -= piece.len;
        }
        None
    }
}

/// How the last attempt of one turn's drain ended (`pty_read_attempt`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PtyDrainEnd {
    /// The call's whole count is taken.
    Full,
    /// An attempt answered `EAGAIN`: nothing is left once the kernel has
    /// flushed its input.
    Empty,
    /// An attempt answered 0: the polling form's empty answer, or a hung-up
    /// terminal's (`hung_up_tty_read`, drivers/tty/tty_io.c:420).
    Zero,
    /// An attempt failed with this errno.
    Error(Errno),
}

/// Whether a turn's drain of a pty read with `completion` that ended with
/// `end`, `taken` bytes in all, must ask `TCGETS` whether the terminal is
/// hung up (`pty_hung_up`) before `pty_drain_verdict` decides. Only a 0 can
/// be a hangup's, and only where the answer changes the verdict:
/// - with nothing taken, for a reader that has waited (it gets `EIO` for a
///   hangup; a polling read's 0 is its answer either way);
/// - with bytes taken, for a minimum read (`VMIN>0`): a hangup returns the
///   bytes, and any other 0 means the termios changed under the read, which
///   keeps waiting by its snapshot. Every other completion returns bytes
///   taken either way.
fn pty_read_probes_hangup(
    completion: PtyReadCompletion,
    end: PtyDrainEnd,
    taken: usize,
    waited: bool,
) -> bool {
    end == PtyDrainEnd::Zero
        && completion != PtyReadCompletion::Polling
        && if taken == 0 {
            waited
        } else {
            matches!(completion, PtyReadCompletion::AtLeast { .. })
        }
}

/// What one turn's drain decides for a pty read (`pty_drain_verdict`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PtyDrainVerdict {
    /// Return this many bytes.
    Complete(usize),
    /// Fail with this errno.
    Fail(Errno),
    /// Keep waiting, until the inter-byte deadline if one runs.
    Wait(Option<LogicalTime>),
}

/// `n_tty_read`'s completion rule (drivers/tty/n_tty.c:2157-2335 in Linux
/// v6.12) for a pty read that has taken `taken` bytes of its count `total`
/// when a turn's drain ended with `end`, at virtual time `now`. `waited`:
/// an earlier turn of this read already waited (the reader was asleep);
/// `hung_up`: the terminal is hung up (`pty_hung_up`, asked only for a 0
/// with nothing taken that a waited reader got); `signaled`: this turn
/// found a signal that ends the wait; `deadline`: a timed read's, from the
/// moment it took the reader lock.
///
/// - Bytes taken win over an error, a hangup and a signal: `if (kb - kbuf)
///   retval = kb - kbuf;` returns them (n_tty.c:2332-2333). A 0 with bytes
///   taken from a terminal that is not hung up is not a hangup: like the
///   waiting reader's 0 below, it means another thread set `VMIN=0,
///   VTIME=0`, which Linux's reader, already inside its read, does not see,
///   so the read's own snapshot rule decides (a minimum read keeps waiting).
/// - With nothing taken, a 0 is the polling form's answer, a hung-up
///   terminal's, or a lone `VEOF` of an `EXTPROC` canonical read. A reader
///   that was already waiting gets `EIO` for a hangup, as `n_tty_read`
///   returns it to a reader asleep when the master closes
///   (`TTY_OTHER_CLOSED`, n_tty.c:2253-2255); one that enters afterwards
///   gets the 0. (A `vhangup` with the master still open gives Linux's
///   sleeping reader 0, not `EIO`: a named gap, since its `TCGETS` fails
///   just as a closed master's does.) A minimum or timed reader that was
///   waiting and gets a 0 from a terminal that is not hung up got it
///   because its termios changed to `VMIN=0, VTIME=0` (`if (!timeout)
///   break;`, n_tty.c:2265-2266), which Linux's sleeping reader does not
///   see: it keeps waiting by its own snapshot.
/// - Otherwise the termios rule: `VMIN=0, VTIME>0` completes with any bytes
///   or, with none, at its deadline; `VMIN>0` completes at `min(VMIN,
///   total)` bytes, or with what it has once `VTIME` has passed since the
///   last turn that took bytes (n_tty.c:2304-2317).
#[expect(
    clippy::too_many_arguments,
    reason = "the verdict is a pure function of the read's whole state, so each input stays a named argument the tests script"
)]
fn pty_drain_verdict(
    completion: PtyReadCompletion,
    total: usize,
    taken: usize,
    end: PtyDrainEnd,
    waited: bool,
    hung_up: bool,
    signaled: bool,
    now: LogicalTime,
    last_progress: Option<LogicalTime>,
    deadline: Option<LogicalTime>,
) -> PtyDrainVerdict {
    match end {
        PtyDrainEnd::Full => return PtyDrainVerdict::Complete(taken),
        PtyDrainEnd::Error(_) if taken > 0 => return PtyDrainVerdict::Complete(taken),
        PtyDrainEnd::Zero if taken > 0 && hung_up => return PtyDrainVerdict::Complete(taken),
        // Not hung up: the termios changed under the read; its snapshot
        // rule below decides, as for a waiting reader with nothing taken.
        PtyDrainEnd::Zero if taken > 0 => {}
        PtyDrainEnd::Error(errno) => return PtyDrainVerdict::Fail(errno),
        PtyDrainEnd::Zero => {
            if completion == PtyReadCompletion::Polling || !waited {
                return PtyDrainVerdict::Complete(0);
            }
            if hung_up {
                return PtyDrainVerdict::Fail(Errno::EIO);
            }
            if matches!(
                completion,
                PtyReadCompletion::Stream | PtyReadCompletion::Extproc { .. }
            ) {
                return PtyDrainVerdict::Complete(0);
            }
        }
        PtyDrainEnd::Empty => {}
    }
    match completion {
        PtyReadCompletion::Polling => PtyDrainVerdict::Complete(taken),
        PtyReadCompletion::Stream | PtyReadCompletion::Extproc { .. } => {
            if taken > 0 {
                PtyDrainVerdict::Complete(taken)
            } else {
                PtyDrainVerdict::Wait(None)
            }
        }
        PtyReadCompletion::Timed(_) => {
            if taken > 0 {
                return PtyDrainVerdict::Complete(taken);
            }
            match deadline {
                Some(deadline) if now >= deadline => PtyDrainVerdict::Complete(0),
                deadline => PtyDrainVerdict::Wait(deadline),
            }
        }
        PtyReadCompletion::AtLeast { vmin, interbyte } => {
            if taken >= vmin.min(total) || (taken > 0 && signaled) {
                return PtyDrainVerdict::Complete(taken);
            }
            let deadline = match (interbyte, last_progress) {
                (Some(interbyte), Some(last)) if taken > 0 => Some(last + interbyte),
                _ => None,
            };
            match deadline {
                Some(deadline) if now >= deadline => PtyDrainVerdict::Complete(taken),
                deadline => PtyDrainVerdict::Wait(deadline),
            }
        }
    }
}

/// `termios`'s completion rule for the slave read that snapshot it,
/// with `VTIME` counting deciseconds as Linux counts it (`TIME_CHAR`
/// in `n_tty_read`, drivers/tty/n_tty.c in Linux v6.12).
fn pty_read_completion(termios: &PtyTermios) -> PtyReadCompletion {
    // With ICANON set, EXTPROC sends the read down the non-canonical copy
    // path, which returns whatever is queued (`Extproc`); without ICANON
    // the MIN/TIME rules below apply in full (measured: ICANON=0/EXTPROC
    // VMIN=0/VTIME=5 returns 0 at the decisecond deadline and VMIN=5 waits
    // past two queued bytes).
    if termios.canonical {
        return if termios.extproc {
            PtyReadCompletion::Extproc { veof: termios.veof }
        } else {
            PtyReadCompletion::Stream
        };
    }
    let vtime = Duration::from_millis(u64::from(termios.vtime) * 100);
    match (termios.vmin, termios.vtime) {
        (0, 0) => PtyReadCompletion::Polling,
        (0, _) => PtyReadCompletion::Timed(vtime),
        (vmin, 0) => PtyReadCompletion::AtLeast {
            vmin: usize::from(vmin),
            interbyte: None,
        },
        (vmin, _) => PtyReadCompletion::AtLeast {
            vmin: usize::from(vmin),
            interbyte: Some(vtime),
        },
    }
}

/// The descriptor whose terminal settings, if it is a pseudoterminal
/// slave, complete `syscall`'s read: a `read`, a `readv`, or a
/// `preadv2` at the current offset, which reads as `readv` does,
/// whatever its flags -- an accepted flag (`RWF_HIPRI` measured)
/// keeps the terminal completion on the original call, flags
/// intact, and a rejected one is refused before any wait
/// (`pty_validate_before_wait`). A positioned form takes the
/// kernel's `ESPIPE` from its own attempt, and every other call
/// has no terminal completion rule.
fn pty_read_fd(syscall: Syscall) -> Option<i32> {
    match syscall {
        Syscall::Read(call) => Some(call.fd()),
        Syscall::Readv(call) => Some(call.fd()),
        Syscall::Preadv2(call)
            if crate::syscalls::files::vectored_offset(call.pos_l(), call.pos_h()) == -1 =>
        {
            Some(call.fd())
        }
        _ => None,
    }
}

/// Linux's checks that precede any wait for a gated minimum read, in
/// their order (measured: `EBADF` wins over an unknown flag, a bad
/// vector's `EFAULT` over that flag): the descriptor can read
/// (`files::can_read`), the vector imports whole within the user
/// limit (`import_read_iovecs`, as `import_iovec` refuses an
/// above-limit extent before the tty wait -- one byte queued of a
/// two-byte minimum still fails at once), then a `preadv2`'s flags
/// are known (`validate_random_vector_read`, whose accepted set the
/// native per-bit controls match, `RWF_HIPRI` included). Returns the
/// capped count `VMIN` is bounded by. A scalar buffer is the
/// one-element range the same limit checks, as `vfs_read`'s
/// `rw_verify_area` checks it. Only a minimum read needs this here:
/// every other completion's first kernel attempt imports and
/// validates in the kernel before it can wait.
fn pty_validate_before_wait<T, G>(
    guest: &G,
    status_flags: i32,
    call: Syscall,
) -> Result<usize, Error>
where
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    if !crate::syscalls::files::can_read(status_flags) {
        return Err(Errno::EBADF.into());
    }
    let (total, flags) = match call {
        Syscall::Read(call) => {
            let limit = crate::iovecs::UserAddressLimit::from_query(guest.user_address_limit())?;
            limit.validate(&[crate::iovecs::ImportedIovec {
                base: call.buf().map_or(0, |address| address.as_raw()),
                len: call.len(),
            }])?;
            (call.len().min(crate::page::max_rw_count()), 0)
        }
        Syscall::Readv(call) => {
            let imported = crate::iovecs::import_read_iovecs(
                &guest.memory(),
                call.iov().map_or(0, |address| address.as_raw()),
                call.len(),
                || crate::iovecs::UserAddressLimit::from_query(guest.user_address_limit()),
            )?;
            (imported.iter().map(|iovec| iovec.len).sum(), 0)
        }
        Syscall::Preadv2(call) => {
            let imported = crate::iovecs::import_read_iovecs(
                &guest.memory(),
                call.iov().map_or(0, |address| address.as_raw()),
                call.iov_len() as usize,
                || crate::iovecs::UserAddressLimit::from_query(guest.user_address_limit()),
            )?;
            (imported.iter().map(|iovec| iovec.len).sum(), call.flags())
        }
        _ => (0, 0),
    };
    crate::syscalls::files::validate_random_vector_read(None, total, flags)?;
    Ok(total)
}

/// One turn's attempt of the pty read `guest`'s thread is running
/// (`ThreadState::pty_read`), which the polling loop
/// (`retry_nonblocking_syscall_helper`) makes in place of its single
/// attempt; `None` when the call is not that read. Returns the result the
/// loop treats as the attempt's -- the call's result once it completes, or
/// `EAGAIN` to keep waiting -- and the deadline its next poll waits by, if
/// one runs (a timed read's, or `VTIME`'s inter-byte timer).
///
/// The read first takes its terminal's reader lock (`PtyRead::key`); while
/// another live reader holds it, the turn makes no attempt and waits, as a
/// second `n_tty_read` waits on `atomic_read_lock`. A read that had to wait
/// takes its termios again once it gets the lock, and a timed read's
/// deadline starts then, as `n_tty_read` reads `VMIN`/`VTIME` and starts
/// its timeout only once it holds the lock (n_tty.c:2207-2226).
///
/// A canonical read (and a packet-mode master) makes one attempt, the
/// guest's own call: the line discipline returns one line per read, the
/// first complete one, and an attempt that finds no complete line flushes
/// the port first (n_tty.c:2248-2251, 2286). Every other read drains: the
/// guest's own call while nothing is taken, then plain `read`s into the
/// next untaken byte, until the count is full or an attempt answers
/// anything but a positive count (`pty_drain`); the termios rule then
/// decides (`pty_drain_verdict`).
async fn pty_read_attempt<T, G>(
    guest: &mut G,
    call: Syscall,
    signaled: bool,
    waited: bool,
) -> Option<(Result<i64, Error>, Option<LogicalTime>)>
where
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    let mut read = guest.thread_state().pty_read.clone()?;
    if pty_read_fd(call) != Some(read.fd) {
        return None;
    }
    if let (Some(key), false) = (read.key, read.holds) {
        let granted = crate::tool_global::pty_reader(
            guest,
            crate::tool_global::PtyReaderControl::Acquire(key),
        )
        .await;
        if !granted {
            if let Some(state) = guest.thread_state_mut().pty_read.as_mut() {
                state.lock_waited = true;
            }
            return Some((Err(Errno::EAGAIN.into()), None));
        }
        read.holds = true;
        if read.lock_waited {
            let end = match key {
                crate::tool_global::PtyReaderKey::Slave { .. } => pty_termios(guest, read.fd)
                    .await
                    .map(|termios| PtyEnd::Slave {
                        termios,
                        key: Some(key),
                    }),
                crate::tool_global::PtyReaderKey::Master(_) => Some(PtyEnd::Master {
                    packet: pty_packet_mode(guest, read.fd).await,
                }),
            };
            if let Some(completion) = end.as_ref().and_then(PtyEnd::completion) {
                read.completion = completion;
                read.total = pty_completion_total(completion, read.call_total);
            }
            read.started = Some(thread_observe_time(guest).await);
        }
    }
    if read.started.is_none() {
        read.started = read.entry;
    }
    if let Some(state) = guest.thread_state_mut().pty_read.as_mut() {
        state.holds = read.holds;
        state.completion = read.completion;
        state.total = read.total;
        state.started = read.started;
    }
    if read.completion == PtyReadCompletion::Stream {
        let result = guest.inject_with_retry(call).await;
        // A 0 is VEOF at the start of a line, or the hung-up terminal; a
        // reader that was already waiting gets `EIO` for the latter
        // (n_tty.c:2253-2255), which a hung-up terminal's `TCGETS` tells
        // apart (`pty_hung_up`).
        if waited && result == Ok(0) && pty_hung_up(guest, read.fd).await {
            return Some((Err(Errno::EIO.into()), None));
        }
        return Some((result.map_err(Error::from), None));
    }
    let (taken, end) = pty_drain(guest, &read, call).await;
    let now = thread_observe_time(guest).await;
    let last_progress = if taken > read.taken {
        Some(now)
    } else {
        read.last_progress
    };
    if let Some(state) = guest.thread_state_mut().pty_read.as_mut() {
        state.taken = taken;
        state.last_progress = last_progress;
    }
    let hung_up = pty_read_probes_hangup(read.completion, end, taken, waited)
        && pty_hung_up(guest, read.fd).await;
    let deadline = match read.completion {
        PtyReadCompletion::Timed(duration) => read.started.map(|started| started + duration),
        _ => None,
    };
    let verdict = pty_drain_verdict(
        read.completion,
        read.total,
        taken,
        end,
        waited,
        hung_up,
        signaled,
        now,
        last_progress,
        deadline,
    );
    Some(match verdict {
        PtyDrainVerdict::Complete(count) => (Ok(count as i64), None),
        PtyDrainVerdict::Fail(errno) => (Err(errno.into()), None),
        PtyDrainVerdict::Wait(deadline) => (Err(Errno::EAGAIN.into()), deadline),
    })
}

/// One turn's drain of the pty read `read` describes: the guest's own call
/// `call` while nothing is taken, then plain `read`s into the next untaken
/// byte (`PtyRead::continuation`), until the count is full or an attempt
/// answers anything but a positive count. Returns the bytes taken in all,
/// counting `read.taken`, and how the drain ended.
///
/// An `EXTPROC` canonical read's attempt that answers 0 on a terminal that
/// is not hung up met a lone `VEOF`, which the kernel consumed
/// (`copy_from_read_buf`, n_tty.c:1976-1987: a single EOF byte alone in
/// `read_buf` becomes a zero-length read). One `n_tty_read` call would have
/// copied it as a byte, with the bytes on either side of it, had the worker
/// moved them all by then, so the drain gives that all-moved result, as it
/// does for every other mode:
/// - after bytes, `VEOF` is written into the next untaken byte, taken, and
///   the drain goes on;
/// - with nothing taken, byte 0 is held for it and the drain reads on into
///   byte 1: any byte that follows puts `VEOF` at byte 0, and a drain that
///   finds nothing after it ends as the zero-length read;
/// - a count of 1 has no byte 1 to read into, so its lone `VEOF` stays the 0
///   (named: there, a later byte's arrival time still decides).
///
/// Dropping a consumed `VEOF` would lose an end-of-file Linux never loses.
async fn pty_drain<T, G>(guest: &mut G, read: &PtyRead, call: Syscall) -> (usize, PtyDrainEnd)
where
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    let mut state = PtyDrainState {
        taken: read.taken,
        leading_veof: false,
    };
    let end = loop {
        let Some(position) = state.position(read.total) else {
            break PtyDrainEnd::Full;
        };
        let attempt = if position == 0 {
            guest.inject_with_retry(call).await
        } else {
            match read.continuation(position) {
                Some(next) => guest.inject_with_retry(next).await,
                None => break PtyDrainEnd::Full,
            }
        };
        let lone_veof = attempt == Ok(0) && pty_lone_veof(guest, read).await;
        let step = state.answer(attempt.map(|count| count as usize), lone_veof, read.total);
        if let Some(end) =
            state.write_veofs(&step, |position| pty_write_veof(guest, read, position))
        {
            break end;
        }
        if let Some(end) = step.end {
            break end;
        }
    };
    (state.taken, state.finish(end))
}

/// The drain's bookkeeping (`pty_drain`), kept pure so the order of the
/// kernel's answers can be scripted in a test: the bytes taken so far, and
/// whether byte 0 is held for a lone `VEOF` the first attempt met.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PtyDrainState {
    taken: usize,
    leading_veof: bool,
}

/// What one attempt's answer makes the drain do (`PtyDrainState::answer`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PtyDrainStep {
    /// The bytes of the call's buffer to fill with `VEOF`, in order.
    veof_at: [Option<usize>; 2],
    /// How the drain ends, once it does.
    end: Option<PtyDrainEnd>,
}

impl PtyDrainState {
    /// The byte the next attempt reads into; `None` once the count is full.
    fn position(&self, total: usize) -> Option<usize> {
        let position = self.taken + usize::from(self.leading_veof);
        (position < total).then_some(position)
    }

    /// Takes one attempt's `answer` (the count, or the errno); `lone_veof`:
    /// a 0 there was a lone `VEOF` the kernel consumed on a terminal that is
    /// not hung up (an `EXTPROC` canonical read; `pty_lone_veof`).
    fn answer(
        &mut self,
        answer: Result<usize, Errno>,
        lone_veof: bool,
        total: usize,
    ) -> PtyDrainStep {
        let mut veof_at = [None, None];
        let end = match answer {
            Ok(count) if count > 0 => {
                if self.leading_veof {
                    veof_at[0] = Some(0);
                    self.leading_veof = false;
                    self.taken += 1;
                }
                self.taken += count;
                None
            }
            Ok(_) if !lone_veof => Some(PtyDrainEnd::Zero),
            Ok(_) if self.taken == 0 && !self.leading_veof => {
                if total < 2 {
                    Some(PtyDrainEnd::Zero)
                } else {
                    self.leading_veof = true;
                    None
                }
            }
            Ok(_) => {
                if self.leading_veof {
                    veof_at[0] = Some(0);
                    self.leading_veof = false;
                    self.taken += 1;
                }
                veof_at[1] = Some(self.taken);
                self.taken += 1;
                None
            }
            Err(Errno::EAGAIN) => Some(PtyDrainEnd::Empty),
            Err(errno) => Some(PtyDrainEnd::Error(errno)),
        };
        PtyDrainStep { veof_at, end }
    }

    /// Writes `step`'s `VEOF` bytes in order with `write` (the guest-memory
    /// write, `pty_write_veof`). `answer` counted them as taken; a byte that
    /// cannot be written ends the drain with `EFAULT` and cuts the count back
    /// to that byte, since every byte before it was written, by the kernel
    /// or here, and none from it on: `n_tty_read` returns the bytes it copied
    /// before a failed copy, or `EFAULT` with none (`if (kb - kbuf) retval =
    /// kb - kbuf;`, n_tty.c:2332-2333). Counting the unwritten byte would
    /// report more than the guest's buffer holds (automated review,
    /// finding 2).
    fn write_veofs(
        &mut self,
        step: &PtyDrainStep,
        mut write: impl FnMut(usize) -> bool,
    ) -> Option<PtyDrainEnd> {
        for &position in step.veof_at.iter().flatten() {
            if !write(position) {
                self.taken = position;
                self.leading_veof = false;
                return Some(PtyDrainEnd::Error(Errno::EFAULT));
            }
        }
        None
    }

    /// The drain's end: a held `VEOF` that nothing followed is the
    /// zero-length read it was.
    fn finish(&self, end: PtyDrainEnd) -> PtyDrainEnd {
        if self.leading_veof && self.taken == 0 {
            PtyDrainEnd::Zero
        } else {
            end
        }
    }
}

/// Whether the 0 an attempt of the `EXTPROC` canonical read `read` just
/// answered is a lone `VEOF` the kernel consumed, not a hangup's 0.
async fn pty_lone_veof<T, G>(guest: &mut G, read: &PtyRead) -> bool
where
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    matches!(read.completion, PtyReadCompletion::Extproc { .. })
        && !pty_hung_up(guest, read.fd).await
}

/// Writes the `EXTPROC` canonical read `read`'s `VEOF` into byte `position`
/// of the call's buffer; false where it cannot.
fn pty_write_veof<T, G>(guest: &G, read: &PtyRead, position: usize) -> bool
where
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    let PtyReadCompletion::Extproc { veof } = read.completion else {
        return false;
    };
    read.byte_address(position)
        .and_then(AddrMut::from_raw)
        .is_some_and(|address| guest.memory().write_exact(address, &[veof]).is_ok())
}

/// The termios of the pseudoterminal `fd` names, by an injected `TCGETS`
/// (`PtyTermios::from_kernel_bytes`); `None` where the query fails (a
/// hung-up terminal) or the discipline is not `N_TTY`.
async fn pty_termios<T, G>(guest: &mut G, fd: i32) -> Option<PtyTermios>
where
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    let (_, bytes) = crate::syscalls::scratch::inject_with_scratch(
        guest,
        [0_u8; KERNEL_TERMIOS_BYTES],
        |buffer| {
            Syscall::Ioctl(
                syscalls::Ioctl::new()
                    .with_fd(fd)
                    .with_request(syscalls::ioctl::Request::TCGETS(Some(buffer.cast()))),
            )
        },
    )
    .await
    .ok()?;
    PtyTermios::from_kernel_bytes(&bytes)
}

/// `TIOCGPKT`, `_IOR('T', 0x38, int)` (include/uapi/asm-generic/ioctls.h).
const TIOCGPKT: usize = 0x8004_5438;

/// Whether the pseudoterminal master `fd` names is in packet mode, by an
/// injected `TIOCGPKT`; `false` where the query fails.
async fn pty_packet_mode<T, G>(guest: &mut G, fd: i32) -> bool
where
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    let probed = crate::syscalls::scratch::inject_with_scratch(guest, [0_u8; 4], |buffer| {
        Syscall::Ioctl(
            syscalls::Ioctl::new()
                .with_fd(fd)
                .with_request(syscalls::ioctl::Request::Other(TIOCGPKT, buffer.as_raw())),
        )
    })
    .await;
    matches!(probed, Ok((_, bytes)) if i32::from_ne_bytes(bytes) != 0)
}

/// Whether the pseudoterminal `fd` names is hung up: its `TCGETS` fails
/// with `EIO`, as every ioctl but `TIOCSPGRP` does on a hung-up terminal
/// (`hung_up_tty_ioctl`, drivers/tty/tty_io.c:436-439 in Linux v6.12).
async fn pty_hung_up<T, G>(guest: &mut G, fd: i32) -> bool
where
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    let probed = crate::syscalls::scratch::inject_with_scratch(
        guest,
        [0_u8; KERNEL_TERMIOS_BYTES],
        |buffer| {
            Syscall::Ioctl(
                syscalls::Ioctl::new()
                    .with_fd(fd)
                    .with_request(syscalls::ioctl::Request::TCGETS(Some(buffer.cast()))),
            )
        },
    )
    .await;
    matches!(probed, Err(Errno::EIO))
}

/// Releases the reader lock the pty read `guest`'s thread ran held, as the
/// read returns, and forgets the read (`ThreadState::pty_read`).
async fn end_pty_read<T, G>(guest: &mut G)
where
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    if let Some(PtyRead {
        key: Some(key),
        holds: true,
        ..
    }) = guest.thread_state_mut().pty_read.take()
    {
        crate::tool_global::pty_reader(guest, crate::tool_global::PtyReaderControl::Release(key))
            .await;
    }
}

/// Which of a socket's two timeouts bounds a call's wait.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SocketTimeoutDirection {
    /// `SO_RCVTIMEO`: a receive's or an accept's wait.
    Receive,
    /// `SO_SNDTIMEO`: a send's or a connect's wait.
    Send,
}

/// The descriptor whose socket timeout, if it is a socket, bounds
/// `syscall`'s wait, and which timeout that is. `None` for every other
/// call. A receive (`recvfrom`, `recvmsg`, `recvmmsg`, `read`, `readv`)
/// and an accept wait by `SO_RCVTIMEO`; a send (`sendto`, `sendmsg`,
/// `sendmmsg`, `write`, `writev`) and a connect wait by `SO_SNDTIMEO`
/// (`sock_sndtimeo` in `unix_stream_connect`, net/unix/af_unix.c:1672,
/// and `inet_stream_connect`, net/ipv4/af_inet.c:694, at v6.17). A `read`
/// or `write` on a descriptor that is not a socket never reaches the
/// timeout: callers check `FdType::Socket` first.
fn socket_timeout_fd(syscall: Syscall) -> Option<(i32, SocketTimeoutDirection)> {
    let direction = match syscall {
        Syscall::Recvfrom(_)
        | Syscall::Recvmsg(_)
        | Syscall::Recvmmsg(_)
        | Syscall::Read(_)
        | Syscall::Readv(_)
        | Syscall::Accept(_)
        | Syscall::Accept4(_) => SocketTimeoutDirection::Receive,
        Syscall::Sendto(_)
        | Syscall::Sendmsg(_)
        | Syscall::Sendmmsg(_)
        | Syscall::Write(_)
        | Syscall::Writev(_)
        | Syscall::Connect(_) => SocketTimeoutDirection::Send,
        _ => return None,
    };
    get_fd(syscall).map(|fd| (fd, direction))
}

/// The errno a socket wait that outlasts its timeout returns. Every
/// timed socket wait fails with EAGAIN -- a send, a receive, an accept
/// and an AF_UNIX connect (see `execute_nonblockable_fd_syscall`) --
/// except an Internet connect: a TCP connect is already in progress
/// when it gives up waiting, so it returns EINPROGRESS and the attempt
/// continues in the background (`inet_stream_connect` presets
/// `-EINPROGRESS` and leaves by `goto out` when its wait's timeo runs
/// out, net/ipv4/af_inet.c:690-703 at v6.17). `family` is the connect
/// address's `sa_family`, read with the timeout snapshot; an unreadable
/// or short address fails on its first attempt with its own errno, so
/// the expiry it never reaches may default to EAGAIN. A non-connect
/// call ignores `family`.
fn socket_timeout_expiry(syscall: Syscall, family: Option<u16>) -> Errno {
    match syscall {
        Syscall::Connect(_)
            if matches!(
                family,
                Some(family) if family == libc::AF_INET as u16 || family == libc::AF_INET6 as u16
            ) =>
        {
            Errno::EINPROGRESS
        }
        _ => Errno::EAGAIN,
    }
}

/// [`interrupt_errno_at_entry`]'s rule: a call that would end with
/// ERESTARTSYS ends with EINTR when it waits by a socket's finite timeout
/// (`socket_timeout`, `None` for any other call). An `Immediate`
/// timeout never waits, and an `Unknown` one keeps the untimed call's
/// ERESTARTSYS.
fn socket_timeout_interrupt_errno(default: Errno, socket_timeout: Option<ReceiveTimeout>) -> Errno {
    match (default, socket_timeout) {
        (Errno::ERESTARTSYS, Some(ReceiveTimeout::After(_))) => Errno::EINTR,
        _ => default,
    }
}

/// Whether `call`, woken by a signal while it would still block, ends the way
/// Linux ends it only through [`woken_poll_errno`]: a `poll` or an unmasked
/// `ppoll`, whose Linux interrupt is a restart code (`ERESTARTNOHAND`, or
/// `ERESTART_RESTARTBLOCK` for a `poll` with a deadline;
/// [`NonblockableSyscall::kernel_restart_errno`]), on a backend that restarts a
/// woken call only through `ERESTARTSYS`'s protocol and cannot hand the
/// delivery Linux's other restart codes
/// ([`crate::syscalls::restarts_woken_calls_only_through_erestartsys`], KVM)
/// (<https://github.com/rrnewton/hermit/issues/4929>). Every other call, and
/// every other backend, keeps its interrupt errno.
fn restarts_without_a_handler_through_erestartsys<T, G, C>(guest: &G, call: &C) -> bool
where
    C: NonblockableSyscall,
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    woken_call_ends_through_erestartsys(
        crate::syscalls::restarts_woken_calls_only_through_erestartsys(&guest.config().backend),
        call,
    )
}

/// [`restarts_without_a_handler_through_erestartsys`], given whether the
/// backend restarts a woken call only through `ERESTARTSYS`.
fn woken_call_ends_through_erestartsys<C: NonblockableSyscall>(
    restarts_only_through_erestartsys: bool,
    call: &C,
) -> bool {
    restarts_only_through_erestartsys
        && call.signal_interrupt_errno() == Errno::EINTR
        && matches!(
            call.kernel_restart_errno(),
            Errno::ERESTARTNOHAND | Errno::ERESTART_RESTARTBLOCK
        )
}

/// The errno a `poll` or an unmasked `ppoll` returns when a signal woke it and
/// it would still block, on a backend that restarts a call only through
/// `ERESTARTSYS` ([`restarts_without_a_handler_through_erestartsys`]); the
/// network trace's wait on a recorded socket ends the same way there
/// (`Detcore::network_wait`).
///
/// Linux ends such a call with a restart code (`do_poll`'s `-ERESTARTNOHAND`,
/// fs/select.c:929-934 at v6.17, which `poll` keeps as `-ERESTART_RESTARTBLOCK`
/// with its end time, 1076-1090) and settles it at the return to user mode,
/// from what that return delivers: `get_signal` drops each ignored copy it
/// dequeues and goes on (kernel/signal.c:2931-2932), and the first handler
/// it reaches turns the restart code into `EINTR`, whether or not the handler
/// has `SA_RESTART` (arch/x86/kernel/signal.c:266-270); with no handler the
/// call is restarted (344-357). That return delivers every signal pending for
/// the thread, in its own queue or its process's, that its mask leaves
/// unblocked, not only the one that woke it, and `get_signal` takes them one
/// after another under the signal lock, so no other thread takes a copy
/// between two of its dequeues.
///
/// This backend's return delivers the same signals in the same order
/// (reverie-linuxemu `next_matching`), but each through a Tool callback whose
/// turn can hand the thread to the scheduler, so other threads run between two
/// of its deliveries and can take a copy from the process's queue in between:
/// an ignored copy's turn let another thread take the caught copy behind it,
/// and the call returned `EINTR` with no handler run (the Codex review of
/// <https://github.com/rrnewton/hermit/issues/4929>, round 4). Only the first
/// delivery comes before any such turn. So the answer is decided from that one
/// signal ([`woken_poll_errno_from_sets`]): `EINTR` when it has a handler,
/// which then runs with that result, and `ERESTARTSYS` otherwise, which leaves
/// every later delivery to the backend's `ERESTARTSYS` protocol, applied at the
/// delivery itself: a handler without `SA_RESTART` then gets `EINTR`, and no
/// handler at all a restart. Two outcomes of that protocol are not Linux's,
/// and each delivery of the return is checked for them
/// ([`check_woken_wait_delivery`], the Codex review of round 5): a handler
/// with `SA_RESTART` for a signal pending behind the first, which restarts the
/// call where Linux fails it with `EINTR`; and an `EINTR` whose handler a
/// sibling removed during the delivery's turn, with no other handler left at
/// that return, which leaves the call failed with no handler run. Either
/// refuses the run by name. A handler without `SA_RESTART` behind a first
/// signal with no handler gets `EINTR` from the protocol, as on Linux, and
/// the record kept for the call's rerun is dropped then.
///
/// It is answered twice. Here, where the wait ends, for what observes the
/// call's result before its return (the DETLOG result line, the restart
/// record, the posthook trace); and again at the return itself, by
/// [`settle_woken_wait_at_return`], the syscall handler's last step, from the
/// sets as they stand after its last await, which is the answer the backend
/// gets: the handler's later awaits can let other threads run. A backend that
/// does not report the sets is answered here alone, as before, from the woken
/// signals' actions (`wait_signal_disposition`, [`woken_poll_errno_for`]).
pub(crate) async fn woken_poll_errno<T, G>(
    guest: &mut G,
    status: ResumeStatus,
) -> Result<Errno, Error>
where
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    if let Ok(mut sets) = guest.signal_sets(guest.tid()) {
        // A shared copy another thread was chosen for isn't this poll's to
        // settle on, as at its entry check. The scheduler can be asked here,
        // while settlement can't ask it anything, so the bits it withholds
        // ride in the wait's record for that last read.
        let eligible =
            crate::tool_global::shared_pending_eligible(guest, sets.shared_pending).await;
        let claimed_for_another = sets.shared_pending & !eligible;
        sets.shared_pending = eligible;
        guest.thread_state_mut().woken_wait = WokenWait::Poll {
            claimed_for_another,
        };
        return Ok(woken_poll_errno_from_sets(sets));
    }
    let mut stack = guest.stack().await;
    let mask_addr = stack.reserve::<KernelSigset>();
    let action_addr = stack.reserve::<KernelSigaction>();
    let _guard = stack.commit()?;
    let query = syscalls::RtSigprocmask::new()
        .with_how(libc::SIG_BLOCK)
        .with_set(None)
        .with_oldset(Some(mask_addr.cast()))
        .with_sigsetsize(KERNEL_SIGSET_SIZE);
    guest.inject_with_retry(query).await?;
    let mask: KernelSigset = guest.memory().read_value(mask_addr)?;
    let disposition = wait_signal_disposition(guest, status, &mask, action_addr, true).await?;
    Ok(woken_poll_errno_for(disposition))
}

/// Whether a copy already pending in the backend's sets must take a woken
/// poll out of its retry loop to delivery/settlement, separate from whether
/// that settlement finally returns `EINTR` ([`woken_poll_errno_from_sets`]):
/// any pending signal Linux acts on at delivery — caught, or a default
/// action that ends the wait — including one queued behind an ignored copy
/// the return discards first. Ignored and default-ignored copies alone
/// never qualify, and neither do blocked ones. No scheduler-held set is
/// subtracted here: this read runs only on the backend-owns-delivery route
/// (`restarts_without_a_handler_through_erestartsys`), whose audited rows
/// are pinned by `only_the_audited_rows_restart_only_through_erestartsys`.
/// On those rows the emulated signal queues are fed only through
/// scheduler-controlled sends (no host-signal forwarding path into the
/// KVM/LinuxEmu queues exists), and child-exit publication is ordered by
/// the scheduler's child-exit barrier, so every copy in these sets arrived
/// through a committed scheduler path, not at a host-timed moment. A
/// future row making the predicate hold must be audited for the same two
/// properties before it relies on this (dh-ng607m seat R1/N1/N3).
fn entry_pending_interrupts(sets: reverie::SignalSets, defers_default_stops: bool) -> bool {
    let state = KernelSignalState::from_backend_sets(&sets);
    state.pending_interrupting(state.blocked, defers_default_stops) != 0
}

/// [`woken_poll_errno`]'s answer from the thread's signal sets: `EINTR` when the
/// first signal the return delivers ([`first_delivered`]) has a handler
/// (`SigCgt`), and `ERESTARTSYS` when it has none (it is ignored, or at a
/// default action) or nothing is pending that the mask leaves unblocked.
fn woken_poll_errno_from_sets(sets: reverie::SignalSets) -> Errno {
    match first_delivered(sets) {
        Some(signal) if sets.caught & kernel_sigset_bit(signal) != 0 => Errno::EINTR,
        _ => Errno::ERESTARTSYS,
    }
}

/// The signal a return to user mode with the thread's signal sets `sets`
/// dequeues first, as Linux's `dequeue_signal` takes it: from the thread's own
/// queue before its process's (kernel/signal.c:634-639 at v6.12), and in each
/// a synchronous signal first, then the lowest number (`next_signal`,
/// 196-218), among those its mask leaves unblocked
/// (`KernelSignalState::next_dequeued`). The KVM backend selects in that order
/// (reverie-linuxemu `take_signal_event_locked`, `next_matching`). `None` when
/// nothing is pending that the mask leaves unblocked.
fn first_delivered(sets: reverie::SignalSets) -> Option<i32> {
    let state = KernelSignalState {
        thread_pending: sets.pending,
        shared_pending: sets.shared_pending,
        ..KernelSignalState::default()
    };
    state.next_dequeued(sets.blocked).map(|(signal, _)| signal)
}

/// What a signal that ended the current syscall's wait leaves for the return
/// to user mode, on a backend that restarts a call only through
/// `ERESTARTSYS`'s protocol (KVM): `ThreadState::woken_wait`.
///
/// That protocol settles the call at each delivery of the return: a handler
/// without `SA_RESTART` gets `EINTR`, one with `SA_RESTART` restarts the call,
/// and no handler at all restarts it too. A woken `poll` must instead fail
/// with `EINTR` whenever a handler runs, and restart only when none does
/// (Linux's `ERESTARTNOHAND`, which reverie-kvm refuses). Detcore cannot tell
/// the backend which; it chooses the errno once, at the return
/// ([`settle_woken_wait_at_return`]), and checks each delivery of that return
/// against the choice ([`check_woken_wait_delivery`]), refusing the run by
/// name where the backend would give a result Linux never gives.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum WokenWait {
    /// The current syscall's wait was not ended that way.
    #[default]
    None,
    /// A woken `poll`, unmasked `ppoll`, or wait on a recorded socket,
    /// answered where its wait ended ([`woken_poll_errno`]).
    /// `claimed_for_another` holds the shared bits the scheduler withheld
    /// there because another thread was chosen for them; settlement is a
    /// plain function after the last await and can't ask again, so it
    /// subtracts this snapshot from the sets it re-reads. Ordering and
    /// deferral keep such a copy from reaching this return in the first
    /// place in the ordinary case, since filtering the sets chooses the
    /// errno and doesn't stop the backend dequeuing it. The snapshot names
    /// bits rather than copies, though: a copy taken and replaced during
    /// the handler's later awaits, or one claimed for a sibling after the
    /// snapshot, isn't what settlement reads. Copy identity through a
    /// delivery permit is the fix, and it isn't in this change.
    Poll { claimed_for_another: u64 },
    /// A blocking send on a recorded socket that a wake with nothing sent and
    /// only ignored copies to deliver ended with `ERESTARTSYS`
    /// (`Detcore::network_send_wait`).
    Send,
    /// The settlement at the return, which its deliveries are checked against.
    Settled(SettledWait),
}

/// The settlement of a woken wait at its return ([`WokenWait::Settled`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SettledWait {
    /// A recorded send ([`WokenWait::Send`]); otherwise a poll.
    send: bool,
    /// The call, whose number the deliveries at its return report in
    /// `orig_rax`, where a delivery anywhere else reports `-1` or another call.
    sysno: Sysno,
    /// The errno the backend got: `EINTR`, or `ERESTARTSYS`.
    errno: Errno,
    /// The signals pending for the thread at the settlement that its mask left
    /// unblocked: one of them is already there when Linux's return runs, and
    /// cannot have come after it.
    pending: u64,
    /// Whether a delivery at the return ran a handler: the first frame decides
    /// the call's result, and later ones stack on its handler.
    handler_seen: bool,
}

/// What [`settle_woken_wait_at_return`] decided.
#[derive(Debug)]
pub(crate) enum Settlement {
    /// Return this result.
    Return(Result<i64, Error>),
    /// End the run with this named refusal, which the caller prints.
    Refuse(String),
}

/// Settles the errno of a syscall `sysno` whose woken wait
/// ([`WokenWait::Poll`] or [`WokenWait::Send`]) ended it, as the syscall
/// handler's last step (`Detcore::handle_syscall_event`), from the thread's
/// signal sets as they stand there, and returns `res` with it, or a refusal.
///
/// On KVM the return is committed here. This is a plain function, called
/// after the handler's last await, and the backend dequeues the first signal
/// its return delivers before it makes any Tool callback there: reverie-kvm's
/// syscall return selects it (`filter_one_pending_signal_with_tool`) before
/// calling `handle_signal_event`, and a timer request due at the return runs
/// its callback first only for a call that made no Tool callback, which this
/// one did. So no scheduling point separates the read below from that
/// dequeue, and the signal found first here is the one dequeued first there.
/// (Only KVM ends a wait this way; on ptrace the kernel settles it.)
///
/// - A poll: the answer given where the wait ended can be stale by now: the
///   handler's later awaits (a slice end at its post-hook, a schedule trace)
///   can let other threads run, and take or send a signal. It is decided again
///   ([`woken_poll_errno_from_sets`]); where the two differ, the delivery's
///   record of the result (`ThreadState::delivery_interruption`) follows the
///   new one, while the DETLOG result line and the posthook trace, already
///   written, keep the old one (DEBUG names the change). Where the answer is
///   `EINTR`, a handler runs at this return and the call is not run again, so
///   the deadline kept for that run is dropped (`Detcore::keep_deadline_for_rerun`).
/// - A recorded send: its `ERESTARTSYS` is admitted again, after the last
///   scheduling point: a signal with an effect may have come during the
///   handler's later awaits, or a disposition may have changed, and then the
///   network record's refusal applies (`Detcore::network_send_wait`).
///
/// Either way the settlement is kept for the deliveries of the return
/// ([`check_woken_wait_delivery`]). Any other result, and a call that did not
/// end that way, is returned unchanged.
pub(crate) fn settle_woken_wait_at_return<T, G>(
    guest: &mut G,
    sysno: Sysno,
    res: Result<i64, Error>,
) -> Settlement
where
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    let (send, claimed_for_another) = match std::mem::take(&mut guest.thread_state_mut().woken_wait)
    {
        WokenWait::Poll {
            claimed_for_another,
        } => (false, claimed_for_another),
        WokenWait::Send => (true, 0),
        WokenWait::None | WokenWait::Settled(_) => return Settlement::Return(res),
    };
    let answered = match &res {
        Err(Error::Errno(errno)) if matches!(*errno, Errno::EINTR | Errno::ERESTARTSYS) => *errno,
        _ => return Settlement::Return(res),
    };
    let Ok(mut sets) = guest.signal_sets(guest.tid()) else {
        return Settlement::Return(res);
    };
    sets.shared_pending &= !claimed_for_another;
    let settled = if send {
        if delivers_a_signal_with_an_effect(sets) {
            return Settlement::Refuse(crate::syscalls::network_trace::send_interruption_refusal());
        }
        answered
    } else {
        let settled = woken_poll_errno_from_sets(sets);
        if settled != answered {
            tracing::debug!(
                "[dtid {}] {} settles at its return with {} where its wait ended with {}: the \
                 first signal the return delivers is {}",
                guest.thread_state().dettid,
                sysno,
                settled,
                answered,
                first_delivered(sets)
                    .map_or_else(|| "none".to_string(), |signal| signal.to_string()),
            );
            if let Some(reverie::Interruption::Return { syscall, .. }) =
                guest.thread_state().delivery_interruption
            {
                guest.thread_state_mut().delivery_interruption =
                    Some(reverie::Interruption::Return {
                        syscall,
                        result: -i64::from(settled.into_raw()),
                    });
            }
        }
        if settled == Errno::EINTR {
            guest.thread_state_mut().restart_block = None;
        }
        settled
    };
    guest.thread_state_mut().woken_wait = WokenWait::Settled(SettledWait {
        send,
        sysno,
        errno: settled,
        pending: (sets.pending | sets.shared_pending) & !sets.blocked,
        handler_seen: false,
    });
    Settlement::Return(Err(settled.into()))
}

/// Whether a return to user mode with the thread's signal sets `sets` would
/// deliver a signal with an effect: one its mask leaves unblocked, pending for
/// it or its process, that is neither ignored nor ignored by default, so that
/// a handler runs, or a default action ends or stops the process. Linux's
/// `get_signal` drops the others without a trace (kernel/signal.c:2815-2816
/// and 2830-2831 at v6.12), and a call they interrupted is made again
/// (`Detcore::network_send_wait`).
pub(crate) fn delivers_a_signal_with_an_effect(sets: reverie::SignalSets) -> bool {
    let deliverable = (sets.pending | sets.shared_pending) & !sets.blocked;
    deliverable & !crate::syscalls::threads::ignored_at_generation(sets.ignored, sets.caught) != 0
}

/// Checks a delivery of `signal` (`delivered`: whether Detcore let the backend
/// deliver it) against the settlement of the woken wait it returns from
/// ([`WokenWait::Settled`]), after the last scheduling point of the delivery's
/// callback (`Detcore::handle_signal_event`), and returns the named refusal if
/// the backend would now give a result Linux never gives. The disposition read
/// here is the one the backend applies: after the callback returns, the
/// backend reads it (`signal_disposition`) and builds the frame with no Tool
/// callback in between, and it takes the next pending signal before any
/// await. Only the deliveries at that return are checked (their registers
/// name the call in `orig_rax`), and only until one runs a handler, whose
/// frame decides the call's result.
///
/// - A poll settled `EINTR`, whose return ends with no handler run: the last
///   delivery at that return, after which no signal the thread's mask leaves
///   unblocked is pending for it or its process, runs no handler, and no
///   earlier one did. A sibling ignored the signal during its delivery's turn
///   (or Detcore dropped the copy). The backend leaves the `EINTR` with no
///   handler run, while Linux, which takes the action under the signal lock,
///   either runs the handler or, finding the signal ignored, restarts the
///   call. Refused. While another signal is pending, the backend takes it next,
///   at the same return, so the check is made again at its delivery: one with
///   a handler gets the `EINTR`, as Linux's return that finds it does.
/// - A poll settled `ERESTARTSYS` (its first signal had no handler), whose
///   delivery runs a handler with `SA_RESTART` while a signal that was already
///   pending at the settlement, with a handler, is that signal or is still
///   pending: the backend restarts the call after the handler, while Linux,
///   whose return finds that signal with the first, fails it with `EINTR`.
///   Refused. Signals are matched by number, not by copy: a later copy of a
///   signal that was pending at the settlement, which came after another
///   thread took that copy during an earlier delivery's turn, is taken for it
///   and refused, where Linux's next pass of the return would restart the
///   call after its handler. A handler without `SA_RESTART` gets `EINTR`, as on
///   Linux, and the record kept for the call's rerun
///   (`RestartCall::PollRerun`) is dropped then, so the program's next `poll`
///   waits its whole timeout; a handler with `SA_RESTART` for a signal that
///   came after the settlement, during an earlier delivery's turn, when no
///   signal pending at the settlement with a handler is left, restarts the
///   call after it, as Linux's next pass of the return does once the first
///   restarted it.
/// - A recorded send settled `ERESTARTSYS`, whose delivery runs a handler
///   without `SA_RESTART`: the send would fail with `EINTR`, which the network
///   record does not model (`Detcore::network_send_wait`). Refused; with
///   `SA_RESTART` the send is made again, as recorded and replayed.
pub(crate) async fn check_woken_wait_delivery<T, G>(
    guest: &mut G,
    signal: i32,
    delivered: bool,
) -> Option<String>
where
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    let WokenWait::Settled(mut settled) = guest.thread_state().woken_wait else {
        return None;
    };
    if settled.handler_seen {
        return None;
    }
    if crate::arch::syscall_number(&guest.regs().await) as i64 != settled.sysno as i64 {
        return None;
    }
    let sets = guest.signal_sets(guest.tid()).ok();
    let delivery = WokenDelivery::new(signal, delivered, sets);
    settled.handler_seen = delivery.runs_handler;
    guest.thread_state_mut().woken_wait = WokenWait::Settled(settled);
    let sa_restart = if delivery.needs_restart_flag(&settled) {
        caught_action_flags(guest, signal)
            .await
            .ok()
            .map(|flags| flags & libc::SA_RESTART as u64 != 0)
    } else {
        None
    };
    if delivery.fails_with_eintr(&settled, sa_restart) {
        // The backend fails the call with EINTR at this handler's frame, so the
        // program's next `poll` is its own and waits its whole timeout: the
        // record kept for a rerun is not taken (`keep_deadline_for_rerun`).
        #[cfg(target_arch = "x86_64")]
        if matches!(
            guest.thread_state().restart_block,
            Some(RestartBlock {
                call: RestartCall::PollRerun(_),
                ..
            })
        ) {
            guest.thread_state_mut().restart_block = None;
        }
    }
    let refusal = delivery.refusal(&settled, sa_restart)?;
    tracing::error!(
        "[dtid {}] signal {} at the return of a woken {} settled with {}: {:?}",
        guest.thread_state().dettid,
        signal,
        settled.sysno,
        settled.errno,
        refusal
    );
    Some(refusal.message(settled.sysno, signal))
}

/// A delivery at the return of a woken wait ([`check_woken_wait_delivery`]).
#[derive(Clone, Copy, Debug)]
struct WokenDelivery {
    /// The signal's bit in a signal set.
    bit: u64,
    /// The delivery runs a handler: Detcore let the backend deliver it, and
    /// the signal is caught now.
    runs_handler: bool,
    /// The delivery ends the process: Detcore let the backend deliver it, and
    /// its default action ends the process.
    ends_process: bool,
    /// The signals still pending for the thread or its process that its mask
    /// leaves unblocked, after this delivery's dequeue: the backend takes the
    /// next of them at the same return.
    remaining: u64,
    /// The signals with a handler now.
    caught: u64,
}

/// A delivery at the return of a woken wait that the backend would settle as
/// Linux never does ([`check_woken_wait_delivery`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WokenRefusal {
    /// A poll settled `EINTR`, whose return ends with no handler run.
    EintrWithoutHandler,
    /// A poll settled `ERESTARTSYS`, whose first handler has `SA_RESTART`
    /// while a signal pending at the settlement, with a handler, is its own
    /// or still pending.
    RestartAfterHandler,
    /// A recorded send, whose first handler has no `SA_RESTART`.
    SendEintr,
}

impl WokenDelivery {
    /// The delivery of `signal`, which Detcore let the backend deliver if
    /// `delivered`, under the thread's signal sets `sets` (`None`: unread), as
    /// they stand after the delivery's dequeue.
    fn new(signal: i32, delivered: bool, sets: Option<reverie::SignalSets>) -> Self {
        let bit = kernel_sigset_bit(signal);
        Self {
            bit,
            runs_handler: delivered && sets.is_some_and(|sets| sets.caught & bit != 0),
            ends_process: delivered
                && sets.is_some_and(|sets| {
                    crate::syscalls::threads::default_action_ends_process(
                        sets.ignored,
                        sets.caught,
                        signal,
                    )
                }),
            remaining: sets.map_or(0, |sets| {
                (sets.pending | sets.shared_pending) & !sets.blocked
            }),
            caught: sets.map_or(0, |sets| sets.caught),
        }
    }

    /// Whether [`Self::refusal`] or [`Self::fails_with_eintr`] needs the
    /// handler's `SA_RESTART`: a handler runs at a return settled
    /// `ERESTARTSYS`.
    fn needs_restart_flag(&self, settled: &SettledWait) -> bool {
        self.runs_handler && (settled.send || settled.errno == Errno::ERESTARTSYS)
    }

    /// Whether the backend fails a poll settled `ERESTARTSYS` with `EINTR` at
    /// this delivery: its handler has no `SA_RESTART` (`None`: unread, taken
    /// as none).
    fn fails_with_eintr(&self, settled: &SettledWait, sa_restart: Option<bool>) -> bool {
        !settled.send
            && settled.errno == Errno::ERESTARTSYS
            && self.runs_handler
            && sa_restart != Some(true)
    }

    /// The refusal this delivery calls for, if any, as
    /// [`check_woken_wait_delivery`] describes, given its handler's
    /// `SA_RESTART` (`None`: unread, which refuses).
    fn refusal(&self, settled: &SettledWait, sa_restart: Option<bool>) -> Option<WokenRefusal> {
        if settled.send {
            return (self.runs_handler && sa_restart != Some(true))
                .then_some(WokenRefusal::SendEintr);
        }
        match settled.errno {
            Errno::EINTR if !self.runs_handler && !self.ends_process && self.remaining == 0 => {
                Some(WokenRefusal::EintrWithoutHandler)
            }
            Errno::ERESTARTSYS
                if self.runs_handler
                    && (settled.pending & self.bit != 0
                        || settled.pending & self.remaining & self.caught != 0)
                    && sa_restart != Some(false) =>
            {
                Some(WokenRefusal::RestartAfterHandler)
            }
            _ => None,
        }
    }
}

impl WokenRefusal {
    /// The refusal as printed, for call `sysno` and signal `signal`.
    fn message(self, sysno: Sysno, signal: i32) -> String {
        match self {
            WokenRefusal::EintrWithoutHandler => format!(
                "hermit: unsupported on the KVM backend: a {sysno} that a signal woke returned \
                 EINTR, which only a handler gives it, but its return ended with signal {signal} \
                 delivered with no handler and no handler run (another thread ignored the \
                 signal while it was being delivered); Linux either runs a handler or, finding \
                 none, restarts the call, and KVM cannot restart it once EINTR is chosen; \
                 refusing the run rather than failing the call with no handler run \
                 (https://github.com/rrnewton/hermit/issues/4929)"
            ),
            WokenRefusal::RestartAfterHandler => format!(
                "hermit: unsupported on the KVM backend: a {sysno} that a signal woke would be \
                 restarted after the handler of signal {signal}, which has SA_RESTART, while a \
                 signal with a handler was pending behind a signal with no handler when the call \
                 returned; Linux fails the call with EINTR whenever a handler interrupts it, and \
                 KVM restarts a call only through ERESTARTSYS, which SA_RESTART restarts; \
                 refusing the run rather than restarting the call \
                 (https://github.com/rrnewton/hermit/issues/4929)"
            ),
            WokenRefusal::SendEintr => crate::syscalls::network_trace::send_interruption_refusal(),
        }
    }
}

/// [`woken_poll_errno`]'s answer for the woken signals' `disposition`, on a
/// backend that does not report the signal sets: `EINTR` only for a handler
/// with `SA_RESTART` (`WaitSignalDisposition::Restart`), which `ERESTARTSYS`
/// would restart; `ERESTARTSYS` for a handler without it, a fatal default, an
/// ignored copy, or none (`None`).
fn woken_poll_errno_for(disposition: Option<WaitSignalDisposition>) -> Errno {
    if matches!(disposition, Some(WaitSignalDisposition::Restart)) {
        Errno::EINTR
    } else {
        Errno::ERESTARTSYS
    }
}

// Private helper. `entry_interrupt_errno` is the interrupt class a
// caller already derived from the same entry snapshot as
// `maybe_timeout` (the socket dispatcher, whose snapshot a yield
// separates from this loop); `None` derives it here, at entry.
// `immediate_expiry` is a deadline already passed when the call began
// (a socket timeout Linux stores as zero): the first would-block
// attempt returns the timeout result without a signal check, as Linux
// fails such a call before it ever waits.
async fn retry_nonblocking_syscall_helper<T, G, C>(
    guest: &mut G,
    call0: C,
    mut rsrc: Resources,
    maybe_timeout: Option<(LogicalTime, Result<i64, Errno>)>,
    subtool: Option<&Detcore<T>>,
    entry_interrupt_errno: Option<Errno>,
    immediate_expiry: bool,
) -> Result<i64, Error>
where
    C: NonblockableSyscall + Into<Syscall>,
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    // Capture the same mark-dependent classification that the first retry
    // will publish, before conversion or a resource request can yield. An
    // ordinary internal pipe's routing alone does not request this capture.
    refresh_guest_poll_state(guest, call0.into(), &mut rsrc);
    let mut guest_held = GuestHeldPollProof::capture(guest, call0.into(), &mut rsrc);
    // The signals the wait takes from the queue (rt_sigtimedwait's set).
    let consumed = call0.signals_consumed_by_wait(&guest.memory());
    // The memory a vectored call copies when it begins (its iovec array, and
    // a message's header, address and control data), which every attempt
    // below sees as it was now, as the kernel's one copy would be
    // (`EntryImport`). Linux copies it before the call can wait, so a thread
    // that rewrites it while the call waits changes nothing the call moves.
    // Boxed, so the call's future stays small (`hot_path_futures_stay_small`).
    let entry_import = EntryImport::capture(&guest.memory(), &call0.into()).map(Box::new);
    let mut completed_observation = None;
    // The stack-allocated memory here needs to live across the loop, which means
    // surviving multiple syscall injections:
    let (mut call, mut maybe_stackguard) = call0.into_nonblocking(guest).await;
    rsrc.poll_deadline = poll_deadline_for(guest, maybe_timeout.map(|(deadline, _)| deadline));
    rsrc.poll_expires = maybe_timeout.is_some();
    // The inter-byte deadline a pty minimum read that holds part of its
    // minimum waits by (`pty_read_attempt`); merged into each probe's poll
    // deadline below.
    let mut pty_gate_deadline: Option<LogicalTime> = None;
    // A restartable call parked in internal IO polling, such as a `read` of an
    // empty pipe, is interrupted by a signal another task sends, as a parked
    // pipe write is (`pipe_writev_resources`). The marker lets the scheduler
    // record the signal for it (`Scheduler::notify_signal_pending`) and answer
    // its next turn `Signaled`; the call then returns `ERESTARTSYS`, and the
    // kernel applies the guest's disposition when it resumes: a handler runs
    // and the call fails with `EINTR` or restarts under `SA_RESTART`. Without
    // it, the poll never saw the signal and waited forever
    // (<https://github.com/rrnewton/hermit/issues/4187>).
    if rsrc.signal_interrupt_errno().is_none()
        && rsrc.resources.len() == 1
        && rsrc.resources.contains_key(&ResourceID::InternalIOPolling)
        && call.signal_interrupt_errno() == Errno::ERESTARTSYS
    {
        rsrc.set_signal_interrupt_errno(Errno::ERESTARTSYS);
        rsrc.set_signal_wake_contract(SignalWakeContract::Restartable);
        // Where guest thread IDs are not host tasks (KVM) the scheduler keeps
        // every signal: the call has made no progress when it returns
        // ERESTARTSYS, and the backend restarts it unless a signal it would
        // deliver is pending, so a blocked or ignored signal leaves it waiting.
        rsrc.signal_state_task = guest_signal_state_task(guest);
    }
    // D50 reader 2 under the in-guest delivery gate (A5 step 3c.1c): no
    // private kernel mask; once an attempt would block, the design's
    // deliverable set under the thread's published mask decides
    // (`gated_wait_ends`), at each turn, the first included.
    let gated = guest.config().in_guest_signal_delivery;
    let checks_at_turn = !gated
        && rsrc.signal_interrupt_errno() == Some(Errno::ERESTARTSYS.into_raw())
        && decides_interruption_at_turn(guest, rsrc.signal_state_task);
    // A part of a call that transferred bytes in an earlier part (a readv
    // reading on into a later iovec, `Detcore::readv_inotify`): Linux's
    // per-iovec loop returns those bytes once the next iovec's read ends
    // early, so any wake that would deliver a signal ends this part, a named
    // wake as well as a copy still pending (`TurnSignals::ends`), while a
    // blocked or ignored signal leaves it waiting. Where the turn does not
    // decide (a backend whose guest threads are not host tasks), the woken
    // part decides from the guest's own mask and dispositions, as a parked
    // pipe write does (`execute_blocking_pipe_write`): the restart errno would
    // end the call with a short count, which the backend's restart of a call
    // with no progress cannot undo.
    let progress = guest
        .thread_state()
        .call_parts
        .as_ref()
        .is_some_and(|parts| parts.progress);
    let decides_itself = !checks_at_turn && !gated;
    let decides_progress_itself = progress && decides_itself;
    // The inotify instance a read began on, whose own O_NONBLOCK decides the
    // errno a signal wake returns (`interrupted_wait_errno`).
    let began_on = inotify_description_of(guest, call0);
    // Where the turn decides, each probe owns the guest's mask while it blocks
    // every blockable signal (`KernelSignalWait::block_in_place`). The mask
    // goes back before a retry yields, so target selection still sees which
    // signals the guest admits. Even an empty pending
    // snapshot needs that protection: a signal arriving afterward could
    // stop the probe, move into the backend's held slot, and disappear from
    // every later pending read while inject_with_retry kept polling. Two
    // such signals could also replace one another in the single held slot
    // (https://github.com/rrnewton/hermit/issues/4273, stage 2).
    // The errno a signal that ends this call returns, read at its entry
    // (`interrupt_errno_at_entry`), or the class the caller derived from
    // the same snapshot as its deadline, which no later read replaces.
    let interrupt_errno = entry_interrupt_errno
        .unwrap_or_else(|| interrupt_errno_at_entry(guest, &call0, call0.signal_interrupt_errno()));
    let mut turn_wait =
        checks_at_turn.then(|| KernelSignalWait::new(guest, 0, false, interrupt_errno));
    let mut published = PublishedWaitMask::default();
    // The pipe read descriptions an attempt of this send passed, whose
    // SIGALRM status it untracked (`Detcore::pipe_reads_an_attempt_passes`).
    let mut untracked_pipe_reads = std::collections::BTreeSet::new();

    let result: Result<i64, Error> = loop {
        // A sibling can replace a descriptor while the previous request
        // waits. Classify the next attempt against the current table. The
        // scheduler's progress/freshness checks prevent the older queued
        // request from justifying an idle jump before this new probe.
        refresh_guest_poll_state(guest, call.into(), &mut rsrc);
        // The refresh above recomputes the classification from the current
        // table; a guest-held proof this call already lost stays lost.
        guest_held.revalidate(guest, &mut rsrc);
        let resumed = match call.into() {
            Syscall::Read(read) if maybe_timeout.is_none() && maybe_stackguard.is_none() => {
                crate::tool_global::polled_read_request(guest, read, rsrc.clone()).await
            }
            _ => resource_request(guest, rsrc.clone()).await,
        };
        guest_held.revalidate(guest, &mut rsrc);
        // The turn's signals, read before its first injection
        // (`read_turn_signals`): the timerfd publication and the real-time
        // action below may inject, and a pending copy could stop that
        // injection and move into the backend's held slot. Every turn reads,
        // the first included, since a signal sent before the poll filed its
        // first request was admitted by no drain
        // (https://github.com/rrnewton/hermit/issues/4273). A backend's own
        // observation of a signal (`Signaled(None)`) is trusted as it is: that
        // signal has already left the kernel's queue.
        // Once the call blocks, the turn decides under the guest's own mask,
        // which the call owns during each probe, never under the full one installed (Codex
        // review of the R2b-2 design rev3, P2-1).
        let turn = if checks_at_turn && !matches!(resumed, ResumeStatus::Signaled(None)) {
            match turn_signals_with_block(
                guest,
                &mut turn_wait,
                ProbeMaskPolicy::PrivateProbe,
                committed_signals(&resumed),
                rsrc.private_sigchld_decides,
                &mut published,
            )
            .await
            {
                Ok(turn) => Some(turn),
                Err(error) => break Err(error),
            }
        } else {
            None
        };
        // A virtual timerfd this probe may observe is readable on the host
        // exactly when its virtual deadline has passed by this turn
        // (`crate::syscalls::timerfd`); its next deadline restores this
        // poller if it backs off.
        // Publishing may take the scratch stack, which the nonblocking form
        // holds; release it first and convert again after.
        let reconvert =
            maybe_stackguard.is_some() && crate::syscalls::timerfd::may_publish(guest, call.into());
        if reconvert {
            maybe_stackguard = None;
        }
        let probe_deadline = match (
            maybe_timeout.map(|(deadline, _)| deadline),
            pty_gate_deadline,
        ) {
            (Some(timeout), Some(gate)) => Some(timeout.min(gate)),
            (timeout, gate) => timeout.or(gate),
        };
        rsrc.poll_deadline =
            crate::syscalls::timerfd::publish_before_probe(guest, call.into(), probe_deadline)
                .await;
        if reconvert {
            (call, maybe_stackguard) = call0.into_nonblocking(guest).await;
        }
        // A signal ends the call only if it would still block, as Linux
        // checks for a pending signal only when the call must wait: a byte
        // written, or the last writer closed, before the signal is read
        // first. The probe below goes through the record/replay path like
        // every attempt (Codex review of
        // https://github.com/rrnewton/hermit/pull/4198).
        // A call that has transferred nothing ends only for a copy still
        // pending; a part after progress ends for a named wake too
        // (`TurnSignals::ends`, `progress` above).
        // A read that began on an inotify instance that is nonblocking for
        // the guest by now ends at a signal wake with EAGAIN
        // (`interrupted_wait_errno`), which, unlike the restart errno, no
        // backend's restart of a call whose signal it would not deliver
        // undoes. Where the turn does not decide, it decides as a part after
        // progress does: a blocked or ignored signal leaves it waiting, as
        // it leaves Linux's reader asleep.
        let mode_wake_decides_itself = decides_itself
            && began_on
                .as_ref()
                .is_some_and(crate::fd::DetFd::is_nonblocking);
        let signaled = match turn {
            Some(turn) => turn.ends(progress),
            None if gated => false,
            // Continuation parts are scalar reads, whose nonblocking form
            // holds no scratch stack (`network_comm_syscall`), as does every
            // read and readv.
            None if (decides_progress_itself || mode_wake_decides_itself)
                && maybe_stackguard.is_none()
                && matches!(resumed, ResumeStatus::Signaled(_)) =>
            {
                match progress_signal_interrupts(guest, resumed.clone()).await {
                    Ok(interrupts) => interrupts,
                    Err(error) => break Err(error),
                }
            }
            None => matches!(resumed, ResumeStatus::Signaled(_)),
        };
        // A pending real-time timer expiration in the set this wait takes
        // (https://github.com/rrnewton/hermit/issues/4089).
        let pending = pending_real_time_among(guest, consumed).await;
        act_on_pending_real_time(guest, pending, consumed, 0).await;
        // The call's memory as it began, for this attempt and for the reads
        // of it below, and what another thread wrote over it meanwhile, which
        // goes back once the attempt is made.
        let mut displaced = entry_import
            .as_ref()
            .map(|entry| entry.reinstate(&mut guest.memory()));
        // Classify the input the kernel will actually import: sendmsg keeps
        // its entry-time header/control, while sendmmsg reads each attempt.
        // The FD table may have changed during either call's retry wait.
        if Detcore::<T>::passes_descriptors_out_now(guest, call.into()) {
            // Never yield with captured bytes installed over a sibling's
            // writes. Restore those writes before reporting the export,
            // then capture the current displaced view after the new grant.
            if let Err(error) = put_back_entry_import(guest, &entry_import, displaced.take(), false)
            {
                break Err(error);
            }
            let dettid = guest.thread_state().dettid;
            let _ = resource_request(guest, Resources::new(dettid)).await;
            displaced = entry_import
                .as_ref()
                .map(|entry| entry.reinstate(&mut guest.memory()));
        }
        // Each pipe read description this attempt passes over SCM_RIGHTS, as
        // Linux will import its messages and look up their descriptors,
        // loses its SIGALRM status first: the handler read them at entry,
        // and an attempt after a wait may pass others
        // (`Detcore::pipe_reads_an_attempt_passes`). The captured bytes go
        // back around the requests, as above, and the attempt reads again
        // after them, until it passes no description it has not untracked.
        let mut untracking = Ok(());
        loop {
            let ids = Detcore::<T>::pipe_reads_an_attempt_passes(
                guest,
                call.into(),
                &untracked_pipe_reads,
            );
            if ids.is_empty() {
                break;
            }
            untracking = put_back_entry_import(guest, &entry_import, displaced.take(), false);
            if untracking.is_err() {
                break;
            }
            Detcore::<T>::untrack_pipe_statuses(guest, &ids).await;
            untracked_pipe_reads.extend(ids);
            displaced = entry_import
                .as_ref()
                .map(|entry| entry.reinstate(&mut guest.memory()));
        }
        if let Err(error) = untracking {
            break Err(error);
        }
        // A receive whose descriptors Detcore names reads its geometry again
        // right before each attempt: a sibling may have changed it while an
        // earlier attempt waited (`ThreadState::receive_geometry`).
        if guest.thread_state().receive_geometry.is_some() {
            let geometry =
                crate::syscalls::scm_rights::ReceiveGeometry::before(&guest.memory(), &call.into());
            guest.thread_state_mut().receive_geometry = Some(geometry);
        }
        // A send whose `SCM_RIGHTS` descriptors Detcore inspected reads them
        // again right before each attempt: a sibling may have rewritten its
        // messages, or replaced what their descriptor numbers name, since the
        // inspection or while an earlier attempt waited
        // (`ThreadState::send_inspection`). An attempt that would pass other
        // placeholders than those whose copies Detcore counted is refused by
        // name. Boxed: only a send that may pass a placeholder carries it.
        if let Some(inspection) = guest.thread_state().send_inspection.clone()
            && let Some(reason) =
                Box::pin(Detcore::<T>::changed_placeholder_send(guest, &inspection)).await
        {
            tracing::error!("Detcore refuses {}: {reason}", inspection.sysno);
            if let Err(error) = put_back_entry_import(guest, &entry_import, displaced, false) {
                break Err(error);
            }
            let panic_on_unsupported_syscalls = guest.config().panic_on_unsupported_syscalls;
            break refuse_unserviceable_operation_with(
                guest,
                panic_on_unsupported_syscalls,
                inspection.sysno,
                Errno::EOPNOTSUPP,
                Some(&reason),
            )
            .await;
        }
        // A sibling may have replaced the destination descriptor while this
        // attempt waited for its turn. The per-attempt check above
        // (`passes_descriptors_out_now`) rechecks the channel immediately
        // before each send, independently of the mutable control data.

        // An inotify read counts its instance's queue right before each
        // attempt, which runs next in this turn, so that the count it keeps
        // is the one before the attempt that completes
        // (`ThreadState::inotify_queue`). Boxed: only such a read counts.
        if guest.thread_state().inotify_queue.is_some() {
            Box::pin(crate::syscalls::inotify::count_before_attempt(
                guest,
                call.into(),
            ))
            .await;
        }
        // Read actual metadata after reinstatement and all earlier awaits.
        // Observation adds no reads or allocation when buffer logging is off.
        let attempt_observation =
            if guest.config().detlog_io_buffers && crate::io_buffers::observed() {
                EntryImport::capture_observation(&guest.memory(), &call.into())
            } else {
                None
            };
        // A pty read makes this turn's attempts itself
        // (`pty_read_attempt`): its reader lock, then one canonical attempt
        // or a drain to `EAGAIN` or a full count, which the termios rule
        // turns into the call's result or an `EAGAIN` that takes the
        // ordinary would-block path below, signals, deadlines and retry
        // accounting included. Reads hold no scratch stack
        // (`maybe_stackguard` is `None` for them), which the hangup probe
        // needs. Boxed, as the inotify count above is, so the future stays
        // small (`hot_path_futures_stay_small`).
        let pty_outcome = if maybe_stackguard.is_none() && guest.thread_state().pty_read.is_some() {
            Box::pin(pty_read_attempt(
                guest,
                call.into(),
                signaled,
                rsrc.poll_attempt > 0,
            ))
            .await
        } else {
            None
        };
        if let Some((_, Some(deadline))) = pty_outcome {
            // The latest inter-byte bound replaces any older one: a turn that
            // took bytes restarts it, and only the merged probe deadline
            // above takes the earlier of distinct waits.
            pty_gate_deadline = Some(deadline);
            rsrc.poll_deadline = Some(match rsrc.poll_deadline {
                Some(earlier) => earlier.min(deadline),
                None => deadline,
            });
            rsrc.poll_expires = true;
        }
        // Route through the record/replay subtool for internal pipes so each poll (an
        // EAGAIN, or the final data-bearing read) becomes one recorded event that replay
        // reproduces deterministically; otherwise execute the syscall directly.
        let res = if let Some((result, _)) = pty_outcome {
            result
        } else {
            match (subtool, call.into()) {
                // A flock waiting in Detcore's flock model asks the model, not
                // the kernel (`Detcore::flock_wait_attempt`).
                (Some(detcore), Syscall::Flock(flock)) => {
                    let (answer, woke) = detcore.flock_wait_attempt(guest, flock).await;
                    // A retry that blocked again but woke other requests changed
                    // what their own retries find: progress, for the scheduler's
                    // check that only idle pollers remain, as a partial pipe
                    // write is (`Resources::previous_attempt_made_progress`).
                    rsrc.previous_attempt_made_progress = woke;
                    answer
                }
                (Some(detcore), _) => {
                    detcore
                        .record_or_replay_preserving_tool_errors(guest, call)
                        .await
                }
                (None, _) => {
                    // The preceding placeholder inspection can await. Publish
                    // persistent/reference effects at the actual issue cut,
                    // not from the descriptor or ancillary view before it.
                    match crate::reserved_input::before_native_call(guest, call.into()) {
                        Ok(()) => guest.inject_with_retry(call).await.map_err(Error::from),
                        // Keep the normal EntryImport restoration below even
                        // when native issue is refused before it begins.
                        Err(error) => Err(error),
                    }
                }
            }
        };
        if let Err(error) = put_back_entry_import(guest, &entry_import, displaced, res.is_ok()) {
            break Err(error);
        }
        // Under record and replay the attempt is a plain injection, which the
        // signal that woke this call, still pending, stops before it runs
        // (ERESTARTSYS, not run): the call then returns that restart errno,
        // as on main, though a byte, end of file or room may have been ready.
        // Making the attempt again would replace the held signal with any
        // other pending one (https://github.com/rrnewton/reverie/issues/1012),
        // and record and replay could not agree on when it is safe.
        let syscall_result = match res {
            Ok(value) => Ok(value),
            Err(Error::Errno(error)) => Err(error),
            Err(error) => break Err(error),
        };
        // Before the signal check: Linux looks for a pending signal only when
        // the call must wait, and a receive on a socket shut down for reading
        // does not. Record and replay poll a receive here only on a
        // socketpair, through `subtool`; finishing it there would add
        // recorded calls, a new recording format, so they keep polling.
        if subtool.is_none()
            && call.syscall_would_have_blocked(syscall_result)
            && let Some(result) = finish_after_read_shutdown(guest, call).await
        {
            break result;
        }
        // A deadline already passed when the call began ends it here,
        // after its first would-block attempt and before any signal
        // check: Linux with a zero timeo fails at once without looking
        // at signals (`sock_alloc_send_pskb`'s `if (!timeo) goto
        // failure` before its signal check, net/core/sock.c:2951-2956;
        // a datagram receive loops only `while (timeo && ...)`,
        // net/unix/af_unix.c:2611-2615, both at v6.17), so a pending
        // signal neither preempts the expiry result nor is consumed
        // by it. A finite deadline keeps the order below.
        if immediate_expiry
            && call.syscall_would_have_blocked(syscall_result)
            && let Some((_, timeout_result)) = maybe_timeout
        {
            break timeout_result.map_err(|e| e.into());
        }
        // A part after progress that would wait while a signal an earlier
        // part completed with is still pending ends, as Linux's next `->read`
        // does when it finds `signal_pending()` before it sleeps
        // (`CallParts::carried`).
        let carried_ends =
            if progress && !signaled && call.syscall_would_have_blocked(syscall_result) {
                match carried_signal_ends(
                    guest,
                    decides_progress_itself && maybe_stackguard.is_none(),
                    gated,
                )
                .await
                {
                    Ok(ends) => ends,
                    Err(error) => break Err(error),
                }
            } else {
                false
            };
        let signaled = signaled || carried_ends;
        // A signal pending before this attempt's request was published was
        // admitted by no drain (`notify_signal_pending` records only against
        // a filed request). On the route that settles a woken poll itself
        // (`restarts_without_a_handler_through_erestartsys`), read the
        // backend's authoritative sets here, after the readiness probe, at
        // this committed retry boundary. Eligibility to leave the loop is
        // separate from the final EINTR decision below: any pending copy
        // Linux would act on at delivery (caught, or a default action that
        // ends the wait) reaches the guarded settlement, which returns
        // EINTR, restarts through ERESTARTSYS, or refuses by name.
        // Unreadable sets never signal the wait: no EINTR is inferred from
        // an absent state (dh-ng607m R2/R3, seat R1).
        let entry_signaled = if restarts_without_a_handler_through_erestartsys(guest, &call) {
            match guest.signal_sets(guest.tid()) {
                Ok(mut sets) => {
                    // A shared copy claimed for another thread of this
                    // process is not this poller's to take: Linux wakes
                    // the chosen receiver, and consuming its copy here
                    // would run the handler on the wrong thread. Ask
                    // the scheduler which shared bits remain eligible.
                    // The guarded settlement re-reads the sets at the
                    // return, so a copy taken meanwhile is not lost.
                    sets.shared_pending =
                        crate::tool_global::shared_pending_eligible(guest, sets.shared_pending)
                            .await;
                    // The original call, not its timeout=0 nonblocking
                    // form: a finite poll's deadline-keeping restart
                    // defers default stops (seat N3).
                    entry_pending_interrupts(sets, call0.restart_keeps_deadline())
                }
                Err(_) => false,
            }
        } else {
            false
        };
        let signaled = signaled || entry_signaled;
        if signaled && call.syscall_would_have_blocked(syscall_result) {
            let errno = interrupted_wait_errno(began_on.as_ref(), interrupt_errno);
            tracing::trace!(
                "retry_nonblocking_syscall: interrupted by signal while {} would block: {:?}",
                call.display(&guest.memory()),
                errno
            );
            if restarts_without_a_handler_through_erestartsys(guest, &call) {
                // The probe's scratch is not used again: the call ends here.
                drop(maybe_stackguard.take());
                break match woken_poll_errno(guest, resumed.clone()).await {
                    Ok(errno) => Err(errno.into()),
                    Err(error) => Err(error),
                };
            }
            break Err(errno.into());
        }
        // Under the gate the wait ends here, where it would block (as
        // Linux checks for a pending signal only then), for a signal sent
        // before it parked or one whose commit woke it.
        if gated && call.syscall_would_have_blocked(syscall_result) {
            match gated_wait_ends(guest, None) {
                Ok(true) => {
                    break Err(interrupted_wait_errno(began_on.as_ref(), interrupt_errno).into());
                }
                Ok(false) => {}
                Err(error) => break Err(error),
            }
        }
        if call.syscall_would_have_blocked(syscall_result) {
            if let Some(wait) = turn_wait.as_mut() {
                // Both observing time and tracing a retry can yield to the
                // scheduler. Its ptrace signal-target selection must see the
                // guest's mask, not this probe's private all-blocked mask.
                // Only the no-execution setter is safe here: an injected
                // restoration could hide a pending signal in the backend's
                // held slot before another probe. A refusal ends this call
                // before any such yield; final cleanup may still restore it.
                if let Err(error) = wait.release_probe_mask_in_place(guest).await {
                    break Err(error);
                }
                publish_wait_mask(guest, None, &mut published).await;
            }
            rsrc.poll_attempt += 1;
            if let Some((timeout, timeout_result)) = maybe_timeout {
                let new_time = thread_observe_time(guest).await;
                // A host-clock wait ends by Expired (its final attempt runs
                // on that grant), never by the virtual clock; anything else
                // ends by virtual time as today.
                let expired = matches!(resumed, ResumeStatus::Expired);
                if expired || (rsrc.host_deadline.is_none() && new_time >= timeout) {
                    tracing::trace!(
                        "Timing out syscall after #{} retries: {}",
                        rsrc.poll_attempt - 1,
                        call.display(&guest.memory())
                    );
                    break timeout_result.map_err(|e| e.into());
                } else {
                    tracing::trace!(
                        "Retry #{} for syscall due to result {:?}, {} from timeout: {}",
                        rsrc.poll_attempt,
                        syscall_result,
                        timeout - new_time,
                        call.display(&guest.memory())
                    );
                    record_retry_event(guest, call).await;
                }
            } else {
                tracing::trace!(
                    "Retry #{} for syscall due to result {:?}: {}",
                    rsrc.poll_attempt,
                    syscall_result,
                    call.display(&guest.memory())
                );
                record_retry_event(guest, call).await;
            }
        } else {
            // A part of a call run in parts completes: a signal this turn
            // found, which would end a later part, stays pending for the
            // parts after it, as Linux's does (`CallParts::carried`).
            if let Some(carried) = carried_signal(turn, &resumed, gated)
                && let Some(parts) = guest.thread_state_mut().call_parts.as_mut()
            {
                parts.carried = Some(carried);
            }
            let normalized =
                call.normalize_nonblocking_result(syscall_result, rsrc.poll_attempt > 0);
            if normalized != syscall_result {
                guest.thread_state_mut().nonblocking_result_normalized = true;
            }
            let res = normalized.map_err(|e| e.into());
            if res.is_ok() {
                completed_observation = attempt_observation;
            }
            tracing::trace!(
                "retry_nonblocking_syscall: syscall completed after {} retries: {} = {:?}",
                rsrc.poll_attempt,
                call.display(&guest.memory()),
                res
            );
            break res;
        }
    };
    let entry_import =
        EntryImport::with_observation(entry_import, call0.into(), completed_observation);
    keep_entry_view(guest, entry_import);

    // The single exit: the guest's mask goes back before the result is
    // returned. A mask `block_in_place` installed goes back through
    // `Guest::set_blocked_signals`, with no scratch memory, and only a
    // refusal falls back to an injected restoration (`KernelSignalWait::restore`).
    // A mask that cannot be put back ends the run before the guest resumes.
    match turn_wait {
        Some(mut wait) if wait.effective_mask().is_some() => {
            let restored = wait.restore(guest, None).await;
            publish_wait_mask(guest, None, &mut published).await;
            match result_after_restore(restored, result) {
                Ok(result) => refuse_held_signal_loss(guest, call0.number(), result).await,
                Err(error) => Err(error),
            }
        }
        _ => result,
    }
}

/// Ends a polled blocking receive as Linux does once its socket's read side is
/// shut down.
///
/// Detcore polls a blocking receive on a physically nonblocking socket with
/// nonblocking attempts (`retry_nonblocking_syscall`). On a datagram socket
/// whose read side is shut down, Linux's blocking receive does not wait: with
/// nothing queued it returns 0 at once (`__skb_wait_for_more_packets`). The
/// nonblocking attempt fails with `EAGAIN` instead, every time, so the polled
/// receive never ended, and a thread that shut a reader's socket down and then
/// joined the reader waited forever.
///
/// After an attempt that would block on a socket whose read side a guest shut
/// down (`DetFd::read_shutdown_requested`), this asks the kernel whether it is
/// still shut (`read_side_shut_down`): a TCP disconnect opens it again. If it
/// is, the blocking call cannot wait, so this runs the guest's call once with
/// `O_NONBLOCK` cleared, then sets the flag back, and returns what Linux
/// returned, with the address lengths it wrote. `None` for any other call or
/// socket, or while the read side is open: the attempt's `EAGAIN` stands and
/// the poll goes on, with no extra call.
async fn finish_after_read_shutdown<T, G, C>(guest: &mut G, call: C) -> Option<Result<i64, Error>>
where
    C: NonblockableSyscall + Into<Syscall>,
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    let fd = get_fd(call.into()).filter(|_| call.ends_at_read_shutdown())?;
    let shut_down_by_guest = guest.thread_state().with_detfd(fd, |detfd| {
        matches!(detfd.ty(), FdType::Socket) && detfd.read_shutdown_requested()
    });
    if shut_down_by_guest != Ok(true) || !read_side_shut_down(guest, fd).await {
        return None;
    }
    let fcntl = |cmd| syscalls::Fcntl::new().with_fd(fd).with_cmd(cmd);
    // Nothing has changed if either of these fails: the attempt's EAGAIN stands.
    let flags = match guest.inject_with_retry(fcntl(FcntlCmd::F_GETFL)).await {
        Ok(flags) => flags as libc::c_int,
        Err(errno) => {
            tracing::warn!("socket {fd}: F_GETFL before a read-shutdown receive failed: {errno}");
            return None;
        }
    };
    let blocking = fcntl(FcntlCmd::F_SETFL(flags & !libc::O_NONBLOCK));
    if let Err(errno) = guest.inject_with_retry(blocking).await {
        tracing::warn!(
            "socket {fd}: clearing O_NONBLOCK for a read-shutdown receive failed: {errno}"
        );
        return None;
    }
    let result = guest.inject_with_retry(call).await.map_err(Error::from);
    // Every later attempt on this description assumes it is nonblocking; one
    // that blocked would hold the turn forever.
    if let Err(errno) = guest
        .inject_with_retry(fcntl(FcntlCmd::F_SETFL(flags)))
        .await
    {
        panic!("socket {fd}: restoring O_NONBLOCK after a read-shutdown receive failed: {errno}");
    }
    tracing::trace!(
        "retry_nonblocking_syscall: {} ran blocking after a read shutdown: {:?}",
        call.display(&guest.memory()),
        result
    );
    Some(result)
}

/// Whether the kernel reports `fd`'s read side shut down: `POLLRDHUP` from a
/// `poll` with a zero timeout, which Linux sets exactly when the socket's
/// `RCV_SHUTDOWN` is set (`datagram_poll`, `unix_dgram_poll`, `tcp_poll`).
async fn read_side_shut_down<T, G>(guest: &mut G, fd: i32) -> bool
where
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    let mut stack = guest.stack().await;
    let pollfd: AddrMut<libc::pollfd> = stack.reserve();
    // aarch64 has ppoll alone: its zero timeout is a zero timespec on
    // the same stack (x86_64 keeps the poll probe below).
    #[cfg(target_arch = "aarch64")]
    let timeout = stack.push(Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    });
    let Ok(_guard) = stack.commit() else {
        return false;
    };
    #[cfg(target_arch = "x86_64")]
    let probe = syscalls::Poll::new()
        .with_fds(Some(pollfd.cast()))
        .with_nfds(1)
        .with_timeout(0);
    #[cfg(target_arch = "aarch64")]
    let probe = syscalls::Ppoll::new()
        .with_fds(Some(pollfd.cast()))
        .with_nfds(1)
        // SAFETY: `timeout` points to exclusively owned stack storage
        // kept alive by `_guard` for the injection below.
        .with_timeout(Some(unsafe { timeout.into_mut() }));
    let request = libc::pollfd {
        fd,
        events: libc::POLLRDHUP,
        revents: 0,
    };
    guest.memory().write_plain(pollfd, &request).is_ok()
        && guest.inject_with_retry(probe).await == Ok(1)
        && guest
            .memory()
            .read_plain(pollfd)
            .is_ok_and(|polled| polled.revents & libc::POLLRDHUP != 0)
}

/// Put back what another thread wrote over a call's memory as it began
/// (`EntryImport::put_back`), after an attempt that `completed` or not. The
/// bytes were written once already, and no guest thread has run since, so a
/// failure is Detcore's own and ends the call rather than leave the guest's
/// memory as the call began.
fn put_back_entry_import<T, G>(
    guest: &mut G,
    entry_import: &Option<Box<EntryImport>>,
    displaced: Option<Displaced>,
    completed: bool,
) -> Result<(), Error>
where
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    let (Some(entry), Some(displaced)) = (entry_import, displaced) else {
        return Ok(());
    };
    if displaced.is_empty() {
        return Ok(());
    }
    entry
        .put_back(&mut guest.memory(), displaced, completed)
        .map_err(|errno| {
            tracing::error!(
                "Detcore could not put back the guest's rewrite of a vectored call's memory: {errno}"
            );
            Error::from(errno)
        })
}

/// Keep a call's memory as it began (`EntryImport`) for the observers that
/// read the call's arguments after it returns (`ThreadState::entry_import`),
/// when another thread has rewritten it since; otherwise those arguments are
/// still the ones the call moved its bytes through.
fn keep_entry_view<T, G>(guest: &mut G, entry_import: Option<Box<EntryImport>>)
where
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    let view =
        entry_import.filter(|entry| entry.has_observation() || entry.differs(&guest.memory()));
    guest.thread_state_mut().entry_import = view;
}

/// Retry a blocking wait on a backend that decides signal interruption from the
/// kernel's signal state (`supports_blocked_wait_signal_interruption`).
///
/// A wait ends early only for a signal that would end it natively: one the guest
/// does not block and that is caught, or whose default action terminates or stops
/// the process (https://github.com/rrnewton/hermit/issues/3146). Blocked,
/// ignored, and default-ignored signals do not end it, and neither does a default
/// job-control stop when Linux's restart of the call keeps its deadline
/// (`NonblockableSyscall::restart_keeps_deadline`). Such a signal that stops one
/// of the wait's injections is absorbed, and the wait runs on. A stop that
/// `KernelSignalWait::inject_absorbing` cannot absorb ends the wait with a
/// transparent restart when the backend holds nothing whose loss matters, and
/// otherwise with a [`HeldSignalRefusal`], which `refuse_held_signal_loss`
/// turns into the unsupported-operation refusal once the guest's mask is back.
///
/// The first probe runs under the guest's own mask, and before the first check
/// for a pending signal (`KernelSignalWait::inject_first_probe`): Linux reports a
/// descriptor that is ready when the call begins, a queued event, and an
/// argument error before it looks at pending signals, so the probe's result
/// stands whenever the signal arrived. If it would block, every blockable signal
/// is blocked for the rest of the wait, so later probes cannot be stopped by one
/// and every signal that arrives stays pending in the kernel, where `/proc`
/// reports it. Each turn classifies the pending set against the guest's mask and
/// dispositions, and an interrupting signal ends the wait with the call's restart
/// errno (see `KernelSignalWait::interrupted_with_state`). The guest's mask is
/// restored before returning, so the signal is delivered as the call returns.
/// The signals a scheduler resume names (`ResumeStatus::Signaled`): signals the
/// scheduler committed to the thread at that point.
fn committed_signals(resumed: &ResumeStatus) -> KernelSigset {
    match resumed {
        ResumeStatus::Signaled(Some(signals)) => signals.iter().fold(0, |set, signal| {
            set | kernel_sigset_bit(signal.0 as libc::c_int)
        }),
        _ => 0,
    }
}

/// What a restartable internal IO poll or a parked pipe write finds at a turn,
/// read from the thread's own state before the turn's first injection, while it
/// is still stopped at its request: every signal sent since is still in the
/// kernel's pending set, and none is yet in the backend's held slot. A copy
/// the turn's own injections later absorb is counted here
/// (<https://github.com/rrnewton/hermit/issues/4273>, R2b-1 rules 2-4).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct TurnSignals {
    /// The signals the turn's answer names (`committed_signals`) that the
    /// call's mask leaves unblocked: a kept send's wake, which Linux's
    /// `TIF_SIGPENDING` keeps in force until the call returns, whatever a later
    /// flush does. For `writev`, which the drain never filters, a real-time
    /// signal, outside the record of copies discarded at send, counts only if
    /// its disposition delivers it now (`NamedRealTime::ByDisposition`); for
    /// the generic poll and the scalar writer the drain's own disposition test
    /// has already decided it, at the wake (R2b-1 rules 1 and 2).
    named: KernelSigset,
    /// The kept copies pending now that would end the call: unblocked under the
    /// call's mask, caught or acting by default, not held (`SIGCHLD` and the
    /// host-timed signals, except one the scheduler committed:
    /// `futex_wait_held_after_wake`), and not discarded at send
    /// (`threads::without_discarded`).
    pending: KernelSigset,
}

impl TurnSignals {
    /// Whether a call that would wait now ends. After progress (`progress`),
    /// Linux returns the bytes transferred on any wake, so a named wake or a
    /// pending copy ends the call. With none, Linux returns `-ERESTARTSYS`,
    /// which delivers a pending copy or restarts invisibly, so only a pending
    /// copy ends it; otherwise the call keeps polling, which the guest cannot
    /// tell from that restart (R2b-1 rule 3).
    fn ends(&self, progress: bool) -> bool {
        self.pending != 0 || (progress && self.named != 0)
    }
}

/// [`TurnSignals`] for a call whose mask is `mask` (the kernel's, by default:
/// the generic poll and the scalar writer install none) and to which the
/// scheduler committed `committed` at this wake (`committed_signals`; none
/// before a turnless first attempt). A thread that is gone ends the call with
/// `ERESTARTNOINTR`, which nothing observes, and a live one whose state cannot
/// be read ends the run (`read_wait_signal_state`).
async fn read_turn_signals<T, G>(
    guest: &mut G,
    mask: Option<KernelSigset>,
    committed: KernelSigset,
    real_time: NamedRealTime,
) -> Result<TurnSignals, Error>
where
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    Ok(
        read_turn_signals_and_state(guest, mask, committed, real_time)
            .await?
            .0,
    )
}

/// `read_turn_signals`, also returning the thread's signal state that the
/// turn read.
async fn read_turn_signals_and_state<T, G>(
    guest: &mut G,
    mask: Option<KernelSigset>,
    committed: KernelSigset,
    real_time: NamedRealTime,
) -> Result<(TurnSignals, KernelSignalState), Error>
where
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    let state = crate::syscalls::read_guest_group_wait_signal_state(guest)?;
    let mask = mask.unwrap_or(state.blocked);
    let host_timed = host_timed_signals(guest).await;
    Ok((
        turn_signals_from_state(guest, &state, mask, host_timed, committed, real_time, 0).await,
        state,
    ))
}

/// [`TurnSignals`] from the thread's state `state` read in this turn, with the
/// record of copies Linux discarded at send applied
/// (`threads::without_discarded`); `private` as for
/// `turn_signals_before_discard`.
async fn turn_signals_from_state<T, G>(
    guest: &mut G,
    state: &KernelSignalState,
    mask: KernelSigset,
    host_timed: KernelSigset,
    committed: KernelSigset,
    real_time: NamedRealTime,
    private: KernelSigset,
) -> TurnSignals
where
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    let before =
        turn_signals_before_discard(state, mask, host_timed, committed, real_time, private);
    let pending =
        crate::syscalls::threads::without_discarded(guest, state, before.pending, committed).await;
    TurnSignals { pending, ..before }
}

/// Which private mask a turn may install. The scalar writer retains its
/// existing pending-only policy after its first guest attempt. A generic
/// read probe needs protection even when its preceding snapshot was empty.
#[derive(Clone, Copy)]
enum ProbeMaskPolicy {
    Guest,
    PendingSignals,
    PrivateProbe,
}

/// A restartable poll's turn on a pipe or a socket that decides at its turn:
/// read the thread's signal state before the turn's first injection, block
/// every blockable signal in place according to `mask_policy`
/// (`KernelSignalWait::block_in_place`, stage 2 of
/// https://github.com/rrnewton/hermit/issues/4273), then decide the turn's
/// signals under the guest's own mask, which the call owns once it blocks.
/// `PrivateProbe` also protects an empty snapshot: a signal arriving after it
/// stays in the kernel's queue for the next turn, rather than being held by
/// a private injection and hidden from subsequent pending-state reads.
///
/// A `SIGCHLD` a guest sent the thread, which the schedule recorded in its
/// private queue, ends the call where `private_decides`
/// (`Resources::private_sigchld_decides`), as on Linux (stage 3): it is
/// admitted only while the block holds (`saved_mask`), so no injection of
/// this turn can take it into the backend's single held slot, and only if
/// the read found it in the thread's own queue, from which only this stopped
/// thread can take it. Nothing runs between the read and the block. The
/// host-timed signals and the record come in one round trip, before any
/// injection (`host_timed_and_private_sigchld`).
async fn turn_signals_with_block<T, G>(
    guest: &mut G,
    wait: &mut Option<KernelSignalWait>,
    mask_policy: ProbeMaskPolicy,
    committed: KernelSigset,
    private_decides: bool,
    published: &mut PublishedWaitMask,
) -> Result<TurnSignals, Error>
where
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    let mask = wait.as_ref().and_then(KernelSignalWait::effective_mask);
    let state = crate::syscalls::read_guest_group_wait_signal_state(guest)?;
    let (host_timed, recorded) = crate::tool_global::host_timed_and_private_sigchld(guest).await;
    let mut private = 0;
    if let Some(wait) = wait.as_mut() {
        // Block before the publication and the probe, so neither can be
        // stopped by a blockable signal, and every pending one stays in the
        // kernel's queue until the guest resumes.
        let needs_protection = match mask_policy {
            ProbeMaskPolicy::Guest => false,
            ProbeMaskPolicy::PendingSignals => {
                state.pending & !state.blocked & blocked_signal_mask() != 0
            }
            ProbeMaskPolicy::PrivateProbe => true,
        };
        if needs_protection && wait.needs_block() && wait.block_in_place(guest, host_timed).await? {
            publish_wait_mask(guest, wait.effective_mask(), published).await;
        }
        if private_decides
            && wait.saved_mask.is_some()
            && state.thread_pending & kernel_sigset_bit(libc::SIGCHLD) != 0
        {
            private = recorded;
        }
    }
    let mask = mask.unwrap_or(state.blocked);
    Ok(turn_signals_from_state(
        guest,
        &state,
        mask,
        host_timed,
        committed,
        NamedRealTime::Woken,
        private,
    )
    .await)
}

/// [`TurnSignals`] from the thread's state (`state`), the call's mask (`mask`),
/// the host-timed signals (`host_timed`) and the scheduler's commitment
/// (`committed`), before the record of copies Linux discarded at send is
/// applied to `pending` (`threads::without_discarded`). The hold leaves out
/// `SIGCHLD` and every host-timed signal, except a signal the scheduler
/// committed that no host-timed source can post (`futex_wait_held_after_wake`),
/// and a recorded private `SIGCHLD` the turn admits (`private`).
fn turn_signals_before_discard(
    state: &KernelSignalState,
    mask: KernelSigset,
    host_timed: KernelSigset,
    committed: KernelSigset,
    real_time: NamedRealTime,
    private: KernelSigset,
) -> TurnSignals {
    use crate::scheduler::discarded_at_send::STANDARD_SIGNALS;
    // A `SIGCHLD` a guest sent this thread, which the schedule recorded in its
    // private queue, is not held where the turn admits it (`private`,
    // `turn_signals_with_block`).
    let held =
        crate::syscalls::threads::futex_wait_held_after_wake(host_timed, committed) & !private;
    let pending = state.pending_interrupting(mask, false) & !held;
    let counted = match real_time {
        NamedRealTime::Woken => !0,
        NamedRealTime::ByDisposition => {
            STANDARD_SIGNALS | (state.interrupting(mask) & !STANDARD_SIGNALS)
        }
    };
    let named = committed & !mask & counted;
    TurnSignals { named, pending }
}

/// How a turn counts a real-time signal its answer names
/// ([`TurnSignals::named`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NamedRealTime {
    /// As any named signal: the drain woke the call only for one whose
    /// disposition delivered it then, and Linux's wake stands after a later
    /// flush (the generic poll and the scalar writer).
    Woken,
    /// Only if its disposition delivers it now: the drain never filters
    /// `writev` (R2b-1 rule 2).
    ByDisposition,
}

/// Whether a poll or a parked pipe write decides interruption at its own turn
/// (`signals_interrupting_poll`): where the record of copies Linux discarded
/// at send is kept (`discarded_at_send::records`, ptrace with sequentialized
/// threads), the thread's state can be read (`task`, its
/// `Resources::signal_state_task`, which needs guest thread IDs that name host
/// tasks), and the pending sets that state holds are the kernel's own
/// (`kernel_signal_state_is_guests`), so a process-directed copy pending there
/// reaches the poller as Linux delivers it. Elsewhere the earlier decision
/// stands: on KVM the backend restarts the call unless it would deliver a
/// signal, and its polled-read observation (`Guest::polled_read_signal_site`)
/// takes a caught signal before the turn, where a `/proc` read could not see
/// it (the Claude re-check of the R2b-1 design, R4-4). KVM keeps the record
/// since SIGSHARE S3b, but its shared queue is not delivered by a kernel: a
/// copy goes to the thread the tool reserves a delivery permit for, so a
/// poller's turn that took any shared copy would take one the tool did not
/// choose (a POSIX timer's SIGUSR1 that Linux leaves to a `sigtimedwait`
/// waiter: `posix-sigwait` in `process_signal_target.c`).
fn decides_interruption_at_turn<T, G>(guest: &G, task: Option<(i32, i32)>) -> bool
where
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    task.is_some() && turn_decides_interruption(guest.config())
}

/// The configuration half of [`decides_interruption_at_turn`].
fn turn_decides_interruption(cfg: &crate::config::Config) -> bool {
    crate::scheduler::discarded_at_send::records(cfg) && cfg.backend.kernel_signal_state_is_guests
}

/// Install the private mask of a pipe `writev` that decides at its turn
/// (`decides_interruption_at_turn`) and goes on polling after its first
/// attempt, through `wait` (`KernelSignalWait::block`, scratch `cell`), and
/// publish the guest's own mask to the scheduler while it is installed
/// (`set_saved_guest_sigmask`). Returns the guest's own mask. A signal that
/// stops the installation is held as `inject_absorbing` holds one, a
/// host-timed one and a copy Linux discarded at send included
/// (`hold_until_return`), and one that would replace a
/// held signal whose loss matters ends the call: with the restart errno, as
/// `Error::Errno`, when the held one would end it natively, and otherwise with
/// a [`HeldSignalRefusal`], which the caller turns into the refusal once the
/// guest's mask is back (`refuse_held_signal_loss`; R2b-1 rule 5). A mask that
/// cannot be installed ends the call with `EFAULT`, as a failed
/// scratch-stack commit does.
async fn install_turn_mask<T, G>(
    guest: &mut G,
    wait: &mut KernelSignalWait,
    cell: AddrMut<'_, KernelSigset>,
) -> Result<KernelSigset, Error>
where
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    // A copy Linux discarded at send that the kernel still holds (a traced
    // task's copy is queued whatever its disposition) is left out of the
    // turn's `pending` (`without_discarded`), so it must not end the call
    // here either: it is held until the call returns, where it is delivered
    // late (https://github.com/rrnewton/hermit/issues/3995), as the turn
    // decided (the Claude re-check of R2b-1, N1).
    let state = crate::syscalls::read_guest_group_wait_signal_state(guest)?;
    let kept = crate::syscalls::threads::without_discarded(guest, &state, state.pending, 0).await;
    wait.hold_until_return(host_timed_signals(guest).await | (state.pending & !kept));
    wait.block(guest, Some(cell)).await?;
    let Some(mask) = wait.effective_mask() else {
        return Err(Errno::EFAULT.into());
    };
    crate::tool_global::begin_wait_mask(guest, Some(mask)).await;
    Ok(mask)
}

/// A5 step 3c.1c (design 16.11, D50): under the in-guest delivery gate, the
/// guest mask a wait under the thread's own mask decides by, in the thread's
/// own turn: the mask it publishes at its requests
/// (`tool_global::publish_request_guest_mask`), or, when it publishes none,
/// `fallback`, which is the kernel's `SigBlk` unless the caller knows the
/// guest's mask better. No backend records the guest's mask apart from the
/// kernel's before step 3c.1e, and step 3c.1b's readers take `SigBlk` then
/// too.
pub(crate) fn gated_own_mask<T, G>(guest: &G, fallback: KernelSigset) -> KernelSigset
where
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    let own = Resources::new(guest.thread_state().dettid);
    crate::tool_global::publish_request_guest_mask(guest, &own).unwrap_or(fallback)
}

/// A5 step 3c.1c (design 16.11, D50): under the in-guest delivery gate, what
/// ends this thread's wait now, read in its own turn from its `/proc` status
/// and its own published mask ([`gated_own_mask`], with `fallback` for
/// `SigBlk` when the caller knows the guest's own mask better). `None` when no
/// signal is deliverable, and always with the gate off. A state that cannot be
/// read is handled as a wait's first read is (`read_thread_wait_signal_state`):
/// a thread that no longer exists ends the call with `ERESTARTNOINTR`, and
/// otherwise the run ends with a diagnostic.
pub(crate) fn gated_wait_end<T, G>(
    guest: &G,
    fallback: Option<KernelSigset>,
) -> Result<Option<crate::wait_signal_end::WaitSignalEnd>, Error>
where
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    gated_wait_end_with_virtual(guest, fallback, 0)
}

/// [`gated_wait_end`] with `virtual_caught`, caught signals the scheduler
/// knows are pending on the process's shared queue with no physical copy
/// (signal phase 1's virtual SIGALRM;
/// `wait_signal_end::wait_end_with_virtual`).
pub(crate) fn gated_wait_end_with_virtual<T, G>(
    guest: &G,
    fallback: Option<KernelSigset>,
    virtual_caught: KernelSigset,
) -> Result<Option<crate::wait_signal_end::WaitSignalEnd>, Error>
where
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    if !guest.config().in_guest_signal_delivery {
        return Ok(None);
    }
    let state = crate::syscalls::read_guest_wait_signal_state(guest)?;
    let mask = gated_own_mask(guest, fallback.unwrap_or(state.blocked));
    Ok(crate::wait_signal_end::wait_end_with_virtual(
        &state,
        mask,
        guest.config().in_guest_reserved_signals,
        virtual_caught,
    ))
}

/// [`gated_wait_end`], recording a found end as the current call's D40 flag
/// (`ThreadState::wait_signal_end`) for the restart checkpoint. Returns
/// whether a signal ends the wait.
pub(crate) fn gated_wait_ends<T, G>(
    guest: &mut G,
    fallback: Option<KernelSigset>,
) -> Result<bool, Error>
where
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    let end = gated_wait_end(guest, fallback)?;
    if let Some(end) = end {
        tracing::info!(
            "[dtid {}] under the in-guest delivery gate, {:?} ends the wait",
            guest.thread_state().dettid,
            end
        );
        guest.thread_state_mut().wait_signal_end = Some(end);
    }
    Ok(end.is_some())
}

/// A5 step 3c.1c, design D41 (amending 16.26), with IR-5 and IR-14: under the
/// in-guest delivery gate, a default-fatal signal already deliverable when a
/// kernel-run call begins (`ResourceID::is_kernel_run_blocking`: a background
/// external call, `rt_sigsuspend`, `vfork`) is one Linux would have delivered
/// before the call, ending the process. So the call is not run: its handler
/// calls this as its first statement, before any guest-visible effect, and
/// returns the error this gives, `ERESTARTNOINTR` with the D40 flag `Fatal`
/// recorded, which the restart checkpoint turns into `-EINTR` (the death path
/// of step 3c.1e follows at the return). A `BehindCaught` end (a caught
/// signal first, and a later delivery in the same loop that could end the
/// process) means the call is not run either: the flag is recorded as it is,
/// and the checkpoint resolves it. `Fatal` gives `-EINTR`. `Caught` (the
/// handlers' masks hold the default-fatal signal, or no reset instance is
/// reached) would need the handler run and then the call restarted, which
/// 3c.1 cannot do, so the checkpoint refuses it by name
/// (HERMIT_RESTART_AFTER_HANDLER, fail closed); in that schedule Linux runs
/// the handler and, unless it changes the default-fatal signal's disposition
/// or mask, ends the process at its `rt_sigreturn`, before the call is made
/// again. Only a single caught signal at entry, or none, keeps today's path
/// (`None`): the call runs. With the gate off, `None`.
pub(crate) fn kernel_run_entry_refusal<T, G>(guest: &mut G) -> Result<Option<Error>, Error>
where
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    match gated_wait_end(guest, None)? {
        Some(
            end @ (crate::wait_signal_end::WaitSignalEnd::Fatal(_)
            | crate::wait_signal_end::WaitSignalEnd::BehindCaught(_)),
        ) => {
            tracing::info!(
                "[dtid {}] under the in-guest delivery gate, {:?} is deliverable at a kernel-run \
                 call's entry: the call is not run",
                guest.thread_state().dettid,
                end
            );
            guest.thread_state_mut().wait_signal_end = Some(end);
            Ok(Some(Errno::ERESTARTNOINTR.into()))
        }
        _ => Ok(None),
    }
}

/// The most instances [`remove_ignored_signals`] dequeues in one call before
/// it gives up: far more than a thread's queues can hold, which
/// `RLIMIT_SIGPENDING` bounds for real-time signals and one per queue bounds
/// for standard ones; reached, the removal fails closed.
const MAX_IGNORED_REMOVALS: usize = 1 << 16;

/// A5 step 3c.1d, design D37: remove the pending instances of `set` (ignored
/// signals Linux would not hold, `ignored_signals::removable`) from the
/// calling thread's queues, in its own turn, by repeated trusted zero-timeout
/// `rt_sigtimedwait` calls until `EAGAIN`. Each call dequeues one instance,
/// the thread's private queue first and then the shared one
/// (`dequeue_signal`, kernel/signal.c:626-639 at v6.12), and with a zero
/// timeout it never sleeps: no instance left gives `-EAGAIN`
/// (`do_sigtimedwait`, :3629-3676). SIGKILL and SIGSTOP are never in `set`
/// (they are never ignored), and the kernel drops them from it anyway
/// (:3648). Nothing is injected for an empty set. An error other than
/// `EAGAIN`, more instances than any queue can hold, or no scratch stack for
/// the call's two cells is Hermit's own failure (`Error::Tool`), never an
/// errno the guest's call could see.
pub(crate) async fn remove_ignored_signals<T, G>(guest: &mut G, set: u64) -> Result<(), Error>
where
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    remove_pending_ignored(guest, set, IgnoredRemoval::NotHeldByLinux).await
}

/// [`remove_ignored_signals`] for the ignored signals a masked wait's
/// temporary mask lets in, pending under the thread's own mask, which Linux
/// discards as the call returns (`get_signal`, kernel/signal.c), on a
/// backend that runs the call itself and cannot discard them inside it
/// (`Detcore::settle_masked_ppoll_enosys`). The same removal, with its own
/// log line.
pub(crate) async fn remove_signals_discarded_under_a_temporary_mask<T, G>(
    guest: &mut G,
    set: u64,
) -> Result<(), Error>
where
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    remove_pending_ignored(guest, set, IgnoredRemoval::LetInByTemporaryMask).await
}

/// [`remove_signals_discarded_under_a_temporary_mask`] in two cells a caller
/// that holds the scratch stack reserved itself: `set_cell`, into which `set`
/// is written, and `timeout`, which is zeroed. The caller writes back what
/// they held.
pub(crate) async fn remove_signals_discarded_under_a_temporary_mask_in<T, G>(
    guest: &mut G,
    set: u64,
    set_cell: usize,
    timeout: AddrMut<'_, Timespec>,
) -> Result<(), Error>
where
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    if set == 0 {
        return Ok(());
    }
    let cell = AddrMut::<u64>::from_raw(set_cell).ok_or_else(|| {
        Error::Tool(anyhow::anyhow!(
            "removing ignored signals {set:#x}: no cell for the set"
        ))
    })?;
    guest.memory().write_value(cell, &set)?;
    guest.memory().write_value(
        timeout,
        &Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        },
    )?;
    remove_pending_ignored_in(
        guest,
        set,
        cell.cast::<libc::sigset_t>(),
        timeout.into(),
        IgnoredRemoval::LetInByTemporaryMask,
    )
    .await
}

/// Why [`remove_pending_ignored`] removes ignored signals, which its log line
/// names.
#[derive(Clone, Copy)]
enum IgnoredRemoval {
    /// D37: ones Linux would not hold, under the in-guest delivery gate.
    NotHeldByLinux,
    /// Ones a temporary mask lets in, which Linux discards as the call returns.
    LetInByTemporaryMask,
}

/// The removal of [`remove_ignored_signals`], logged for `why`, in two cells
/// of its own.
async fn remove_pending_ignored<T, G>(
    guest: &mut G,
    set: u64,
    why: IgnoredRemoval,
) -> Result<(), Error>
where
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    if set == 0 {
        return Ok(());
    }
    let mut stack = guest.stack().await;
    let set_cell = stack.push(set);
    let timeout = stack.push(Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    });
    // A stack with no room for the two cells is Hermit's own failure too, never
    // an EFAULT of the guest's call (round-3 ruling 4).
    let _stack_guard = stack.commit().map_err(|errno| {
        Error::Tool(anyhow::anyhow!(
            "removing ignored signals {set:#x}: no scratch stack for the trusted \
             rt_sigtimedwait ({errno})"
        ))
    })?;
    // SAFETY: the kernel only reads the set; Reverie types the argument as
    // mutable.
    let set_cell = unsafe { set_cell.cast::<libc::sigset_t>().into_mut() };
    remove_pending_ignored_in(guest, set, set_cell, timeout, why).await
}

/// The removal of [`remove_ignored_signals`]: trusted zero-timeout
/// `rt_sigtimedwait` calls for `set`, held in `set_cell`, with the zero
/// timeout in `timeout`, until `EAGAIN`.
async fn remove_pending_ignored_in<T, G>(
    guest: &mut G,
    set: u64,
    set_cell: AddrMut<'_, libc::sigset_t>,
    timeout: Addr<'_, Timespec>,
    why: IgnoredRemoval,
) -> Result<(), Error>
where
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    for _ in 0..MAX_IGNORED_REMOVALS {
        let taken = guest
            .inject(
                syscalls::RtSigtimedwait::new()
                    .with_set(Some(set_cell))
                    .with_info(None)
                    .with_timeout(Some(timeout))
                    .with_sigsetsize(KERNEL_SIGSET_SIZE),
            )
            .await;
        match (taken, why) {
            (Ok(signal), IgnoredRemoval::NotHeldByLinux) => tracing::info!(
                "[dtid {}] under the in-guest delivery gate, removed ignored signal {} that Linux \
                 would not hold (D37)",
                guest.thread_state().dettid,
                signal
            ),
            (Ok(signal), IgnoredRemoval::LetInByTemporaryMask) => tracing::info!(
                "[dtid {}] removed ignored signal {} that a temporary mask lets in, which Linux \
                 discards as the call returns",
                guest.thread_state().dettid,
                signal
            ),
            (Err(Errno::EAGAIN), _) => return Ok(()),
            // Hermit's own failure, never the guest's result: the guest's call
            // (rt_sigaction, rt_sigsuspend, a masked wait) cannot return it.
            (Err(errno), _) => {
                return Err(Error::Tool(anyhow::anyhow!(
                    "removing ignored signals {set:#x}: the trusted rt_sigtimedwait failed with \
                     {errno}"
                )));
            }
        }
    }
    Err(Error::Tool(anyhow::anyhow!(
        "removing ignored signals {set:#x} dequeued {MAX_IGNORED_REMOVALS} instances without \
         emptying the queues"
    )))
}

/// Which of a thread's two queues [`remove_ignored_from_queue`] empties of a
/// signal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OneQueue {
    /// The thread's private queue (`SigPnd`).
    Private,
    /// Its thread group's shared queue (`ShdPnd`).
    Shared,
}

/// A5 step 3c.1e A, D37's R2 per queue: remove every pending instance of the
/// ignored signal `signal` from `queue` only, leaving the other queue's
/// instances as they are, in the thread's own turn. `rt_sigtimedwait`
/// dequeues the private queue first (`dequeue_signal`, kernel/signal.c:
/// 626-639 at v6.12), so:
///
/// - `Private`: one trusted zero-timeout `rt_sigtimedwait` per instance, for
///   as long as the thread's `/proc` status shows `signal` in `SigPnd`.
/// - `Shared`: the private instances are dequeued first, each with its
///   siginfo, then the shared ones until `EAGAIN`, then the private ones are
///   queued again, in their order, with their own siginfo, by
///   `rt_tgsigqueueinfo` to the thread itself (`do_rt_tgsigqueueinfo` lets a
///   thread queue any siginfo to itself, kernel/signal.c:4112-4114; the
///   signal is blocked by the kernel's mask then, the guest's own mask, which
///   blocks it since Linux kept it, or the in-guest runtime's, so it is
///   queued and not discarded, `sig_ignored`, :104-120).
///
/// Nothing is injected when `signal` is not pending in `queue`. A failed
/// injection, more instances than any queue holds, or no scratch stack is
/// Hermit's own failure (`Error::Tool`), never an errno of the guest's call.
pub(crate) async fn remove_ignored_from_queue<T, G>(
    guest: &mut G,
    signal: i32,
    queue: OneQueue,
) -> Result<(), Error>
where
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    let bit = crate::syscalls::kernel_sigset_bit(signal);
    let failed = |what: &str| {
        Error::Tool(anyhow::anyhow!(
            "removing ignored signal {signal} from the {queue:?} queue: {what}"
        ))
    };
    let state = crate::syscalls::read_guest_wait_signal_state(guest)?;
    let in_queue = match queue {
        OneQueue::Private => state.thread_pending,
        OneQueue::Shared => state.shared_pending,
    };
    if in_queue & bit == 0 {
        return Ok(());
    }
    let mut stack = guest.stack().await;
    let set_cell = stack.push(bit);
    let timeout = stack.push(Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    });
    // A siginfo cell, kept as bytes: `siginfo_t` holds raw pointers, so an
    // address typed by it could not live across an await.
    let info = stack.reserve::<[u8; 128]>();
    let _stack_guard = stack
        .commit()
        .map_err(|errno| failed(&format!("no scratch stack ({errno})")))?;
    // SAFETY: the kernel only reads the set; Reverie types it as mutable.
    let set_cell = unsafe { set_cell.cast::<libc::sigset_t>().into_mut() };
    let dequeue = move |with_info: bool| {
        syscalls::RtSigtimedwait::new()
            .with_set(Some(set_cell))
            .with_info(with_info.then(|| info.cast()))
            .with_timeout(Some(timeout))
            .with_sigsetsize(KERNEL_SIGSET_SIZE)
    };
    // The private instances, dequeued one at a time while `SigPnd` shows
    // them; their siginfo is kept to queue them again for `Shared`.
    let mut kept: Vec<[u8; 128]> = Vec::new();
    let mut removals = 0;
    while crate::syscalls::read_guest_wait_signal_state(guest)?.thread_pending & bit != 0 {
        removals += 1;
        if removals > MAX_IGNORED_REMOVALS {
            return Err(failed("too many instances"));
        }
        match guest.inject(dequeue(queue == OneQueue::Shared)).await {
            Ok(_) => {
                if queue == OneQueue::Shared {
                    kept.push(guest.memory().read_value(info)?);
                }
            }
            Err(errno) => return Err(failed(&format!("rt_sigtimedwait failed with {errno}"))),
        }
    }
    if queue == OneQueue::Private {
        tracing::info!(
            "[dtid {}] under the in-guest delivery gate, removed ignored signal {} from the \
             private queue, which Linux discarded at send (D37)",
            guest.thread_state().dettid,
            signal
        );
        return Ok(());
    }
    loop {
        removals += 1;
        if removals > MAX_IGNORED_REMOVALS {
            return Err(failed("too many instances"));
        }
        match guest.inject(dequeue(false)).await {
            Ok(_) => {}
            Err(Errno::EAGAIN) => break,
            Err(errno) => return Err(failed(&format!("rt_sigtimedwait failed with {errno}"))),
        }
    }
    for siginfo in kept {
        guest.memory().write_value(info, &siginfo)?;
        let requeue = syscalls::RtTgsigqueueinfo::new()
            .with_tgid(guest.pid().as_raw())
            .with_tid(guest.tid().as_raw())
            .with_sig(signal)
            .with_siginfo(Some(info.cast()));
        if let Err(errno) = guest.inject(requeue).await {
            return Err(failed(&format!(
                "queueing a kept private instance again failed with {errno}"
            )));
        }
    }
    tracing::info!(
        "[dtid {}] under the in-guest delivery gate, removed ignored signal {} from the shared \
         queue, which Linux discarded at send, keeping its private instances (D37)",
        guest.thread_state().dettid,
        signal
    );
    Ok(())
}

/// What a temporary-mask wait's check finds under the in-guest delivery gate
/// ([`temporary_mask_check`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TemporaryMaskCheck {
    /// Nothing ends the wait; the ignored signals Linux would not hold were
    /// removed (D37 rule (ii)).
    Waits,
    /// A default-fatal signal the temporary mask lets in ends it: the D40
    /// flag `Fatal` is recorded, and the call returns its restart code
    /// (`-ERESTARTNOHAND`; `-EINTR` for the `epoll` forms), which the restart
    /// checkpoint turns into `-EINTR` for the death path of step 3c.1e.
    Fatal,
    /// A masked `epoll_pwait` or `epoll_pwait2` at its park: an ignored signal
    /// pending at entry that only the temporary mask lets in, removed, and
    /// the call returns `EINTR` (D37's exception, IR-3).
    EpollInterrupted,
    /// A caught signal would end the wait (or be delivered first): its
    /// handler would run under the temporary mask, which step 3c.w owns and
    /// which 3c.1 never reaches (phase 1 refuses every temporary-mask call in
    /// a process that handles SIGALRM, F8). The stopping refusal
    /// HERMIT_TEMPORARY_MASK_CAUGHT_END was filed (D49); were the run to go
    /// on, the call returns `EINTR`.
    Refused,
}

/// A5 step 3c.1d (design D37, D39, D50, IR-7): the check of a wait under a
/// temporary mask `m_temp` (`rt_sigsuspend`, a masked `pselect6`, `ppoll`,
/// `epoll_pwait` or `epoll_pwait2`), at the point where Linux tests for a
/// pending signal: the call would wait (nothing ready), in the thread's own
/// turn, from its `/proc` status (one read).
///
/// 1. The design's deliverable set under `m_temp` (`wait_signal_end`): a
///    default-fatal signal ends the wait (`Fatal`, the D40 flag recorded). A
///    caught one would run its handler under the temporary mask (step 3c.w,
///    unreachable in 3c.1): a named stopping refusal (`Refused`).
/// 2. D37 rule (ii) with IR-7's per-instance masks: the ignored signals `I`
///    pending now, less `I ∩ M_req ∩ M_next`, are removed, where `M_next` is
///    `m_temp` and `M_req` is the mask in force when the instance was
///    queued. `entry` is `Some(!0)` at the wait's first check, which every
///    form makes in the call's own turn, before any scheduler request, so
///    every instance pending then was pending at entry and was queued under
///    the guest's own mask ([`gated_own_mask`]); `None` at any later check,
///    where every instance kept from entry is in both masks, so `M_req` =
///    `m_temp` for all of them. (A narrower `entry` set limits the at-entry
///    rule to those bits.)
/// 3. `epoll` (a masked `epoll_pwait` or `epoll_pwait2`) at the first check:
///    an instance pending at entry in `I ∩ M_own ∖ M_temp` makes the call
///    return `EINTR` (`EpollInterrupted`), as `ep_poll` does
///    (`ignored_signals::epoll_interrupting`).
///
/// With the gate off it is never called.
pub(crate) async fn temporary_mask_check<T, G>(
    guest: &mut G,
    m_temp: KernelSigset,
    entry: Option<KernelSigset>,
    epoll: bool,
) -> Result<TemporaryMaskCheck, Error>
where
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    use crate::wait_signal_end::WaitSignalEnd;
    let state = crate::syscalls::read_guest_wait_signal_state(guest)?;
    let reserved = guest.config().in_guest_reserved_signals;
    match crate::wait_signal_end::wait_end(&state, m_temp, reserved) {
        None => {}
        Some(end @ WaitSignalEnd::Fatal(_)) => {
            tracing::info!(
                "[dtid {}] under the in-guest delivery gate, {:?} ends the wait under its \
                 temporary mask {:#x}",
                guest.thread_state().dettid,
                end,
                m_temp
            );
            guest.thread_state_mut().wait_signal_end = Some(end);
            return Ok(TemporaryMaskCheck::Fatal);
        }
        Some(end) => {
            let signal = match end {
                WaitSignalEnd::Caught(signal) => signal,
                _ => {
                    (state.pending & !m_temp & state.caught & !reserved).trailing_zeros() as i32 + 1
                }
            };
            let reason = crate::refused_signal_controls::temporary_mask_caught_end_refusal(
                guest.thread_state().dettid.as_raw(),
                signal,
            );
            tracing::error!("{}", reason);
            crate::tool_global::stopping_refusal(guest, reason).await;
            return Ok(TemporaryMaskCheck::Refused);
        }
    }
    let own = gated_own_mask(guest, state.blocked);
    let now = crate::ignored_signals::pending_ignored(&state, reserved);
    let (removed, interrupted) = match entry {
        Some(entry) => {
            let at_entry = KernelSignalState {
                pending: state.pending & entry,
                ..state
            };
            let since = KernelSignalState {
                pending: state.pending & !entry,
                ..state
            };
            let interrupted = epoll
                && crate::ignored_signals::epoll_interrupting(&at_entry, own, m_temp, reserved)
                    != 0;
            (
                crate::ignored_signals::removable(&at_entry, own, m_temp, reserved)
                    | crate::ignored_signals::removable(&since, m_temp, m_temp, reserved),
                interrupted,
            )
        }
        None => (now & !m_temp, false),
    };
    remove_ignored_signals(guest, removed).await?;
    Ok(if interrupted {
        TemporaryMaskCheck::EpollInterrupted
    } else {
        TemporaryMaskCheck::Waits
    })
}

/// The `sa_flags` of `signal`'s current action, as the guest set it, read in
/// this thread's turn with a query `rt_sigaction` (the in-guest runtime
/// answers it from the guest's action, phase 1's virtual SIGALRM included):
/// for the restart checkpoint's caught row (A5 design D40).
pub(crate) async fn caught_action_flags<T, G>(guest: &mut G, signal: i32) -> Result<u64, Error>
where
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    Ok(caught_action(guest, signal).await?.flags)
}

/// The `sa_mask` and `sa_flags` of `signal`'s current action, as the guest set
/// it, read in this thread's turn with a query `rt_sigaction` (the in-guest
/// runtime answers it from the guest's action, phase 1's virtual SIGALRM
/// included): for the restart checkpoint's resolution of a
/// `WaitSignalEnd::BehindCaught` (A5 design D40) and its caught row. Called
/// only where the thread holds no committed scratch stack.
pub(crate) async fn caught_action<T, G>(
    guest: &mut G,
    signal: i32,
) -> Result<crate::wait_signal_end::CaughtAction, Error>
where
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    let mut stack = guest.stack().await;
    let action = stack.reserve::<KernelSigaction>();
    let _stack_guard = stack.commit()?;
    guest
        .inject_with_retry(
            syscalls::RtSigaction::new()
                .with_signum(signal)
                .with_action(None)
                .with_old_action(Some(action.cast()))
                .with_sigsetsize(KERNEL_SIGSET_SIZE),
        )
        .await?;
    let action: KernelSigaction = guest.memory().read_value(action)?;
    Ok(crate::wait_signal_end::CaughtAction {
        mask: action.mask,
        flags: action.flags,
    })
}

/// Whether the scheduler keeps a guest mask that differs from the kernel's
/// `SigBlk` (`Scheduler::saved_guest_sigmasks`) and reads it in its place, so
/// that a thread must publish it: under signal-target modelling
/// (`Config::models_signal_targets`, which is where the discarded-at-send
/// record is kept, `discarded_at_send::records`), and under the in-guest
/// delivery gate (`Config::in_guest_signal_delivery`; A5 step 3c.1b), where the
/// kernel's mask may be the in-guest runtime's. With both off, nothing is
/// published and every reader takes `SigBlk`, as before step 3c.1b.
pub(crate) fn publishes_guest_masks(cfg: &crate::Config) -> bool {
    crate::scheduler::discarded_at_send::records(cfg) || cfg.in_guest_signal_delivery
}

/// The waiting thread's mask as last told to the scheduler
/// (`publish_wait_mask`). It is deliberately not `Copy`: a wait loop in an
/// `async move` block must reborrow it, or the block would publish into a
/// copy and the clear after the block would see nothing to clear.
#[derive(Debug, Default)]
pub(crate) struct PublishedWaitMask(Option<KernelSigset>);

/// Tell the scheduler the waiting thread's effective mask
/// (`KernelSignalWait::effective_mask`, or `None` once the wait is over) if it
/// differs from `published`, the last one told. The scheduler reads it in
/// place of the thread's `SigBlk` (`set_saved_guest_sigmask`), for example to
/// decide whether a leader ignores an `ITIMER_REAL` expiry at generation
/// (https://github.com/rrnewton/hermit/issues/4139). Only where the scheduler
/// reads it for a wait (`publishes_guest_masks`): under signal-target
/// modelling, or under the in-guest delivery gate.
pub(crate) async fn publish_wait_mask<T, G>(
    guest: &mut G,
    mask: Option<KernelSigset>,
    published: &mut PublishedWaitMask,
) where
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    if mask == published.0 || !publishes_guest_masks(guest.config()) {
        return;
    }
    // A wait publication begins (or ends, for `None`) the thread's
    // wait-mask interval, with the legacy saved mask in the same
    // mutation (`Scheduler::begin_wait_mask` / `withdraw_wait_mask`).
    match mask {
        Some(mask) => crate::tool_global::begin_wait_mask(guest, Some(mask)).await,
        None => crate::tool_global::withdraw_wait_mask(guest).await,
    }
    published.0 = mask;
}

/// End a wait's publication at its return: an interrupted end hands the
/// interval off to the delivery (the overlay ends; the legacy mask stays
/// published until the thread's next request, as Linux keeps the
/// temporary mask in `blocked` through the handler), and any other end
/// withdraws it with the legacy saved mask. No publication in force is
/// no end, as in `publish_wait_mask`.
pub(crate) async fn finish_wait_mask<T, G>(
    guest: &mut G,
    interrupted: bool,
    published: &mut PublishedWaitMask,
) where
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    if published.0.is_none() || !publishes_guest_masks(guest.config()) {
        return;
    }
    if interrupted {
        crate::tool_global::end_wait_mask(guest).await;
    } else {
        crate::tool_global::withdraw_wait_mask(guest).await;
    }
    published.0 = None;
}

async fn retry_blocking_wait_with_kernel_signal_state<T, G, C>(
    guest: &mut G,
    call0: C,
    rsrc: Resources,
    maybe_timeout: Option<(LogicalTime, Result<i64, Errno>)>,
) -> Result<i64, Error>
where
    C: NonblockableSyscall + Into<Syscall>,
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    retry_blocking_wait_under_mask(guest, call0, rsrc, maybe_timeout, None)
        .await
        .0
}

/// `retry_blocking_wait_with_kernel_signal_state` for a call that sleeps under
/// `wait_mask` instead of the guest's own mask, when it is set: the temporary
/// mask of an `epoll_pwait` (`KernelSignalWait::with_wait_mask`). `call0`
/// carries no mask, so its probes run under the guest's own mask until every
/// blockable signal is blocked, as for any other wait. Also returns whether the
/// signal that ended the wait must still be delivered under `wait_mask`: one
/// that only `wait_mask` lets in, pending in the kernel under the guest's own
/// mask once it is put back, which the caller delivers with
/// `inject_signal_delivery`, as a masked pselect6 does.
pub(crate) async fn retry_blocking_wait_under_mask<T, G, C>(
    guest: &mut G,
    call0: C,
    mut rsrc: Resources,
    maybe_timeout: Option<(LogicalTime, Result<i64, Errno>)>,
    wait_mask: Option<KernelSigset>,
) -> (Result<i64, Error>, bool)
where
    C: NonblockableSyscall + Into<Syscall>,
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    let mut guest_held = GuestHeldPollProof::capture(guest, call0.into(), &mut rsrc);
    // The restart code of this call, read at its entry
    // (`interrupt_errno_at_entry`).
    let restart_errno = interrupt_errno_at_entry(guest, &call0, call0.kernel_restart_errno());
    let mut signals = KernelSignalWait::new(
        guest,
        call0.signals_consumed_by_wait(&guest.memory()),
        call0.restart_keeps_deadline(),
        restart_errno,
    )
    .with_deadline(maybe_timeout.is_some())
    .with_wait_mask(wait_mask);
    // Set when a signal that only `wait_mask` lets in ends the wait.
    let mut deliver_under_wait_mask = false;
    let mut published = PublishedWaitMask::default();
    publish_wait_mask(guest, signals.effective_mask(), &mut published).await;
    rsrc.poll_deadline = poll_deadline_for(guest, maybe_timeout.map(|(deadline, _)| deadline));
    rsrc.poll_expires = maybe_timeout.is_some();
    let (mut call, mut guard) = call0.into_nonblocking(guest).await;
    let mut first_turn = true;
    // Set when only a signal the scheduler committed in this turn ends the
    // wait: the turn's probe runs first, and the wait ends with the restart
    // errno only if the call has nothing to report.
    let mut interrupt_after_probe;

    let result = loop {
        interrupt_after_probe = false;
        // A scheduler `Signaled` answer only says a signal may be pending. The kernel's
        // state below decides whether it ends the wait.
        let resumed = resource_request(guest, rsrc.clone()).await;
        guest_held.revalidate(guest, &mut rsrc);
        // Read in this turn, before any injection: another thread may have
        // armed a host-timed source since the last turn, and none can until
        // this turn ends. The same round trip gives the `SIGCHLD` a guest sent
        // this thread that the schedule recorded in its private queue, which
        // an injection of this turn (the timerfd publication below) could
        // otherwise take into the backend's single held slot (R2b-2 stage 3,
        // https://github.com/rrnewton/hermit/issues/4273).
        let (host_timed, recorded) =
            crate::tool_global::host_timed_and_private_sigchld(guest).await;
        signals.hold_until_return(host_timed);
        // A `SIGCHLD` the scheduler committed to this thread in this turn, sent
        // at a commit point (a child's child-exit timer, or a POSIX timer whose
        // signal is `SIGCHLD`), ends the wait, as on Linux
        // (https://github.com/rrnewton/hermit/issues/4005), and so does a
        // recorded private one: both are admitted (`KernelSignalWait::admit`).
        let committed = committed_signals(&resumed) & kernel_sigset_bit(libc::SIGCHLD);
        let private = match signals
            .admit_under_block(guest, committed, recorded, host_timed, &mut published)
            .await
        {
            Ok(private) => private,
            Err(error) => break Err(error),
        };
        signals.admit(committed, private);
        // As in `retry_nonblocking_syscall_helper`: virtual timerfds first.
        // As in `retry_nonblocking_syscall_helper`: release the nonblocking
        // form's scratch stack before publishing, and convert again after.
        let reconvert =
            guard.is_some() && crate::syscalls::timerfd::may_publish(guest, call.into());
        if reconvert {
            guard = None;
        }
        rsrc.poll_deadline = crate::syscalls::timerfd::publish_before_probe(
            guest,
            call.into(),
            maybe_timeout.map(|(deadline, _)| deadline),
        )
        .await;
        if reconvert {
            (call, guard) = call0.into_nonblocking(guest).await;
        }
        // A pending real-time timer expiration that this wait would consume or
        // be ended by (https://github.com/rrnewton/hermit/issues/4089).
        let pending = pending_real_time_among(guest, REAL_TIME_SIGNALS).await;
        if pending != 0 {
            match signals.observable_now(guest) {
                Ok(observable) => act_on_pending_real_time(guest, pending, observable, 0).await,
                Err(error) => break Err(error),
            }
        }
        let first = std::mem::take(&mut first_turn);
        // Never `inject_with_retry`: see `KernelSignalWait`.
        let injected = if first {
            // The first probe runs before the check, so a source that was ready when
            // the call began, or an argument error, is reported as Linux reports it
            // whatever signal is pending (`inject_first_probe`).
            signals.inject_first_probe(guest, call).await
        } else {
            let state = match signals.interrupted_with_state(guest) {
                Ok((false, state)) => state,
                // Linux takes a completion before it returns EINTR: a queued
                // signal of rt_sigtimedwait's set (`do_sigtimedwait` dequeues
                // first, and again after it sleeps), a ready descriptor of poll
                // or epoll_wait. A signal the scheduler committed in this turn
                // was sent at the same fixed point as any completion this turn
                // can see, so the completion wins, as on Linux (Codex review of
                // https://github.com/rrnewton/hermit/pull/4039).
                Ok((true, state)) if signals.interrupts_only_by_committed(&state) => {
                    interrupt_after_probe = true;
                    deliver_under_wait_mask = signals.interrupts_only_under_wait_mask(&state);
                    state
                }
                Ok((true, state)) => {
                    deliver_under_wait_mask = signals.interrupts_only_under_wait_mask(&state);
                    let errno = restart_errno;
                    tracing::trace!(
                        "retry_nonblocking_syscall: pending signals interrupt {}: {:?}",
                        call.display(&guest.memory()),
                        errno
                    );
                    break Err(errno.into());
                }
                Err(error) => break Err(error),
            };
            signals.inject_absorbing_after(guest, call, state).await
        };
        let syscall_result = match injected {
            Ok(result) => result,
            Err(error) => {
                tracing::trace!(
                    "retry_nonblocking_syscall: a signal stop ends the wait in {}: {:?}",
                    call.display(&guest.memory()),
                    error
                );
                break Err(error);
            }
        };
        if !call.syscall_would_have_blocked(syscall_result) {
            let normalized =
                call.normalize_nonblocking_result(syscall_result, rsrc.poll_attempt > 0);
            if normalized != syscall_result {
                guest.thread_state_mut().nonblocking_result_normalized = true;
            }
            let res = normalized.map_err(|e| e.into());
            tracing::trace!(
                "retry_nonblocking_syscall: syscall completed after {} retries: {} = {:?}",
                rsrc.poll_attempt,
                call.display(&guest.memory()),
                res
            );
            break res;
        }
        if interrupt_after_probe {
            let errno = restart_errno;
            tracing::trace!(
                "retry_nonblocking_syscall: a committed signal interrupts {}: {:?}",
                call.display(&guest.memory()),
                errno
            );
            break Err(errno.into());
        }
        if first {
            // The first turn's check, after its probe found nothing to report.
            match signals.interrupted_with_state(guest) {
                Ok((false, _)) => {}
                Ok((true, state)) => {
                    deliver_under_wait_mask = signals.interrupts_only_under_wait_mask(&state);
                    let errno = restart_errno;
                    tracing::trace!(
                        "retry_nonblocking_syscall: pending signals interrupt {}: {:?}",
                        call.display(&guest.memory()),
                        errno
                    );
                    break Err(errno.into());
                }
                Err(error) => break Err(error),
            }
        }
        if signals.needs_block() {
            // Only one scratch-stack guard may be live, so release the probe's, block
            // signals from a fresh one, and rebuild the probe.
            guard = None;
            if let Err(error) = signals.block(guest, None).await {
                break Err(error);
            }
            publish_wait_mask(guest, signals.effective_mask(), &mut published).await;
            (call, guard) = call0.into_nonblocking(guest).await;
        }
        rsrc.poll_attempt += 1;
        if let Some((timeout, timeout_result)) = maybe_timeout {
            let new_time = thread_observe_time(guest).await;
            // A host-clock wait ends by Expired, never by the virtual
            // clock, as in `retry_nonblocking_syscall_helper`.
            let expired = matches!(resumed, ResumeStatus::Expired);
            if expired || (rsrc.host_deadline.is_none() && new_time >= timeout) {
                tracing::trace!(
                    "Timing out syscall after #{} retries: {}",
                    rsrc.poll_attempt - 1,
                    call.display(&guest.memory())
                );
                break timeout_result.map_err(|e| e.into());
            }
            tracing::trace!(
                "Retry #{} for syscall due to result {:?}, {} from timeout: {}",
                rsrc.poll_attempt,
                syscall_result,
                timeout - new_time,
                call.display(&guest.memory())
            );
        } else {
            tracing::trace!(
                "Retry #{} for syscall due to result {:?}: {}",
                rsrc.poll_attempt,
                syscall_result,
                call.display(&guest.memory())
            );
        }
        record_retry_event(guest, call).await;
    };

    drop(guard);
    let restored = signals.restore(guest, None).await;
    finish_wait_mask(
        guest,
        matches!(
            result,
            Err(Error::Errno(Errno::ERESTARTNOHAND | Errno::EINTR))
        ),
        &mut published,
    )
    .await;
    let result = match result_after_restore(restored, result) {
        Ok(result) => result,
        Err(error) => return (Err(error), false),
    };
    // A signal the backend holds is delivered as the guest resumes, under the
    // guest's own mask (https://github.com/rrnewton/reverie/issues/1011).
    let deliver = deliver_under_wait_mask && !signals.holds_signal() && result.is_err();
    (
        refuse_held_signal_loss(guest, call0.number(), result).await,
        deliver,
    )
}

/// The internal failure, if any, that `refusal` names, for thread `dettid`
/// handling the guest's `sysno`. `UnsupportedOperation::ToolDecided` is a
/// backend's statement that it left a call Detcore injected to the Tool,
/// because the Tool decides that call on every backend (the KVM executor's
/// CPU, scheduling, priority, id, getrandom, prlimit64, membarrier, seccomp
/// and getpgrp calls). Detcore answers every such call itself, except the
/// getpgrp that a clone3 race passes through to the backend
/// (https://github.com/rrnewton/hermit/issues/4531); so one that reached the
/// backend is a Detcore defect or that race, never an answer for the guest.
/// Every other refusal belongs to the call site that injected it and is not
/// judged here.
pub(crate) fn tool_decided_injection_failure(
    refusal: Option<reverie::UnsupportedRefusal>,
    dettid: DetTid,
    sysno: Sysno,
) -> Option<String> {
    refusal
        .filter(|refusal| refusal.operation == reverie::UnsupportedOperation::ToolDecided)
        .map(|refusal| {
            format!(
                "HERMIT_INTERNAL_FAILURE class=tool-decided-injection dtid={dettid} \
                 syscall={sysno}: the backend refused a call Detcore injected, as one the Tool \
                 decides on every backend ({}); Detcore must answer it itself",
                refusal.diagnostic
            )
        })
}

/// Ends the run as an internal failure when the last call Detcore injected
/// while handling the guest's `sysno` came back with a `ToolDecided` refusal
/// ([`tool_decided_injection_failure`]), instead of letting its ENOSYS reach
/// the guest. The panic text and the error log carry
/// `HERMIT_INTERNAL_FAILURE class=tool-decided-injection`; the CLI's own
/// summary line classifies the run as `class=container-child-panic`.
///
/// This is not a general guard. That no Detcore path injects one of these
/// calls on KVM rests on an audit of Detcore's handlers. The one known
/// exception is a race: under --no-sequentialize-threads a sibling can
/// rewrite clone3's argument struct between Detcore's read and the KVM
/// executor's, so a child Detcore marks as in a nested PID namespace passes
/// its getpgrp through to the backend (tracked in
/// https://github.com/rrnewton/hermit/issues/4531). This check mitigates
/// that path: it runs once per syscall event, after Detcore's handler
/// returns and before the result is used, and a backend's refusal describes
/// only the latest injection, so it sees a handler's pass-through when that
/// is the event's last injection. It does not see:
/// - an injection of one of these calls followed by another injection in the
///   same event, which clears the first one's refusal;
/// - a refusal that a consumer takes and filters first, such as
///   `report_backend_signal_refusal` (signal.rs), behind the
///   thread-directed process signal capability that is false on KVM;
/// - injections from Tool callbacks other than the syscall handler (signal
///   events, thread start, post-exec, exit, timers);
/// - `tail_inject`, whose result goes straight to the guest.
///
/// A general guard needs a Reverie API hook and is not part of this change.
///
/// Any other refusal it takes counts the call as refused in the syscall
/// histogram (`crate::syscall_histogram`). A signalfd operation the backend
/// does not model (`UnsupportedOperation::Signalfd`: a read that would wait,
/// an epoll registration, a process created while one is open), or an
/// operation on a pidfd for another process that it does not model
/// (`UnsupportedOperation::Pidfd`: sending one in an `SCM_RIGHTS` message), is
/// named in a warning as well: no handler takes that refusal, and its ENOSYS
/// reaches the guest as the backend answered.
pub(crate) fn fail_on_tool_decided_injection<T, G>(guest: &mut G, sysno: Sysno)
where
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    let refusal = guest.take_unsupported_refusal();
    judge_backend_refusal::<T, G>(guest, refusal, sysno);
}

/// [`fail_on_tool_decided_injection`]'s judgement of a refusal already taken
/// from the backend: also used by `Detcore::report_backend_refusal` for a
/// refusal that is not the one its call can be refused with.
pub(crate) fn judge_backend_refusal<T, G>(
    guest: &mut G,
    refusal: Option<reverie::UnsupportedRefusal>,
    sysno: Sysno,
) where
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    let dettid = guest.thread_state().dettid;
    if refusal.is_some() {
        crate::syscall_histogram::mark_refused::<T, G>(guest);
    }
    if let Some(refusal) = refusal.filter(|refusal| {
        matches!(
            refusal.operation,
            reverie::UnsupportedOperation::Signalfd | reverie::UnsupportedOperation::Pidfd
        )
    }) {
        tracing::warn!(
            "[dtid {dettid}] {sysno} refused by the backend: {}",
            refusal.diagnostic
        );
    }
    if let Some(failure) = tool_decided_injection_failure(refusal, dettid, sysno) {
        tracing::error!("{failure}");
        panic!("{failure}");
    }
}

#[cfg(test)]
thread_local! {
    /// The message of every refusal this thread has reported through
    /// [`report_refusal_reason`], in order. A test that asserts which reason a
    /// refusal gave reads it here, where it is reported: the log carries the
    /// same text, but a subscriber that a test sets for its own thread can miss
    /// the event if another test's refusal is the first to reach the logging
    /// callsite (tracing-core 0.1.36, `callsite.rs`: while one dispatcher is
    /// registered, `DefaultCallsite::register` asks only the registering
    /// thread's own subscriber and keeps its answer as the callsite's interest
    /// for every thread).
    pub(crate) static REFUSAL_MESSAGES: std::cell::RefCell<Vec<String>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Report a named refusal through tracing, and, when the run ends
/// (`fail_closed`, the setting `panic_on_unsupported_syscalls`), directly on
/// stderr as well, as the `flock` refusal does, so that neither `--log=off` nor
/// `--log-file` hides why the run ended. A run that allows unsupported
/// operations goes on with the refusal's errno and has the reason in its log
/// only, as the refusals of a held signal and of a `pselect6` mask do: on a
/// backend whose tool runs inside the guest process, stderr is the guest's own
/// descriptor 2, which the guest may have pointed anywhere.
pub(crate) fn report_refusal_reason(fail_closed: bool, message: &str) {
    #[cfg(test)]
    REFUSAL_MESSAGES.with(|messages| messages.borrow_mut().push(message.to_owned()));
    tracing::error!("{message}");
    if fail_closed {
        let _ = std::io::Write::write_fmt(
            &mut crate::util::RetryingStderr,
            format_args!("hermit: {message}\n"),
        );
    }
}

/// The policy of `Detcore::refuse_unserviceable_operation`, for a caller that
/// holds the guest but not the tool. `panic_on_unsupported_syscalls` is the
/// setting of that name: the tool's own copy in the method, the guest's
/// configuration in `refuse_held_signal_loss`.
pub(crate) async fn refuse_unserviceable_operation_with<T, G>(
    guest: &mut G,
    panic_on_unsupported_syscalls: bool,
    sysno: Sysno,
    fallback: Errno,
    reason: Option<&str>,
) -> Result<i64, Error>
where
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    crate::syscall_histogram::mark_refused::<T, G>(guest);
    if !panic_on_unsupported_syscalls {
        return Err(fallback.into());
    }
    if guest.config().shutdown_on_unsupported_syscall {
        // Fail-closed policy: the operation is unserviceable and the config
        // forbids passing it through. Say why first: on an in-guest backend
        // the exit below ends only the guest process, and the launcher learns
        // the reason from the coordinator.
        let reason = match reason {
            Some(reason) => format!("{sysno}: {reason}"),
            None => format!(
                "{sysno} cannot be serviced on this backend (with \
                 --allow-unsupported-syscalls the guest would see {fallback})"
            ),
        };
        crate::tool_global::report_policy_refusal(guest, reason).await;
        crate::tool_global::unrecoverable_shutdown(
            guest,
            detcore_model::HERMIT_POLICY_REFUSAL_EXIT,
        )
        .await;
    }
    if guest.config().exit_on_unsupported_syscall {
        return Err(match reason {
            Some(reason) => unserviceable_operation_error(sysno, reason),
            None => Error::Tool(anyhow::Error::new(crate::UnsupportedSyscallError(sysno))),
        });
    }
    panic!("unserviceable operation on syscall: {sysno:?}");
}

/// The request Linux performs for the ioctl `call`. `ioctl(2)` takes its
/// command as an `unsigned int` (fs/ioctl.c, `SYSCALL_DEFINE3(ioctl, ...)`),
/// so a command whose high 32 bits are set names the same request as its low
/// 32 bits; `ioctl::Request::from_raw` matches the whole register and decodes
/// such a spelling as `Other`. For the record and replay policies that must
/// not miss a request by its spelling (the TIOCGPTPEER stop, the TIOCLINUX
/// mark and refusal). Decides only: the call forwarded, and every argument
/// read, stay the guest's own.
pub fn linux_ioctl_request<'a>(call: syscalls::Ioctl) -> syscalls::ioctl::Request<'a> {
    let args = call.into_parts().1;
    syscalls::ioctl::Request::from_raw(args.arg1 as u32 as usize, args.arg2)
}

/// The typed refusal of an operation Hermit will not serve, with `reason` as
/// its context: what `refuse_unserviceable_operation_with` returns in a run
/// that exits on an unsupported syscall, and what a record or replay tool
/// returns for an event it must refuse. The context keeps the
/// `UnsupportedSyscallError` reachable by a downcast, so the CLI reports it
/// as a policy refusal (exit 122), with `reason` and then `unsupported
/// syscall: <sysno>` in the error chain.
pub fn unserviceable_operation_error(sysno: Sysno, reason: &str) -> Error {
    Error::Tool(
        anyhow::Error::new(crate::UnsupportedSyscallError(sysno)).context(reason.to_owned()),
    )
}

/// The signals the guest ignores, blocked for one wait that Detcore runs in the
/// kernel under the thread's own mask: the `epoll_wait` family (`ep_poll`), and
/// `poll`, `select`, and `ppoll` and `pselect6` naming no mask (`do_sys_poll`,
/// `core_sys_select`). Linux discards a signal the process ignores when it is
/// generated (`sig_ignored`), so it never ends such a wait, but it queues one
/// for a traced thread. An epoll wait then returned `EINTR` to the guest. A
/// poll-family wait ended with a restart code instead: a `poll` restarts
/// through `restart_syscall`, which Detcore refuses, and a `select`,
/// `pselect6` or `ppoll` runs again in place, or returns `EINTR` when Linux
/// cannot write back its time left (`poll_select_finish`). Blocked for the
/// wait, such a signal stays pending without ending it; once the guest's mask
/// is back it is delivered and ignored, as it was before.
/// The mask changes through the backend (`Guest::set_blocked_signals`, on
/// ptrace `PTRACE_SETSIGMASK`), so no syscall the guest or the recorder sees is
/// added. Replay, which serves the wait from the recording, raises the same
/// shield: the scheduler reads the thread's mask when it commits the wait's
/// request (`Resources::blocked_signal_mask`), and record and replay must
/// present the same one.
#[must_use]
pub(crate) struct IgnoredSignalShield {
    /// The guest's mask to put back, when the shield is up.
    guest_mask: Option<u64>,
}

impl IgnoredSignalShield {
    /// No shield: the wait cannot block, or runs under its own temporary mask
    /// (or one the tracer cannot read).
    pub(crate) fn none() -> Self {
        Self { guest_mask: None }
    }

    /// Blocks the signals the guest ignores and does not block, read from the
    /// kernel (`KernelSignalState::discarded_at_generation`). If the state
    /// cannot be read or the backend refuses the change and left the mask as
    /// it was, the wait runs under the guest's own mask, as it did before. A
    /// change that may have been written without being confirmed ends the
    /// run: the guest must not resume as if its mask were known
    /// (`MaskChangeRefused::Failed`).
    pub(crate) async fn raise<T, G>(guest: &mut G) -> Result<Self, Error>
    where
        T: RunMode,
        G: Guest<Detcore<T>>,
    {
        let state = match crate::syscalls::read_guest_thread_signal_state(guest) {
            Ok(state) => state,
            Err(errno) => {
                tracing::debug!("[tid {}] no ignored-signal shield: {errno}", guest.tid());
                return Ok(Self::none());
            }
        };
        let Some(mask) = ignored_signal_shield_mask(&state) else {
            return Ok(Self::none());
        };
        match guest.set_blocked_signals(mask).await {
            Ok(guest_mask) => Ok(Self {
                guest_mask: Some(guest_mask),
            }),
            Err(refused) if shield_refusal_leaves_the_mask_known(&refused) => {
                tracing::debug!("[tid {}] no ignored-signal shield: {refused}", guest.tid());
                Ok(Self::none())
            }
            Err(refused) => Err(Error::Tool(anyhow::anyhow!(
                "[tid {}] could not block the signals the guest ignores ({mask:#x}) for a wait, \
                 and its signal mask is unknown: {refused}",
                guest.tid()
            ))),
        }
    }

    /// Puts the guest's mask back. The guest must not resume under the
    /// shield, so a mask that cannot be put back ends the run.
    pub(crate) async fn lower<T, G>(mut self, guest: &mut G) -> Result<(), Error>
    where
        T: RunMode,
        G: Guest<Detcore<T>>,
    {
        let Some(guest_mask) = self.guest_mask.take() else {
            return Ok(());
        };
        match guest.set_blocked_signals(guest_mask).await {
            Ok(_) | Err(MaskChangeRefused::Gone) => Ok(()),
            Err(refused) => Err(Error::Tool(anyhow::anyhow!(
                "[tid {}] could not put back the guest's signal mask {guest_mask:#x} after a \
                 wait that blocked the signals it ignores: {refused}",
                guest.tid()
            ))),
        }
    }
}

/// A shield is dropped with its mask still to put back only when the
/// backend cancelled the handler around it, which it does when the thread
/// dies during the wait or an injection (a sibling's `exit_group` or
/// `execve`, a SIGKILL), or when a backend error is ending the run. Drop
/// cannot tell those apart, so its log claims neither: it says only that
/// the handler ended with the mask unrestored.
/// The log line for a shield dropped with its mask still to put back.
/// It must not claim the thread is gone: Drop cannot prove that (the
/// handler may also be cancelled by a backend error ending the run).
fn shield_drop_message(guest_mask: u64) -> String {
    format!(
        "an ignored-signal shield ended with its handler, leaving the guest's mask \
         {guest_mask:#x} unrestored; the handler ended before the mask could be put \
         back (the thread may have died, or the run may be ending)"
    )
}

impl Drop for IgnoredSignalShield {
    fn drop(&mut self) {
        if let Some(guest_mask) = self.guest_mask {
            tracing::debug!("{}", shield_drop_message(guest_mask));
        }
    }
}

/// Whether a refused shield change left the thread's mask as it was, so the
/// wait can run under it: every refusal but a failure after which the backend
/// could not confirm the mask (`MaskChangeRefused::Failed`'s `mask_unknown`).
fn shield_refusal_leaves_the_mask_known(refused: &MaskChangeRefused) -> bool {
    !matches!(
        refused,
        MaskChangeRefused::Failed {
            mask_unknown: true,
            ..
        }
    )
}

/// The mask an ignored-signal shield sets over `state`: the thread's mask and
/// the signals it would discard at generation, or `None` when there are none
/// (`IgnoredSignalShield`).
fn ignored_signal_shield_mask(state: &KernelSignalState) -> Option<KernelSigset> {
    let ignored = state.discarded_at_generation();
    (ignored != 0).then_some(state.blocked | ignored)
}

/// Refuse the guest's `sysno` call when its wait ended with a
/// [`HeldSignalRefusal`], through the unsupported-operation policy
/// (`refuse_unserviceable_operation_with`): a fail-closed run, which ordinary
/// `hermit run` is, ends with the policy's exit, and a run started with
/// `--allow-unsupported-syscalls` gets `ERESTARTNOINTR`, the transparent
/// restart that such a wait returned before, unless a signal already ended
/// the call (`HeldSignalLoss::MaskedDelivery`), which keeps Linux's own
/// `ERESTARTNOHAND` (round-10 High 1 on
/// https://github.com/rrnewton/hermit/pull/3361). The message names the call,
/// the signals and that pull request. Callers pass the wait's result after the
/// wait has put the guest's mask back. Every other result passes through.
///
/// Whether a wait meets such a stop can depend on host timing, as a signal
/// sent from outside the guest does, so a refusal can be host-timed: it
/// replaces a run that would have gone on to depend on that timing.
pub(crate) async fn refuse_held_signal_loss<T, G>(
    guest: &mut G,
    sysno: Sysno,
    result: Result<i64, Error>,
) -> Result<i64, Error>
where
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    use std::io::Write as _;
    let refusal = match &result {
        Err(Error::Tool(error)) => match error.downcast_ref::<HeldSignalRefusal>() {
            Some(refusal) => HeldSignalRefusal {
                wait: Some(sysno),
                ..*refusal
            },
            None => return result,
        },
        _ => return result,
    };
    let panic_on_unsupported_syscalls = guest.config().panic_on_unsupported_syscalls;
    tracing::error!("[tid {}] {}", guest.tid(), refusal);
    if panic_on_unsupported_syscalls {
        // The run ends: report why even when logging is disabled or redirected,
        // as the refusal of a nonleader exec does.
        let _ = writeln!(crate::util::RetryingStderr, "{refusal}");
    }
    // A masked delivery already ended the call for a signal, and Linux's
    // ppoll never restarts after a handler, even with SA_RESTART. The
    // transparent restart the other losses get would hang an infinite wait
    // and turn a finite one's EINTR into a timeout, so the opt-in keeps
    // Linux's own errno and only gives up the mask guarantee.
    let fallback = if refusal.loss == HeldSignalLoss::MaskedDelivery {
        Errno::ERESTARTNOHAND
    } else {
        Errno::ERESTARTNOINTR
    };
    refuse_unserviceable_operation_with(guest, panic_on_unsupported_syscalls, sysno, fallback, None)
        .await
}

/// Signal handling for one blocking wait whose interruption is decided from the
/// kernel's signal state (`supports_blocked_wait_signal_interruption`).
///
/// A wait ends early only for a signal that would end it natively: one the guest
/// does not block and that is caught, or whose default action terminates or stops
/// the process (https://github.com/rrnewton/hermit/issues/3146). Blocked,
/// ignored, and default-ignored signals do not end it, and neither does a default
/// job-control stop when `defers_default_stops` is set
/// (`KernelSignalState::interrupting_wait`), apart from the stops that
/// `inject_absorbing` cannot absorb safely, which end it with a restart.
///
/// The first probe runs under the guest's own mask. If it would block, `block`
/// blocks every blockable signal for the rest of the wait, so later probes cannot
/// be stopped by one and every signal that arrives stays pending in the kernel,
/// where `/proc` reports it. `interrupted_with_state` classifies the pending set
/// against the guest's mask and dispositions each turn, and `restore` puts the
/// guest's mask back before the call returns, so a pending interrupting signal
/// is delivered as the call returns its restart errno.
///
/// Probes and the mask change go through `inject_absorbing`, never
/// `inject_with_retry`. A signal that stops the guest around an injection is
/// dequeued from the kernel and held by the backend in a single slot, so a blind
/// retry that is stopped again would replace it. `inject_absorbing` works out
/// from `/proc` which signal the backend holds and injects again only when that
/// signal would not end the wait natively. Before the mask is set, a signal
/// pending at the turn's `/proc` read that would end the wait is reported by
/// `interrupted_with_state`, and any other unblocked one stops the next
/// injection and is absorbed; a signal that arrives after the read can stop an
/// injection in a way that cannot be identified, and is held without ending the
/// wait, so the wait keeps its deadline and its checks, unless the backend held
/// a signal whose loss matters, which ends the wait with a
/// [`HeldSignalRefusal`] (`inject_absorbing`).
/// Afterwards only a signal that cannot be blocked can stop an injection. A stop
/// after a probe ran replaces its result, so a probe that consumed something (an
/// edge-triggered event, a dequeued signal) loses it; that remains a known gap.
///
/// No failure of this machinery reaches the guest as an errno the wait call
/// cannot return. A `/proc` read that fails for a thread that still exists, or a
/// guest mask that cannot be put back, ends the run with a
/// [`BlockedWaitSignalError`]; a thread that no longer exists gets
/// `ERESTARTNOINTR`, which nothing observes (`read_wait_signal_state`). If the
/// mask cannot be changed at all (no scratch room below the guest's stack
/// pointer, https://github.com/rrnewton/hermit/issues/3328), `block` leaves the
/// guest's own mask in place and every later probe runs under it, as the first
/// probe does.
/// The real-time signals, 32 to 64, as kernel sigset bits.
pub(crate) const REAL_TIME_SIGNALS: KernelSigset = !0 << 31;

/// The signals a thread whose mask becomes `mask` lets the kernel take from
/// its queues: those `mask` does not block, split into the ones whose delivery
/// the guest observes and the ones Linux discards on delivery because their
/// disposition is `SIG_IGN`.
pub(crate) fn unblocked_by(
    state: &KernelSignalState,
    mask: KernelSigset,
) -> (KernelSigset, KernelSigset) {
    unblocked_by_ignored(state.ignored, mask)
}

/// [`unblocked_by`] given only the thread's ignored set, from wherever it
/// comes (the kernel's `/proc` view or Detcore's copy).
pub(crate) fn unblocked_by_ignored(
    ignored: KernelSigset,
    mask: KernelSigset,
) -> (KernelSigset, KernelSigset) {
    let unblocked = !mask;
    (unblocked & !ignored, unblocked & ignored)
}

/// The real-time timer expirations among `candidates` (a kernel sigset) that
/// are pending for the calling thread's process because every thread blocked
/// them when they expired (`Scheduler::pending_real_time_expirations`,
/// https://github.com/rrnewton/hermit/issues/4089). 0 without asking the
/// scheduler until one has been kept pending in this run
/// (`scheduler::real_time_expiration_kept_pending`), or when `candidates`
/// holds no real-time signal. Asked in the calling thread's turn.
pub(crate) async fn pending_real_time_among<T, G>(guest: &mut G, candidates: KernelSigset) -> u64
where
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    let candidates = candidates & REAL_TIME_SIGNALS;
    if candidates == 0 || !crate::scheduler::real_time_expiration_kept_pending() {
        return 0;
    }
    let Some(detpid) = guest.thread_state().detpid else {
        return 0;
    };
    crate::tool_global::pending_real_time_expirations(guest, detpid).await & candidates
}

/// Where a call lets the guest observe the signals in `observable` (deliver,
/// dequeue or report them), refuse the run by name if one of the `pending`
/// real-time timer expirations (`pending_real_time_among`) is among them, and
/// discard the pending ones in `discarded`, which Linux discards there.
pub(crate) async fn act_on_pending_real_time<T, G>(
    guest: &mut G,
    pending: KernelSigset,
    observable: KernelSigset,
    discarded: KernelSigset,
) where
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    let observed = pending & observable;
    if observed != 0 {
        crate::scheduler::refuse_real_time_expiration(observed.trailing_zeros() as i32 + 1);
    }
    if pending & discarded != 0
        && let Some(detpid) = guest.thread_state().detpid
    {
        crate::tool_global::discard_pending_real_time_expirations(
            guest,
            detpid,
            pending & discarded,
        )
        .await;
    }
}

/// For a call that runs under the temporary mask `mask`: refuse by name for a
/// pending real-time timer expiration the mask lets the kernel deliver, and
/// discard one it lets the kernel discard. Reads the thread's dispositions
/// only when one is pending.
pub(crate) async fn observe_under_mask<T, G>(guest: &mut G, mask: KernelSigset) -> Result<(), Error>
where
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    let pending = pending_real_time_among(guest, !mask).await;
    if pending != 0 {
        let ignored = match crate::syscalls::signal_shadow::copied_dispositions(guest) {
            Some(copied) => copied.ignored,
            None => crate::syscalls::read_guest_wait_signal_state(guest)?.ignored,
        };
        let (observable, discarded) = unblocked_by_ignored(ignored, mask);
        act_on_pending_real_time(guest, pending, observable, discarded).await;
    }
    Ok(())
}

pub(crate) struct KernelSignalWait {
    pid: reverie::Pid,
    tid: reverie::Pid,
    /// Signals the wait itself consumes (rt_sigtimedwait's set), which never
    /// interrupt it.
    consumed: KernelSigset,
    /// Whether a default job-control stop leaves the wait running, because Linux's
    /// restart of the call keeps its deadline
    /// (`NonblockableSyscall::restart_keeps_deadline`).
    defers_default_stops: bool,
    /// The errno that ends the wait for an interrupting signal: the restart code
    /// Linux uses for the call (`NonblockableSyscall::kernel_restart_errno`). A
    /// signal the backend holds turns `ERESTART_RESTARTBLOCK` into `ERESTARTNOHAND`
    /// (`held_signal_restart_errno`).
    restart_errno: Errno,
    /// Signals that never end the wait, even ones that would end it natively.
    /// They stay pending in the kernel, or held by the backend, and are
    /// delivered as the call returns, once the guest's mask is put back. In
    /// every wait but `select`'s and `pselect6`'s (`for_select`) this is
    /// `SIGCHLD`, whichever process sent it: the kernel also posts one for a
    /// child's exit, stop or continue at a moment set by host timing, and
    /// `/proc` shows no siginfo that would tell the two apart
    /// (https://github.com/rrnewton/hermit/issues/3146). The scheduler's own
    /// send of a `SIGCHLD` to this thread at a commit point lifts the hold for the
    /// turn whose resume names it (`admit`,
    /// https://github.com/rrnewton/hermit/issues/4005). The gated loop adds,
    /// in each of its turns, every signal a host-timed source armed by a guest
    /// can post to this process (`hold_until_return`).
    held_until_return: KernelSigset,
    /// Whether the wait has a finite deadline (`with_deadline`). Hermit cannot
    /// install the restart block with which Linux keeps the absolute deadline
    /// of a restarted `poll` or timed futex wait, and a restarted `ppoll`,
    /// `epoll_wait`, `epoll_pwait` or `rt_sigtimedwait` runs again with the
    /// guest's unchanged timeout. So a transparent restart would start the
    /// timeout again, and such a wait never ends with `ERESTARTNOINTR`
    /// (`inject_absorbing`).
    deadline: bool,
    /// The guest's own mask while the wait runs with every signal blocked.
    saved_mask: Option<KernelSigset>,
    /// `block` could not change the mask, so probes run under the guest's own.
    unblockable: bool,
    /// `saved_mask` was installed by `block_in_place`, through
    /// `Guest::set_blocked_signals`, so `restore` puts it back the same way,
    /// with no injection and no scratch memory.
    blocked_in_place: bool,
    /// The signal the backend holds since `inject_absorbing` absorbed a stop;
    /// `None` also after a stop it could not identify (`held_unidentified`).
    held: Option<HeldSignal>,
    /// The backend holds a signal from a stop that `inject_absorbing` could not
    /// identify, which may be one whose loss matters, so no later stop may
    /// replace it (`would_replace_precious`).
    held_unidentified: Option<UnidentifiedReason>,
    /// The backend hold generation this wait last accounted for. A different
    /// one at an injection entry means an injection outside the wait changed
    /// the slot, and the wait adopts that hold before guarding it.
    held_generation: Option<u64>,
    /// The signals `hold_until_return` added because a host-timed source armed
    /// by a guest can post them; a committed signal never lifts these
    /// (`admit`).
    host_timed: KernelSigset,
    /// Signals the scheduler committed to this thread in the current turn,
    /// which end the wait even though it holds them (`admit`).
    committed: KernelSigset,
    /// The `SIGCHLD` a guest sent this thread, which the schedule recorded in
    /// its private queue, admitted in the current turn (`admit_under_block`):
    /// it ends the wait from the thread's own queue only, even though the
    /// wait holds it (R2b-2 stage 3,
    /// https://github.com/rrnewton/hermit/issues/4273).
    private: KernelSigset,
    /// The mask the wait sleeps under, when it is not the guest's own: the
    /// temporary mask of a `pselect6` (`with_wait_mask`). A signal decides
    /// against it whether it ends the wait; `restore` still puts back the
    /// guest's own mask (https://github.com/rrnewton/hermit/issues/3991).
    wait_mask: Option<KernelSigset>,
    /// The guest's own mask, from the first state this wait read before an
    /// injection, while no probe had run yet. A masked ppoll never blocks
    /// signals itself, so `saved_mask` stays `None` there, and after a probe
    /// the kernel itself ended `/proc` reports the temporary mask instead;
    /// this is what `masked_delivery_refusal` compares that mask against.
    /// Siblings cannot change this thread's mask, and the thread is stopped
    /// in the call, so it cannot move during the wait.
    own_mask: Option<KernelSigset>,
    /// Signals a probe the kernel ended took off a queue after the call had
    /// already returned its restart errno. Between syscall stops the ending
    /// signal stays pending in `/proc`, but a probe the backend has to
    /// single-step -- a guest with its own seccomp filter, or a filtered
    /// tracer -- meets the signal delivery on the way out, so the backend
    /// holds that signal and `/proc` no longer shows it. This stays separate
    /// from `held`, which is what stopped a probe before the kernel
    /// installed the mask: a post-probe hold reached the backend under the
    /// temporary mask, so `masked_delivery_refusal` judges it beside the
    /// pending set rather than as a reason to distrust the ending.
    kernel_ended_held: KernelSigset,
    /// A kernel-ended probe ran on a backend that can't name its hold, so the
    /// wait can't prove what that probe took off a queue. No live backend
    /// reaches this, and it fails closed rather than approve an ending it
    /// couldn't examine.
    kernel_ended_hold_unknown: bool,
}

/// A signal that stopped one of a wait's injections and that the backend holds
/// for delivery when the guest resumes (`KernelSignalWait::inject_absorbing`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct HeldSignal {
    signal: i32,
    /// The queue it came off, where `/proc` named the stop. A stop only the
    /// backend can name (`Guest::injection_held_signal`) has none, and such a
    /// signal never merges with a later one here: keeping a refusal where
    /// Linux would merge is better than losing a signal.
    queue: Option<SignalQueue>,
    kind: HeldKind,
}

/// Whether losing a held signal, which a later stop would replace, changes what
/// the guest or the scheduler observes.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
enum HeldKind {
    /// Its delivery does nothing: it is ignored, or default-ignored and not
    /// `SIGCHLD`.
    Harmless,
    /// Its delivery matters, or is kept as if it did: a signal the wait holds
    /// until the call returns (`held_until_return`), which may run a handler
    /// then, any other `SIGCHLD`, or a default job-control stop that the wait
    /// defers.
    Precious,
}

/// Why `identified_stop` withheld identification: the first check that
/// failed, in the order that function runs them, over contract-valid backend
/// answers. It therefore doesn't rule out the checks after it. The arms still
/// call for different remedies, so a refusal names its own instead of
/// collapsing them into one bool.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum UnidentifiedReason {
    /// The backend can't name its hold, and `/proc` didn't name the stop.
    BackendUnknown,
    /// A tracking backend reports no hold after the injection.
    BackendHoldsNothing,
    /// A tracking backend's hold generation didn't change.
    GenerationUnchanged,
    /// A hold existed before the injection and none does after it.
    HoldVanished,
    /// The mask or dispositions changed around the stop.
    MaskOrDispositionsChanged,
    /// A second signal left a queue beside the held one.
    SecondSignalDeparted,
    /// Signals left a queue, and the one the backend holds isn't among them.
    ProcDisagreesWithBackend,
}

impl UnidentifiedReason {
    fn label(self) -> &'static str {
        match self {
            Self::BackendUnknown => "the backend can't name its hold",
            Self::BackendHoldsNothing => "the backend reports no hold",
            Self::GenerationUnchanged => "the backend's hold didn't change",
            Self::HoldVanished => "the backend's hold vanished",
            Self::MaskOrDispositionsChanged => "the mask or dispositions changed",
            Self::SecondSignalDeparted => "a second signal left a queue",
            Self::ProcDisagreesWithBackend => "/proc disagrees with the backend",
        }
    }
}

/// How a wait would lose a signal that the backend holds, or deliver it in
/// place of the result Linux gives (`HeldSignalRefusal`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum HeldSignalLoss {
    /// Another pending signal would stop the next injection, and the backend,
    /// which has one slot for a held signal, would drop the held one for it.
    Replaced,
    /// A stop that `/proc` cannot identify replaced a held signal whose loss
    /// matters (`HeldKind::Precious`), or one that could not be identified
    /// either and so may matter.
    UnidentifiedStop,
    /// The wait reached `MAX_ABSORBED_STOPS` absorbed stops while the backend
    /// held a signal whose loss matters or that could not be identified.
    StopBound,
    /// A signal that a wait without a deadline consumes stopped an injection,
    /// so the backend holds it and delivers it rather than the wait returning
    /// it, and either it is one the wait holds until the call returns
    /// (`held_until_return`) or it replaced a held signal whose loss matters.
    Consumed,
    /// A signal stopped an injection of `restore`, which puts the guest's mask
    /// back and so must run whatever is pending, and the backend dropped a held
    /// signal whose loss matters, or one that could not be identified, for it.
    Restoration,
    /// A signal both the guest's own mask and the wait's temporary mask admit
    /// ended a masked wait while a signal the temporary mask blocks was
    /// pending or held. Linux delivers the interrupting signal under the
    /// temporary mask, with the blocked one still pending; Hermit cannot
    /// promise that, because the interrupting signal may stop a probe before
    /// the kernel installs the temporary mask and then be delivered from the
    /// backend's slot under the guest's own mask, where the blocked signal
    /// can nest inside its handler. Which of those a run takes is set by host
    /// timing, so the wait refuses from the guest state alone, at every
    /// signal ending (`KernelSignalWait::masked_delivery_refusal`).
    MaskedDelivery,
}

/// A wait that ends because going on, or restarting the call, would lose a
/// signal the backend holds, or deliver it in place of the result Linux gives.
///
/// Every path that used to end such a wait with a fallback that returns
/// success (a transparent `ERESTARTNOINTR` restart, or a wait that went on and
/// let a stop replace the held signal) returns this instead (round-10 High 1 on
/// https://github.com/rrnewton/hermit/pull/3361). The wait puts the guest's mask
/// back, and its caller then applies the unsupported-operation policy
/// (`refuse_held_signal_loss`). A complete successful repair preserving signal
/// information needs additional framework support with the current generic
/// API: the backend holds one signal and may not say which, and delivers it
/// without the tool. A Detcore-only refusal or capability withdrawal can
/// prevent the determinism regression.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct HeldSignalRefusal {
    /// The guest call whose wait ends, once the caller names it
    /// (`refuse_held_signal_loss`).
    pub(crate) wait: Option<Sysno>,
    /// The signal the backend holds that would be lost or delivered wrongly;
    /// `None` when it could not be identified.
    pub(crate) held: Option<i32>,
    /// The signal that would replace it, or that stopped the injection, when
    /// known.
    pub(crate) replacing: Option<i32>,
    /// How it would be lost.
    pub(crate) loss: HeldSignalLoss,
    /// Why the held signal couldn't be identified, where that's the loss.
    pub(crate) unidentified: Option<UnidentifiedReason>,
    /// Why the stop that ended the wait couldn't be identified, where one did.
    pub(crate) stop_unidentified: Option<UnidentifiedReason>,
}

/// A signal's name, such as `SIGCHLD`, or its number for a real-time signal.
fn signal_label(signal: Option<i32>) -> String {
    match signal {
        Some(signal) => match nix::sys::signal::Signal::try_from(signal) {
            Ok(named) => named.as_str().to_string(),
            Err(_) => format!("signal {signal}"),
        },
        None => "a signal that could not be identified".to_string(),
    }
}

impl std::fmt::Display for HeldSignalRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let wait = self
            .wait
            .map_or_else(|| "a blocking".to_string(), |sysno| sysno.to_string());
        let held = match self.held {
            Some(_) => format!(
                "the held signal {}{}",
                signal_label(self.held),
                self.unidentified.map_or_else(String::new, |reason| format!(
                    ", which replaced a held signal that could not be identified ({})",
                    reason.label()
                ))
            ),
            None => match self.unidentified {
                Some(reason) => format!(
                    "a held signal that could not be identified ({})",
                    reason.label()
                ),
                None => "a held signal that could not be identified".to_string(),
            },
        };
        let replacing = signal_label(self.replacing);
        let stop_reason = self
            .stop_unidentified
            .map_or_else(String::new, |reason| format!(" ({})", reason.label()));
        match self.loss {
            HeldSignalLoss::Replaced => write!(
                f,
                "unsupported: the {wait} wait cannot keep {held}: the pending {replacing} \
                 would stop the next injection and replace it"
            )?,
            HeldSignalLoss::UnidentifiedStop => write!(
                f,
                "unsupported: the {wait} wait cannot keep {held}: a signal stop that \
                 cannot be identified{stop_reason} replaced it"
            )?,
            HeldSignalLoss::StopBound => write!(
                f,
                "unsupported: the {wait} wait cannot keep {held}: the wait absorbed the \
                 maximum number of signal stops"
            )?,
            HeldSignalLoss::Consumed => {
                write!(
                    f,
                    "unsupported: the {wait} wait cannot return {replacing}, which it consumes: \
                     the signal stopped an injection, so the backend would deliver it instead"
                )?;
                if self.held.is_some() {
                    write!(f, ", in place of {held}")?;
                }
            }
            HeldSignalLoss::Restoration => write!(
                f,
                "unsupported: the {wait} wait cannot keep {held}: {replacing}{stop_reason} \
                 stopped the injection that puts the guest's signal mask back and replaced it"
            )?,
            HeldSignalLoss::MaskedDelivery => write!(
                f,
                "unsupported: the {wait} wait cannot keep the pending {replacing} \
                 under its temporary mask: Hermit cannot promise the kernel delivers \
                 the ending signal under that mask"
            )?,
        }
        if self.loss == HeldSignalLoss::MaskedDelivery {
            write!(
                f,
                " (scope reduction of https://github.com/rrnewton/hermit/pull/3361; rerun \
                 with --allow-unsupported-syscalls to end the call without that guarantee)"
            )
        } else {
            write!(
                f,
                " (scope reduction of https://github.com/rrnewton/hermit/pull/3361; rerun \
                 with --allow-unsupported-syscalls to restart the call instead)"
            )
        }
    }
}

impl std::error::Error for HeldSignalRefusal {}

/// What a signal that stopped one of a wait's injections means for the wait.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum StopVerdict {
    /// The wait goes on; the backend holds the signal.
    Absorb(HeldKind),
    /// The wait ends with this errno.
    End(Errno),
}

/// The first real-time signal number in the kernel. A standard signal below it
/// is pending at most once; a second one sent while it is pending is merged.
const KERNEL_SIGRTMIN: i32 = 32;

impl KernelSignalWait {
    pub(crate) fn new<T, G>(
        guest: &G,
        consumed: KernelSigset,
        defers_default_stops: bool,
        restart_errno: Errno,
    ) -> Self
    where
        T: RunMode,
        G: Guest<Detcore<T>>,
    {
        Self {
            pid: guest.pid(),
            tid: guest.tid(),
            consumed,
            defers_default_stops,
            restart_errno,
            held_until_return: kernel_sigset_bit(libc::SIGCHLD),
            deadline: false,
            saved_mask: None,
            unblockable: false,
            blocked_in_place: false,
            held: None,
            held_unidentified: None,
            held_generation: None,
            host_timed: 0,
            committed: 0,
            private: 0,
            wait_mask: None,
            own_mask: None,
            kernel_ended_held: 0,
            kernel_ended_hold_unknown: false,
        }
    }

    /// This wait, with a finite deadline when `deadline` is set (the `deadline`
    /// field): no fallback of `inject_absorbing` then ends it with
    /// `ERESTARTNOINTR`, which would start the guest's timeout again.
    pub(crate) fn with_deadline(self, deadline: bool) -> Self {
        Self { deadline, ..self }
    }

    /// The wait of `select` and of `pselect6`, which holds no signal until the
    /// call returns (`held_until_return` is empty); a `pselect6` with a
    /// temporary mask adds it with `with_wait_mask`:
    /// any pending signal that could interrupt it ends it, `SIGCHLD` included.
    ///
    /// Linux ends these calls with `ERESTARTNOHAND` whenever no descriptor is
    /// ready and a signal is pending (`core_sys_select`), so a caught `SIGCHLD`
    /// ends them whoever sent it. Detcore's select and pselect6 waits did the
    /// same before this machinery existed: their probes ran under the guest's
    /// own mask, and a pending caught signal stopped one.
    ///
    /// This is a known gap that these waits had before, and it is left as it
    /// was: the `SIGCHLD` the kernel posts for a child's exit, stop or continue
    /// ends the wait at the first turn whose read sees it, and host timing
    /// decides which turn that is (https://github.com/rrnewton/hermit/issues/3146).
    /// Every other wait holds `SIGCHLD` until it returns, unless the scheduler
    /// commits it to the thread in that turn (`admit`).
    pub(crate) fn for_select<T, G>(guest: &G) -> Self
    where
        T: RunMode,
        G: Guest<Detcore<T>>,
    {
        Self {
            held_until_return: 0,
            ..Self::new(guest, 0, false, Errno::ERESTARTNOHAND)
        }
    }

    /// This wait, sleeping under `mask` instead of the guest's own (`wait_mask`):
    /// a `pselect6` with a temporary mask. Linux installs that mask for the
    /// whole call, so a signal it blocks never ends the call, even one the
    /// guest's own mask leaves unblocked, and one it leaves unblocked ends the
    /// call although the guest's own mask blocks it.
    pub(crate) fn with_wait_mask(self, mask: Option<KernelSigset>) -> Self {
        Self {
            wait_mask: mask,
            ..self
        }
    }

    /// The mask Linux's `blocked` holds for the waiting thread when the
    /// kernel's `SigBlk` does not show it: the wait's temporary mask
    /// (`wait_mask`), or else the guest's own mask once `block` has replaced
    /// it (`saved_mask`). `None` while `SigBlk` is the guest's own mask.
    pub(crate) fn effective_mask(&self) -> Option<KernelSigset> {
        self.wait_mask.or(self.saved_mask)
    }

    /// Whether the backend holds a signal from a stop of one of this wait's
    /// injections (`held`, `held_unidentified`), which it delivers when the
    /// guest resumes.
    pub(crate) fn holds_signal(&self) -> bool {
        self.held.is_some() || self.held_unidentified.is_some()
    }

    /// Whether a signal that ends the wait, pending in the kernel per `state`,
    /// is one the guest's own mask blocks: it ends the wait only because the
    /// wait mask (`with_wait_mask`) leaves it unblocked, and it stays pending
    /// when the guest's own mask is put back. A signal the wait holds until
    /// the call returns counts once the scheduler committed it in this turn
    /// (`admit`), as in `interrupted_with_state`: otherwise a
    /// committed `SIGCHLD` that only the wait mask lets in ended the call
    /// without its handler (Claude review of
    /// https://github.com/rrnewton/hermit/pull/4217).
    pub(crate) fn interrupts_only_under_wait_mask(&self, state: &KernelSignalState) -> bool {
        let own_mask = self.saved_mask.unwrap_or(state.blocked);
        let held_until_return = self.held_until_return & !self.committed;
        let could_interrupt = self.could_interrupt(state);
        let interrupting = (state.pending & !held_until_return
            | state.thread_pending & self.private)
            & could_interrupt;
        self.wait_mask.is_some() && interrupting & own_mask != 0
    }

    /// Adds `signals` to the ones this wait holds until the call returns
    /// (`held_until_return`). The gated loop passes, in each of its turns, the
    /// signals that a host-timed source armed by a guest can post to this
    /// process, such as a parent-death signal (`tool_global::host_timed_signals`):
    /// the kernel posts those at a moment set by host timing, so ending the wait
    /// for one would make the run depend on host timing. Never called for a
    /// `select` wait (`for_select`), which holds nothing.
    pub(crate) fn hold_until_return(&mut self, signals: KernelSigset) {
        self.held_until_return |= signals;
        self.host_timed |= signals;
    }

    /// Sets the signals the scheduler committed to this thread in this turn
    /// (`committed`): its resume named them (`ResumeStatus::Signaled`). Such a
    /// signal was sent at a fixed point of the schedule, so a wait may end for
    /// it although the wait holds it, unless a host-timed source can post it
    /// too (`host_timed`). The loop passes a committed `SIGCHLD`, which the
    /// scheduler sends at a commit point (a child's child-exit timer, or a
    /// POSIX timer whose signal is `SIGCHLD`); the kernel's
    /// own copy of it, posted at a host-timed moment, decides nothing, since
    /// only the resume that names it lifts the hold, for that turn alone
    /// (https://github.com/rrnewton/hermit/issues/4005).
    ///
    /// `private` is the `SIGCHLD` a guest sent this thread, recorded in its
    /// private queue, that the turn admits (`admit_under_block`): it lifts the
    /// hold only against the thread's own queue, for this turn alone.
    pub(crate) fn admit(&mut self, committed: KernelSigset, private: KernelSigset) {
        self.committed = committed & !self.host_timed;
        self.private = private & !self.host_timed;
    }

    /// The private `SIGCHLD` this turn admits (`admit`), from `recorded`, the
    /// schedule's record (`Scheduler::private_sigchld`). A turn that admits a
    /// `SIGCHLD`, committed or recorded, first blocks every blockable signal
    /// in place, before any injection of the turn, and publishes the guest's
    /// mask while it holds (`block_in_place`, `publish_wait_mask`). The
    /// recorded one is then kept only while that block holds (`saved_mask`;
    /// an earlier injected `block` that failed leaves none), and only if the
    /// thread's own queue holds `SIGCHLD`, read after the block: only this
    /// stopped thread can take it from there, and no injection can now. If
    /// the setter refuses, the wait keeps its fallback, the injected `block`
    /// after the first probe (rev4 1f), and holds the recorded `SIGCHLD` as
    /// before.
    pub(crate) async fn admit_under_block<T, G>(
        &mut self,
        guest: &mut G,
        committed: KernelSigset,
        recorded: KernelSigset,
        host_timed: KernelSigset,
        published: &mut PublishedWaitMask,
    ) -> Result<KernelSigset, Error>
    where
        T: RunMode,
        G: Guest<Detcore<T>>,
    {
        if (committed | recorded) & !host_timed == 0 {
            return Ok(0);
        }
        if self.needs_block() {
            if self.block_in_place(guest, host_timed).await? {
                publish_wait_mask(guest, self.effective_mask(), published).await;
            } else {
                // Keep today's fallback for this wait.
                self.unblockable = false;
            }
        }
        if recorded == 0 || self.saved_mask.is_none() {
            return Ok(0);
        }
        let state = crate::syscalls::read_guest_group_wait_signal_state(guest)?;
        Ok(recorded & state.thread_pending)
    }

    /// Whether, of the signals that end the wait per `state`, only signals the
    /// scheduler committed in this turn do (`admit`): without them
    /// the wait would go on.
    pub(crate) fn interrupts_only_by_committed(&self, state: &KernelSignalState) -> bool {
        let held = self.held.map_or(0, |held| kernel_sigset_bit(held.signal));
        let interrupting = (state.pending | held) & self.could_interrupt(state);
        (self.committed | self.private) != 0 && interrupting & !self.held_until_return == 0
    }

    /// Whether the caller should still call `block`: it has neither blocked the
    /// guest's signals nor found that it cannot.
    pub(crate) fn needs_block(&self) -> bool {
        self.saved_mask.is_none() && !self.unblockable
    }

    /// The signals that would end the wait natively under the guest's mask, given
    /// the kernel's `state`.
    /// The signals whose pending presence this wait would observe now: those
    /// it consumes, and those that would end it under the guest's mask, or
    /// the wait mask when it has one (`could_interrupt`). Read from the kernel's state in this turn.
    pub(crate) fn observable_now<T, G>(&self, guest: &G) -> Result<KernelSigset, Error>
    where
        T: RunMode,
        G: Guest<Detcore<T>>,
    {
        let state = crate::syscalls::read_guest_group_wait_signal_state(guest)?;
        Ok(self.consumed | self.could_interrupt(&state))
    }

    fn could_interrupt(&self, state: &KernelSignalState) -> KernelSigset {
        let guest_mask = self.wait_mask.or(self.saved_mask).unwrap_or(state.blocked);
        state.interrupting_wait(guest_mask, self.defers_default_stops) & !self.consumed
    }

    /// `interrupted_with_state` without the state, for the tests, which read
    /// their own thread's `/proc` state.
    #[cfg(test)]
    pub(crate) fn interrupted(&self) -> Result<bool, Error> {
        Ok(self
            .interrupted_in(read_wait_signal_state(self.pid, self.tid)?)
            .0)
    }

    /// Whether a signal that would end the wait natively is pending, in which case
    /// the caller returns the call's restart errno, with the kernel's state that
    /// this read, which `inject_absorbing_after` takes as its first read in the same
    /// turn. The guest thread has been stopped inside the call since it was
    /// intercepted, so such a signal arrived while the call was waiting, and Linux
    /// returns the restart errno for that. Linux reports a source that was ready
    /// when the call began, or an argument error, before any pending signal, so
    /// `retry_blocking_wait_with_kernel_signal_state` runs its first probe before
    /// this check (`inject_first_probe`). There, a source that becomes ready in a
    /// later turn in which a signal is also pending is put behind the signal,
    /// because the turn cannot tell which came first. The waits of `select` and
    /// `pselect6` run every probe before this check, as Linux's do_select polls
    /// every descriptor on each pass before it tests for a pending signal. A
    /// signal the wait holds until the call returns (`held_until_return`) never
    /// counts. A signal that the backend holds since `inject_absorbing` absorbed
    /// it counts as pending. A failed read is never returned as the call's errno
    /// (`read_wait_signal_state`).
    pub(crate) fn interrupted_with_state<T, G>(
        &self,
        guest: &G,
    ) -> Result<(bool, KernelSignalState), Error>
    where
        T: RunMode,
        G: Guest<Detcore<T>>,
    {
        Ok(self.interrupted_in(crate::syscalls::read_guest_group_wait_signal_state(guest)?))
    }

    /// [`Self::interrupted_with_state`] given the thread's state.
    fn interrupted_in(&self, state: KernelSignalState) -> (bool, KernelSignalState) {
        let could_interrupt = self.could_interrupt(&state);
        let held = self.held.map_or(0, |held| kernel_sigset_bit(held.signal));
        let held_until_return = self.held_until_return & !self.committed;
        // An admitted private `SIGCHLD` counts against the thread's own queue
        // only (`admit`).
        let interrupting = ((state.pending | held) & !held_until_return
            | state.thread_pending & self.private)
            & could_interrupt;
        if interrupting != 0 {
            tracing::trace!(
                "[tid {}] pending signals {:#x} interrupt a blocking wait",
                self.tid,
                interrupting
            );
        }
        (interrupting != 0, state)
    }

    /// Inject `call`, a probe or a mask change, absorbing the signal stops that do
    /// not end the wait. `Ok` carries the call's own result; `Err` ends the wait.
    ///
    /// A signal that stops the guest around an injection is dequeued from the
    /// kernel and held by the backend, which delivers it when the guest resumes,
    /// and the injection returns a restart errno instead of the call's result.
    /// The backend does not say which signal it holds, so the kernel's state is
    /// read before each injection (in a polling turn of
    /// `retry_blocking_wait_with_kernel_signal_state` under the full mask, the
    /// turn's own read: `inject_absorbing_after`), which names the signal the
    /// kernel dequeues next (`KernelSignalState::next_dequeued`), and again
    /// after a stop. The stop is identified only if exactly that signal left its queue
    /// and the mask and dispositions did not change; it then decides:
    ///
    /// - A signal the wait consumes (`consumed`) is delivered rather than
    ///   consumed. In a wait without a deadline it ends the wait with
    ///   `ERESTARTNOINTR`, and the call runs again, unless the wait holds it
    ///   until the call returns (`held_until_return`), so that its delivery now
    ///   could follow host timing: then the wait ends with a
    ///   [`HeldSignalRefusal`]. In a wait with a deadline (`deadline`) it is
    ///   classified as if the wait did not consume it, by the rules below.
    /// - A signal that would end the wait natively ends it with the restart
    ///   errno, except a signal the wait holds until the call returns
    ///   (`held_until_return`), which is held.
    /// - Any other `SIGCHLD`, and a default job-control stop that the wait
    ///   defers, are held, and so are an ignored signal and a default-ignored
    ///   one. The injection runs again.
    /// - A signal that the wait mask (`with_wait_mask`) blocks is held: Linux
    ///   keeps it pending until the call returns.
    /// - Anything else, which is the backend's own preemption signal, ends the
    ///   wait with `ERESTARTNOINTR`, or is held in a wait with a deadline.
    ///
    /// A pending signal that would end the wait ends it before the injection,
    /// with the restart errno, so it is never held, except by a probe made by
    /// `inject_first_probe`: the first probe of a wait, and every probe of the
    /// waits of `select` and `pselect6`. A stop that cannot be identified, by a
    /// signal that arrived after the read, does not end the wait while the
    /// backend held nothing whose loss matters: the backend holds that signal
    /// in place of any held one and the injection runs again, as the blind
    /// retry before this machinery did, so the wait keeps its deadline and
    /// every check that ends it. Which signal it was would need the backend to
    /// say, so it is recorded only as unidentified (`held_unidentified`), and
    /// it is delivered as the call returns.
    ///
    /// The backend has one slot for a held signal, and a stop replaces what it
    /// holds. A held signal whose loss matters (`HeldKind::Precious`), or one
    /// that could not be identified and so may matter, is never given up for a
    /// result that reads as success, with or without a deadline:
    ///
    /// - An injection that another pending signal would stop is not made. If
    ///   the held signal would end the wait natively, the wait ends with the
    ///   restart errno, as Linux ends it for that signal; otherwise it ends
    ///   with a `HeldSignalRefusal`. The same standard signal on the same queue
    ///   is the exception, because Linux merges the two.
    /// - A stop that cannot be identified, which has already replaced such a
    ///   signal, ends the wait with a `HeldSignalRefusal`.
    /// - After `MAX_ABSORBED_STOPS` absorbed stops, a wait without a deadline
    ///   ends with a `HeldSignalRefusal`, or with `ERESTARTNOINTR` when the
    ///   backend holds nothing whose loss matters. A wait with a deadline,
    ///   whose restart would start the guest's timeout again, absorbs stops
    ///   without a bound.
    ///
    /// Each refusal is a scope reduction. It replaces a transparent
    /// `ERESTARTNOINTR` restart, or, in a wait with a deadline, an injection
    /// that went on and let a stop replace the held signal (round-10 High 1 on
    /// https://github.com/rrnewton/hermit/pull/3361): the restart made the
    /// backend deliver the held signal before the wait completed, at a moment
    /// host timing could set. A complete successful repair preserving signal
    /// information needs additional framework support with the current generic
    /// API. A Detcore-only refusal or capability withdrawal can prevent the
    /// determinism regression.
    ///
    /// In a probe made by `inject_first_probe` that two pending signals would
    /// stop in turn, the first of which would end the wait, the wait ends with
    /// the restart errno before the probe has run, so a ready source, or an
    /// argument error, is reported behind the signal: the order compromise that
    /// a later turn of `retry_blocking_wait_with_kernel_signal_state` already
    /// makes (`interrupted_with_state`).
    pub(crate) async fn inject_absorbing<T, G, S>(
        &mut self,
        guest: &mut G,
        call: S,
    ) -> Result<Result<i64, Errno>, Error>
    where
        T: RunMode,
        G: Guest<Detcore<T>>,
        S: SyscallInfo,
    {
        self.inject_absorbing_from(guest, call, None, false).await
    }

    /// The first probe of a wait, and every probe of the waits of `select` and
    /// `pselect6`, which runs before the turn's `interrupted_with_state` check:
    /// `inject_absorbing`, except that a signal that would end the wait neither
    /// ends it before the injection nor when it stops the injection.
    ///
    /// Linux reports a descriptor that is ready when the call begins, a queued
    /// event, and an argument error before it looks at pending signals:
    /// `do_poll` tests `signal_pending` only when no descriptor is ready, and so
    /// does `core_sys_select`, whose `max_select_fd` first returns `EBADF` for a
    /// descriptor in the sets that is not open; `ep_poll` sends queued events
    /// before it tests it, `do_epoll_wait` rejects a bad descriptor or
    /// `maxevents` first, and `do_sigtimedwait` copies its set first. So the
    /// probe runs even when such a signal is pending. `do_select` also polls
    /// every descriptor on each pass before it tests `signal_pending`, so the
    /// waits of `select` and `pselect6` make every probe this way; once `block`
    /// has blocked every blockable signal, a pending one cannot stop a probe
    /// there, and the check that follows a probe that would block counts it.
    /// A pending signal that the guest does not block stops the injection
    /// before the probe runs; when the stop is identified, the signal is held
    /// as a precious one (`HeldKind::Precious`) and the probe runs again, so
    /// its result stands, and the backend delivers the signal as the call
    /// returns. If the probe would block, the caller's check that follows
    /// counts the held signal (`interrupted_with_state`) and ends the wait with
    /// the restart errno. A stop that cannot be identified is held, as
    /// `inject_absorbing` describes.
    pub(crate) async fn inject_first_probe<T, G, S>(
        &mut self,
        guest: &mut G,
        call: S,
    ) -> Result<Result<i64, Errno>, Error>
    where
        T: RunMode,
        G: Guest<Detcore<T>>,
        S: SyscallInfo,
    {
        self.inject_absorbing_from(guest, call, None, true).await
    }

    /// `inject_absorbing` in a turn whose `interrupted_with_state` read `state`
    /// and found no signal that ends the wait.
    ///
    /// Once `block` has blocked every blockable signal (`saved_mask`), `state`
    /// serves as the first read before the injection, so a polling turn reads
    /// `/proc` once, as it did before injections absorbed stops. The caller must
    /// run nothing between the two that resumes the guest thread or changes its
    /// signal state. `retry_blocking_wait_with_kernel_signal_state`, which serves
    /// ppoll, poll, epoll_pwait, epoll_wait, rt_sigtimedwait and polling futex
    /// waits and is the only caller, runs nothing there. So between the two reads
    /// the guest thread stays stopped and only it can change its own mask, and
    /// with threads sequentialized no other guest thread runs in its turn, so a
    /// signal that arrives meanwhile arrives at a
    /// host-timed moment: sent from outside the guest, or posted by the kernel.
    /// A signal that the full mask blocks stays pending, cannot stop the
    /// injection, and is classified at the next turn's read, as one that arrives
    /// just after a fresh read is. One that the full mask leaves unblocked
    /// (`SIGKILL`, `SIGSTOP`, glibc's two reserved signals, `PERF_EVENT_SIGNAL`)
    /// and that stops the injection is not named by `state`, so the stop is not
    /// identified and is handled as a stop by a signal that arrives just after a
    /// fresh read is. `interrupted_with_state` found
    /// no signal in `state` that ends the wait, so the check before the injection
    /// does not end it either.
    ///
    /// Before `block` takes effect, or when it cannot, the probe runs under the
    /// guest's own mask and a fresh read is taken, so a signal that arrived
    /// after `state` is still identified or ends the wait before the injection.
    pub(crate) async fn inject_absorbing_after<T, G, S>(
        &mut self,
        guest: &mut G,
        call: S,
        state: KernelSignalState,
    ) -> Result<Result<i64, Errno>, Error>
    where
        T: RunMode,
        G: Guest<Detcore<T>>,
        S: SyscallInfo,
    {
        let first = self.saved_mask.is_some().then_some(state);
        self.inject_absorbing_from(guest, call, first, false).await
    }

    /// Adopts a hold this wait hasn't accounted for, by generation: an
    /// injection outside the wait may have filled the slot or overwritten a
    /// hold the wait recorded. Only a proven backend stop in a deadline wait
    /// is harmless.
    fn adopt_unaccounted_hold<T, G>(&mut self, guest: &mut G)
    where
        T: RunMode,
        G: Guest<Detcore<T>>,
    {
        if let reverie::InjectionHeldSignal::Held(held) = guest.injection_held_signal()
            && self.held_generation != Some(held.generation())
        {
            self.held_generation = Some(held.generation());
            self.held_unidentified = None;
            self.held = Some(HeldSignal {
                signal: held.number(),
                queue: None,
                kind: if held.backend_own() && self.deadline {
                    HeldKind::Harmless
                } else {
                    HeldKind::Precious
                },
            });
        }
    }

    /// Records the backend's current hold generation as accounted for.
    fn note_hold_generation<T, G>(&mut self, guest: &mut G)
    where
        T: RunMode,
        G: Guest<Detcore<T>>,
    {
        if let reverie::InjectionHeldSignal::Held(held) = guest.injection_held_signal() {
            self.held_generation = Some(held.generation());
        }
    }

    /// Accounts for a hold the backend took during one injection that no stop
    /// reported, given the kernel's state `before` it. A probe the backend
    /// couldn't run between syscall stops meets a signal's delivery after the
    /// call has already returned, whatever it returned: the kernel dequeued
    /// that signal, so `/proc` no longer shows it and nothing else in the wait
    /// would ever see it. Left unaccounted, a kernel-ended probe would look
    /// like an ending the kernel owned outright, and a would-block probe
    /// would leave the wait running to its deadline, or forever, with the
    /// interrupting signal in the backend's slot.
    ///
    /// `kernel_ended` keeps the two holds apart. A signal taken while the
    /// temporary mask still had its restore pending reached the backend under
    /// that mask, so it joins `kernel_ended_held`; any other outcome had the
    /// guest's own mask back by then, so the signal joins `held`, where the
    /// turn's check counts it as pending. A new hold that replaced one whose
    /// loss matters refuses, as a stop that replaced it would.
    ///
    /// The replacement check runs before the outcome split, because the
    /// backend's single slot has already overwritten whatever it held by the
    /// time this sees a new generation. A proven backend notification isn't a
    /// guest signal, but it still took that slot, so it clears a harmless
    /// record rather than leave the wait naming a signal nobody holds.
    ///
    /// Only ptrace and e9patch declare
    /// `supports_blocked_wait_signal_interruption` today, and e9patch runs
    /// under the ptrace tracer, whose `injection_held_signal` answers `Held`
    /// or `None`. The capability doesn't promise hold tracking, though, and a
    /// planned backend would inherit `Unknown`, so a kernel-ended probe on
    /// one fails closed instead of approving an ending it couldn't examine.
    /// Bits that merely departed `/proc` wouldn't prove a hold in any case.
    fn account_for_changed_hold(
        &mut self,
        before: &KernelSignalState,
        held_before: reverie::InjectionHeldSignal,
        held_after: reverie::InjectionHeldSignal,
        kernel_ended: bool,
    ) -> Result<(), Error> {
        let held = match held_after {
            reverie::InjectionHeldSignal::None => return Ok(()),
            reverie::InjectionHeldSignal::Unknown => {
                if kernel_ended {
                    self.kernel_ended_hold_unknown = true;
                }
                return Ok(());
            }
            reverie::InjectionHeldSignal::Held(held) => held,
        };
        if matches!(held_before, reverie::InjectionHeldSignal::Held(previous)
            if previous.generation() == held.generation())
        {
            return Ok(());
        }
        if self.holds_precious() {
            return Err(self.refusal(Some(held.number()), HeldSignalLoss::Replaced));
        }
        if held.backend_own() {
            self.held = None;
            self.held_unidentified = None;
            return Ok(());
        }
        if kernel_ended {
            self.kernel_ended_held |= kernel_sigset_bit(held.number());
            return Ok(());
        }
        let bit = kernel_sigset_bit(held.number());
        let default_ignored = [libc::SIGCONT, libc::SIGURG, libc::SIGWINCH]
            .into_iter()
            .fold(0, |set, signal| set | kernel_sigset_bit(signal));
        self.held_unidentified = None;
        self.held = Some(HeldSignal {
            signal: held.number(),
            queue: None,
            kind: if (before.ignored | (default_ignored & !before.caught)) & bit != 0 {
                HeldKind::Harmless
            } else {
                HeldKind::Precious
            },
        });
        Ok(())
    }

    /// `inject_absorbing`, taking `first`, if any, as the state read before the
    /// first injection. For `first_probe`, a signal that would end the wait does
    /// not end it, and one that stops the injection is held
    /// (`inject_first_probe`).
    async fn inject_absorbing_from<T, G, S>(
        &mut self,
        guest: &mut G,
        call: S,
        mut first: Option<KernelSignalState>,
        first_probe: bool,
    ) -> Result<Result<i64, Errno>, Error>
    where
        T: RunMode,
        G: Guest<Detcore<T>>,
        S: SyscallInfo,
    {
        // Each absorbed stop takes one signal off a kernel queue, so only signals
        // sent faster than the injections run can reach this. A wait with a
        // deadline has no bound, as the blind retry before this machinery had
        // none: ending it would start its timeout again (`deadline`).
        const MAX_ABSORBED_STOPS: usize = 64;
        let mut absorbed = 0;
        loop {
            let before = match first.take() {
                Some(state) => state,
                None => crate::syscalls::read_guest_group_wait_signal_state(guest)?,
            };
            if self.own_mask.is_none() && self.saved_mask.is_none() {
                self.own_mask = Some(before.blocked);
            }
            let ends_wait = self.could_interrupt(&before) & !self.held_until_return;
            if !first_probe && before.pending & ends_wait != 0 {
                return Err(self.restart_errno.into());
            }
            self.adopt_unaccounted_hold(guest);
            let next = before.next_dequeued(before.blocked);
            if let Some((signal, queue)) = next
                && self.would_replace_precious(signal, queue)
            {
                if let Some(held) = self.held
                    && self.held_ends_wait(&before, held.signal)
                {
                    tracing::trace!(
                        "[tid {}] signal {} would replace the held signal {}, which ends the wait",
                        self.tid,
                        signal,
                        held.signal
                    );
                    return Err(held_signal_restart_errno(self.restart_errno, held.signal).into());
                }
                // Round-10 High 1 on https://github.com/rrnewton/hermit/pull/3361:
                // this used to end a wait without a deadline with ERESTARTNOINTR,
                // and let a wait with one go on and lose the held signal.
                tracing::trace!(
                    "[tid {}] signal {} would replace the held signal {:?}; the wait is refused",
                    self.tid,
                    signal,
                    self.held
                );
                return Err(self.refusal(Some(signal), HeldSignalLoss::Replaced));
            }
            let held_before = guest.injection_held_signal();
            let result = guest.inject(call).await;
            self.note_hold_generation(guest);
            let held_after = guest.injection_held_signal();
            let Err(errno) = result else {
                self.account_for_changed_hold(&before, held_before, held_after, false)?;
                return Ok(result);
            };
            if !probe_was_interrupted_by_signal(errno) {
                self.account_for_changed_hold(&before, held_before, held_after, false)?;
                return Ok(result);
            }
            let after = crate::syscalls::read_guest_group_wait_signal_state(guest)?;
            // A probe that carries the call's temporary mask, as a masked
            // ppoll's does (`with_wait_mask`), and that the kernel itself
            // ended, for a pending signal the mask lets in, leaves that mask
            // installed with its restore pending until the signal is delivered
            // as the guest resumes, so `/proc` reports a mask other than the one
            // before the injection. That ERESTARTNOHAND is the call's own
            // result, not a stop, and no injection may follow it: a repeated
            // probe would save the temporary mask as the guest's
            // (https://github.com/rrnewton/reverie/issues/1003). A pselect6
            // wait's probes carry no mask, so this never holds for one.
            if self.wait_mask.is_some()
                && errno == Errno::ERESTARTNOHAND
                && after.blocked != before.blocked
            {
                self.account_for_changed_hold(&before, held_before, held_after, true)?;
                return Ok(result);
            }
            let identified =
                identified_stop(&before, &after, held_before, guest.injection_held_signal());
            let Ok(IdentifiedStop {
                signal,
                queue,
                backend_own,
            }) = identified
            else {
                let Err(reason) = identified else {
                    unreachable!()
                };
                // A signal that `before` did not show stopped the injection. The
                // backend holds it in place of any held one and delivers it when
                // the guest resumes, but `/proc` cannot name it. If the backend
                // held a signal whose loss matters, or one it could not identify
                // either, that signal is gone, and the wait is refused. Otherwise
                // the wait goes on and the injection runs again, as the blind
                // retry before this machinery did, so the wait keeps its
                // deadline; the signals that `/proc` still shows are classified
                // as before, and every check that ends the wait still runs at
                // the read before the injection and at each turn's
                // `interrupted_with_state`.
                if self.holds_precious() {
                    tracing::trace!(
                        "[tid {}] a signal stop that cannot be identified ({}) replaced the held signal {:?}; the wait is refused",
                        self.tid,
                        reason.label(),
                        self.held
                    );
                    return Err(self.refusal_with_stop(
                        None,
                        HeldSignalLoss::UnidentifiedStop,
                        reason,
                    ));
                }
                if !self.deadline && absorbed >= MAX_ABSORBED_STOPS {
                    // The backend now holds the unidentified signal.
                    self.held = None;
                    self.held_unidentified = Some(reason);
                    return Err(self.refusal(None, HeldSignalLoss::StopBound));
                }
                absorbed += 1;
                tracing::trace!(
                    "[tid {}] a signal stop that cannot be identified ({}) is held; the injection runs again",
                    self.tid,
                    reason.label()
                );
                self.held = None;
                self.held_unidentified = Some(reason);
                continue;
            };
            // A stop with no queue wasn't pending at the read before the
            // injection, so the guard above never saw what it replaced.
            if queue.is_none() && self.holds_precious() {
                tracing::trace!(
                    "[tid {}] signal {} stopped an injection and replaced the held signal {:?}; the wait is refused",
                    self.tid,
                    signal,
                    self.held
                );
                return Err(self.refusal(Some(signal), HeldSignalLoss::Replaced));
            }
            let bit = kernel_sigset_bit(signal);
            let verdict = match self.stop_verdict(&before, signal, backend_own) {
                // A probe made by `inject_first_probe` holds a signal that would
                // end the wait and runs again.
                StopVerdict::End(_)
                    if first_probe
                        && self.consumed & bit == 0
                        && self.could_interrupt(&before) & bit != 0 =>
                {
                    StopVerdict::Absorb(HeldKind::Precious)
                }
                verdict => verdict,
            };
            match verdict {
                StopVerdict::Absorb(kind) => {
                    let kind = self.held.map_or(kind, |held| held.kind.max(kind));
                    let unidentified = self.held_unidentified.take();
                    self.held = Some(HeldSignal {
                        signal,
                        queue,
                        kind,
                    });
                    self.held_unidentified = None;
                    if !self.deadline && absorbed >= MAX_ABSORBED_STOPS {
                        if kind == HeldKind::Precious || unidentified.is_some() {
                            self.held_unidentified = unidentified;
                            return Err(self.refusal(None, HeldSignalLoss::StopBound));
                        }
                        return Err(Errno::ERESTARTNOINTR.into());
                    }
                    absorbed += 1;
                    tracing::trace!(
                        "[tid {}] signal {} stopped an injection and is held ({:?})",
                        self.tid,
                        signal,
                        kind
                    );
                }
                // A signal that a wait without a deadline consumes, delivered
                // rather than returned: refused when the wait holds it until the
                // call returns, or when it replaced a held signal whose loss
                // matters, and otherwise ended with ERESTARTNOINTR (stop_verdict).
                StopVerdict::End(_)
                    if !self.deadline
                        && self.consumed & bit != 0
                        && (self.held_until_return & bit != 0 || self.holds_precious()) =>
                {
                    tracing::trace!(
                        "[tid {}] consumed signal {} stopped an injection; the wait is refused",
                        self.tid,
                        signal
                    );
                    return Err(self.refusal(Some(signal), HeldSignalLoss::Consumed));
                }
                // The backend holds `signal`, which stopped the injection.
                StopVerdict::End(errno) => {
                    return Err(held_signal_restart_errno(errno, signal).into());
                }
            }
        }
    }

    /// What a stop by `signal` means for the wait, given the kernel's state
    /// `before` the injection (see `inject_absorbing`).
    fn stop_verdict(
        &self,
        before: &KernelSignalState,
        signal: i32,
        backend_own: bool,
    ) -> StopVerdict {
        // A stop the backend proved is its own isn't a guest signal, and
        // `interrupting` already excludes it. The number alone wouldn't prove
        // that, since a guest can send the timer number itself and Hermit
        // promises its default action, so only the backend's proof earns this.
        if backend_own {
            return if self.deadline {
                StopVerdict::Absorb(HeldKind::Harmless)
            } else {
                StopVerdict::End(Errno::ERESTARTNOINTR)
            };
        }
        let bit = kernel_sigset_bit(signal);
        let interrupts = if self.consumed & bit != 0 {
            if !self.deadline {
                return StopVerdict::End(Errno::ERESTARTNOINTR);
            }
            // The backend delivers the signal rather than the wait consuming it,
            // as Linux does for one the guest does not block, so it is classified
            // as if the wait did not consume it.
            let guest_mask = self.wait_mask.or(self.saved_mask).unwrap_or(before.blocked);
            before.interrupting_wait(guest_mask, self.defers_default_stops) & bit != 0
        } else {
            self.could_interrupt(before) & bit != 0
        };
        if interrupts {
            return if self.held_until_return & bit != 0 {
                StopVerdict::Absorb(HeldKind::Precious)
            } else {
                StopVerdict::End(self.restart_errno)
            };
        }
        if signal == libc::SIGCHLD
            || (self.defers_default_stops && before.default_job_control_stops() & bit != 0)
        {
            return StopVerdict::Absorb(HeldKind::Precious);
        }
        let default_ignored = [libc::SIGCONT, libc::SIGURG, libc::SIGWINCH]
            .into_iter()
            .fold(0, |set, signal| set | kernel_sigset_bit(signal));
        if (before.ignored | (default_ignored & !before.caught)) & bit != 0 {
            return StopVerdict::Absorb(HeldKind::Harmless);
        }
        // A signal that the wait mask blocks, and the guest's own mask does
        // not, can stop an injection that runs before `block` takes effect.
        // Linux keeps it pending for the whole call, under the temporary mask,
        // and delivers it as the call returns, so it is held and never ends
        // the wait (review of
        // https://github.com/rrnewton/hermit/pull/4051).
        if self.deadline || self.wait_mask.is_some_and(|mask| mask & bit != 0) {
            StopVerdict::Absorb(HeldKind::Precious)
        } else {
            StopVerdict::End(Errno::ERESTARTNOINTR)
        }
    }

    /// Whether an injection that `signal`, pending on `queue`, stops would make
    /// the backend drop a held signal whose delivery matters
    /// (`HeldKind::Precious`), or one it could not identify, which may matter
    /// (`held_unidentified`). Linux merges a standard signal into the same one
    /// pending on the same queue, so that one replaces nothing.
    fn would_replace_precious(&self, signal: i32, queue: SignalQueue) -> bool {
        self.held_unidentified.is_some()
            || self.held.is_some_and(|held| {
                held.kind == HeldKind::Precious
                    && !(signal == held.signal
                        && held.queue == Some(queue)
                        && signal < KERNEL_SIGRTMIN)
            })
    }

    /// Whether the backend holds a signal whose loss matters
    /// (`HeldKind::Precious`), or one it could not identify, which may matter.
    fn holds_precious(&self) -> bool {
        self.held_unidentified.is_some()
            || self
                .held
                .is_some_and(|held| held.kind == HeldKind::Precious)
    }

    /// The `HeldSignalRefusal` where an unidentified stop caused the loss, so
    /// the text can name that stop's own reason beside any earlier one.
    fn refusal_with_stop(
        &self,
        replacing: Option<i32>,
        loss: HeldSignalLoss,
        stop: UnidentifiedReason,
    ) -> Error {
        Error::Tool(anyhow::Error::new(HeldSignalRefusal {
            wait: None,
            held: self.held.map(|held| held.signal),
            replacing,
            loss,
            unidentified: self.held_unidentified,
            stop_unidentified: Some(stop),
        }))
    }

    /// The `HeldSignalRefusal` that ends the wait, naming the signal the backend
    /// holds, if known, and `replacing`, the one that would replace it or that
    /// stopped the injection.
    fn refusal(&self, replacing: Option<i32>, loss: HeldSignalLoss) -> Error {
        Error::Tool(anyhow::Error::new(HeldSignalRefusal {
            wait: None,
            held: self.held.map(|held| held.signal),
            replacing,
            loss,
            unidentified: self.held_unidentified,
            stop_unidentified: None,
        }))
    }

    /// Whether a held `signal` would end the wait natively, given the kernel's
    /// state `before` an injection: it could interrupt the wait, and the wait
    /// does not hold it until the call returns (`held_until_return`).
    fn held_ends_wait(&self, before: &KernelSignalState, signal: i32) -> bool {
        self.could_interrupt(before) & !self.held_until_return & kernel_sigset_bit(signal) != 0
    }

    /// The refusal for a masked wait that a signal is ending, given the
    /// kernel's `state` at that ending, or `None` where Hermit can keep what
    /// Linux gives (`HeldSignalLoss::MaskedDelivery`).
    ///
    /// Linux installs the temporary mask for the whole call, so a signal it
    /// blocks stays pending through the interrupting signal's handler. A
    /// probed wait only has that mask inside each probe. Between probes the
    /// kernel holds the guest's own mask, and an interrupting signal both
    /// masks admit can stop a probe before the kernel installs the temporary
    /// one; the backend then holds it and delivers it under the guest's own
    /// mask, where the blocked signal is admitted and can nest inside the
    /// handler. The same guest state can also reach the kernel ending the
    /// probe itself, correctly, or a stop the wait cannot identify, which
    /// already refused. Host timing chose among those, so a recorded refusal
    /// for this state sometimes completed with Linux's line and the wrong
    /// handler mask. This decides from the state alone instead, and the
    /// caller asks it at every signal ending of the wait.
    ///
    /// The condition stays narrow. Nothing is refused unless a signal the
    /// temporary mask blocks, the guest's own mask admits, and whose delivery
    /// matters is pending or held, so an empty temporary mask and one that
    /// only narrows the guest's own never refuse here. A signal only the
    /// temporary mask lets in cannot stop a probe, and an ignored one is
    /// discarded on resume, so an ending the kernel provably owned stays
    /// safe. A fatal signal beside a blocked caught one does lose to the
    /// refusal, even though both routes end in death: telling that apart
    /// from a fatal signal beside a caught one only the temporary mask
    /// admits needs more than this state, and the scope reduction is the
    /// honest answer for now. A ready descriptor and a timeout never reach
    /// here, because no signal ended the wait, while every restart that
    /// resumes the guest does, `ERESTARTNOINTR` included.
    pub(crate) fn masked_delivery_refusal(&self, state: &KernelSignalState) -> Option<Error> {
        let wait_mask = self.wait_mask?;
        let own_mask = self.saved_mask.or(self.own_mask)?;
        let held = self.held.map_or(0, |held| kernel_sigset_bit(held.signal));
        let blocked = (state.pending | held) & wait_mask & state.interrupting(own_mask);
        if blocked == 0 {
            return None;
        }
        // Only an ending this wait can prove the kernel owned is safe: the
        // kernel left the temporary mask installed with its restore pending,
        // the backend holds nothing and nothing went unidentified, and no
        // signal both masks admit, whose delivery matters, is pending. That
        // last clause is what keeps the decision off host timing, since the
        // same pending set could have stopped the probe and been held. An
        // ignored signal the kernel ended the probe for passes, because
        // Linux discards it and restarts the call with the blocked signal
        // still pending, and so does a signal only the temporary mask lets
        // in. Every other ending resumes the guest, or delivers a held
        // signal, under its own mask while the blocked signal is admitted.
        if state.blocked == wait_mask
            && held == 0
            && self.held_unidentified.is_none()
            && !self.kernel_ended_hold_unknown
            && (state.pending | self.kernel_ended_held) & state.interrupting(wait_mask) & !own_mask
                == 0
        {
            return None;
        }
        let at_risk = blocked.trailing_zeros() as i32 + 1;
        Some(self.refusal(Some(at_risk), HeldSignalLoss::MaskedDelivery))
    }
    /// Block every blockable signal for the rest of the wait, and keep blocked the
    /// signals the guest blocks itself, which the blockable set leaves out (the C
    /// library's reserved signals). `scratch` is a guest cell for the mask when
    /// the caller holds the only scratch-stack guard; otherwise a fresh guard is
    /// taken. The change goes through `inject_absorbing`, so a signal that stops
    /// it is handled as one that stops a probe. If that ends the wait, the guest's
    /// mask is still recorded, and the caller's final `restore` reads the
    /// kernel's mask and puts the guest's back if the change took effect.
    ///
    /// If the mask cannot be changed for another reason, the guest's mask is
    /// unchanged and no wait call can return that error, so the wait continues
    /// with every probe under the guest's own mask, as the first probe runs, and
    /// `block` is not tried again (`needs_block`). `interrupted_with_state` reads
    /// that mask from the kernel each turn. The scratch-stack commit fails this
    /// way on a guest stack with no room below its stack pointer
    /// (https://github.com/rrnewton/hermit/issues/3328); poll and epoll_wait
    /// probes need no scratch of their own, so for them this is the first need.
    pub(crate) async fn block<'a, T, G>(
        &mut self,
        guest: &mut G,
        scratch: Option<AddrMut<'a, KernelSigset>>,
    ) -> Result<(), Error>
    where
        T: RunMode,
        G: Guest<Detcore<T>>,
    {
        let guest_mask = crate::syscalls::read_guest_group_wait_signal_state(guest)?.blocked;
        let mask = blocked_signal_mask() | guest_mask;
        let result = match scratch {
            Some(cell) => match guest.memory().write_value(cell, &mask) {
                Ok(()) => {
                    self.inject_absorbing(guest, set_signal_mask_call(cell.into()))
                        .await
                }
                Err(errno) => Ok(Err(errno)),
            },
            None => {
                let mut stack = guest.stack().await;
                let cell = stack.push(mask);
                match stack.commit() {
                    Ok(_guard) => {
                        self.inject_absorbing(guest, set_signal_mask_call(cell))
                            .await
                    }
                    Err(_) => Ok(Err(Errno::EFAULT)),
                }
            }
        };
        match result {
            Ok(Ok(_)) => {
                self.saved_mask = Some(guest_mask);
                Ok(())
            }
            Ok(Err(errno)) => {
                tracing::debug!(
                    "[tid {}] cannot block signals for a wait ({}); its probes run under the \
                     guest's mask",
                    self.tid,
                    errno
                );
                self.unblockable = true;
                Ok(())
            }
            Err(error) => {
                self.saved_mask = Some(guest_mask);
                Err(error)
            }
        }
    }

    /// Block every blockable signal until restored, as `block` does,
    /// but through `Guest::set_blocked_signals`: no guest code runs, so no
    /// pending signal is taken from the kernel's queues, and every one stays
    /// there for the kernel to deliver, in its own order, once `restore` puts
    /// the guest's mask back. `block` instead injects `rt_sigprocmask`, which a
    /// pending signal can stop before it runs, moving that signal into the
    /// backend's single held slot, where a second one replaces it
    /// (https://github.com/rrnewton/hermit/issues/4273, stage 2). No scratch
    /// memory is needed, here or in `restore` (the Claude review of the R2b-2
    /// design, M1).
    ///
    /// `host_timed` is the turn's host-timed signals, held until the call
    /// returns as `hold_until_return` holds them.
    ///
    /// Returns whether the mask is now blocked. A refusal changes nothing
    /// (`MaskChangeRefused::Unsupported`, `RestorePending`), and neither does a
    /// failure that put the old mask back, so the wait goes on under the
    /// guest's own mask, as before this existed. A failure that leaves the mask
    /// unknown ends the run before the guest resumes
    /// ([`BlockedWaitSignalError::MaskNotRestored`]).
    pub(crate) async fn block_in_place<T, G>(
        &mut self,
        guest: &mut G,
        host_timed: KernelSigset,
    ) -> Result<bool, Error>
    where
        T: RunMode,
        G: Guest<Detcore<T>>,
    {
        // As `install_turn_mask` does for `writev`: the signals a host-timed
        // source can post (`host_timed`) are held until the call returns, so a
        // fallback injected restoration holds one that stops it
        // (`absorb_restoration_stop`) rather than counting it lost.
        self.hold_until_return(host_timed);
        let guest_mask = crate::syscalls::read_guest_group_wait_signal_state(guest)?.blocked;
        match guest
            .set_blocked_signals(blocked_signal_mask() | guest_mask)
            .await
        {
            Ok(old) => {
                self.saved_mask = Some(old);
                self.blocked_in_place = true;
                Ok(true)
            }
            Err(MaskChangeRefused::Failed {
                errno,
                mask_unknown: true,
            }) => Err(self.mask_not_restored(1, Some(errno))),
            Err(refused) => {
                tracing::debug!(
                    "[tid {}] cannot block signals in place for a wait ({}); its attempts run \
                     under the guest's mask",
                    self.tid,
                    refused
                );
                // Not tried again for this wait (`needs_block`).
                self.unblockable = true;
                Ok(false)
            }
        }
    }

    /// The error that ends the run when the guest's mask cannot be put back.
    fn mask_not_restored(&self, attempts: usize, last_error: Option<Errno>) -> Error {
        Error::Tool(anyhow::Error::new(
            BlockedWaitSignalError::MaskNotRestored {
                pid: self.pid,
                tid: self.tid,
                attempts,
                last_error,
            },
        ))
    }

    /// Release an in-place probe mask before yielding, without executing guest
    /// code. Linux's `PTRACE_SETSIGMASK` updates the stopped task's mask and
    /// leaves pending recalculation until resume (`kernel/ptrace.c`, v7.1.3),
    /// so a queued signal stays visible for the next protected probe.
    ///
    /// Unlike final `restore`, this cannot fall back to an injection: a signal
    /// stopping that injection could disappear into the backend's held slot
    /// before the next turn reads it. A known-unchanged refusal retains the
    /// saved state for final cleanup but is fatal to this retry loop. An unknown
    /// mask is fatal without any further speculative restoration.
    async fn release_probe_mask_in_place<T, G>(&mut self, guest: &mut G) -> Result<(), Error>
    where
        T: RunMode,
        G: Guest<Detcore<T>>,
    {
        let Some(guest_mask) = self.saved_mask else {
            // An initial refusal to block still takes the original unmasked
            // fallback; there is no private mask to release in that case.
            return Ok(());
        };
        if !self.blocked_in_place {
            return Err(self.mask_not_restored(0, None));
        }
        match guest.set_blocked_signals(guest_mask).await {
            Ok(_) => {
                self.saved_mask = None;
                self.blocked_in_place = false;
                Ok(())
            }
            Err(MaskChangeRefused::Gone) => {
                self.saved_mask = None;
                self.blocked_in_place = false;
                // The same unobserved outcome as read_wait_signal_state for
                // a vanished task. Do not hand off or probe it again merely
                // to rediscover the exit through procfs.
                Err(Errno::ERESTARTNOINTR.into())
            }
            Err(MaskChangeRefused::Failed {
                errno,
                mask_unknown: true,
            }) => {
                self.saved_mask = None;
                self.blocked_in_place = false;
                Err(self.mask_not_restored(1, Some(errno)))
            }
            Err(refused) => {
                let errno = match refused {
                    MaskChangeRefused::Failed { errno, .. } => Some(errno),
                    _ => None,
                };
                Err(self.mask_not_restored(1, errno))
            }
        }
    }

    /// Put back the guest's mask, if `block` replaced it. A signal can stop the guest
    /// around the call, before or after it takes effect, so success is read back
    /// from the kernel and the call is repeated until the kernel reports the
    /// guest's mask. The guest never resumes with every signal blocked: if the
    /// mask cannot be put back, the run ends with
    /// [`BlockedWaitSignalError::MaskNotRestored`].
    ///
    /// The backend holds the signal that stops one of these injections, in place
    /// of any it held, as it does for a probe (`inject_absorbing`). Each such
    /// stop is recorded from the read before the injection and the read after it
    /// (`absorb_restoration_stop`). If one replaced a held signal whose loss
    /// matters, or one that could not be identified, the mask is still put back
    /// and then the first such loss is returned as a [`HeldSignalRefusal`]
    /// (`HeldSignalLoss::Restoration`), which the caller turns into the wait's
    /// result (`result_after_restore`). Round-11 High F1 on
    /// https://github.com/rrnewton/hermit/pull/3361: these stops used to be
    /// retried without that check, so the held signal was lost silently.
    pub(crate) async fn restore<'a, T, G>(
        &mut self,
        guest: &mut G,
        scratch: Option<AddrMut<'a, KernelSigset>>,
    ) -> Result<(), Error>
    where
        T: RunMode,
        G: Guest<Detcore<T>>,
    {
        let Some(guest_mask) = self.saved_mask else {
            return Ok(());
        };
        // A mask `block_in_place` installed goes back the same way, with no
        // injection, so no signal can stop the restoration and none is held.
        // That call is refused under the same rules as the block; a refusal
        // or a failure that left the mask as it was falls back to the
        // injected restoration below, which needs scratch memory (the Codex
        // and Claude reviews of https://github.com/rrnewton/reverie/pull/1083,
        // F4).
        if std::mem::take(&mut self.blocked_in_place) {
            match guest.set_blocked_signals(guest_mask).await {
                Ok(_) | Err(MaskChangeRefused::Gone) => {
                    self.saved_mask = None;
                    return Ok(());
                }
                Err(MaskChangeRefused::Failed {
                    errno,
                    mask_unknown: true,
                }) => {
                    self.saved_mask = None;
                    return Err(self.mask_not_restored(1, Some(errno)));
                }
                Err(refused) => {
                    tracing::debug!(
                        "[tid {}] cannot restore the mask in place ({}); injecting it",
                        self.tid,
                        refused
                    );
                }
            }
        }
        // `stop_verdict` reads the guest's mask from `saved_mask`, so it is cleared
        // only once the restoration has ended.
        let restored = self.restore_mask(guest, guest_mask, scratch).await;
        self.saved_mask = None;
        restored
    }

    /// `restore`, for a wait whose guest mask is `guest_mask`.
    async fn restore_mask<'a, T, G>(
        &mut self,
        guest: &mut G,
        guest_mask: KernelSigset,
        scratch: Option<AddrMut<'a, KernelSigset>>,
    ) -> Result<(), Error>
    where
        T: RunMode,
        G: Guest<Detcore<T>>,
    {
        // Under the all-blocked mask only a signal that cannot be blocked (SIGKILL,
        // SIGSTOP) can stop the call before it takes effect, and each such stop needs
        // another signal sent, so a bound this large is never reached in practice.
        const ATTEMPTS: usize = 16;
        let mut attempts = 0;
        let mut last_error = None;
        // The kernel's state before an injection that a signal stopped, until the
        // next read records the stop.
        let mut stopped = None;
        // The first held signal that a stop replaced, as the refusal to return once
        // the mask is back.
        let mut loss = None;
        self.adopt_unaccounted_hold(guest);
        while attempts < ATTEMPTS {
            let state = crate::syscalls::read_guest_group_wait_signal_state(guest)?;
            if let Some(before) = stopped.take() {
                let (before, held_before) = before;
                let replaced = self.absorb_restoration_stop(
                    &before,
                    &state,
                    held_before,
                    guest.injection_held_signal(),
                );
                loss = loss.or(replaced);
            }
            if state.blocked == guest_mask {
                return loss.map_or(Ok(()), Err);
            }
            attempts += 1;
            let held_before = guest.injection_held_signal();
            match inject_signal_mask(guest, guest_mask, scratch).await {
                Ok(()) => return loss.map_or(Ok(()), Err),
                // Stopped by a signal: the next read records the stop and decides
                // whether the mask took effect.
                Err(errno) if probe_was_interrupted_by_signal(errno) => {
                    last_error = Some(errno);
                    stopped = Some((state, held_before));
                }
                // The call could not run, so the mask is unchanged.
                Err(errno) => {
                    last_error = Some(errno);
                    break;
                }
            }
        }
        let state = crate::syscalls::read_guest_group_wait_signal_state(guest)?;
        if let Some((before, held_before)) = stopped.take() {
            let replaced = self.absorb_restoration_stop(
                &before,
                &state,
                held_before,
                guest.injection_held_signal(),
            );
            loss = loss.or(replaced);
        }
        if state.blocked == guest_mask {
            return loss.map_or(Ok(()), Err);
        }
        Err(Error::Tool(anyhow::Error::new(
            BlockedWaitSignalError::MaskNotRestored {
                pid: self.pid,
                tid: self.tid,
                attempts,
                last_error,
            },
        )))
    }

    /// Record a signal stop of an injection of `restore`, given the kernel's state
    /// `before` the injection and `after` it, as `inject_absorbing` records a stop
    /// of a probe: the backend holds the signal that stopped it in place of any it
    /// held. Returns the `HeldSignalRefusal` when that replaced a held signal
    /// whose loss matters, or one that could not be identified
    /// (`would_replace_precious`, `holds_precious`), naming the held signal as it
    /// was before the stop.
    ///
    /// A stop is identified only when exactly the signal that the kernel would
    /// take next under the mask `before` left its queue and the mask did not
    /// change (`stop_took_only`); a stop after which the mask took effect, or one
    /// that `before` did not show, is recorded as unidentified. The call's result
    /// is already decided, so a signal that would have ended the wait is kept as
    /// one whose delivery matters.
    fn absorb_restoration_stop(
        &mut self,
        before: &KernelSignalState,
        after: &KernelSignalState,
        held_before: reverie::InjectionHeldSignal,
        held_after: reverie::InjectionHeldSignal,
    ) -> Option<Error> {
        let identified = identified_stop(before, after, held_before, held_after);
        let Ok(IdentifiedStop {
            signal,
            queue,
            backend_own,
        }) = identified
        else {
            let Err(reason) = identified else {
                unreachable!()
            };
            let loss = self
                .holds_precious()
                .then(|| self.refusal_with_stop(None, HeldSignalLoss::Restoration, reason));
            tracing::trace!(
                "[tid {}] a signal stop that cannot be identified ({}) stopped the mask restoration; it replaced the held signal {:?}",
                self.tid,
                reason.label(),
                self.held
            );
            self.held = None;
            self.held_unidentified = Some(reason);
            return loss;
        };
        let loss = (queue.map_or(self.holds_precious(), |queue| {
            self.would_replace_precious(signal, queue)
        }))
        .then(|| self.refusal(Some(signal), HeldSignalLoss::Restoration));
        let kind = match self.stop_verdict(before, signal, backend_own) {
            StopVerdict::Absorb(kind) => kind,
            // The call's result is decided, so a proven backend stop that
            // would end a non-deadline wait is harmless here rather than
            // precious over the next restoration stop.
            StopVerdict::End(_) if backend_own => HeldKind::Harmless,
            StopVerdict::End(_) => HeldKind::Precious,
        };
        let kind = self.held.map_or(kind, |held| held.kind.max(kind));
        tracing::trace!(
            "[tid {}] signal {} stopped the mask restoration and is held ({:?}) in place of {:?}",
            self.tid,
            signal,
            kind,
            self.held
        );
        self.held = Some(HeldSignal {
            signal,
            queue,
            kind,
        });
        self.held_unidentified = None;
        loss
    }
}

/// The wait's result once `restore` has put the guest's mask back. A
/// [`HeldSignalRefusal`] from the restoration (`HeldSignalLoss::Restoration`)
/// replaces `result`, as a loss during the wait does, unless `result` is
/// already such a refusal, which came first, or a fatal mask-restoration
/// failure. Cleanup must not turn that failure into an unsupported-operation
/// restart through `refuse_held_signal_loss`. Every other
/// restoration error, such as [`BlockedWaitSignalError::MaskNotRestored`], is
/// returned as the error that ends the run, as before.
pub(crate) fn result_after_restore(
    restored: Result<(), Error>,
    result: Result<i64, Error>,
) -> Result<Result<i64, Error>, Error> {
    let is_refusal =
        |error: &Error| matches!(error, Error::Tool(error) if error.is::<HeldSignalRefusal>());
    let is_mask_failure = |error: &Error| {
        matches!(error, Error::Tool(error) if matches!(
            error.downcast_ref::<BlockedWaitSignalError>(),
            Some(BlockedWaitSignalError::MaskNotRestored { .. })
        ))
    };
    match restored {
        Ok(()) => Ok(result),
        Err(refusal) if is_refusal(&refusal) => match &result {
            Err(error) if is_refusal(error) || is_mask_failure(error) => Ok(result),
            _ => Ok(Err(refusal)),
        },
        Err(error) => Err(error),
    }
}

/// Replace the guest's signal mask with `mask`, written to `scratch` or, when the
/// caller holds no scratch-stack guard, to a fresh one.
async fn inject_signal_mask<'a, T, G>(
    guest: &mut G,
    mask: KernelSigset,
    scratch: Option<AddrMut<'a, KernelSigset>>,
) -> Result<(), Errno>
where
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    match scratch {
        Some(cell) => {
            guest.memory().write_value(cell, &mask)?;
            guest
                .inject(set_signal_mask_call(cell.into()))
                .await
                .map(drop)
        }
        None => {
            let mut stack = guest.stack().await;
            let cell = stack.push(mask);
            let _guard = stack.commit().map_err(|_| Errno::EFAULT)?;
            guest.inject(set_signal_mask_call(cell)).await.map(drop)
        }
    }
}

/// `rt_sigprocmask(SIG_SETMASK, cell, NULL)`.
fn set_signal_mask_call(cell: Addr<'_, KernelSigset>) -> syscalls::RtSigprocmask {
    syscalls::RtSigprocmask::new()
        .with_how(libc::SIG_SETMASK)
        .with_set(Some(cell.cast()))
        .with_oldset(None)
        .with_sigsetsize(KERNEL_SIGSET_SIZE)
}

/// One stop a wait can name, with its queue where `/proc` supplied one and
/// whether the backend proved the signal is its own mechanism's.
#[derive(Debug, Eq, PartialEq)]
struct IdentifiedStop {
    signal: i32,
    queue: Option<SignalQueue>,
    backend_own: bool,
}

/// The signal a stop took, where `/proc`, the backend, or both can name it.
/// Where the backend's hold changed across the injection it names the signal,
/// and `/proc` supplies the queue only when it agrees about the number; a
/// disagreement, a changed mask or disposition, or a second signal gone from
/// a queue withholds identification, as it did before the backend could
/// answer. Only a backend that can't answer leaves `/proc` to decide alone:
/// a tracking backend whose hold didn't change proves this injection took
/// no signal into its slot.
fn identified_stop(
    before: &KernelSignalState,
    after: &KernelSignalState,
    held_before: reverie::InjectionHeldSignal,
    held_after: reverie::InjectionHeldSignal,
) -> Result<IdentifiedStop, UnidentifiedReason> {
    let proc = before
        .next_dequeued(before.blocked)
        .filter(|&(signal, queue)| stop_took_only(before, after, signal, queue));
    let held = match (held_before, held_after) {
        (reverie::InjectionHeldSignal::Unknown, _) | (_, reverie::InjectionHeldSignal::Unknown) => {
            return proc
                .map(|(signal, queue)| IdentifiedStop {
                    signal,
                    queue: Some(queue),
                    backend_own: false,
                })
                .ok_or(UnidentifiedReason::BackendUnknown);
        }
        (reverie::InjectionHeldSignal::Held(_), reverie::InjectionHeldSignal::None) => {
            return Err(UnidentifiedReason::HoldVanished);
        }
        (reverie::InjectionHeldSignal::None, reverie::InjectionHeldSignal::None) => {
            return Err(UnidentifiedReason::BackendHoldsNothing);
        }
        (reverie::InjectionHeldSignal::None, reverie::InjectionHeldSignal::Held(h)) => h,
        (reverie::InjectionHeldSignal::Held(a), reverie::InjectionHeldSignal::Held(b)) => {
            if a.generation() == b.generation() {
                return Err(UnidentifiedReason::GenerationUnchanged);
            }
            b
        }
    };
    if before.blocked != after.blocked
        || before.caught != after.caught
        || before.ignored != after.ignored
    {
        return Err(UnidentifiedReason::MaskOrDispositionsChanged);
    }
    let departed = (before.thread_pending & !after.thread_pending)
        | (before.shared_pending & !after.shared_pending);
    if departed != 0 && departed & kernel_sigset_bit(held.number()) == 0 {
        return Err(UnidentifiedReason::ProcDisagreesWithBackend);
    }
    if departed & !kernel_sigset_bit(held.number()) != 0
        || (before.thread_pending & !after.thread_pending)
            & (before.shared_pending & !after.shared_pending)
            != 0
    {
        return Err(UnidentifiedReason::SecondSignalDeparted);
    }
    // Any signal `proc` names here is the held one: it left its queue, and only
    // the held number did.
    Ok(IdentifiedStop {
        signal: held.number(),
        queue: proc.map(|(_, queue)| queue),
        backend_own: held.backend_own(),
    })
}

/// Whether a signal stop between the kernel states `before` and `after` took
/// exactly `signal` off `queue`: it is no longer there, no other signal left
/// either queue, and the mask and dispositions did not change. Signals may have
/// arrived in between.
fn stop_took_only(
    before: &KernelSignalState,
    after: &KernelSignalState,
    signal: i32,
    queue: SignalQueue,
) -> bool {
    let bit = kernel_sigset_bit(signal);
    let other = match queue {
        SignalQueue::Thread => SignalQueue::Shared,
        SignalQueue::Shared => SignalQueue::Thread,
    };
    before.blocked == after.blocked
        && before.ignored == after.ignored
        && before.caught == after.caught
        && after.queued(queue) & bit == 0
        && before.queued(queue) & !bit & !after.queued(queue) == 0
        && before.queued(other) & !after.queued(other) == 0
}

/// Whether an injected call's error means a signal stopped the guest around it
/// rather than that the call produced a result: the backend's restart errno, or
/// `EINTR` where a backend runs the call itself. None of these calls blocks.
pub(crate) fn probe_was_interrupted_by_signal(errno: Errno) -> bool {
    matches!(
        errno,
        Errno::EINTR
            | Errno::ERESTARTSYS
            | Errno::ERESTARTNOINTR
            | Errno::ERESTARTNOHAND
            | Errno::ERESTART_RESTARTBLOCK
    )
}

pub(crate) async fn record_retry_event<G, C, T>(guest: &mut G, call: C)
where
    C: SyscallInfo,
    T: RunMode,
    G: Guest<Detcore<T>>,
{
    let dettid = guest.thread_state().dettid;
    let cfg = &guest.config();
    if cfg.sequentialize_threads && cfg.observes_schedevents() {
        trace_schedevent(
            guest,
            with_guest_time(
                guest,
                SchedEvent::syscall(dettid, call.number(), SyscallPhase::Polling),
            ),
            true,
        )
        .await;
    }
}

// A helper function for enriching the schedevent with local information.
pub fn with_guest_time<G, T>(guest: &G, event: SchedEvent) -> SchedEvent
where
    G: Guest<Detcore<T>>,
    T: RunMode,
{
    let dettime = &guest.thread_state().thread_logical_time;
    event.with_dettime(dettime)
}

// Enrich the event with the RIP register from the current guest state, but only if it is unset.
pub async fn with_guest_rip<G, T>(guest: &mut G, mut event: SchedEvent) -> SchedEvent
where
    G: Guest<Detcore<T>>,
    T: RunMode,
{
    assert!(event.end_rip.is_none());

    let regs = guest.regs().await;
    let end_rip =
        NonZeroUsize::new(crate::arch::instruction_pointer(&regs).try_into().unwrap()).unwrap();
    event.end_rip = Some(end_rip);
    event
}

// Convert to absolute logical time point for the timeout.
// 0 duration means no timeout, and this will return None.
pub async fn millis_duration_to_absolute_timeout<G: Guest<Detcore<T>>, T: RunMode>(
    guest: &mut G,
    timeout_millis: i32,
) -> Option<LogicalTime> {
    match positive_millis_as_nanos(timeout_millis) {
        Some(timeout_nanos) => nanos_duration_to_absolute_timeout(guest, timeout_nanos).await,
        None => None,
    }
}

/// Milliseconds to nanoseconds for a strictly positive timeout; `None` for the
/// non-positive values Linux treats as "return immediately" (0) or "wait
/// forever" (-1), neither of which is a deadline.
///
/// Kept as a separate, unit-bracketed function on purpose. This conversion was
/// previously inlined as `* 1000` instead of `* 1_000_000`, which made every
/// finite deadline 1000x too short (a 1 ms timeout expired after 1 us). That
/// is invisible in an end-to-end test that only checks a syscall's return
/// value, so the arithmetic is pinned here by `millis_to_nanos_conversion`.
fn positive_millis_as_nanos(timeout_millis: i32) -> Option<u128> {
    (timeout_millis > 0).then(|| (timeout_millis as u128) * 1_000_000)
}

// Convert to absolute logical time point for the timeout.
// 0 duration means no timeout, and this will return None.
pub async fn nanos_duration_to_absolute_timeout<G: Guest<Detcore<T>>, T: RunMode>(
    guest: &mut G,
    timeout_nanos: u128,
) -> Option<LogicalTime> {
    if timeout_nanos > 0 {
        let ns_delta = Duration::from_nanos(timeout_nanos as u64);
        let base_time = thread_observe_time(guest).await;
        let target_time = base_time + ns_delta;
        Some(target_time)
    } else {
        None
    }
}

/// The number of `pollfd` entries `poll` and `ppoll` read. Linux declares
/// their `nfds` parameter `unsigned int`, so only the low 32 bits of the
/// register count; a guest may leave the high word set. Every reader of a
/// guest's pollfd array sizes it from this, never from `nfds` itself.
pub fn poll_nfds(nfds: libc::nfds_t) -> u32 {
    nfds as u32
}

/// The guest process's virtual `RLIMIT_NOFILE` current value, as Detcore
/// keeps it (`ThreadState::resource_limits`), never the host's real limit.
/// Linux checks descriptor numbers and counts against this value in
/// `do_sys_poll` (fs/select.c), `ksys_dup3` and `f_dupfd` (fs/file.c); a
/// forwarded call would be checked against the host's limit instead, so
/// those handlers compare first and answer from the virtual one. The
/// comparison is a pure function of virtual state, the same at record
/// and replay, so a refusal it produces consumes no recording. Every
/// reader of the limit goes through `ResourceLimits::nofile`, here or
/// directly.
pub(crate) fn nofile_limit<G: Guest<Detcore<T>>, T: RunMode>(guest: &G) -> u64 {
    guest
        .thread_state()
        .resource_limits
        .lock()
        .expect("resource limits mutex poisoned")
        .nofile()
}

/// Whether a `poll` or `ppoll` entry count (`poll_nfds`) exceeds `limit`,
/// as `do_sys_poll` refuses it with `EINVAL`: strictly above, so a count
/// at the limit still polls.
pub(crate) fn poll_nfds_exceeds_nofile(nfds: u32, limit: u64) -> bool {
    u64::from(nfds) > limit
}

/// Whether descriptor number `fd` is at or above `limit`, as `ksys_dup3`
/// refuses such a `newfd` with `EBADF` and `f_dupfd` such an `F_DUPFD`
/// argument with `EINVAL`. The kernel's parameters are unsigned, so a
/// negative number is a huge one and also at or above.
pub(crate) fn fd_at_or_above_nofile(fd: i32, limit: u64) -> bool {
    u64::from(fd as u32) >= limit
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The backend drops a handler when its thread dies during a wait, and
    /// the shield with it: that must not panic, though the mask was never put
    /// back (a debug assertion did, and ended the run).
    #[test]
    fn a_shield_dropped_with_its_handler_ends_quietly() {
        drop(IgnoredSignalShield {
            guest_mask: Some(0),
        });
        drop(IgnoredSignalShield::none());
    }

    /// B0's dispatcher predicate is total on a fresh request: only a
    /// finite, non-indefinite `poll`/unmasked `ppoll` with a normalized
    /// descriptor count of zero, outside record/replay and with no
    /// blocked-mask staging, carries the triple; every other shape
    /// leaves the bit clear and claims no mark. The stamped
    /// `poll_deadline` is never consulted, so an infinite or saturated
    /// original timeout stays ineligible beside an armed timerfd (its
    /// finite hint lives only in that stamped field).
    #[test]
    fn no_descriptor_poll_classification_is_dispatcher_owned_and_total() {
        let finite = Some(LogicalTime::from_nanos(1_000_000));
        let classify_stamped = |call: Syscall,
                                timeout: Option<LogicalTime>,
                                recordreplay: bool,
                                mask: Option<u64>,
                                stamped: Option<LogicalTime>| {
            let mut rsrc = Resources::new(DetTid::from_raw(1));
            rsrc.blocked_signal_mask = mask;
            rsrc.poll_deadline = stamped;
            classify_no_descriptor_poll(call, &mut rsrc, timeout, recordreplay);
            (
                rsrc.poll_has_no_descriptors,
                rsrc.polls_guest_state_only,
                rsrc.relies_on_guest_held_marks,
            )
        };
        let classify =
            |call: Syscall, timeout: Option<LogicalTime>, recordreplay: bool, mask: Option<u64>| {
                classify_stamped(call, timeout, recordreplay, mask, None)
            };
        let eligible = (true, true, false);
        let ineligible = (false, false, false);

        #[cfg(target_arch = "x86_64")]
        {
            let empty_poll: Syscall = reverie::syscalls::Poll::new().with_nfds(0).into();
            assert_eq!(classify(empty_poll, finite, false, None), eligible);
            assert_eq!(classify(empty_poll, None, false, None), ineligible);
            let saturated = LogicalTime::from_nanos(u64::MAX - 1) + LogicalTime::from_nanos(2);
            assert!(saturated.is_indefinite(), "start + duration saturates");
            assert_eq!(
                classify(empty_poll, Some(saturated), false, None),
                ineligible,
                "a saturated original timeout is never eligible"
            );
            assert_eq!(
                classify(empty_poll, Some(LogicalTime::INDEFINITE), false, None),
                ineligible,
                "the indefinite sentinel is never eligible"
            );
            assert_eq!(classify(empty_poll, finite, true, None), ineligible);
            assert_eq!(classify(empty_poll, finite, false, Some(1)), ineligible);
            let one_fd: Syscall = reverie::syscalls::Poll::new().with_nfds(1).into();
            assert_eq!(classify(one_fd, finite, false, None), ineligible);
            let high_bits: Syscall = reverie::syscalls::Poll::new().with_nfds(1 << 32).into();
            assert_eq!(
                classify(high_bits, finite, false, None),
                eligible,
                "Linux nfds is unsigned int, so 1<<32 normalizes to 0"
            );
        }
        let empty_ppoll: Syscall = reverie::syscalls::Ppoll::new()
            .with_nfds(0)
            .with_sigmask(None)
            .into();
        assert_eq!(classify(empty_ppoll, finite, false, None), eligible);
        assert_eq!(
            classify(empty_ppoll, Some(LogicalTime::INDEFINITE), false, None),
            ineligible
        );
        assert_eq!(classify(empty_ppoll, finite, false, Some(1)), ineligible);
        let masked_ppoll: Syscall = reverie::syscalls::Ppoll::new()
            .with_nfds(0)
            .with_sigmask(Addr::from_raw(0x1000))
            .into();
        assert_eq!(classify(masked_ppoll, finite, false, None), ineligible);
        let one_fd_ppoll: Syscall = reverie::syscalls::Ppoll::new()
            .with_nfds(1)
            .with_sigmask(None)
            .into();
        assert_eq!(classify(one_fd_ppoll, finite, false, None), ineligible);
        assert_eq!(
            classify_stamped(empty_ppoll, None, false, None, finite),
            ineligible,
            "a finite stamped deadline cannot create eligibility"
        );
        assert_eq!(
            classify_stamped(
                empty_ppoll,
                Some(LogicalTime::INDEFINITE),
                false,
                None,
                finite,
            ),
            ineligible,
            "a timerfd-stamped finite deadline cannot create eligibility"
        );
        #[cfg(target_arch = "x86_64")]
        {
            let epoll: Syscall = reverie::syscalls::EpollWait::new().into();
            assert_eq!(classify(epoll, finite, false, None), ineligible);
        }
    }

    /// One Resources value cannot carry a B0 classification into its next
    /// classification: every rejected reuse clears all three fields.
    #[test]
    fn no_descriptor_classification_does_not_survive_reuse() {
        let fin = Some(LogicalTime::from_nanos(1_000_000));
        let mut rsrc = Resources::new(DetTid::from_raw(1));
        #[cfg(target_arch = "x86_64")]
        {
            let empty_poll: Syscall = reverie::syscalls::Poll::new().with_nfds(0).into();
            classify_no_descriptor_poll(empty_poll, &mut rsrc, fin, false);
            assert!(rsrc.poll_has_no_descriptors);
            assert!(rsrc.polls_guest_state_only);
            assert!(!rsrc.relies_on_guest_held_marks);

            let cases: Vec<Syscall> = vec![
                reverie::syscalls::Poll::new().with_nfds(1).into(),
                reverie::syscalls::Poll::new().with_nfds(0).into(),
                reverie::syscalls::Read::new().into(),
            ];
            for (i, call) in cases.into_iter().enumerate() {
                // Start from an eligible triple for every rejected reuse:
                // a descriptor poll, then the same poll in record/replay
                // mode, then an ordinary descriptor syscall.
                rsrc.poll_has_no_descriptors = true;
                rsrc.polls_guest_state_only = true;
                rsrc.relies_on_guest_held_marks = true;
                classify_no_descriptor_poll(call, &mut rsrc, fin, i == 1);
                assert!(!rsrc.poll_has_no_descriptors, "case {i}");
                assert!(!rsrc.polls_guest_state_only, "case {i}");
                assert!(!rsrc.relies_on_guest_held_marks, "case {i}");
            }

            // Independently supplied guest-held authority is not B0-owned:
            // a descriptor poll and an ordinary descriptor call retain it
            // exactly, while an eligible zero-descriptor poll replaces it
            // with the B0 triple.
            let mut held = Resources::new(DetTid::from_raw(1));
            held.polls_guest_state_only = true;
            held.relies_on_guest_held_marks = true;
            let one_fd: Syscall = reverie::syscalls::Poll::new().with_nfds(1).into();
            classify_no_descriptor_poll(one_fd, &mut held, fin, false);
            assert!(!held.poll_has_no_descriptors);
            assert!(held.polls_guest_state_only);
            assert!(held.relies_on_guest_held_marks);
            let read: Syscall = reverie::syscalls::Read::new().with_fd(8).into();
            classify_no_descriptor_poll(read, &mut held, fin, false);
            assert!(!held.poll_has_no_descriptors);
            assert!(held.polls_guest_state_only);
            assert!(held.relies_on_guest_held_marks);
            classify_no_descriptor_poll(empty_poll, &mut held, fin, false);
            assert!(held.poll_has_no_descriptors);
            assert!(held.polls_guest_state_only);
            assert!(!held.relies_on_guest_held_marks);
        }
        let ppoll: Syscall = reverie::syscalls::Ppoll::new()
            .with_nfds(0)
            .with_sigmask(None)
            .into();
        classify_no_descriptor_poll(ppoll, &mut rsrc, fin, false);
        assert!(rsrc.poll_has_no_descriptors && rsrc.polls_guest_state_only);
        let masked: Syscall = reverie::syscalls::Ppoll::new()
            .with_nfds(0)
            .with_sigmask(Addr::from_raw(0x1000))
            .into();
        classify_no_descriptor_poll(masked, &mut rsrc, fin, false);
        assert!(!rsrc.poll_has_no_descriptors);
        assert!(!rsrc.polls_guest_state_only);
        assert!(!rsrc.relies_on_guest_held_marks);
    }

    /// A handler-supplied guest-held poll keeps its mark-dependent
    /// proof through classification on both retry mechanisms: the
    /// generic path refreshes before capture, while the kernel-signal
    /// path captures the dispatcher's request directly.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn guest_held_poll_authority_survives_classification_to_capture() {
        use crate::syscall_hot_path_tests::InjectGuest;

        let mut guest = InjectGuest::<crate::SeededMode>::new(Ok(0));
        let detfd = crate::fd::DetFd::new(
            8,
            nix::fcntl::OFlag::O_RDWR,
            crate::fd::FdType::Pipe,
            crate::types::OpenFileId::new(crate::types::DetPid::from_raw(4242), 900),
        );
        detfd.set_guest_held();
        guest
            .thread_state()
            .file_metadata
            .lock()
            .unwrap()
            .file_handles
            .insert(8, detfd);
        let mut pollfd = libc::pollfd {
            fd: 8,
            events: libc::POLLIN,
            revents: 0,
        };
        let address = &mut pollfd as *mut libc::pollfd as usize;
        let calls: [Syscall; 2] = [
            reverie::syscalls::Poll::new()
                .with_fds(AddrMut::from_raw(address))
                .with_nfds(1)
                .into(),
            reverie::syscalls::Ppoll::new()
                .with_fds(AddrMut::from_raw(address))
                .with_nfds(1)
                .with_sigmask(None)
                .into(),
        ];
        let finite = Some(LogicalTime::from_nanos(1_000_000));
        for generic in [false, true] {
            for call in calls {
                let mut rsrc = Resources::new(guest.thread_state().dettid);
                rsrc.relies_on_guest_held_marks =
                    poll_targets_guest_held(&mut guest, Some(address), 1);
                rsrc.polls_guest_state_only = rsrc.relies_on_guest_held_marks;
                assert!(rsrc.relies_on_guest_held_marks);
                classify_no_descriptor_poll(call, &mut rsrc, finite, false);
                if generic {
                    refresh_guest_poll_state(&mut guest, call, &mut rsrc);
                }
                let _proof = GuestHeldPollProof::capture(&mut guest, call, &mut rsrc);
                assert!(!rsrc.poll_has_no_descriptors, "generic={generic}");
                assert!(rsrc.polls_guest_state_only, "generic={generic}");
                assert!(rsrc.relies_on_guest_held_marks, "generic={generic}");
            }
        }
    }

    /// Refresh preserves a dispatcher-classified B0 request only while
    /// its operands still name that same zero-descriptor poll. Changed
    /// operands, a mask, another syscall, or record/replay revoke the
    /// complete B0-derived triple before ordinary classification runs.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn refresh_revokes_stale_no_descriptor_authority() {
        use crate::syscall_hot_path_tests::InjectGuest;

        let mut guest = InjectGuest::<crate::SeededMode>::new(Ok(0));
        let detfd = crate::fd::DetFd::new(
            8,
            nix::fcntl::OFlag::O_RDWR,
            crate::fd::FdType::Pipe,
            crate::types::OpenFileId::new(crate::types::DetPid::from_raw(4242), 901),
        );
        detfd.set_guest_held();
        guest
            .thread_state()
            .file_metadata
            .lock()
            .unwrap()
            .file_handles
            .insert(8, detfd);
        let mut pollfd = libc::pollfd {
            fd: 8,
            events: libc::POLLIN,
            revents: 0,
        };
        let address = &mut pollfd as *mut libc::pollfd as usize;
        let stale = || {
            let mut rsrc = Resources::new(DetTid::from_raw(1));
            rsrc.poll_has_no_descriptors = true;
            rsrc.polls_guest_state_only = true;
            rsrc
        };
        let triple = |rsrc: &Resources| {
            (
                rsrc.poll_has_no_descriptors,
                rsrc.polls_guest_state_only,
                rsrc.relies_on_guest_held_marks,
            )
        };
        let empty_poll: Syscall = reverie::syscalls::Poll::new().with_nfds(0).into();
        let mut rsrc = stale();
        refresh_guest_poll_state(&mut guest, empty_poll, &mut rsrc);
        assert_eq!(triple(&rsrc), (true, true, false));

        let one_fd: Syscall = reverie::syscalls::Poll::new()
            .with_fds(AddrMut::from_raw(address))
            .with_nfds(1)
            .into();
        let mut rsrc = stale();
        refresh_guest_poll_state(&mut guest, one_fd, &mut rsrc);
        assert_eq!(triple(&rsrc), (false, true, true));

        let masked: Syscall = reverie::syscalls::Ppoll::new()
            .with_fds(AddrMut::from_raw(address))
            .with_nfds(0)
            .with_sigmask(Addr::from_raw(0x1000))
            .into();
        let mut rsrc = stale();
        refresh_guest_poll_state(&mut guest, masked, &mut rsrc);
        assert_eq!(triple(&rsrc), (false, false, false));

        let read: Syscall = reverie::syscalls::Read::new().with_fd(8).into();
        let mut rsrc = stale();
        refresh_guest_poll_state(&mut guest, read, &mut rsrc);
        assert_eq!(triple(&rsrc), (false, true, true));

        let flock: Syscall = reverie::syscalls::Flock::new().with_fd(8).into();
        let mut rsrc = stale();
        refresh_guest_poll_state(&mut guest, flock, &mut rsrc);
        assert_eq!(triple(&rsrc), (false, false, false));

        guest.config.recordreplay_modes = true;
        let mut rsrc = stale();
        refresh_guest_poll_state(&mut guest, empty_poll, &mut rsrc);
        assert_eq!(triple(&rsrc), (false, false, false));
    }

    /// The virtual `RLIMIT_NOFILE` comparisons Linux makes: a poll count
    /// binds only strictly above the limit (`do_sys_poll`), a descriptor
    /// number at it as well (`ksys_dup3`, `do_fcntl`), the kernel's
    /// unsigned parameters make a negative number huge, and the limit the
    /// guest set for itself is the one read, not the host's.
    #[test]
    fn nofile_comparisons_bind_at_the_kernel_boundaries() {
        assert!(!poll_nfds_exceeds_nofile(0, 0));
        assert!(!poll_nfds_exceeds_nofile(16, 16));
        assert!(poll_nfds_exceeds_nofile(17, 16));
        assert!(!poll_nfds_exceeds_nofile(u32::MAX, libc::RLIM64_INFINITY));
        assert!(poll_nfds_exceeds_nofile(1_048_577, 1_048_576));

        assert!(!fd_at_or_above_nofile(15, 16));
        assert!(fd_at_or_above_nofile(16, 16));
        assert!(fd_at_or_above_nofile(0, 0));
        assert!(fd_at_or_above_nofile(-1, 16));
        assert!(!fd_at_or_above_nofile(-1, libc::RLIM64_INFINITY));
        assert!(fd_at_or_above_nofile(1_048_576, 1_048_576));

        let guest = crate::syscall_hot_path_tests::InjectGuest::<crate::SeededMode>::new(Ok(0));
        assert_eq!(nofile_limit(&guest), 1_048_576, "the virtual default");
        guest.thread_state().resource_limits.lock().unwrap().set(
            reverie::syscalls::linux_abi::RLIMIT_NOFILE,
            crate::tool_local::ResourceLimit {
                current: 16,
                maximum: 1_048_576,
            },
        );
        assert_eq!(nofile_limit(&guest), 16, "the guest's lowered limit");
    }

    /// The drop log must not assert the thread is gone: Drop runs when
    /// the backend cancels the handler, which also happens when a
    /// backend error ends the run while the thread still exists.
    #[test]
    fn a_dropped_shield_log_does_not_claim_the_thread_is_gone() {
        let message = shield_drop_message(0x2a);
        assert!(message.contains("ended with its handler"), "{message}");
        assert!(message.contains("unrestored"), "{message}");
        assert!(!message.contains("is gone"), "{message}");
        assert!(!message.contains("are gone"), "{message}");
    }

    #[test]
    fn an_ignored_signal_shield_blocks_only_what_the_guest_ignores() {
        use crate::syscalls::threads::kernel_sigset_bit as bit;
        let state = |blocked, ignored, caught| KernelSignalState {
            blocked,
            ignored,
            caught,
            ..Default::default()
        };
        let default_ignored =
            bit(libc::SIGCHLD) | bit(libc::SIGCONT) | bit(libc::SIGURG) | bit(libc::SIGWINCH);
        // With every disposition at its default, the shield blocks exactly the
        // default-ignored signals, on top of the thread's own mask.
        assert_eq!(
            ignored_signal_shield_mask(&state(bit(libc::SIGUSR2), 0, 0)),
            Some(bit(libc::SIGUSR2) | default_ignored)
        );
        // A signal set to SIG_IGN joins them; a caught one leaves them.
        assert_eq!(
            ignored_signal_shield_mask(&state(0, bit(libc::SIGUSR1), bit(libc::SIGCHLD))),
            Some(bit(libc::SIGUSR1) | (default_ignored & !bit(libc::SIGCHLD)))
        );
        // Nothing to block when every ignored signal is caught or already blocked.
        assert_eq!(
            ignored_signal_shield_mask(&state(
                bit(libc::SIGCONT) | bit(libc::SIGURG),
                0,
                bit(libc::SIGCHLD) | bit(libc::SIGWINCH)
            )),
            None
        );
        // A refused change leaves the wait under the guest's own mask, unless the
        // backend could not confirm what the mask is.
        for refused in [
            MaskChangeRefused::Unsupported,
            MaskChangeRefused::Gone,
            MaskChangeRefused::RestorePending {
                saved: 0,
                effective: 1,
            },
            MaskChangeRefused::Failed {
                errno: Errno::ESRCH,
                mask_unknown: false,
            },
        ] {
            assert!(shield_refusal_leaves_the_mask_known(&refused), "{refused}");
        }
        assert!(!shield_refusal_leaves_the_mask_known(
            &MaskChangeRefused::Failed {
                errno: Errno::ESRCH,
                mask_unknown: true,
            }
        ));
    }

    /// Linux polls every entry with a non-negative descriptor and ignores the
    /// rest (fs/select.c `do_pollfd`), so only those decide whether a poll is
    /// guest-held; the `events` and `revents` halves are not descriptors.
    #[test]
    fn pollfd_descriptors_are_the_non_negative_entries() {
        let entries = [
            libc::pollfd {
                fd: 7,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: -1,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: 0,
                events: libc::POLLOUT,
                revents: libc::POLLHUP,
            },
        ];
        let bytes: Vec<u8> = entries
            .iter()
            .flat_map(|entry| {
                let mut bytes = entry.fd.to_ne_bytes().to_vec();
                bytes.extend(entry.events.to_ne_bytes());
                bytes.extend(entry.revents.to_ne_bytes());
                bytes
            })
            .collect();
        assert_eq!(pollfd_descriptors(&bytes), vec![7, 0]);
        assert!(pollfd_descriptors(&[]).is_empty());
    }

    /// Bracket the millisecond-to-nanosecond timeout conversion in both
    /// directions: the non-positive values that are NOT deadlines, and the
    /// positive values whose magnitude must be exactly 1e6 ns per ms.
    ///
    /// The 1 ms case is the specific regression guard: an inlined `* 1000`
    /// yields 1_000 here instead of 1_000_000, i.e. a deadline 1000x too
    /// short. Asserting the exact value (not merely "nonzero" or "greater
    /// than") is what makes that failure visible.
    #[test]
    fn millis_to_nanos_conversion() {
        // Not deadlines: -1 is "infinite", 0 is "return immediately".
        assert_eq!(positive_millis_as_nanos(-1), None);
        assert_eq!(positive_millis_as_nanos(i32::MIN), None);
        assert_eq!(positive_millis_as_nanos(0), None);

        // Positive timeouts: exactly 1e6 nanoseconds per millisecond.
        assert_eq!(positive_millis_as_nanos(1), Some(1_000_000));
        assert_eq!(positive_millis_as_nanos(1_000), Some(1_000_000_000));
        assert_eq!(
            positive_millis_as_nanos(i32::MAX),
            Some(i32::MAX as u128 * 1_000_000)
        );

        // The scale itself, stated independently of any single case so a
        // future refactor cannot satisfy the above by coincidence.
        for millis in [1, 2, 7, 250, 1_000, 86_400_000] {
            assert_eq!(
                positive_millis_as_nanos(millis),
                Some(millis as u128 * 1_000_000),
                "1 ms must convert to 1_000_000 ns, not 1_000"
            );
        }
    }

    #[test]
    fn connect_nonblocking_results() {
        let call = reverie::syscalls::Connect::new();
        assert!(call.syscall_would_have_blocked(Err(Errno::EINPROGRESS)));
        assert!(call.syscall_would_have_blocked(Err(Errno::EALREADY)));
        assert_eq!(
            call.normalize_nonblocking_result(Err(Errno::EISCONN), true),
            Ok(0)
        );
        assert_eq!(
            call.normalize_nonblocking_result(Err(Errno::EISCONN), false),
            Err(Errno::EISCONN)
        );
    }

    /// `MSG_DONTWAIT` keeps every socket send and receive from waiting,
    /// whatever else its flags carry, and no other flag does: recvmmsg's
    /// `MSG_WAITFORONE` still waits for the first datagram. Calls with no
    /// per-call flags always follow the file.
    #[test]
    fn only_msg_dontwait_keeps_a_socket_call_from_waiting() {
        use reverie::syscalls::*;
        let dontwait = libc::MSG_DONTWAIT;
        let others = libc::MSG_PEEK | libc::MSG_WAITALL | libc::MSG_NOSIGNAL | libc::MSG_TRUNC;
        let cases: [(&str, bool, bool); 6] = [
            (
                "recvfrom",
                Recvfrom::new()
                    .with_flags(others | dontwait)
                    .flags_forbid_waiting(),
                Recvfrom::new().with_flags(others).flags_forbid_waiting(),
            ),
            (
                "recvmsg",
                Recvmsg::new().with_flags(dontwait).flags_forbid_waiting(),
                Recvmsg::new().with_flags(others).flags_forbid_waiting(),
            ),
            (
                "recvmmsg",
                Recvmmsg::new()
                    .with_flags((libc::MSG_WAITFORONE | dontwait) as u32)
                    .flags_forbid_waiting(),
                Recvmmsg::new()
                    .with_flags(libc::MSG_WAITFORONE as u32)
                    .flags_forbid_waiting(),
            ),
            (
                "sendto",
                Sendto::new()
                    .with_flags(dontwait as u32)
                    .flags_forbid_waiting(),
                Sendto::new()
                    .with_flags(others as u32)
                    .flags_forbid_waiting(),
            ),
            (
                "sendmsg",
                Sendmsg::new().with_flags(dontwait).flags_forbid_waiting(),
                Sendmsg::new().with_flags(others).flags_forbid_waiting(),
            ),
            (
                "sendmmsg",
                Sendmmsg::new().with_flags(dontwait).flags_forbid_waiting(),
                Sendmmsg::new().with_flags(others).flags_forbid_waiting(),
            ),
        ];
        for (name, with_dontwait, without) in cases {
            assert!(with_dontwait, "{name} with MSG_DONTWAIT may wait");
            assert!(!without, "{name} without MSG_DONTWAIT never waits");
        }
        assert!(!Read::new().flags_forbid_waiting());
        assert!(
            Preadv2::new()
                .with_flags(libc::RWF_NOWAIT)
                .flags_forbid_waiting(),
            "preadv2 with RWF_NOWAIT may wait"
        );
        assert!(
            !Preadv2::new()
                .with_flags(libc::RWF_HIPRI)
                .flags_forbid_waiting(),
            "preadv2 without RWF_NOWAIT never waits"
        );
        assert!(!Accept4::new().flags_forbid_waiting());
        assert!(!Connect::new().flags_forbid_waiting());
    }

    /// The `ioaction_based_on_fd_status` decision itself: a call whose own
    /// flags forbid waiting (MSG_DONTWAIT, RWF_NOWAIT) on a descriptor the
    /// guest left blocking runs once (PassThru), where the same call without
    /// them is retried (NonblockizeRetry). A mutant dropping the flags term
    /// fails this test.
    #[test]
    fn ioaction_decision_runs_a_nowait_call_once_on_a_blocking_descriptor() {
        use super::IOAction;
        use super::ioaction_for_fd_status;
        // FT with no-wait flags: runs once, as Linux does.
        assert_eq!(
            ioaction_for_fd_status(3, false, true, true),
            IOAction::PassThru
        );
        // FT without them: simulate blocking by retrying.
        assert_eq!(
            ioaction_for_fd_status(3, false, true, false),
            IOAction::NonblockizeRetry
        );
        // TT already runs once, flags or not; FF can only block externally.
        assert_eq!(
            ioaction_for_fd_status(3, true, true, false),
            IOAction::PassThru
        );
        assert_eq!(
            ioaction_for_fd_status(3, false, false, true),
            IOAction::Blocking
        );
    }

    /// `MSG_DONTWAIT` keeps every socket send and receive from waiting,
    /// whatever else its flags carry, and no other flag does: recvmmsg's
    /// `MSG_WAITFORONE` still waits for the first datagram. Calls with no
    /// per-call flags always follow the file.
    /// The three receive calls read the error queue exactly when their flags
    /// carry `MSG_ERRQUEUE`, which does not by itself keep them from waiting;
    /// a send's flags never read it.
    #[test]
    fn msg_errqueue_marks_only_a_receive_as_an_error_queue_read() {
        use reverie::syscalls::*;
        let errqueue = libc::MSG_ERRQUEUE;
        assert!(Recvfrom::new().with_flags(errqueue).reads_error_queue());
        assert!(
            Recvmsg::new()
                .with_flags(errqueue | libc::MSG_PEEK)
                .reads_error_queue()
        );
        assert!(
            Recvmmsg::new()
                .with_flags(errqueue as u32)
                .reads_error_queue()
        );
        assert!(
            !Recvfrom::new()
                .with_flags(libc::MSG_DONTWAIT)
                .reads_error_queue()
        );
        assert!(
            !Recvmsg::new()
                .with_flags(libc::MSG_PEEK)
                .reads_error_queue()
        );
        assert!(
            !Recvmmsg::new()
                .with_flags(libc::MSG_WAITFORONE as u32)
                .reads_error_queue()
        );
        assert!(!Recvmsg::new().with_flags(errqueue).flags_forbid_waiting());
        assert!(
            !Sendto::new()
                .with_flags(errqueue as u32)
                .reads_error_queue()
        );
        assert!(!Sendmsg::new().with_flags(errqueue).reads_error_queue());
        assert!(!Sendmmsg::new().with_flags(errqueue).reads_error_queue());
        assert!(!Read::new().reads_error_queue());
    }

    /// <https://github.com/rrnewton/hermit/issues/4929> (review round 2,
    /// finding A): on a backend with a process signal control, a woken `poll`
    /// or unmasked `ppoll`, whose Linux interrupt is a restart code, ends
    /// through ERESTARTSYS, which the backend restarts when no handler runs,
    /// unless a handler with SA_RESTART catches the signal, which ERESTARTSYS
    /// would restart and Linux never does: that gets EINTR. Every other call,
    /// and every other backend, keeps its interrupt errno.
    #[test]
    fn a_woken_poll_restarts_through_erestartsys_where_linux_restarts_it() {
        // x86_64 only: aarch64 has ppoll alone.
        #[cfg(target_arch = "x86_64")]
        let poll = reverie::syscalls::Poll::new().with_timeout(-1);
        #[cfg(target_arch = "x86_64")]
        let timed_poll = reverie::syscalls::Poll::new().with_timeout(100);
        let ppoll = reverie::syscalls::Ppoll::new();
        for control in [true, false] {
            #[cfg(target_arch = "x86_64")]
            assert_eq!(woken_call_ends_through_erestartsys(control, &poll), control);
            #[cfg(target_arch = "x86_64")]
            assert_eq!(
                woken_call_ends_through_erestartsys(control, &timed_poll),
                control
            );
            assert_eq!(
                woken_call_ends_through_erestartsys(control, &ppoll),
                control
            );
            #[cfg(target_arch = "x86_64")]
            assert!(!woken_call_ends_through_erestartsys(
                control,
                &reverie::syscalls::EpollWait::new()
            ));
            assert!(!woken_call_ends_through_erestartsys(
                control,
                &reverie::syscalls::RtSigtimedwait::new()
            ));
            assert!(!woken_call_ends_through_erestartsys(
                control,
                &reverie::syscalls::Read::new()
            ));
        }
        assert_eq!(
            woken_poll_errno_for(Some(WaitSignalDisposition::Restart)),
            Errno::EINTR
        );
        assert_eq!(
            woken_poll_errno_for(Some(WaitSignalDisposition::Interrupt)),
            Errno::ERESTARTSYS
        );
        assert_eq!(woken_poll_errno_for(None), Errno::ERESTARTSYS);
    }

    /// <https://github.com/rrnewton/hermit/issues/4929> (the Codex review of
    /// slice 2, rounds 3 and 4): a woken `poll` is settled by the first signal
    /// its return to user mode delivers, in Linux's dequeue order: the
    /// thread's own queue before its process's, and in each a synchronous
    /// signal first, then the lowest number, outside its mask. EINTR when that
    /// one has a handler, whatever its SA_RESTART, and ERESTARTSYS otherwise,
    /// whichever signal woke it. A caught signal behind an ignored one does
    /// not decide it: the ignored copy's delivery can hand the thread to the
    /// scheduler, and another thread can take the caught copy first, so the
    /// backend's ERESTARTSYS protocol settles it at its own delivery.
    #[test]
    fn a_woken_poll_is_settled_by_the_signals_its_return_delivers() {
        let bit = |signal: i32| 1u64 << (signal - 1);
        let alrm = bit(libc::SIGALRM);
        let usr1 = bit(libc::SIGUSR1);
        let term = bit(libc::SIGTERM);
        let hup = bit(libc::SIGHUP);
        let segv = bit(libc::SIGSEGV);
        let sets_of = reverie::SignalSets::new;
        for (label, sets, errno) in [
            // Codex's shared probe: an ignored SIGUSR1 comes first, and the
            // caught SIGALRM behind it is left to the backend's protocol: a
            // sibling may take it during the SIGUSR1 delivery's turn.
            (
                "ignored first, caught behind",
                sets_of(0, alrm | usr1, 0, usr1, alrm),
                Errno::ERESTARTSYS,
            ),
            // The thread's own queue comes first: its ignored SIGTERM before
            // the process's caught SIGUSR1, whose number is lower.
            (
                "own queue first",
                sets_of(term, usr1, 0, term, usr1),
                Errno::ERESTARTSYS,
            ),
            // And its caught SIGTERM before the process's ignored SIGHUP.
            (
                "own queue first, caught",
                sets_of(term, hup, 0, hup, term),
                Errno::EINTR,
            ),
            // A synchronous signal comes before a lower number.
            (
                "synchronous first",
                sets_of(0, hup | segv, 0, segv, hup),
                Errno::ERESTARTSYS,
            ),
            // A blocked signal is not dequeued: the caught one after it is.
            (
                "blocked one skipped",
                sets_of(0, alrm | usr1, usr1, usr1, alrm),
                Errno::EINTR,
            ),
            // An ignored SIGALRM woke it, and a caught SIGUSR1 waits in the
            // process's queue: that handler runs at the return.
            (
                "mixed",
                sets_of(0, alrm | usr1, 0, alrm, usr1),
                Errno::EINTR,
            ),
            // The same with SIGUSR1 in the thread's own queue.
            (
                "mixed, own queue",
                sets_of(usr1, alrm, 0, alrm, usr1),
                Errno::EINTR,
            ),
            // A caught copy alone.
            ("caught", sets_of(0, alrm, 0, 0, alrm), Errno::EINTR),
            // The ignored copy alone is dropped, and the call restarts.
            (
                "ignored",
                sets_of(0, alrm, 0, alrm, usr1),
                Errno::ERESTARTSYS,
            ),
            // The caught copy it was woken for was taken by another thread
            // first: nothing is delivered, and the call restarts.
            (
                "taken",
                sets_of(0, 0, 0, 0, alrm | usr1),
                Errno::ERESTARTSYS,
            ),
            // A caught signal its mask blocks stays pending.
            (
                "blocked",
                sets_of(0, alrm | usr1, usr1, alrm, usr1),
                Errno::ERESTARTSYS,
            ),
            // A default action runs no handler: it ends the process, or the
            // copy is dropped and the call restarts.
            (
                "default",
                sets_of(0, bit(libc::SIGTERM), 0, 0, usr1),
                Errno::ERESTARTSYS,
            ),
        ] {
            assert_eq!(woken_poll_errno_from_sets(sets), errno, "{label}");
        }
    }

    #[test]
    fn pty_noncanonical_vtime_read_preserves_linux_timeout() {
        // The kernel layout a TCGETS writes (PtyTermios::from_kernel_bytes):
        // four flag words, the discipline, then c_cc with VTIME at 5 and
        // VMIN at 6. Outside canonical mode with VMIN=0 and VTIME=1 the
        // read is timed by one decisecond and answers 0 (dh-s0wj1y D1).
        let mut bytes = [0_u8; KERNEL_TERMIOS_BYTES];
        bytes[17 + libc::VTIME] = 1;
        let termios = PtyTermios::from_kernel_bytes(&bytes).expect("N_TTY settings parse");
        assert_eq!(
            termios,
            PtyTermios {
                canonical: false,
                extproc: false,
                vmin: 0,
                vtime: 1,
                veof: 0,
            }
        );
        assert_eq!(
            pty_read_completion(&termios),
            PtyReadCompletion::Timed(Duration::from_millis(100)),
            "VMIN=0, VTIME=1 must finite-return 0 at the decisecond deadline"
        );
        // A discipline other than N_TTY gives no settings to complete by.
        bytes[16] = 1;
        assert_eq!(PtyTermios::from_kernel_bytes(&bytes), None);
        // With ICANON, EXTPROC takes the non-canonical copy path, which
        // returns whatever is queued (Extproc, carrying VEOF: ^D here);
        // without ICANON, MIN/TIME applies in full under EXTPROC too (this
        // VMIN=0/VTIME=1 case timed-returns 0, and VMIN=5 waits past two
        // queued bytes).
        bytes[16] = 0;
        bytes[17 + libc::VEOF] = 4;
        for (label, lflag, expected) in [
            ("canonical", libc::ICANON, PtyReadCompletion::Stream),
            (
                "canonical+extproc",
                libc::ICANON | libc::EXTPROC,
                PtyReadCompletion::Extproc { veof: 4 },
            ),
            (
                "noncanonical",
                0,
                PtyReadCompletion::Timed(Duration::from_millis(100)),
            ),
            (
                "noncanonical+extproc",
                libc::EXTPROC,
                PtyReadCompletion::Timed(Duration::from_millis(100)),
            ),
        ] {
            bytes[12..16].copy_from_slice(&lflag.to_le_bytes());
            let parsed = PtyTermios::from_kernel_bytes(&bytes).expect("N_TTY settings parse");
            assert_eq!(pty_read_completion(&parsed), expected, "{label}");
        }
    }

    #[test]
    fn pty_noncanonical_vmin_read_waits_for_required_bytes() {
        let settings = |canonical, vmin, vtime| PtyTermios {
            canonical,
            extproc: false,
            vmin,
            vtime,
            veof: 4,
        };
        for (label, termios, expected) in [
            (
                "canonical keeps the stream rule",
                settings(true, 0, 9),
                PtyReadCompletion::Stream,
            ),
            (
                "canonical with EXTPROC drains what is queued",
                PtyTermios {
                    extproc: true,
                    ..settings(true, 0, 9)
                },
                PtyReadCompletion::Extproc { veof: 4 },
            ),
            (
                "VMIN=0, VTIME=0 polls",
                settings(false, 0, 0),
                PtyReadCompletion::Polling,
            ),
            (
                "VMIN>0, VTIME=0 waits without a deadline",
                settings(false, 5, 0),
                PtyReadCompletion::AtLeast {
                    vmin: 5,
                    interbyte: None,
                },
            ),
            (
                "VMIN>0, VTIME>0 bounds the wait between bytes",
                settings(false, 5, 3),
                PtyReadCompletion::AtLeast {
                    vmin: 5,
                    interbyte: Some(Duration::from_millis(300)),
                },
            ),
            (
                "VMIN=1 is the ordinary byte-at-a-time wait",
                settings(false, 1, 0),
                PtyReadCompletion::AtLeast {
                    vmin: 1,
                    interbyte: None,
                },
            ),
        ] {
            assert_eq!(pty_read_completion(&termios), expected, "{label}");
        }
    }

    #[test]
    fn pty_flagged_preadv2_keeps_the_kernel_flag_validation() {
        // A current-offset preadv2 completes by the terminal's rules
        // whatever its flags, on its original call; the upfront flag
        // check (`validate_random_vector_read`, which the minimum
        // path runs before it can wait) is what keeps a rejected bit
        // from reaching the gate, matching the native per-bit
        // controls: HIPRI accepted, ATOMIC and unknown bits refused.
        let current = syscalls::Preadv2::new().with_fd(3).with_pos_l(u64::MAX);
        assert_eq!(pty_read_fd(Syscall::Preadv2(current)), Some(3));
        for flags in [0x8000_0000_u32 as i32, libc::RWF_HIPRI, libc::RWF_NOWAIT] {
            assert_eq!(
                pty_read_fd(Syscall::Preadv2(current.with_flags(flags))),
                Some(3),
                "flags {flags:#x} name the same terminal read"
            );
        }
        let positioned = syscalls::Preadv2::new().with_fd(3);
        assert_eq!(pty_read_fd(Syscall::Preadv2(positioned)), None);
        let validate = crate::syscalls::files::validate_random_vector_read;
        assert!(validate(None, 1, libc::RWF_HIPRI).is_ok(), "HIPRI accepted");
        assert_eq!(
            validate(None, 1, 0x8000_0000_u32 as i32),
            Err(Errno::EOPNOTSUPP),
            "unknown bit refused before any wait"
        );
        assert_eq!(
            validate(None, 1, libc::RWF_ATOMIC),
            Err(Errno::EOPNOTSUPP),
            "ATOMIC refused as measured"
        );
    }

    #[test]
    fn pty_drain_completes_by_the_termios_rule_and_bytes_win() {
        let t0 = LogicalTime::from_millis(1_000);
        let ms = Duration::from_millis;
        let at_least = |vmin, interbyte| PtyReadCompletion::AtLeast { vmin, interbyte };
        let timed = PtyReadCompletion::Timed(ms(500));
        let extproc = PtyReadCompletion::Extproc { veof: 4 };
        let deadline = Some(t0 + ms(500));
        use PtyDrainEnd as E;
        use PtyDrainVerdict as V;
        // (label, completion, total, taken, end, waited, hung_up, signaled, now,
        //  last_progress, deadline, expected)
        let cases = [
            (
                "full count completes",
                at_least(5, None),
                3,
                3,
                E::Full,
                false,
                false,
                false,
                t0,
                Some(t0),
                None,
                V::Complete(3),
            ),
            (
                "minimum completes",
                at_least(2, None),
                16,
                2,
                E::Empty,
                false,
                false,
                false,
                t0,
                Some(t0),
                None,
                V::Complete(2),
            ),
            (
                "part of a minimum waits, no timer",
                at_least(5, None),
                16,
                2,
                E::Empty,
                true,
                false,
                false,
                t0,
                Some(t0),
                None,
                V::Wait(None),
            ),
            (
                "part of a minimum waits for its inter-byte deadline",
                at_least(5, Some(ms(100))),
                16,
                2,
                E::Empty,
                true,
                false,
                false,
                t0 + ms(50),
                Some(t0),
                None,
                V::Wait(Some(t0 + ms(100))),
            ),
            (
                "inter-byte expiry returns the part",
                at_least(5, Some(ms(100))),
                16,
                2,
                E::Empty,
                true,
                false,
                false,
                t0 + ms(100),
                Some(t0),
                None,
                V::Complete(2),
            ),
            (
                "nothing yet: no timer runs",
                at_least(5, Some(ms(100))),
                16,
                0,
                E::Empty,
                true,
                false,
                false,
                t0,
                None,
                None,
                V::Wait(None),
            ),
            (
                "a signal returns the part",
                at_least(5, None),
                16,
                2,
                E::Empty,
                true,
                false,
                true,
                t0,
                Some(t0),
                None,
                V::Complete(2),
            ),
            (
                "a signal with nothing taken waits for the loop",
                at_least(5, None),
                16,
                0,
                E::Empty,
                true,
                false,
                true,
                t0,
                None,
                None,
                V::Wait(None),
            ),
            (
                "a minimum above the chunk completes at the capped count",
                at_least(100, None),
                64,
                64,
                E::Empty,
                true,
                false,
                false,
                t0,
                Some(t0),
                None,
                V::Complete(64),
            ),
            (
                "timed read returns any bytes",
                timed,
                16,
                1,
                E::Empty,
                false,
                false,
                false,
                t0,
                Some(t0),
                deadline,
                V::Complete(1),
            ),
            (
                "timed read with none waits for its deadline",
                timed,
                16,
                0,
                E::Empty,
                false,
                false,
                false,
                t0,
                None,
                deadline,
                V::Wait(deadline),
            ),
            (
                "timed read at its deadline returns 0",
                timed,
                16,
                0,
                E::Empty,
                true,
                false,
                false,
                t0 + ms(500),
                None,
                deadline,
                V::Complete(0),
            ),
            (
                "polling returns what it has",
                PtyReadCompletion::Polling,
                16,
                0,
                E::Zero,
                false,
                false,
                false,
                t0,
                None,
                None,
                V::Complete(0),
            ),
            (
                "polling returns 0 when it finds nothing",
                PtyReadCompletion::Polling,
                16,
                0,
                E::Empty,
                false,
                false,
                false,
                t0,
                None,
                None,
                V::Complete(0),
            ),
            (
                "bytes win over an error",
                at_least(5, None),
                16,
                2,
                E::Error(Errno::EFAULT),
                true,
                false,
                false,
                t0,
                Some(t0),
                None,
                V::Complete(2),
            ),
            (
                "an error with none fails",
                at_least(5, None),
                16,
                0,
                E::Error(Errno::EFAULT),
                false,
                false,
                false,
                t0,
                None,
                None,
                V::Fail(Errno::EFAULT),
            ),
            (
                "bytes win over a hangup",
                at_least(5, None),
                16,
                2,
                E::Zero,
                true,
                true,
                false,
                t0,
                Some(t0),
                None,
                V::Complete(2),
            ),
            (
                "a waiting reader at hangup gets EIO",
                at_least(1, None),
                16,
                0,
                E::Zero,
                true,
                true,
                false,
                t0,
                None,
                None,
                V::Fail(Errno::EIO),
            ),
            (
                "a timed reader at hangup gets EIO",
                timed,
                16,
                0,
                E::Zero,
                true,
                true,
                false,
                t0,
                None,
                deadline,
                V::Fail(Errno::EIO),
            ),
            (
                "a reader entering after hangup gets 0",
                at_least(1, None),
                16,
                0,
                E::Zero,
                false,
                true,
                false,
                t0,
                None,
                None,
                V::Complete(0),
            ),
            (
                "a waiting minimum reader's 0 with no hangup keeps its snapshot's wait",
                at_least(1, None),
                16,
                0,
                E::Zero,
                true,
                false,
                false,
                t0,
                None,
                None,
                V::Wait(None),
            ),
            (
                "a waiting timed reader's 0 with no hangup waits for its deadline",
                timed,
                16,
                0,
                E::Zero,
                true,
                false,
                false,
                t0,
                None,
                deadline,
                V::Wait(deadline),
            ),
            (
                "extproc returns what is queued",
                extproc,
                16,
                3,
                E::Empty,
                false,
                false,
                false,
                t0,
                Some(t0),
                None,
                V::Complete(3),
            ),
            (
                "extproc with nothing waits",
                extproc,
                16,
                0,
                E::Empty,
                true,
                false,
                false,
                t0,
                None,
                None,
                V::Wait(None),
            ),
            (
                "extproc's lone VEOF is a 0, even after waiting",
                extproc,
                16,
                0,
                E::Zero,
                true,
                false,
                false,
                t0,
                None,
                None,
                V::Complete(0),
            ),
            (
                "an extproc reader at hangup gets EIO",
                extproc,
                16,
                0,
                E::Zero,
                true,
                true,
                false,
                t0,
                None,
                None,
                V::Fail(Errno::EIO),
            ),
        ];
        for (
            label,
            completion,
            total,
            taken,
            end,
            waited,
            hung_up,
            signaled,
            now,
            last,
            deadline,
            expected,
        ) in cases
        {
            assert_eq!(
                pty_drain_verdict(
                    completion, total, taken, end, waited, hung_up, signaled, now, last, deadline
                ),
                expected,
                "{label}"
            );
        }
    }

    #[test]
    fn pty_end_completion_and_the_read_chunk() {
        // A master is raw VMIN=1 (its termios ioctls act on the slave), and
        // in packet mode keeps one attempt per turn, so no TIOCPKT header
        // lands inside the data.
        assert_eq!(
            PtyEnd::Master { packet: false }.completion(),
            Some(PtyReadCompletion::AtLeast {
                vmin: 1,
                interbyte: None
            })
        );
        assert_eq!(
            PtyEnd::Master { packet: true }.completion(),
            Some(PtyReadCompletion::Stream)
        );
        assert_eq!(PtyEnd::Unknown.completion(), None);
        // n_tty_read compares VMIN with one 64-byte chunk (measured on the
        // host kernel): above 64 the read takes exactly 64; at or below, the
        // whole count.
        let at_least = |vmin| PtyReadCompletion::AtLeast {
            vmin,
            interbyte: None,
        };
        assert_eq!(pty_completion_total(at_least(100), 200), 64);
        assert_eq!(pty_completion_total(at_least(65), 200), 64);
        assert_eq!(pty_completion_total(at_least(100), 50), 50);
        assert_eq!(pty_completion_total(at_least(64), 200), 200);
        assert_eq!(
            pty_completion_total(PtyReadCompletion::Timed(Duration::from_millis(100)), 200),
            200
        );
        assert_eq!(pty_completion_total(PtyReadCompletion::Polling, 200), 200);
    }

    /// The drain's VEOF bookkeeping under scripted kernel answers, forcing
    /// the orders a split arrival produces (seat A R3 on v2.1): whatever the
    /// worker had moved, the result is the all-moved copy.
    #[test]
    fn pty_drain_state_gives_the_all_moved_result_for_split_veof() {
        use PtyDrainEnd as E;
        /// Runs SCRIPT, (answer, lone VEOF) per attempt, to the drain's end:
        /// (taken, end, VEOF bytes written, bytes each attempt read into).
        fn run(
            total: usize,
            script: &[(Result<usize, Errno>, bool)],
        ) -> (usize, PtyDrainEnd, Vec<usize>, Vec<usize>) {
            let mut state = PtyDrainState {
                taken: 0,
                leading_veof: false,
            };
            let (mut writes, mut positions) = (Vec::new(), Vec::new());
            for &(answer, lone) in script {
                let Some(position) = state.position(total) else {
                    return (state.taken, state.finish(E::Full), writes, positions);
                };
                positions.push(position);
                let step = state.answer(answer, lone, total);
                writes.extend(step.veof_at.iter().flatten().copied());
                if let Some(end) = step.end {
                    return (state.taken, state.finish(end), writes, positions);
                }
            }
            // A drain whose count filled on the last answer ends full.
            assert!(
                state.position(total).is_none(),
                "the script ended before the drain did"
            );
            (state.taken, state.finish(E::Full), writes, positions)
        }
        let lone = (Ok(0), true);
        let eagain = (Err(Errno::EAGAIN), false);
        let bytes = |count| (Ok(count), false);
        // "ab" moved, then a VEOF alone in read_buf, then "cd": "ab^Dcd".
        assert_eq!(
            run(16, &[bytes(2), lone, bytes(2), eagain]),
            (5, E::Empty, vec![2], vec![0, 2, 3, 5])
        );
        // A VEOF alone first, then "ef": byte 0 held, the drain reads on.
        assert_eq!(
            run(16, &[lone, bytes(2), eagain]),
            (3, E::Empty, vec![0], vec![0, 1, 3])
        );
        // Two lone VEOFs in a row are two bytes, as one copy of both is.
        assert_eq!(
            run(16, &[lone, lone, eagain]),
            (2, E::Empty, vec![0, 1], vec![0, 1, 2])
        );
        // A lone VEOF that nothing follows is the zero-length read.
        assert_eq!(run(16, &[lone, eagain]), (0, E::Zero, vec![], vec![0, 1]));
        // A count of 1 has no byte 1 to read on into: it stays the 0 (named).
        assert_eq!(run(1, &[lone]), (0, E::Zero, vec![], vec![0]));
        // A hangup's 0 is no VEOF: the drain ends with the bytes it has.
        assert_eq!(
            run(16, &[bytes(2), (Ok(0), false)]),
            (2, E::Zero, vec![], vec![0, 2])
        );
        // A VEOF that fills the count ends the drain full.
        assert_eq!(
            run(3, &[bytes(2), lone, eagain]),
            (3, E::Full, vec![2], vec![0, 2])
        );
        // Every other drain: to EAGAIN or to the full count, no VEOF.
        assert_eq!(
            run(4, &[bytes(3), bytes(1)]),
            (4, E::Full, vec![], vec![0, 3])
        );
    }

    #[test]
    fn pty_continuation_reads_into_the_next_untaken_byte() {
        let read = PtyRead {
            fd: 7,
            completion: PtyReadCompletion::AtLeast {
                vmin: 5,
                interbyte: None,
            },
            key: None,
            holds: false,
            lock_waited: false,
            entry: None,
            started: None,
            call_total: 6,
            total: 6,
            taken: 0,
            last_progress: None,
            pieces: vec![
                crate::iovecs::ImportedIovec {
                    base: 0x1000,
                    len: 2,
                },
                crate::iovecs::ImportedIovec {
                    base: 0x2000,
                    len: 4,
                },
            ],
        };
        let at = |taken| {
            read.continuation(taken)
                .map(|next| (next.fd(), next.buf().map(|b| b.as_raw()), next.len()))
        };
        assert_eq!(at(1), Some((7, Some(0x1001), 1)), "inside the first piece");
        assert_eq!(at(2), Some((7, Some(0x2000), 4)), "at the second piece");
        assert_eq!(at(5), Some((7, Some(0x2003), 1)), "inside the second piece");
        assert_eq!(at(6), None, "the buffer is full");
        assert_eq!(read.byte_address(1), Some(0x1001));
        assert_eq!(read.byte_address(2), Some(0x2000));
        assert_eq!(read.byte_address(5), Some(0x2003));
        assert_eq!(read.byte_address(6), None);
    }

    /// A continuation reads no more than the read can still take (automated
    /// review, finding 3). A `VMIN` above 64 completes at the 64
    /// bytes one `n_tty_read` call copies (`pty_completion_total`), so a turn
    /// that resumes such a read with 30 bytes taken reads at most 34 more,
    /// whatever room the call's buffer has, and a read whose total is its count
    /// is bounded by its buffer as before.
    #[test]
    fn a_pty_continuation_reads_no_more_than_the_reads_total() {
        let read = |total, pieces: &[(usize, usize)]| PtyRead {
            fd: 7,
            completion: PtyReadCompletion::AtLeast {
                vmin: 100,
                interbyte: None,
            },
            key: None,
            holds: true,
            lock_waited: false,
            entry: None,
            started: None,
            call_total: 200,
            total,
            taken: 0,
            last_progress: None,
            pieces: pieces
                .iter()
                .map(|&(base, len)| crate::iovecs::ImportedIovec { base, len })
                .collect(),
        };
        let at = |read: &PtyRead, taken| {
            read.continuation(taken)
                .map(|next| (next.buf().map(|b| b.as_raw()), next.len()))
        };
        let one = read(64, &[(0x1000, 200)]);
        assert_eq!(
            at(&one, 30),
            Some((Some(0x101e), 34)),
            "VMIN>64 resumed at 30"
        );
        assert_eq!(at(&one, 63), Some((Some(0x103f), 1)), "one byte left of 64");
        assert_eq!(at(&one, 64), None, "the read's 64 are taken");
        let vector = read(64, &[(0x1000, 10), (0x2000, 100)]);
        assert_eq!(
            at(&vector, 30),
            Some((Some(0x2014), 34)),
            "the bound holds in a later piece"
        );
        let whole = read(200, &[(0x1000, 200)]);
        assert_eq!(
            at(&whole, 30),
            Some((Some(0x101e), 170)),
            "a total that is the count leaves the buffer as the bound"
        );
    }

    /// A `VEOF` byte the drain cannot write into the guest's buffer is not
    /// counted (automated review, finding 2): the count is cut
    /// back to that byte, since the bytes before it were written and none from
    /// it on, so the read returns them, or `EFAULT` with none, as `n_tty_read`
    /// returns what it copied before a failed copy.
    #[test]
    fn a_pty_veof_byte_that_cannot_be_written_is_not_counted() {
        use PtyDrainEnd as E;
        let completion = PtyReadCompletion::Extproc { veof: 4 };
        let verdict = |taken, end| {
            pty_drain_verdict(
                completion,
                16,
                taken,
                end,
                false,
                false,
                false,
                LogicalTime::from_nanos(0),
                None,
                None,
            )
        };
        // "abc" taken, then a VEOF alone, written at byte 3, which faults.
        let mut state = PtyDrainState {
            taken: 3,
            leading_veof: false,
        };
        let step = state.answer(Ok(0), true, 16);
        assert_eq!(step.veof_at, [None, Some(3)]);
        let mut writes = Vec::new();
        let end = state.write_veofs(&step, |position| {
            writes.push(position);
            position != 3
        });
        assert_eq!(
            (state.taken, end, writes),
            (3, Some(E::Error(Errno::EFAULT)), vec![3]),
            "the faulting VEOF is not counted"
        );
        assert_eq!(
            verdict(state.taken, state.finish(E::Error(Errno::EFAULT))),
            PtyDrainVerdict::Complete(3)
        );
        // A lone VEOF first holds byte 0; "de" follows, and byte 0 faults.
        let mut state = PtyDrainState {
            taken: 0,
            leading_veof: false,
        };
        assert_eq!(state.answer(Ok(0), true, 16).veof_at, [None, None]);
        let step = state.answer(Ok(2), false, 16);
        assert_eq!(step.veof_at, [Some(0), None]);
        let end = state.write_veofs(&step, |position| position != 0);
        assert_eq!((state.taken, state.leading_veof), (0, false));
        assert_eq!(
            verdict(state.taken, state.finish(end.unwrap())),
            PtyDrainVerdict::Fail(Errno::EFAULT),
            "nothing written before byte 0"
        );
        // Two lone VEOFs in a row; the second faults, the first is counted.
        let mut state = PtyDrainState {
            taken: 0,
            leading_veof: false,
        };
        assert_eq!(state.answer(Ok(0), true, 16).veof_at, [None, None]);
        let step = state.answer(Ok(0), true, 16);
        assert_eq!(step.veof_at, [Some(0), Some(1)]);
        let end = state.write_veofs(&step, |position| position != 1);
        assert_eq!(state.taken, 1);
        assert_eq!(
            verdict(state.taken, state.finish(end.unwrap())),
            PtyDrainVerdict::Complete(1)
        );
        // Every write succeeding leaves the count as `answer` made it.
        let mut state = PtyDrainState {
            taken: 3,
            leading_veof: false,
        };
        let step = state.answer(Ok(0), true, 16);
        assert_eq!(state.write_veofs(&step, |_| true), None);
        assert_eq!(state.taken, 4);
    }

    /// A 0 with bytes taken (automated review, finding 4). A minimum read
    /// (`VMIN=5`) that holds 2 bytes when another thread sets `VMIN=0,
    /// VTIME=0` gets a 0 from its next attempt, and keeps waiting by its own
    /// snapshot, as Linux's reader already inside its read does; only a true
    /// hangup returns the held bytes early. Every other completion returns
    /// bytes taken either way, and an inter-byte timer keeps its deadline.
    #[test]
    fn a_pty_zero_with_bytes_taken_completes_only_on_a_hangup() {
        let at_least = PtyReadCompletion::AtLeast {
            vmin: 5,
            interbyte: None,
        };
        let now = LogicalTime::from_nanos(1_000);
        let last = Some(LogicalTime::from_nanos(500));
        let verdict = |completion, hung_up| {
            pty_drain_verdict(
                completion,
                10,
                2,
                PtyDrainEnd::Zero,
                true,
                hung_up,
                false,
                now,
                last,
                None,
            )
        };
        assert_eq!(
            verdict(at_least, false),
            PtyDrainVerdict::Wait(None),
            "the termios changed under the read: it keeps waiting"
        );
        assert_eq!(
            verdict(at_least, true),
            PtyDrainVerdict::Complete(2),
            "a hangup returns the held bytes"
        );
        for completion in [
            PtyReadCompletion::Stream,
            PtyReadCompletion::Extproc { veof: 4 },
            PtyReadCompletion::Polling,
            PtyReadCompletion::Timed(Duration::from_millis(100)),
        ] {
            assert_eq!(
                verdict(completion, false),
                PtyDrainVerdict::Complete(2),
                "{completion:?}"
            );
        }
        let gap = PtyReadCompletion::AtLeast {
            vmin: 5,
            interbyte: Some(Duration::from_millis(100)),
        };
        assert!(
            matches!(
                pty_drain_verdict(
                    gap,
                    10,
                    2,
                    PtyDrainEnd::Zero,
                    true,
                    false,
                    false,
                    now,
                    last,
                    None
                ),
                PtyDrainVerdict::Wait(Some(_))
            ),
            "the inter-byte timer keeps running"
        );
    }

    /// A drain asks whether the terminal hung up only where the answer
    /// decides the verdict (automated review, finding 4): a 0 with nothing
    /// taken for a reader that has waited, and a 0 with bytes taken for a
    /// minimum read. A polling read, and every non-0 end, never asks.
    #[test]
    fn a_pty_read_probes_for_a_hangup_only_where_it_decides() {
        use PtyDrainEnd as E;
        let at_least = PtyReadCompletion::AtLeast {
            vmin: 5,
            interbyte: None,
        };
        assert!(
            pty_read_probes_hangup(at_least, E::Zero, 2, true),
            "bytes held from a turn"
        );
        assert!(
            pty_read_probes_hangup(at_least, E::Zero, 2, false),
            "bytes taken this turn"
        );
        assert!(
            pty_read_probes_hangup(at_least, E::Zero, 0, true),
            "nothing taken, waited"
        );
        assert!(
            !pty_read_probes_hangup(at_least, E::Zero, 0, false),
            "nothing taken, entered now"
        );
        assert!(!pty_read_probes_hangup(
            PtyReadCompletion::Polling,
            E::Zero,
            0,
            true
        ));
        assert!(!pty_read_probes_hangup(
            PtyReadCompletion::Stream,
            E::Zero,
            2,
            true
        ));
        assert!(!pty_read_probes_hangup(
            PtyReadCompletion::Timed(Duration::from_millis(100)),
            E::Zero,
            2,
            true
        ));
        for end in [E::Empty, E::Full, E::Error(Errno::EIO)] {
            assert!(!pty_read_probes_hangup(at_least, end, 2, true), "{end:?}");
        }
    }

    /// dh-ng607m seat R1: eligibility to leave the retry loop for a copy
    /// pending before publication is separate from the final EINTR
    /// decision above. A default-action copy and a caught copy queued
    /// behind an ignored one must both reach delivery/settlement; the
    /// old caught-first-only predicate left both spinning in the loop.
    #[test]
    fn entry_pending_progress_is_not_the_final_eintr_decision() {
        let bit = |signal: i32| 1u64 << (signal - 1);
        let alrm = bit(libc::SIGALRM);
        let usr1 = bit(libc::SIGUSR1);
        let term = bit(libc::SIGTERM);
        let chld = bit(libc::SIGCHLD);
        let tstp = bit(libc::SIGTSTP);
        let sets_of = reverie::SignalSets::new;
        for (label, sets, defers_stops, expected) in [
            // The two R1 counterexamples: progress, though the settlement
            // above returns ERESTARTSYS for both shapes.
            ("default SIGTERM", sets_of(0, term, 0, 0, usr1), false, true),
            (
                "ignored first, caught behind",
                sets_of(0, alrm | usr1, 0, usr1, alrm),
                false,
                true,
            ),
            // Controls: no progress for copies Linux does not act on.
            (
                "ignored only",
                sets_of(0, alrm, 0, alrm, usr1),
                false,
                false,
            ),
            (
                "default-ignored SIGCHLD, no handler",
                sets_of(0, chld, 0, 0, usr1),
                false,
                false,
            ),
            (
                "blocked caught",
                sets_of(0, alrm, alrm, 0, alrm),
                false,
                false,
            ),
            ("nothing pending", sets_of(0, 0, 0, 0, alrm), false, false),
            // A caught SIGCHLD does progress on this route: child-exit
            // publication there is scheduler-committed, not host-timed.
            ("caught SIGCHLD", sets_of(0, chld, 0, 0, chld), false, true),
            // Default job-control stops defer only where the wait's restart
            // keeps its deadline.
            (
                "default stop, deferred",
                sets_of(0, tstp, 0, 0, 0),
                true,
                false,
            ),
            (
                "default stop, not deferred",
                sets_of(0, tstp, 0, 0, 0),
                false,
                true,
            ),
        ] {
            assert_eq!(
                entry_pending_interrupts(sets, defers_stops),
                expected,
                "{label}"
            );
        }
    }

    /// <https://github.com/rrnewton/hermit/issues/4929> (the Codex review of
    /// slice 2, round 2): a receive or an accept on a socket with a finite
    /// `SO_RCVTIMEO` ends with EINTR, whatever its handler's `SA_RESTART`, as
    /// Linux's `sock_intr_errno` ends it; a send or a connect by a finite
    /// `SO_SNDTIMEO` ends the same way; an untimed one keeps ERESTARTSYS,
    /// which `SA_RESTART` restarts; every other call keeps its errno. The
    /// same mapping picks the deadline a polled socket call waits by
    /// (`execute_nonblockable_fd_syscall`).
    #[test]
    fn a_wait_by_a_finite_socket_timeout_is_interrupted_with_eintr() {
        use reverie::syscalls;
        let second = ReceiveTimeout::After(std::time::Duration::from_secs(1));
        for (label, syscall, expected) in [
            (
                "recvfrom",
                Syscall::from(syscalls::Recvfrom::new().with_fd(3)),
                Some((3, SocketTimeoutDirection::Receive)),
            ),
            (
                "recvmsg",
                Syscall::from(syscalls::Recvmsg::new().with_sockfd(4)),
                Some((4, SocketTimeoutDirection::Receive)),
            ),
            (
                "recvmmsg",
                Syscall::from(syscalls::Recvmmsg::new().with_fd(5)),
                Some((5, SocketTimeoutDirection::Receive)),
            ),
            (
                "read",
                Syscall::from(syscalls::Read::new().with_fd(6)),
                Some((6, SocketTimeoutDirection::Receive)),
            ),
            (
                "readv",
                Syscall::from(syscalls::Readv::new().with_fd(7)),
                Some((7, SocketTimeoutDirection::Receive)),
            ),
            (
                "accept",
                Syscall::from(syscalls::Accept::new().with_sockfd(8)),
                Some((8, SocketTimeoutDirection::Receive)),
            ),
            (
                "accept4",
                Syscall::from(syscalls::Accept4::new().with_sockfd(9)),
                Some((9, SocketTimeoutDirection::Receive)),
            ),
            (
                "sendto",
                Syscall::from(syscalls::Sendto::new().with_fd(10)),
                Some((10, SocketTimeoutDirection::Send)),
            ),
            (
                "sendmsg",
                Syscall::from(syscalls::Sendmsg::new().with_fd(11)),
                Some((11, SocketTimeoutDirection::Send)),
            ),
            (
                "sendmmsg",
                Syscall::from(syscalls::Sendmmsg::new().with_sockfd(12)),
                Some((12, SocketTimeoutDirection::Send)),
            ),
            (
                "write",
                Syscall::from(syscalls::Write::new().with_fd(13)),
                Some((13, SocketTimeoutDirection::Send)),
            ),
            (
                "writev",
                Syscall::from(syscalls::Writev::new().with_fd(14)),
                Some((14, SocketTimeoutDirection::Send)),
            ),
            (
                "connect",
                Syscall::from(syscalls::Connect::new().with_fd(15)),
                Some((15, SocketTimeoutDirection::Send)),
            ),
            #[cfg(target_arch = "x86_64")]
            ("poll", Syscall::from(syscalls::Poll::new()), None),
        ] {
            assert_eq!(socket_timeout_fd(syscall), expected, "{label}");
        }
        for (default, timeout, expected) in [
            (Errno::ERESTARTSYS, Some(second), Errno::EINTR),
            (
                Errno::ERESTARTSYS,
                Some(ReceiveTimeout::None),
                Errno::ERESTARTSYS,
            ),
            (
                Errno::ERESTARTSYS,
                Some(ReceiveTimeout::Immediate),
                Errno::ERESTARTSYS,
            ),
            (
                Errno::ERESTARTSYS,
                Some(ReceiveTimeout::Unknown),
                Errno::ERESTARTSYS,
            ),
            (Errno::ERESTARTSYS, None, Errno::ERESTARTSYS),
            (Errno::ERESTARTNOHAND, Some(second), Errno::ERESTARTNOHAND),
            (Errno::EINTR, Some(second), Errno::EINTR),
            (Errno::EINTR, None, Errno::EINTR),
        ] {
            assert_eq!(
                socket_timeout_interrupt_errno(default, timeout),
                expected,
                "{default:?} {timeout:?}"
            );
        }
    }

    /// Only an Internet connect answers a passed timeout with
    /// EINPROGRESS (`inet_stream_connect`, net/ipv4/af_inet.c:690-703 at
    /// v6.17); every other timed socket wait, an AF_UNIX connect
    /// included (net/unix/af_unix.c:1720-1733), answers EAGAIN.
    #[test]
    fn only_an_internet_connect_expires_with_einprogress() {
        use reverie::syscalls;
        let connect = Syscall::from(syscalls::Connect::new().with_fd(3));
        let sendto = Syscall::from(syscalls::Sendto::new().with_fd(3));
        for (label, syscall, family, expected) in [
            (
                "inet",
                connect,
                Some(libc::AF_INET as u16),
                Errno::EINPROGRESS,
            ),
            (
                "inet6",
                connect,
                Some(libc::AF_INET6 as u16),
                Errno::EINPROGRESS,
            ),
            ("unix", connect, Some(libc::AF_UNIX as u16), Errno::EAGAIN),
            ("unread", connect, None, Errno::EAGAIN),
            (
                "sendto inet",
                sendto,
                Some(libc::AF_INET as u16),
                Errno::EAGAIN,
            ),
        ] {
            assert_eq!(socket_timeout_expiry(syscall, family), expected, "{label}");
        }
    }

    #[test]
    fn signal_interruption_errno_matches_linux_restart_policy() {
        // x86_64 only: aarch64 has no poll or epoll_wait, only ppoll and
        // epoll_pwait.
        #[cfg(target_arch = "x86_64")]
        assert_eq!(
            reverie::syscalls::Poll::new().signal_interrupt_errno(),
            Errno::EINTR
        );
        assert_eq!(
            reverie::syscalls::Ppoll::new().signal_interrupt_errno(),
            Errno::EINTR
        );
        #[cfg(target_arch = "x86_64")]
        assert_eq!(
            reverie::syscalls::EpollWait::new().signal_interrupt_errno(),
            Errno::EINTR
        );
        assert_eq!(
            reverie::syscalls::EpollPwait::new().signal_interrupt_errno(),
            Errno::EINTR
        );
        let sigtimedwait = reverie::syscalls::RtSigtimedwait::new();
        assert_eq!(sigtimedwait.signal_interrupt_errno(), Errno::EINTR);
        assert!(sigtimedwait.syscall_would_have_blocked(Err(Errno::EAGAIN)));
        assert_eq!(sigtimedwait.timeout_return_val(), Err(Errno::EAGAIN));
        assert_eq!(
            reverie::syscalls::Read::new().signal_interrupt_errno(),
            Errno::ERESTARTSYS
        );
        // A zero-progress writev interruption returns this internal errno on
        // ptrace so Linux applies the handler's SA_RESTART policy.
        assert_eq!(
            reverie::syscalls::Writev::new().signal_interrupt_errno(),
            Errno::ERESTARTSYS
        );
        assert_eq!(
            reverie::syscalls::Futex::new().signal_interrupt_errno(),
            Errno::ERESTARTSYS
        );
    }

    #[test]
    fn kernel_restart_errno_matches_linux_restart_policy() {
        // Signal-state interruption hands the kernel the wait's own restart code, so
        // the guest's disposition decides between a handler's EINTR and a restart
        // (https://github.com/rrnewton/hermit/issues/3146).
        // A poll with a positive timeout and a timed futex wait end with Linux's own
        // code: a handler turns it into EINTR, and with no handler the kernel runs
        // restart_syscall, which Detcore resumes with the deadline it kept
        // (`RestartBlock`, https://github.com/rrnewton/hermit/issues/3358).
        // x86_64 only: aarch64 has no poll or epoll_wait, only ppoll and
        // epoll_pwait.
        #[cfg(target_arch = "x86_64")]
        assert_eq!(
            reverie::syscalls::Poll::new()
                .with_timeout(300)
                .kernel_restart_errno(),
            Errno::ERESTART_RESTARTBLOCK
        );
        // A zero timeout never blocks and a negative one never expires, so there is
        // no deadline to keep, and running the call again is Linux's restart.
        #[cfg(target_arch = "x86_64")]
        assert_eq!(
            reverie::syscalls::Poll::new().kernel_restart_errno(),
            Errno::ERESTARTNOHAND
        );
        #[cfg(target_arch = "x86_64")]
        assert_eq!(
            reverie::syscalls::Poll::new()
                .with_timeout(-1)
                .kernel_restart_errno(),
            Errno::ERESTARTNOHAND
        );
        assert_eq!(
            reverie::syscalls::Ppoll::new().kernel_restart_errno(),
            Errno::ERESTARTNOHAND
        );
        // epoll_wait and sigtimedwait never restart after a handler.
        #[cfg(target_arch = "x86_64")]
        assert_eq!(
            reverie::syscalls::EpollWait::new().kernel_restart_errno(),
            Errno::EINTR
        );
        assert_eq!(
            reverie::syscalls::EpollPwait::new().kernel_restart_errno(),
            Errno::EINTR
        );
        assert_eq!(
            reverie::syscalls::RtSigtimedwait::new().kernel_restart_errno(),
            Errno::EINTR
        );
        assert_eq!(
            reverie::syscalls::Futex::new().kernel_restart_errno(),
            Errno::ERESTARTSYS
        );
        // A timed wait is never restarted after a handler runs. FUTEX_WAIT's timeout
        // is relative, so its deadline is kept as poll's is.
        let timeout = reverie::syscalls::Addr::from_raw(0x1000).unwrap();
        assert_eq!(
            reverie::syscalls::Futex::new()
                .with_timeout(Some(timeout))
                .kernel_restart_errno(),
            Errno::ERESTART_RESTARTBLOCK
        );
        // FUTEX_WAIT_BITSET's timeout is an absolute deadline, which Linux copies
        // into the restart block as it does FUTEX_WAIT's, so a deadline the guest
        // moves in memory after the wait began has no effect. Running the call
        // again, which ERESTARTNOHAND did, read the moved deadline (round-10
        // finding Medium 4 on https://github.com/rrnewton/hermit/pull/3361).
        let bitset = reverie::syscalls::Futex::new()
            .with_futex_op(libc::FUTEX_WAIT_BITSET | libc::FUTEX_PRIVATE_FLAG)
            .with_val3(-1);
        assert_eq!(bitset.kernel_restart_errno(), Errno::ERESTARTSYS);
        assert!(!bitset.restart_keeps_deadline());
        assert_eq!(
            bitset.with_timeout(Some(timeout)).kernel_restart_errno(),
            Errno::ERESTART_RESTARTBLOCK
        );
        assert!(bitset.with_timeout(Some(timeout)).restart_keeps_deadline());
        // FUTEX_LOCK_PI and FUTEX_LOCK_PI2 are always restarted, timed or not, and
        // the restarted call reads its absolute deadline again (`futex_lock_pi`).
        for op in [
            libc::FUTEX_LOCK_PI,
            libc::FUTEX_LOCK_PI | libc::FUTEX_PRIVATE_FLAG,
            libc::FUTEX_LOCK_PI2 | libc::FUTEX_CLOCK_REALTIME,
        ] {
            let lock = reverie::syscalls::Futex::new().with_futex_op(op);
            assert_eq!(lock.kernel_restart_errno(), Errno::ERESTARTNOINTR);
            let timed = lock.with_timeout(Some(timeout));
            assert_eq!(timed.kernel_restart_errno(), Errno::ERESTARTNOINTR);
            assert!(!timed.restart_keeps_deadline());
        }
    }

    #[test]
    fn a_held_signal_is_reported_unless_it_is_sigstop() {
        // The backend passes a held signal on unreported when the call returns
        // ERESTART_RESTARTBLOCK, so a held signal other than SIGSTOP ends the wait
        // with ERESTARTNOHAND, which a handler also turns into EINTR.
        for signal in [libc::SIGUSR1, libc::SIGTERM, libc::SIGTSTP, libc::SIGCHLD] {
            assert_eq!(
                held_signal_restart_errno(Errno::ERESTART_RESTARTBLOCK, signal),
                Errno::ERESTARTNOHAND,
                "signal {signal}"
            );
        }
        // SIGSTOP is never reported, and its restart must keep the deadline.
        assert_eq!(
            held_signal_restart_errno(Errno::ERESTART_RESTARTBLOCK, libc::SIGSTOP),
            Errno::ERESTART_RESTARTBLOCK
        );
        // Every other restart code is the call's own.
        for errno in [
            Errno::ERESTARTNOHAND,
            Errno::ERESTARTSYS,
            Errno::ERESTARTNOINTR,
            Errno::EINTR,
        ] {
            for signal in [libc::SIGUSR1, libc::SIGSTOP] {
                assert_eq!(held_signal_restart_errno(errno, signal), errno);
            }
        }
    }

    #[test]
    fn resumed_kernel_wait_result_maps_only_erestartsys() {
        // The backend's code for a signal that stopped the injected restart
        // before it ran; the kernel's restart block is still in place.
        assert_eq!(
            resumed_kernel_wait_result(Err(Errno::ERESTARTSYS)),
            Err(Errno::ERESTART_RESTARTBLOCK)
        );
        // Every other result is the restarted wait's own.
        for result in [
            Ok(0),
            Err(Errno::ERESTART_RESTARTBLOCK),
            Err(Errno::EINTR),
            Err(Errno::ETIMEDOUT),
            Err(Errno::EAGAIN),
        ] {
            assert_eq!(resumed_kernel_wait_result(result), result);
        }
    }

    #[test]
    fn a_restart_block_resumes_only_at_the_interrupted_call() {
        let timeout = reverie::syscalls::Addr::from_raw(0x1000).unwrap();
        let block = RestartBlock {
            rip: 0x4000_1234,
            deadline: Some(LogicalTime::from_nanos(300_000_000)),
            host_deadline: None,
            call: RestartCall::Futex(reverie::syscalls::Futex::new().with_timeout(Some(timeout))),
        };
        // The kernel's restart runs restart_syscall at the interrupted call's address.
        assert_eq!(block.resumed_at(0x4000_1234), Some(block));
        // A restart_syscall anywhere else is the guest's own call.
        assert_eq!(block.resumed_at(0x4000_1236), None);
        assert_eq!(block.resumed_at(0x4000_1232), None);
    }

    /// <https://github.com/rrnewton/hermit/issues/4929> (the Claude review of
    /// slice 2, round 6, finding 1): a `poll` takes only the record a woken
    /// `poll` kept for its own rerun (`RestartCall::PollRerun`), at the same
    /// address with the same arguments. The record a `poll` interrupted by
    /// `ERESTART_RESTARTBLOCK` keeps for the kernel's `restart_syscall`
    /// (`RestartCall::Poll`) is not taken: a program's own retry after a
    /// handler's EINTR is a new call, which Linux gives its whole timeout
    /// again, and one that took that record ended at the first call's end
    /// time on ptrace.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn a_poll_takes_only_the_record_kept_for_its_rerun() {
        let poll = reverie::syscalls::Poll::new()
            .with_nfds(1)
            .with_timeout(100);
        let deadline = Some(LogicalTime::from_nanos(100_000_000));
        let record = |call| RestartBlock {
            rip: 0x4000_1234,
            deadline,
            host_deadline: None,
            call,
        };
        let rerun = record(RestartCall::PollRerun(poll));
        assert_eq!(rerun.rerun_deadline(0x4000_1234, poll), Some(deadline));
        // Another address or other arguments make another call.
        assert_eq!(rerun.rerun_deadline(0x4000_1236, poll), None);
        assert_eq!(
            rerun.rerun_deadline(0x4000_1234, poll.with_timeout(200)),
            None
        );
        // The record kept for the kernel's restart serves only that restart.
        let restart = record(RestartCall::Poll(poll));
        assert_eq!(restart.rerun_deadline(0x4000_1234, poll), None);
        assert_eq!(restart.resumed_at(0x4000_1234), Some(restart));
    }

    #[test]
    fn writev_signal_result_uses_disposition_and_progress() {
        let call = reverie::syscalls::Writev::new();
        for disposition in [
            WaitSignalDisposition::Interrupt,
            WaitSignalDisposition::Restart,
        ] {
            assert!(matches!(
                interrupted_write_result(&call, 0, Some(disposition)),
                Some(Err(Error::Errno(Errno::ERESTARTSYS)))
            ));
            assert!(matches!(
                interrupted_write_result(&call, 17, Some(disposition)),
                Some(Ok(17))
            ));
        }
        assert!(interrupted_write_result(&call, 0, None).is_none());
        assert!(interrupted_write_result(&call, 17, None).is_none());
    }

    #[test]
    fn pipe_writev_requests_signal_disposition() {
        let dettid = DetTid::from_raw(42);
        let call = reverie::syscalls::Writev::new();
        let request = pipe_writev_resources(dettid, call, true);

        assert_eq!(
            request.signal_interrupt_errno(),
            Some(Errno::ERESTARTSYS.into_raw())
        );
        assert!(request.decides_signal_interruption_itself);
        assert_eq!(request.resources.len(), 1);
        assert!(
            request.relies_on_guest_held_marks,
            "an escaped read end can make a blocked pipe writev progress"
        );
        let external = pipe_writev_resources(dettid, call, false);
        assert!(
            !external.polls_guest_state_only,
            "a pipe imported from outside may have a host reader without any guest export"
        );
        assert!(!external.relies_on_guest_held_marks);
    }
}

/// How record and replay route a blocking accept: in the caller's turn, or in
/// the background, where replay serves it from the recording.
#[cfg(test)]
mod accept_routing_tests {
    use nix::fcntl::OFlag;
    use reverie::Pid;
    use reverie::Tool;

    use super::*;
    use crate::config::Config;
    use crate::record_or_replay::NoopTool;
    use crate::syscall_hot_path_tests::InjectGuest;

    const LISTENER: i32 = 5;
    const ALIAS: i32 = 6;
    const NOT_ELIGIBLE: i32 = 7;
    const UNMODELLED: i32 = 9;

    fn accept_on(fd: i32) -> reverie::syscalls::Accept4 {
        reverie::syscalls::Accept4::new().with_sockfd(fd)
    }

    /// A replaying Detcore with its own descriptor table, where accepts may
    /// run in turn (`Detcore::accept_in_turn_enabled`), and a guest whose
    /// table holds `LISTENER`, a stream socket marked eligible, as
    /// `socket(2)` marks one the container creates.
    fn replay_with_listener() -> (
        Detcore<crate::SeededMode<NoopTool>>,
        InjectGuest<crate::SeededMode>,
    ) {
        let config = Config {
            sequentialize_threads: true,
            ..Config::default()
        };
        let mut tool =
            <Detcore<crate::SeededMode<NoopTool>> as Tool>::new(Pid::from_raw(4242), &config);
        tool.cfg.recordreplay_modes = true;
        tool.cfg.replaying = true;
        assert!(tool.accept_in_turn_enabled());
        let mut guest = InjectGuest::<crate::SeededMode>::new(Ok(0));
        guest.config = config;
        guest.config.recordreplay_modes = true;
        guest.config.replaying = true;
        let state = guest.thread_state();
        state
            .add_fd(LISTENER, OFlag::empty(), FdType::Socket, None)
            .unwrap();
        state
            .with_detfd(LISTENER, |detfd| detfd.set_accept_in_turn_eligible())
            .unwrap();
        (tool, guest)
    }

    /// An accept on a stream listener the container created and never passed
    /// out runs in the caller's turn, so replay allocates the new descriptor
    /// where record did. An
    /// accept on a socket never marked eligible does not.
    #[test]
    fn an_accept_on_an_unexported_listener_runs_in_turn() {
        let (tool, mut guest) = replay_with_listener();
        assert!(tool.accept_runs_in_turn(&mut guest, accept_on(LISTENER)));
        guest
            .thread_state()
            .add_fd(NOT_ELIGIBLE, OFlag::empty(), FdType::Socket, None)
            .unwrap();
        assert!(!tool.accept_runs_in_turn(&mut guest, accept_on(NOT_ELIGIBLE)));
    }

    /// Once a send names the listener over `SCM_RIGHTS`, a process outside
    /// Detcore's view may hold it, so the send marks it exported
    /// (`DetFd::set_exported`), and the descriptor a receiver joins to it
    /// (`InFlightOpenFile::descriptor`, `ThreadState::install_alias`) shares
    /// that mark. An accept through either then runs in the background, and
    /// replay serves it from the recording. This pins the documented path
    /// (the "scm-rights" mode of tests/c/record_replay_tcp_accept_threads.c);
    /// none of the mutants measured against it -- replay's log-served waits
    /// disabled, accepts forced to the background, or log service limited
    /// to modelled sockets -- is expected to fail it.
    #[test]
    fn an_accept_on_a_received_alias_of_an_exported_listener_is_log_served() {
        let (tool, mut guest) = replay_with_listener();
        let state = guest.thread_state();
        state
            .with_detfd(LISTENER, |detfd| detfd.set_exported())
            .unwrap();
        let sent = state
            .with_detfd(LISTENER, |detfd| detfd.in_flight_open_file(true))
            .unwrap();
        state.install_alias(sent.descriptor(ALIAS, false).unwrap());
        for fd in [LISTENER, ALIAS] {
            assert!(
                !tool.accept_runs_in_turn(&mut guest, accept_on(fd)),
                "descriptor {fd}"
            );
            assert!(
                replay_serves_socket_call_from_log::<_, crate::SeededMode>(
                    &mut guest,
                    Syscall::from(accept_on(fd))
                ),
                "descriptor {fd}"
            );
        }
    }

    /// Replay serves an accept from the recording whatever descriptor it
    /// names, one Detcore keeps no model of included, so the scheduler commits
    /// no other turn while it runs in the background.
    #[test]
    fn replay_serves_an_accept_on_an_unmodelled_descriptor_from_the_log() {
        let (_tool, mut guest) = replay_with_listener();
        assert!(guest.thread_state().with_detfd(UNMODELLED, |_| ()).is_err());
        for (label, call) in [
            (
                "accept",
                Syscall::from(reverie::syscalls::Accept::new().with_sockfd(UNMODELLED)),
            ),
            ("accept4", Syscall::from(accept_on(UNMODELLED))),
        ] {
            assert!(
                replay_serves_socket_call_from_log::<_, crate::SeededMode>(&mut guest, call),
                "{label}"
            );
        }
    }
}

/// `KernelSignalWait` against a scripted guest and a scripted `/proc` read
/// (`signal_state_read_seam`). No failure of the wait's signal handling may reach
/// the guest as an errno its wait call cannot return, and the guest must never
/// resume with every signal blocked
/// (https://github.com/rrnewton/hermit/issues/3146).
#[cfg(test)]
pub(crate) mod kernel_signal_wait_failures {
    use std::collections::VecDeque;
    use std::sync::Arc;
    use std::sync::Mutex;

    use reverie::GlobalRPC;
    use reverie::GlobalTool;
    use reverie::Pid;
    use reverie::Signal;
    use reverie::syscalls::LocalMemory;

    use super::*;
    use crate::Config;
    use crate::GlobalState;
    use crate::ThreadState;
    use crate::syscalls::threads::KernelSignalState;
    use crate::syscalls::threads::kernel_sigset_bit;
    use crate::syscalls::threads::signal_state_read_seam;
    use crate::types::DetPid;

    /// What an injected `rt_sigprocmask` does.
    #[derive(Clone, Copy, Debug)]
    enum MaskOutcome {
        /// The call runs: the mask changes and it returns 0.
        Apply,
        /// A signal stops the guest before the call runs: the mask is unchanged
        /// and the backend reports its restart errno.
        StoppedBefore,
        /// The call cannot run at all.
        Fail(Errno),
        /// `StoppedBefore`, by a signal that `/proc` never showed because it
        /// arrived after the read before the injection, such as a `SIGSTOP`
        /// sent from outside: the backend holds it in its single slot
        /// (`FakeKernel::held_slot`).
        StoppedBy(i32),
    }

    /// What one scripted masked `ppoll` probe does. The shield, the entry
    /// stop and the kernel's own signal test all live below Detcore, so a case
    /// names the route it wants instead of growing a second model of them.
    enum PpollOutcome {
        /// A descriptor is ready.
        Ready,
        /// Nothing is ready. `arrives` becomes pending once the probe has
        /// run, which is the window between a probe and the turn's check.
        WouldBlock { arrives: KernelSigset },
        /// The kernel ended the probe for a pending signal its temporary mask
        /// lets in, and left that mask installed with the restore pending.
        KernelEnded,
        /// The same, on a probe the backend had to single-step: the kernel
        /// dequeued `signal` for delivery after the call returned, so the
        /// backend holds it and `/proc` no longer shows it.
        KernelEndedHolding(i32),
        /// Nothing was ready when the kernel tested for a pending signal, and
        /// `signal` landed after that test: the single-stepped probe met its
        /// delivery on the way out, with the guest's own mask back, so the
        /// backend holds it and the probe still returns 0.
        WouldBlockHolding(i32),
        /// A descriptor was ready, and the probe took `signal` on the way out.
        ReadyHolding(i32),
        /// The call failed for a reason that isn't a signal, and the probe
        /// took `signal` on the way out.
        ErrorHolding(Errno, i32),
        /// `signal` stopped the probe before the kernel installed the mask,
        /// so the backend holds it. `co_departed` left a queue in the same
        /// injection, as a taken timer notification or a discarded step trap
        /// does, which is what withholds identification of the stop.
        Stopped {
            signal: i32,
            co_departed: KernelSigset,
        },
    }

    /// The kernel's view of the guest thread, shared by the scripted `/proc`
    /// read and the scripted guest.
    #[derive(Default)]
    struct FakeKernel {
        /// The thread's mask (`SigBlk`).
        blocked: KernelSigset,
        /// Pending signals (`SigPnd | ShdPnd`).
        pending: KernelSigset,
        /// The signals of `pending` pending only on the thread group's shared
        /// queue (`ShdPnd`); every other one is on the thread's own
        /// (`SigPnd`).
        shared: KernelSigset,
        /// Signals with a handler (`SigCgt`).
        caught: KernelSigset,
        /// Signals whose disposition is `SIG_IGN` (`SigIgn`).
        ignored: KernelSigset,
        /// Whether a pending signal outside the mask stops each injection before
        /// the call runs, as on ptrace, where an ignored signal still queues for
        /// a traced task: it leaves the queue for the backend to hold
        /// (`taken`), and the injection reports a restart errno.
        stops_for_pending: bool,
        /// The signals that stopped an injection, in order.
        taken: Vec<i32>,
        /// Errors for the next reads, one per read.
        read_failures: VecDeque<Errno>,
        /// The backend confirmed exit; every later proc read sees ESRCH.
        gone: bool,
        /// Outcomes for the next `rt_sigprocmask` calls; `Apply` once empty.
        outcomes: VecDeque<MaskOutcome>,
        /// Enable an empty nonblocking read, counting the probes that actually
        /// run. A signal stop before the probe returns ERESTARTSYS instead,
        /// so Guest's real default retry wrapper must retry it.
        empty_read_probes: Option<usize>,
        /// Bound an actual retry-loop test by making this probe ready, if a
        /// lost signal prevents the earlier interruption it must observe.
        read_ready_after: Option<usize>,
        /// Physical masks at the private read probes that actually execute.
        read_probe_masks: Vec<KernelSigset>,
        /// Bounded scalar-write probes and their physical masks. A signal
        /// posted after the first attempt is first visible on its retry turn.
        write_probe_masks: Option<Vec<KernelSigset>>,
        pending_after_first_write: KernelSigset,
        /// Every mask the guest was asked to set, in order.
        requested: Vec<KernelSigset>,
        /// How many more signals that stop an injection are sent again, as by
        /// a sender faster than the injections: each such signal is pending
        /// again from the read after the one that follows the stop, which still
        /// shows it gone, so the stop is identified (`pending_repost`).
        repost_after_take: usize,
        /// The signals sent after the next snapshot, which the following read
        /// shows. Also models a first arrival racing an empty pending snapshot.
        pending_repost: KernelSigset,
        /// The backend's one slot for a held signal: each signal that stops an
        /// injection (`taken`, `MaskOutcome::StoppedBy`) replaces the one there,
        /// as Reverie's ptrace backend does (`hold_pending_signal`).
        held_slot: Option<i32>,
        /// Whether the guest names `held_slot` (`Guest::injection_held_signal`),
        /// as the ptrace backend does. Off by default, as a backend that cannot
        /// say what it holds.
        reports_held: bool,
        /// Holds this kernel has taken, as the backend's generation counts them.
        held_generation: u64,
        /// Signals whose holds the backend proves are its own.
        backend_own: KernelSigset,
        /// The signals that a stop dropped from `held_slot`, in order. A standard
        /// signal that replaces itself is merged, as Linux merges a second one
        /// sent while the first is pending, and is not lost.
        lost: Vec<i32>,
        /// Answers for the next `Guest::set_blocked_signals` calls: `None`
        /// sets the mask and returns the old one; once empty, every call is
        /// refused as `Unsupported`, as the trait's default refuses.
        setter: VecDeque<Option<MaskChangeRefused>>,
        /// Every mask `Guest::set_blocked_signals` was asked to set, in order.
        set_calls: Vec<KernelSigset>,
        /// Outcomes for the next masked `ppoll` probes, one per probe. A case
        /// that scripts none keeps the proof script's probes.
        ppoll_outcomes: VecDeque<PpollOutcome>,
        /// How many `/proc` reads have run, and the failure the read after a
        /// named count returns, so a case can fail one particular read.
        reads: usize,
        read_failure_after: Option<(usize, Errno)>,
        /// The scheduler's answer to `HostTimedAndPrivateSigchld`: the
        /// host-timed signals, then the recorded private `SIGCHLD`. `None`
        /// panics, as every other request does.
        private_record: Option<(KernelSigset, KernelSigset)>,
    }

    impl FakeKernel {
        /// The backend holds `signal`, which stopped an injection.
        fn hold(&mut self, signal: i32) {
            self.held_generation = self.held_generation.wrapping_add(1);
            if let Some(previous) = self.held_slot.replace(signal)
                && !(previous == signal && signal < KERNEL_SIGRTMIN)
            {
                self.lost.push(previous);
            }
        }
    }

    type Kernel = Arc<Mutex<FakeKernel>>;

    /// Room for one mask, 8-byte aligned like a real stack slot.
    const ARENA_WORDS: usize = 2;

    /// A scratch stack in this process's memory whose commit can fail like the
    /// ptrace scratch below an `rsp` with no writable memory under it
    /// (https://github.com/rrnewton/hermit/issues/3328).
    struct WaitStack {
        commit_fails: bool,
        arena: usize,
    }

    struct WaitStackGuard;

    impl Drop for WaitStackGuard {
        fn drop(&mut self) {}
    }

    impl reverie::Stack for WaitStack {
        type StackGuard = WaitStackGuard;

        fn size(&self) -> usize {
            panic!("a blocked wait must not query the scratch size")
        }
        fn capacity(&self) -> usize {
            panic!("a blocked wait must not query the scratch capacity")
        }
        fn push<'stack, T>(&mut self, value: T) -> Addr<'stack, T> {
            assert!(std::mem::size_of::<T>() <= ARENA_WORDS * std::mem::size_of::<u64>());
            // SAFETY: the arena is a live, 8-byte aligned buffer owned by the guest,
            // large enough for `T` (asserted above).
            unsafe { std::ptr::write(self.arena as *mut T, value) };
            Addr::from_raw(self.arena).unwrap()
        }
        fn reserve<'stack, T>(&mut self) -> AddrMut<'stack, T> {
            panic!("a blocked wait pushes its mask rather than reserving room")
        }
        fn commit(self) -> Result<Self::StackGuard, Errno> {
            if self.commit_fails {
                Err(Errno::EFAULT)
            } else {
                Ok(WaitStackGuard)
            }
        }
    }

    struct WaitGuest {
        config: Config,
        thread: ThreadState<crate::SeededMode>,
        pid: Pid,
        tid: Pid,
        commit_fails: bool,
        arena: Box<[u64; ARENA_WORDS]>,
        kernel: Kernel,
        proof_script: Option<Arc<Mutex<ProofScript>>>,
        /// The signal sets `Guest::signal_sets` reports, where it reports any.
        sets: Option<reverie::SignalSets>,
        /// The eligible shared mask the scheduler answers, or identity.
        eligible_shared: Option<u64>,
    }

    impl WaitGuest {
        /// A guest for thread `tid` of this process, with the guest's own `mask`
        /// installed.
        fn new(tid: Pid, mask: KernelSigset) -> (Self, Kernel) {
            let config = Config::default();
            let thread = ThreadState::<crate::SeededMode>::new(DetPid::from_raw(1), &config, ());
            let kernel = Arc::new(Mutex::new(FakeKernel {
                blocked: mask,
                ..FakeKernel::default()
            }));
            let guest = Self {
                config,
                thread,
                pid: Pid::from_raw(std::process::id() as i32),
                tid,
                commit_fails: false,
                arena: Box::new([u64::MAX; ARENA_WORDS]),
                kernel: kernel.clone(),
                proof_script: None,
                sets: None,
                eligible_shared: None,
            };
            (guest, kernel)
        }

        /// A guest for the calling thread, which exists.
        fn live(mask: KernelSigset) -> (Self, Kernel) {
            // SAFETY: gettid has no preconditions.
            Self::new(Pid::from_raw(unsafe { libc::gettid() }), mask)
        }
    }

    /// The decision `ioaction_based_on_fd_status` takes from the call's own
    /// flags. On a socket the guest left blocking, which Detcore keeps
    /// physically nonblocking, a send or receive is retried until it stops
    /// failing with `EAGAIN` (`NonblockizeRetry`), unless its flags carry
    /// `MSG_DONTWAIT`: then it runs once (`PassThru`), as Linux runs it.
    /// recvmmsg's `MSG_WAITFORONE` alone still waits for the first datagram.
    /// On a socket the guest made `O_NONBLOCK`, every call runs once, and on
    /// one Detcore leaves physically blocking every call takes the blocking
    /// path.
    #[test]
    fn msg_dontwait_runs_a_call_once_on_a_socket_the_guest_left_blocking() {
        use std::os::fd::AsRawFd;

        use reverie::syscalls::Recvfrom;
        use reverie::syscalls::Recvmmsg;
        use reverie::syscalls::Recvmsg;
        use reverie::syscalls::Sendmmsg;
        use reverie::syscalls::Sendmsg;
        use reverie::syscalls::Sendto;

        let (mut guest, _) = WaitGuest::live(guest_mask());
        let (socket, _peer) = std::os::unix::net::UnixDatagram::pair().unwrap();
        let fd = socket.as_raw_fd();
        guest
            .thread
            .add_fd(fd, nix::fcntl::OFlag::O_RDWR, FdType::Socket, None)
            .unwrap();
        let dontwait = libc::MSG_DONTWAIT;
        let waitforone = libc::MSG_WAITFORONE;
        let once = Ok(IOAction::PassThru);
        let retry = Ok(IOAction::NonblockizeRetry);
        let decisions = |guest: &mut WaitGuest| {
            [
                (
                    "recvfrom",
                    ioaction_based_on_fd_status(
                        guest,
                        Recvfrom::new().with_fd(fd).with_flags(dontwait),
                    ),
                    ioaction_based_on_fd_status(guest, Recvfrom::new().with_fd(fd)),
                ),
                (
                    "recvmsg",
                    ioaction_based_on_fd_status(
                        guest,
                        Recvmsg::new().with_sockfd(fd).with_flags(dontwait),
                    ),
                    ioaction_based_on_fd_status(guest, Recvmsg::new().with_sockfd(fd)),
                ),
                (
                    "recvmmsg",
                    ioaction_based_on_fd_status(
                        guest,
                        Recvmmsg::new()
                            .with_fd(fd)
                            .with_flags((waitforone | dontwait) as u32),
                    ),
                    ioaction_based_on_fd_status(
                        guest,
                        Recvmmsg::new().with_fd(fd).with_flags(waitforone as u32),
                    ),
                ),
                (
                    "sendto",
                    ioaction_based_on_fd_status(
                        guest,
                        Sendto::new().with_fd(fd).with_flags(dontwait as u32),
                    ),
                    ioaction_based_on_fd_status(guest, Sendto::new().with_fd(fd)),
                ),
                (
                    "sendmsg",
                    ioaction_based_on_fd_status(
                        guest,
                        Sendmsg::new().with_fd(fd).with_flags(dontwait),
                    ),
                    ioaction_based_on_fd_status(guest, Sendmsg::new().with_fd(fd)),
                ),
                (
                    "sendmmsg",
                    ioaction_based_on_fd_status(
                        guest,
                        Sendmmsg::new().with_sockfd(fd).with_flags(dontwait),
                    ),
                    ioaction_based_on_fd_status(guest, Sendmmsg::new().with_sockfd(fd)),
                ),
            ]
        };
        // A socket Detcore leaves physically blocking (an external socket
        // under record and replay) keeps the blocking path, flag or not.
        for (name, with_dontwait, without) in decisions(&mut guest) {
            let blocking = Ok(IOAction::Blocking);
            assert_eq!(
                with_dontwait, blocking,
                "{name} with MSG_DONTWAIT, blocking"
            );
            assert_eq!(without, blocking, "{name} without MSG_DONTWAIT, blocking");
        }
        guest
            .thread
            .with_detfd(fd, |d| d.set_physically_nonblocking())
            .unwrap();
        for (name, with_dontwait, without) in decisions(&mut guest) {
            assert_eq!(with_dontwait, once, "{name} with MSG_DONTWAIT");
            assert_eq!(without, retry, "{name} without MSG_DONTWAIT");
        }
        guest
            .thread
            .with_detfd(fd, |d| d.set_nonblocking(true))
            .unwrap();
        for (name, with_dontwait, without) in decisions(&mut guest) {
            assert_eq!(with_dontwait, once, "{name} with MSG_DONTWAIT, O_NONBLOCK");
            assert_eq!(without, once, "{name} without MSG_DONTWAIT, O_NONBLOCK");
        }
    }

    /// A discovered pseudoterminal keeps the inherited-input route its
    /// provenance earned (dh-s0wj1y checkpoint D2): with both cached
    /// flags nonblocking -- the stale state after another holder of the
    /// shared description clears the kernel's `O_NONBLOCK` -- the flag
    /// decision alone would pass the read through to wait in the kernel
    /// holding the turn, so provenance must announce blocking instead,
    /// whatever `FdType` classification assigned. Without provenance
    /// the same descriptor announces nothing, and writes never do.
    #[test]
    fn inherited_pty_read_announces_blocking_despite_stale_nonblock() {
        use std::os::fd::AsRawFd;

        let (mut guest, _) = WaitGuest::live(guest_mask());
        let file = std::fs::File::open("/dev/null").expect("open /dev/null");
        let fd = file.as_raw_fd();
        guest
            .thread
            .add_fd(fd, nix::fcntl::OFlag::O_RDWR, FdType::Pty, None)
            .unwrap();
        guest
            .thread
            .with_detfd(fd, |detfd| {
                detfd.set_physically_nonblocking();
                detfd.set_nonblocking(true);
            })
            .unwrap();
        assert_eq!(
            ioaction_based_on_fd_status(&mut guest, syscalls::Read::new().with_fd(fd)),
            Ok(IOAction::PassThru),
            "the stale cached flags alone would pass the read through"
        );
        let read = Syscall::Read(syscalls::Read::new().with_fd(fd));
        assert!(
            !inherited_read_must_announce_blocking(&guest, read),
            "a guest-created pty end announces nothing"
        );
        guest
            .thread
            .with_detfd(fd, |detfd| {
                detfd.set_inherited_external_read(crate::fd::InheritedExternalRead {
                    origin: detfd.open_file_id(),
                    dev: 0,
                    inode: 0,
                    rdev: libc::makedev(136, 0),
                    file_type: libc::S_IFCHR,
                    access_mode: libc::O_RDWR,
                    resource: detfd.resource(),
                });
            })
            .unwrap();
        for (label, call) in [
            ("read", Syscall::Read(syscalls::Read::new().with_fd(fd))),
            ("readv", Syscall::Readv(syscalls::Readv::new().with_fd(fd))),
            (
                "preadv2",
                Syscall::Preadv2(syscalls::Preadv2::new().with_fd(fd)),
            ),
        ] {
            assert!(
                inherited_read_must_announce_blocking(&guest, call),
                "inherited {label} must announce blocking despite the stale flags"
            );
        }
        assert!(
            !inherited_read_must_announce_blocking(
                &guest,
                Syscall::Write(syscalls::Write::new().with_fd(fd)),
            ),
            "only reads wait for inherited outside input"
        );
    }

    #[derive(Clone, Copy, Debug)]
    enum ProofAction {
        None,
        Dup { from: i32, to: i32 },
        Operand { address: usize, fd: i32 },
        Mark { fd: i32, held: bool },
    }

    #[derive(Default)]
    struct ProofScript {
        requests: Vec<Resources>,
        actions: VecDeque<ProofAction>,
        probes: usize,
        observe_retry_masks: bool,
        published_mask: Option<KernelSigset>,
        publications: Vec<Option<KernelSigset>>,
        retry_boundaries: Vec<(&'static str, KernelSigset, Option<KernelSigset>)>,
        route_child_on_retry: bool,
        /// The pty reader-lock controls the guest sent, in order.
        pty_reader: Vec<crate::tool_global::PtyReaderControl>,
    }

    impl WaitGuest {
        async fn proof_action(&self, action: ProofAction) {
            match action {
                ProofAction::None => {}
                ProofAction::Dup { from, to } => {
                    // Run the real mutation handler in a sibling sharing the
                    // descriptor table while the reader awaits its next turn.
                    let (mut sibling, _) = Self::new(Pid::from_raw(2), 0);
                    sibling.config = self.config.clone();
                    sibling.thread.dettid = DetTid::from_raw(2);
                    sibling.thread.detpid = self.thread.detpid;
                    sibling.thread.file_metadata = self.thread.file_metadata.clone();
                    sibling.proof_script = Some(Arc::new(Mutex::new(ProofScript::default())));
                    let tool = Detcore {
                        detpid: self.thread.detpid.unwrap(),
                        cfg: self.config.clone(),
                        record_or_replay: crate::record_or_replay::NoopTool,
                    };
                    #[cfg(target_arch = "x86_64")]
                    assert_eq!(
                        tool.handle_dup2(
                            &mut sibling,
                            syscalls::Dup2::new().with_oldfd(from).with_newfd(to),
                        )
                        .await
                        .unwrap(),
                        i64::from(to)
                    );
                    #[cfg(target_arch = "aarch64")]
                    assert_eq!(
                        tool.handle_dup3(
                            &mut sibling,
                            syscalls::Dup3::new()
                                .with_oldfd(from)
                                .with_newfd(to)
                                .with_flags(nix::fcntl::OFlag::empty()),
                        )
                        .await
                        .unwrap(),
                        i64::from(to)
                    );
                }
                ProofAction::Operand { address, fd } => {
                    // A sibling can change the shared pollfd array without
                    // changing either descriptor-table entry.
                    LocalMemory::new()
                        .write_value(AddrMut::<i32>::from_raw(address).unwrap(), &fd)
                        .unwrap();
                }
                ProofAction::Mark { fd, held } => {
                    self.thread
                        .with_detfd(fd, |entry| {
                            if held {
                                entry.set_guest_held();
                            } else {
                                entry.clear_guest_held();
                            }
                        })
                        .unwrap();
                }
            }
        }
    }

    /// Reuse the local-memory guest for descriptor guards that need no injections.
    #[cfg(target_arch = "x86_64")]
    pub(crate) fn fd_test_guest() -> impl Guest<Detcore> {
        WaitGuest::live(0).0
    }

    /// A signal that ends a polled read that would still wait returns the
    /// read's restart errno, except for a read that began on an inotify
    /// instance that is nonblocking for the guest by then, as another
    /// thread's F_SETFL or FIONBIO makes it during the wait: `inotify_read`
    /// tests O_NONBLOCK before a pending signal, so Linux returns EAGAIN. A
    /// pipe read keeps the restart errno, as `pipe_read`'s interrupted wait
    /// returns -ERESTARTSYS itself. The description the read began on
    /// decides, not what its number names at the wake: a pipe read whose
    /// number a sibling's dup2 points at a nonblocking inotify instance keeps
    /// the restart errno, as Linux's read keeps the pipe it began on.
    #[test]
    fn a_signal_ends_an_inotify_read_made_nonblocking_meanwhile_with_eagain() {
        use std::os::fd::AsRawFd;
        use std::os::fd::FromRawFd;

        let (mut guest, _) = WaitGuest::live(guest_mask());
        // SAFETY: inotify_init1 returns a new owned descriptor.
        let inotify = unsafe {
            std::fs::File::from_raw_fd(libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC))
        };
        let (pipe, _writer) = std::os::unix::net::UnixStream::pair().unwrap();
        let (inotify, pipe) = (inotify.as_raw_fd(), pipe.as_raw_fd());
        guest
            .thread
            .add_fd(inotify, nix::fcntl::OFlag::O_RDONLY, FdType::Inotify, None)
            .unwrap();
        guest
            .thread
            .add_fd(pipe, nix::fcntl::OFlag::O_RDONLY, FdType::Pipe, None)
            .unwrap();
        for fd in [inotify, pipe] {
            guest
                .thread
                .with_detfd(fd, |d| d.set_physically_nonblocking())
                .unwrap();
        }
        let read = |fd| syscalls::Read::new().with_fd(fd);
        let inotify_read = inotify_description_of(&guest, read(inotify));
        let pipe_read = inotify_description_of(&guest, read(pipe));
        assert!(inotify_read.is_some());
        assert!(pipe_read.is_none(), "only an inotify read is bound");
        assert_eq!(
            interrupted_wait_errno(
                inotify_read.as_ref(),
                read(inotify).signal_interrupt_errno()
            ),
            Errno::ERESTARTSYS
        );
        assert_eq!(
            interrupted_wait_errno(pipe_read.as_ref(), read(pipe).signal_interrupt_errno()),
            Errno::ERESTARTSYS
        );
        for fd in [inotify, pipe] {
            guest
                .thread
                .with_detfd(fd, |d| d.set_logical_nonblocking(true))
                .unwrap();
        }
        assert_eq!(
            interrupted_wait_errno(
                inotify_read.as_ref(),
                read(inotify).signal_interrupt_errno()
            ),
            Errno::EAGAIN
        );
        assert_eq!(
            interrupted_wait_errno(
                inotify_read.as_ref(),
                syscalls::Readv::new()
                    .with_fd(inotify)
                    .signal_interrupt_errno()
            ),
            Errno::EAGAIN
        );
        assert_eq!(
            interrupted_wait_errno(pipe_read.as_ref(), read(pipe).signal_interrupt_errno()),
            Errno::ERESTARTSYS
        );
        // A sibling's dup2 points the pipe read's number at the nonblocking
        // inotify instance: the read began on the pipe, whose restart errno
        // stands.
        guest
            .thread
            .dup_fd(inotify, pipe, nix::fcntl::OFlag::empty())
            .unwrap();
        assert_eq!(
            interrupted_wait_errno(pipe_read.as_ref(), read(pipe).signal_interrupt_errno()),
            Errno::ERESTARTSYS
        );
        assert!(inotify_description_of(&guest, read(pipe)).is_some());
    }

    /// The signal a part of a call run in parts completes with carries to the
    /// parts after it (`carried_signal`): one the turn found that would end a
    /// part after progress, a pending copy or a named wake; where the turn does
    /// not decide, its signal wake; and none under the in-guest delivery gate
    /// or for a turn that found nothing. It ends the first later part that
    /// would wait, once (`carried_signal_ends`).
    #[test]
    fn a_part_carries_the_signal_its_turn_found_to_the_next() {
        let pending = TurnSignals {
            named: 0,
            pending: kernel_sigset_bit(libc::SIGUSR1),
        };
        let named = TurnSignals {
            named: kernel_sigset_bit(libc::SIGUSR1),
            pending: 0,
        };
        let wake = ResumeStatus::Signaled(None);
        assert!(matches!(
            carried_signal(Some(pending), &ResumeStatus::Normal, false),
            Some(CarriedSignal::Decided)
        ));
        assert!(matches!(
            carried_signal(Some(named), &wake, false),
            Some(CarriedSignal::Decided)
        ));
        assert!(carried_signal(Some(TurnSignals::default()), &wake, false).is_none());
        assert!(matches!(
            carried_signal(None, &wake, false),
            Some(CarriedSignal::Wake(ResumeStatus::Signaled(None)))
        ));
        assert!(carried_signal(None, &wake, true).is_none());
        assert!(carried_signal(None, &ResumeStatus::Normal, false).is_none());

        let (mut guest, _) = WaitGuest::live(guest_mask());
        let ends = |guest: &mut WaitGuest, carried, decides_itself, gated| {
            guest.thread.call_parts = Some(CallParts {
                progress: true,
                carried,
            });
            let ends =
                futures::executor::block_on(carried_signal_ends(guest, decides_itself, gated))
                    .unwrap();
            let left = guest.thread.call_parts.as_ref().unwrap().carried.is_some();
            (ends, left)
        };
        assert_eq!(
            ends(&mut guest, Some(CarriedSignal::Decided), false, false),
            (true, false)
        );
        assert_eq!(
            ends(
                &mut guest,
                Some(CarriedSignal::Wake(wake.clone())),
                false,
                false
            ),
            (true, false)
        );
        assert_eq!(
            ends(&mut guest, Some(CarriedSignal::Wake(wake)), false, true),
            (false, false)
        );
        assert_eq!(ends(&mut guest, None, false, false), (false, false));
    }

    /// The error-queue branch of `ioaction_based_on_fd_status`. A receive
    /// with `MSG_ERRQUEUE` on a socket whose protocol reads that queue
    /// without waiting (`crate::fd::error_queue_read_never_waits`, a UDP or
    /// TCP socket) runs once (`PassThru`) on a socket the guest left
    /// blocking, which Detcore keeps physically nonblocking, where the same
    /// receive on a socket whose protocol ignores the flag (AF_UNIX) and a
    /// call without it are retried (`NonblockizeRetry`). On a socket Detcore
    /// leaves physically blocking the receive keeps the blocking path, and on
    /// one the guest made `O_NONBLOCK` it runs once anyway.
    /// `ioaction_based_on_fd`, the descriptor-only answer for a call that has
    /// no per-call flags, ignores all of this and follows the descriptor.
    #[test]
    fn an_error_queue_read_runs_once_only_where_its_protocol_never_waits() {
        use std::os::fd::AsRawFd;

        use reverie::syscalls::Recvfrom;
        use reverie::syscalls::Recvmmsg;
        use reverie::syscalls::Recvmsg;
        use reverie::syscalls::Sendto;

        let (mut guest, _) = WaitGuest::live(guest_mask());
        let (socket, _peer) = std::os::unix::net::UnixDatagram::pair().unwrap();
        let fd = socket.as_raw_fd();
        guest
            .thread
            .add_fd(fd, nix::fcntl::OFlag::O_RDWR, FdType::Socket, None)
            .unwrap();
        let errqueue = libc::MSG_ERRQUEUE;
        // Each error-queue receive, and calls on the same socket that do not
        // read the queue: a plain receive, and a send whose flags carry the
        // bit (a send never reads the queue).
        let decisions = |guest: &mut WaitGuest| {
            [
                (
                    "recvfrom MSG_ERRQUEUE",
                    ioaction_based_on_fd_status(
                        guest,
                        Recvfrom::new().with_fd(fd).with_flags(errqueue),
                    ),
                ),
                (
                    "recvmsg MSG_ERRQUEUE",
                    ioaction_based_on_fd_status(
                        guest,
                        Recvmsg::new().with_sockfd(fd).with_flags(errqueue),
                    ),
                ),
                (
                    "recvmmsg MSG_ERRQUEUE",
                    ioaction_based_on_fd_status(
                        guest,
                        Recvmmsg::new().with_fd(fd).with_flags(errqueue as u32),
                    ),
                ),
            ]
        };
        let others = |guest: &mut WaitGuest| {
            [
                (
                    "recvfrom",
                    ioaction_based_on_fd_status(guest, Recvfrom::new().with_fd(fd)),
                ),
                (
                    "sendto MSG_ERRQUEUE",
                    ioaction_based_on_fd_status(
                        guest,
                        Sendto::new().with_fd(fd).with_flags(errqueue as u32),
                    ),
                ),
            ]
        };
        let set_never_waits = |guest: &mut WaitGuest, never_waits: bool| {
            guest
                .thread
                .with_detfd(fd, |d| d.set_error_queue_never_waits(never_waits))
                .unwrap();
        };
        let by_fd = |guest: &mut WaitGuest| ioaction_based_on_fd(guest, fd);
        let blocking = Ok(IOAction::Blocking);
        let once = Ok(IOAction::PassThru);
        let retry = Ok(IOAction::NonblockizeRetry);

        // Physically blocking (an external socket under record and replay):
        // the blocking path, whatever the protocol.
        set_never_waits(&mut guest, true);
        for (name, action) in decisions(&mut guest) {
            assert_eq!(action, blocking, "{name}, physically blocking");
        }
        assert_eq!(by_fd(&mut guest), blocking, "by fd, physically blocking");

        // Left blocking by the guest, physically nonblocking.
        guest
            .thread
            .with_detfd(fd, |d| d.set_physically_nonblocking())
            .unwrap();
        // A protocol that ignores the flag (AF_UNIX): retried.
        set_never_waits(&mut guest, false);
        for (name, action) in decisions(&mut guest) {
            assert_eq!(action, retry, "{name}, protocol waits");
        }
        // A protocol that reads the queue without waiting: runs once, and
        // only the error-queue receives do.
        set_never_waits(&mut guest, true);
        for (name, action) in decisions(&mut guest) {
            assert_eq!(action, once, "{name}, protocol never waits");
        }
        for (name, action) in others(&mut guest) {
            assert_eq!(action, retry, "{name}, protocol never waits");
        }
        assert_eq!(by_fd(&mut guest), retry, "by fd, left blocking");

        // Made O_NONBLOCK by the guest: every call runs once.
        guest
            .thread
            .with_detfd(fd, |d| d.set_nonblocking(true))
            .unwrap();
        for (name, action) in decisions(&mut guest).into_iter().chain(others(&mut guest)) {
            assert_eq!(action, once, "{name}, O_NONBLOCK");
        }
        assert_eq!(by_fd(&mut guest), once, "by fd, O_NONBLOCK");
    }

    #[test]
    fn inherited_input_exempts_only_authenticated_reads_from_the_internal_guard() {
        use std::os::fd::AsRawFd;
        let (mut guest, _) = WaitGuest::live(guest_mask());
        let slot = tempfile::tempfile().unwrap();
        let fd = slot.as_raw_fd();
        let input = reverie::InheritedInput::pipe(fd).unwrap();
        let identity = input.identity().clone();
        let (reader, _writer) = input.into_reader_and_writer();
        assert_eq!(unsafe { libc::dup2(reader.as_raw_fd(), fd) }, fd);
        guest
            .thread
            .add_fd(fd, nix::fcntl::OFlag::O_RDONLY, FdType::Pipe, None)
            .unwrap();
        let calls = [
            Syscall::from(syscalls::Read::new().with_fd(fd)),
            Syscall::from(syscalls::Readv::new().with_fd(fd)),
            Syscall::from(syscalls::Write::new().with_fd(fd)),
            Syscall::from(syscalls::Writev::new().with_fd(fd)),
        ];
        for call in calls {
            assert!(syscall_targets_internal_fd(&mut guest, call));
        }
        guest
            .thread
            .file_metadata
            .lock()
            .unwrap()
            .apply_exec_fd_state(
                guest.thread.dettid,
                crate::tool_local::ExecFdState {
                    initial_input: Some(identity),
                    ..Default::default()
                },
                true,
            )
            .unwrap();
        for (index, call) in calls.into_iter().enumerate() {
            assert_eq!(syscall_targets_internal_fd(&mut guest, call), index >= 2);
        }
        assert!(
            !guest
                .thread
                .with_detfd(fd, |d| d.physically_nonblocking())
                .unwrap()
        );
        assert_eq!(
            unsafe { libc::fcntl(fd, libc::F_GETFL) } & libc::O_NONBLOCK,
            0
        );
        let (internal, _writer) = nix::unistd::pipe().unwrap();
        guest
            .thread
            .add_fd(
                internal.as_raw_fd(),
                nix::fcntl::OFlag::O_RDONLY,
                FdType::Pipe,
                None,
            )
            .unwrap();
        assert!(syscall_targets_internal_fd(
            &mut guest,
            syscalls::Read::new().with_fd(internal.as_raw_fd()).into()
        ));
        // Socketpair ownership remains internal as well.
        let (socket, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
        guest
            .thread
            .add_fd(
                socket.as_raw_fd(),
                nix::fcntl::OFlag::O_RDWR,
                FdType::Socket,
                None,
            )
            .unwrap();
        guest
            .thread
            .with_detfd(socket.as_raw_fd(), |d| d.set_socketpair_endpoint())
            .unwrap();
        assert!(syscall_targets_internal_fd(
            &mut guest,
            syscalls::Readv::new().with_fd(socket.as_raw_fd()).into()
        ));
    }

    #[test]
    fn a_socketpair_poll_uses_revocable_provenance_without_changing_internal_routing() {
        use std::os::fd::AsRawFd;

        use nix::sys::socket::AddressFamily;
        use nix::sys::socket::SockFlag;
        use nix::sys::socket::SockType;
        use nix::sys::socket::socketpair;

        let (mut guest, _) = WaitGuest::live(guest_mask());
        let pairs = [SockType::Datagram, SockType::Stream, SockType::SeqPacket].map(|kind| {
            let (socket, peer) =
                socketpair(AddressFamily::Unix, kind, None, SockFlag::empty()).unwrap();
            (kind, socket, peer)
        });
        for (kind, socket, _peer) in &pairs {
            let fd = socket.as_raw_fd();
            guest
                .thread
                .add_fd(fd, nix::fcntl::OFlag::O_RDWR, FdType::Socket, None)
                .unwrap();
            let alias = guest
                .thread
                .with_detfd(fd, |d| {
                    d.set_socketpair_endpoint();
                    d.clone()
                })
                .unwrap();
            // Datagram pairs are deliberately not guest-held at creation:
            // binding and AF_UNSPEC disconnect can admit outside senders.
            // Connected stream/seqpacket pairs have the stronger mark.
            let connection = *kind != SockType::Datagram;
            if connection {
                alias.set_guest_held();
            }
            let calls = [
                syscalls::Read::new().with_fd(fd).into(),
                syscalls::Readv::new().with_fd(fd).into(),
                syscalls::Recvfrom::new().with_fd(fd).into(),
                syscalls::Recvmsg::new().with_sockfd(fd).into(),
            ];
            for call in calls {
                let internal = syscall_targets_internal_fd(&mut guest, call);
                assert!(internal, "{kind:?}: live record/replay routing is retained");
                let readiness = single_fd_poll_readiness(&mut guest, call, internal);
                assert_eq!(
                    readiness,
                    (connection, connection),
                    "{kind:?}: readiness needs revocable provenance"
                );
                let mut request = Resources::new(DetTid::from_raw(5));
                request.insert(ResourceID::InternalIOPolling, Permission::W);
                request.poll_attempt = 1;
                (
                    request.polls_guest_state_only,
                    request.relies_on_guest_held_marks,
                ) = readiness;
                crate::scheduler::assert_poll_export_revocation_for_test(request, connection);
            }
            // Cached record/replay peer credentials are another routing fact,
            // and must not override a socketpair's readiness provenance either.
            alias.set_guest_peer();
            for call in calls {
                let internal = syscall_targets_internal_fd(&mut guest, call);
                assert_eq!(
                    single_fd_poll_readiness(&mut guest, call, internal),
                    (connection, connection),
                    "cached guest-peer routing is not socketpair readiness proof"
                );
            }
            alias.clear_guest_held();
            for call in calls {
                let internal = syscall_targets_internal_fd(&mut guest, call);
                assert!(internal, "revocation must not change live routing");
                assert_eq!(
                    single_fd_poll_readiness(&mut guest, call, internal),
                    (false, false),
                    "withdrawing a mark through an alias withdraws readiness"
                );
            }
        }

        // The socketpair repair does not reclassify other internal descriptors.
        let (pipe, _writer) = nix::unistd::pipe().unwrap();
        guest
            .thread
            .add_fd(
                pipe.as_raw_fd(),
                nix::fcntl::OFlag::O_RDONLY,
                FdType::Pipe,
                None,
            )
            .unwrap();
        let (socket, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
        guest
            .thread
            .add_fd(
                socket.as_raw_fd(),
                nix::fcntl::OFlag::O_RDWR,
                FdType::Socket,
                None,
            )
            .unwrap();
        guest
            .thread
            .with_detfd(socket.as_raw_fd(), |d| d.set_guest_peer())
            .unwrap();
        for fd in [pipe.as_raw_fd(), socket.as_raw_fd()] {
            let call = syscalls::Read::new().with_fd(fd).into();
            let internal = syscall_targets_internal_fd(&mut guest, call);
            assert!(internal);
            assert_eq!(
                single_fd_poll_readiness(&mut guest, call, internal),
                (true, false)
            );
        }
    }

    /// Answer this thread's `/proc` reads from `kernel` until the result drops.
    fn scripted_proc(kernel: &Kernel) -> signal_state_read_seam::Installed {
        let kernel = kernel.clone();
        signal_state_read_seam::install(move |_, _| {
            let mut kernel = kernel.lock().unwrap();
            kernel.reads += 1;
            let read = match kernel
                .gone
                .then_some(Errno::ESRCH)
                .or_else(|| {
                    kernel
                        .read_failure_after
                        .filter(|(after, _)| kernel.reads > *after)
                        .map(|(_, errno)| errno)
                })
                .or_else(|| kernel.read_failures.pop_front())
            {
                Some(errno) => Err(errno),
                None => Ok(KernelSignalState {
                    pending: kernel.pending,
                    thread_pending: kernel.pending & !kernel.shared,
                    shared_pending: kernel.pending & kernel.shared,
                    blocked: kernel.blocked,
                    caught: kernel.caught,
                    ignored: kernel.ignored,
                }),
            };
            kernel.pending |= std::mem::take(&mut kernel.pending_repost);
            Some(read)
        })
    }

    #[reverie::tool]
    impl GlobalRPC<GlobalState> for WaitGuest {
        async fn send_rpc(
            &self,
            message: <GlobalState as GlobalTool>::Request,
        ) -> <GlobalState as GlobalTool>::Response {
            if let Some(script) = &self.proof_script {
                use crate::tool_global::GlobalRequest;
                use crate::tool_global::GlobalResponse;
                match &message.2 {
                    GlobalRequest::RequestResources(resources, _) => {
                        let (action, signal) = {
                            let mut script = script.lock().unwrap();
                            assert!(script.requests.len() < 4, "unbounded retry fixture");
                            script.requests.push(resources.clone());
                            let mut signal = None;
                            if script.observe_retry_masks {
                                let mut kernel = self.kernel.lock().unwrap();
                                let published = script.published_mask;
                                script.retry_boundaries.push((
                                    "request",
                                    kernel.blocked,
                                    published,
                                ));
                                // Model the ptrace target selector: a caught
                                // child notification is sent only to a task
                                // whose physical mask admits it at this yield.
                                if script.route_child_on_retry
                                    && script.requests.len() == 2
                                    && kernel.blocked & kernel_sigset_bit(libc::SIGCHLD) == 0
                                {
                                    kernel.pending |= kernel_sigset_bit(libc::SIGCHLD);
                                    signal = Some(crate::types::SigWrapper::from(Signal::SIGCHLD));
                                }
                            }
                            (
                                script.actions.pop_front().unwrap_or(ProofAction::None),
                                signal,
                            )
                        };
                        self.proof_action(action).await;
                        return (
                            None,
                            GlobalResponse::RequestResources(
                                signal.map_or(ResumeStatus::Normal, |signal| {
                                    ResumeStatus::Signaled(Some(vec![signal]))
                                }),
                            ),
                        );
                    }
                    GlobalRequest::GlobalTimeLowerBound => {
                        return (
                            None,
                            GlobalResponse::GlobalTimeLowerBound(LogicalTime::from_nanos(
                                1_000_000_000,
                            )),
                        );
                    }
                    GlobalRequest::ReleasePort(_) => {
                        return (None, GlobalResponse::ReleasePort(None));
                    }
                    GlobalRequest::HostTimedAndPrivateSigchld(_) => {
                        return (None, GlobalResponse::HostTimedAndPrivateSigchld(0, 0));
                    }
                    GlobalRequest::SetSavedGuestSigmask(mask) => {
                        let mut script = script.lock().unwrap();
                        script.published_mask = *mask;
                        script.publications.push(*mask);
                        return (None, GlobalResponse::SetSavedGuestSigmask(()));
                    }
                    GlobalRequest::BeginWaitMask(mask) => {
                        let mut script = script.lock().unwrap();
                        script.published_mask = *mask;
                        script.publications.push(*mask);
                        return (None, GlobalResponse::BeginWaitMask(()));
                    }
                    GlobalRequest::WithdrawWaitMask => {
                        let mut script = script.lock().unwrap();
                        script.published_mask = None;
                        script.publications.push(None);
                        return (None, GlobalResponse::WithdrawWaitMask(()));
                    }
                    GlobalRequest::EndWaitMask => {
                        return (None, GlobalResponse::EndWaitMask(()));
                    }
                    GlobalRequest::PopDeliveryMask => {
                        return (None, GlobalResponse::PopDeliveryMask(()));
                    }
                    GlobalRequest::TraceSchedEvent(..) => {
                        let mut script = script.lock().unwrap();
                        assert!(script.observe_retry_masks);
                        let blocked = self.kernel.lock().unwrap().blocked;
                        let published = script.published_mask;
                        script.retry_boundaries.push(("trace", blocked, published));
                        return (
                            None,
                            GlobalResponse::TraceSchedEvent(
                                serde_json::from_value(serde_json::json!({
                                    "print_stack_strace": null,
                                    "timeslice": null,
                                    "schedule_released": false,
                                    "schedule_over": false,
                                }))
                                .unwrap(),
                            ),
                        );
                    }
                    GlobalRequest::DiscardedSignal(_) => {
                        return (
                            None,
                            GlobalResponse::DiscardedSignal(
                                crate::scheduler::discarded_at_send::DiscardedSignalAnswer::Bits {
                                    thread: 0,
                                    process: 0,
                                },
                            ),
                        );
                    }
                    GlobalRequest::PendingRealTimeExpirations(_) => {
                        return (None, GlobalResponse::PendingRealTimeExpirations(0));
                    }
                    GlobalRequest::SharedPendingEligible(_, shared) => {
                        // Identity unless the test scripts an eligible mask
                        // (a copy claimed for another thread).
                        return (
                            None,
                            GlobalResponse::SharedPendingEligible(
                                self.eligible_shared.unwrap_or(*shared),
                            ),
                        );
                    }
                    GlobalRequest::PtyReader(control) => {
                        script.lock().unwrap().pty_reader.push(*control);
                        return (None, GlobalResponse::PtyReader(false));
                    }
                    _ => panic!("unexpected proof fixture RPC: {:?}", message.2),
                }
            }
            match (&message.2, self.kernel.lock().unwrap().private_record) {
                (
                    crate::tool_global::GlobalRequest::HostTimedAndPrivateSigchld(_),
                    Some((host_timed, private)),
                ) => (
                    None,
                    crate::tool_global::GlobalResponse::HostTimedAndPrivateSigchld(
                        host_timed, private,
                    ),
                ),
                _ => panic!("these waits must not send an RPC: {:?}", message.2),
            }
        }
        fn config(&self) -> &Config {
            &self.config
        }
    }

    #[reverie::tool]
    impl Guest<Detcore> for WaitGuest {
        type Memory = LocalMemory;
        type Stack = WaitStack;

        fn tid(&self) -> Pid {
            self.tid
        }
        fn pid(&self) -> Pid {
            self.pid
        }
        fn ppid(&self) -> Option<Pid> {
            None
        }
        fn memory(&self) -> Self::Memory {
            LocalMemory::new()
        }
        /// The test's own `sets` where it installed any; otherwise the fake
        /// kernel's sets, as a backend that delivers signals itself reports them
        /// (`provides_process_signal_control`, KVM here); every other backend
        /// reports nothing, as the trait's default.
        fn signal_sets(&self, tid: Pid) -> Result<reverie::SignalSets, reverie::FactError> {
            if let Some(sets) = self.sets {
                return Ok(sets);
            }
            if !self.config.backend.provides_process_signal_control {
                return Err(reverie::FactError::NotProvided);
            }
            let mut kernel = self.kernel.lock().unwrap();
            if tid != self.tid || kernel.gone {
                return Err(reverie::FactError::Errno(Errno::ESRCH));
            }
            if let Some(errno) = kernel.read_failures.pop_front() {
                return Err(reverie::FactError::Errno(errno));
            }
            Ok(reverie::SignalSets::new(
                kernel.pending & !kernel.shared,
                kernel.pending & kernel.shared,
                kernel.blocked,
                kernel.ignored,
                kernel.caught,
            ))
        }
        fn thread_state_mut(&mut self) -> &mut ThreadState<crate::SeededMode> {
            &mut self.thread
        }
        fn thread_state(&self) -> &ThreadState<crate::SeededMode> {
            &self.thread
        }
        async fn regs(&mut self) -> libc::user_regs_struct {
            if self
                .proof_script
                .as_ref()
                .is_some_and(|script| script.lock().unwrap().observe_retry_masks)
            {
                let mut regs: libc::user_regs_struct = unsafe { std::mem::zeroed() };
                #[cfg(target_arch = "x86_64")]
                {
                    regs.rip = self.arena.as_ptr() as u64;
                }
                #[cfg(target_arch = "aarch64")]
                {
                    regs.pc = self.arena.as_ptr() as u64;
                }
                return regs;
            }
            panic!("a blocked wait must not read registers")
        }
        async fn stack(&mut self) -> Self::Stack {
            WaitStack {
                commit_fails: self.commit_fails,
                arena: self.arena.as_mut_ptr() as usize,
            }
        }
        async fn daemonize(&mut self) {
            panic!("a blocked wait must not daemonize")
        }
        fn injection_held_signal(&mut self) -> reverie::InjectionHeldSignal {
            let kernel = self.kernel.lock().unwrap();
            if !kernel.reports_held {
                return reverie::InjectionHeldSignal::Unknown;
            }
            match kernel.held_slot {
                None => reverie::InjectionHeldSignal::None,
                Some(number) => reverie::HeldInjectionSignal::new(
                    number,
                    kernel.held_generation,
                    Some([0; reverie::SIGNAL_INFO_SIZE]),
                    kernel.backend_own & kernel_sigset_bit(number) != 0,
                )
                .map_or(
                    reverie::InjectionHeldSignal::None,
                    reverie::InjectionHeldSignal::Held,
                ),
            }
        }
        async fn inject<S: SyscallInfo>(&mut self, syscall: S) -> Result<i64, Errno> {
            let (number, args) = syscall.into_parts();
            if let Syscall::Ppoll(call) = Syscall::from_raw(number, args)
                && !self.kernel.lock().unwrap().ppoll_outcomes.is_empty()
            {
                let outcome = self
                    .kernel
                    .lock()
                    .unwrap()
                    .ppoll_outcomes
                    .pop_front()
                    .unwrap();
                let mut kernel = self.kernel.lock().unwrap();
                return match outcome {
                    PpollOutcome::Ready => Ok(1),
                    PpollOutcome::WouldBlock { arrives } => {
                        kernel.pending |= arrives;
                        Ok(0)
                    }
                    PpollOutcome::WouldBlockHolding(signal) => {
                        kernel.pending &= !kernel_sigset_bit(signal);
                        kernel.hold(signal);
                        Ok(0)
                    }
                    PpollOutcome::ReadyHolding(signal) => {
                        kernel.pending &= !kernel_sigset_bit(signal);
                        kernel.hold(signal);
                        Ok(1)
                    }
                    PpollOutcome::ErrorHolding(errno, signal) => {
                        kernel.pending &= !kernel_sigset_bit(signal);
                        kernel.hold(signal);
                        Err(errno)
                    }
                    PpollOutcome::KernelEnded | PpollOutcome::KernelEndedHolding(_) => {
                        let mask = call.sigmask().expect("a masked probe carries its mask");
                        kernel.blocked =
                            LocalMemory::new().read_value(mask.cast::<KernelSigset>())?;
                        if let PpollOutcome::KernelEndedHolding(signal) = outcome {
                            kernel.pending &= !kernel_sigset_bit(signal);
                            kernel.hold(signal);
                        }
                        Err(Errno::ERESTARTNOHAND)
                    }
                    PpollOutcome::Stopped {
                        signal,
                        co_departed,
                    } => {
                        kernel.pending &= !(kernel_sigset_bit(signal) | co_departed);
                        kernel.taken.push(signal);
                        kernel.hold(signal);
                        Err(Errno::ERESTARTSYS)
                    }
                };
            }
            if let Some(script) = &self.proof_script {
                match Syscall::from_raw(number, args) {
                    #[cfg(target_arch = "x86_64")]
                    Syscall::Dup2(call) => {
                        // These descriptors are owned by this test. The real
                        // handler performs the corresponding model update.
                        let result = unsafe { libc::dup2(call.oldfd(), call.newfd()) };
                        assert!(result >= 0, "owned fixture descriptor duplication failed");
                        return Ok(i64::from(result));
                    }
                    #[cfg(target_arch = "aarch64")]
                    Syscall::Dup3(call) => {
                        let result =
                            unsafe { libc::dup3(call.oldfd(), call.newfd(), call.flags().bits()) };
                        assert!(result >= 0, "owned fixture descriptor duplication failed");
                        return Ok(i64::from(result));
                    }
                    // x86_64 only: aarch64 has ppoll alone (next arm).
                    #[cfg(target_arch = "x86_64")]
                    Syscall::Poll(_) => {
                        let mut script = script.lock().unwrap();
                        script.probes += 1;
                        return if script.probes == 4 { Ok(1) } else { Ok(0) };
                    }
                    Syscall::Readv(_) | Syscall::Ppoll(_) => {
                        let mut script = script.lock().unwrap();
                        script.probes += 1;
                        return if script.probes == 4 {
                            Ok(1)
                        } else if matches!(Syscall::from_raw(number, args), Syscall::Readv(_)) {
                            Err(Errno::EAGAIN)
                        } else {
                            Ok(0)
                        };
                    }
                    _ => {}
                }
            }
            if matches!(Syscall::from_raw(number, args), Syscall::Read(_)) {
                let mut kernel = self.kernel.lock().unwrap();
                assert!(kernel.empty_read_probes.is_some(), "unexpected read probe");
                let deliverable = kernel.pending & !kernel.blocked;
                if kernel.stops_for_pending && deliverable != 0 {
                    let signal = deliverable.trailing_zeros() as i32 + 1;
                    kernel.pending &= !kernel_sigset_bit(signal);
                    kernel.taken.push(signal);
                    kernel.hold(signal);
                    return Err(Errno::ERESTARTSYS);
                }
                *kernel.empty_read_probes.as_mut().unwrap() += 1;
                let blocked = kernel.blocked;
                kernel.read_probe_masks.push(blocked);
                if kernel
                    .read_ready_after
                    .is_some_and(|ready| kernel.empty_read_probes.unwrap() >= ready)
                {
                    return Ok(1);
                }
                return Err(Errno::EAGAIN);
            }
            if matches!(Syscall::from_raw(number, args), Syscall::Write(_)) {
                let mut kernel = self.kernel.lock().unwrap();
                let blocked = kernel.blocked;
                let probes = kernel
                    .write_probe_masks
                    .as_mut()
                    .expect("unexpected write probe");
                probes.push(blocked);
                let attempt = probes.len();
                assert!(attempt <= 3, "unbounded scalar-write fixture");
                if attempt == 1 {
                    let pending = std::mem::take(&mut kernel.pending_after_first_write);
                    kernel.pending |= pending;
                }
                return if attempt == 3 {
                    Ok(1)
                } else {
                    Err(Errno::EAGAIN)
                };
            }
            let Syscall::RtSigprocmask(call) = Syscall::from_raw(number, args) else {
                panic!("a blocked wait injected {number}, not rt_sigprocmask")
            };
            assert_eq!(call.how(), libc::SIG_SETMASK);
            assert!(call.oldset().is_none());
            let set = call.set().expect("rt_sigprocmask without a mask");
            let mask: KernelSigset = LocalMemory::new().read_value(set.cast::<KernelSigset>())?;
            let mut kernel = self.kernel.lock().unwrap();
            kernel.requested.push(mask);
            let deliverable = kernel.pending & !kernel.blocked;
            if kernel.stops_for_pending && deliverable != 0 {
                let signal = deliverable.trailing_zeros() as i32 + 1;
                kernel.pending &= !kernel_sigset_bit(signal);
                kernel.taken.push(signal);
                kernel.hold(signal);
                if kernel.repost_after_take > 0 {
                    kernel.repost_after_take -= 1;
                    kernel.pending_repost |= kernel_sigset_bit(signal);
                }
                return Err(Errno::ERESTARTSYS);
            }
            match kernel.outcomes.pop_front().unwrap_or(MaskOutcome::Apply) {
                MaskOutcome::Apply => {
                    kernel.blocked = mask;
                    Ok(0)
                }
                MaskOutcome::StoppedBefore => Err(Errno::ERESTARTNOINTR),
                MaskOutcome::StoppedBy(signal) => {
                    kernel.hold(signal);
                    Err(Errno::ERESTARTNOINTR)
                }
                MaskOutcome::Fail(errno) => Err(errno),
            }
        }
        async fn set_blocked_signals(&mut self, mask: u64) -> Result<u64, MaskChangeRefused> {
            let mut kernel = self.kernel.lock().unwrap();
            kernel.set_calls.push(mask);
            match kernel.setter.pop_front() {
                Some(None) => Ok(std::mem::replace(&mut kernel.blocked, mask)),
                Some(Some(refused)) => {
                    if matches!(refused, MaskChangeRefused::Gone) {
                        kernel.gone = true;
                    }
                    Err(refused)
                }
                None => Err(MaskChangeRefused::Unsupported),
            }
        }

        async fn tail_inject<S: SyscallInfo>(&mut self, _: S) -> reverie::Never {
            panic!("a blocked wait must not retire the guest")
        }
        fn set_timer(&mut self, _: reverie::TimerSchedule) -> Result<(), Error> {
            panic!("a blocked wait must not set a timer")
        }
        fn set_timer_precise(&mut self, _: reverie::TimerSchedule) -> Result<(), Error> {
            panic!("a blocked wait must not set a timer")
        }
        fn read_clock(&mut self) -> Result<u64, Error> {
            panic!("a blocked wait must not read a clock")
        }
    }

    /// A pty read whose handler future ended without returning never ran
    /// `end_pty_read`, so `ThreadState::pty_read` still says it holds the
    /// terminal's reader lock. The next call on the nonblockable route resets
    /// that state, and must release the lock as it does (automated
    /// review, finding 1): forgetting it alone would leave the
    /// terminal's other readers waiting until this thread deregisters. Driven
    /// through `execute_nonblockable_fd_syscall` with an ordinary pipe read, so
    /// the reset the route makes at its start is what is checked.
    #[tokio::test]
    async fn the_next_nonblockable_call_releases_a_stale_held_pty_read() {
        use std::os::fd::AsRawFd;

        let (mut guest, kernel) = WaitGuest::new(Pid::from_raw(3), 0);
        guest.config.sequentialize_threads = true;
        guest.config.backend.kernel_signal_targets_are_predictable = false;
        guest.thread.dettid = DetTid::from_raw(3);
        guest.thread.detpid = Some(DetPid::from_raw(3));
        let _proc = scripted_proc(&kernel);
        let (reader, writer) = nix::unistd::pipe2(nix::fcntl::OFlag::O_NONBLOCK).unwrap();
        let fd = reader.as_raw_fd();
        guest
            .thread
            .add_fd(fd, nix::fcntl::OFlag::O_RDONLY, FdType::Pipe, None)
            .unwrap();
        guest
            .thread
            .with_detfd(fd, |entry| {
                entry.set_physically_nonblocking();
                entry.set_guest_held();
            })
            .unwrap();
        assert_eq!(nix::unistd::write(&writer, b"x").unwrap(), 1);
        let key = crate::tool_global::PtyReaderKey::Slave { dev: 1, rdev: 2 };
        guest.thread.pty_read = Some(PtyRead {
            fd: fd + 100,
            completion: PtyReadCompletion::AtLeast {
                vmin: 5,
                interbyte: None,
            },
            key: Some(key),
            holds: true,
            lock_waited: false,
            entry: None,
            started: None,
            call_total: 5,
            total: 5,
            taken: 2,
            last_progress: None,
            pieces: Vec::new(),
        });
        let script = Arc::new(Mutex::new(ProofScript::default()));
        guest.proof_script = Some(script.clone());
        let tool = Detcore {
            detpid: guest.thread.detpid.unwrap(),
            cfg: guest.config.clone(),
            record_or_replay: crate::record_or_replay::NoopTool,
        };
        let mut byte = 0_u8;
        let iov = libc::iovec {
            iov_base: (&mut byte as *mut u8).cast(),
            iov_len: 1,
        };
        let result = tool
            .execute_nonblockable_fd_syscall(
                &mut guest,
                syscalls::Readv::new()
                    .with_fd(fd)
                    .with_iov(Addr::from_raw(&iov as *const _ as usize))
                    .with_len(1),
            )
            .await;
        // The scripted guest answers the read's count; the bytes are not
        // copied, as in `proof_requests_from`.
        assert_eq!(result.unwrap(), 1, "the pipe read itself is unchanged");
        assert_eq!(
            script.lock().unwrap().pty_reader,
            [crate::tool_global::PtyReaderControl::Release(key)],
            "the stale read's lock is released, once"
        );
        assert!(
            guest.thread.pty_read.is_none(),
            "the stale read is forgotten"
        );
    }

    /// Exercise the actual retry/publication path. The host owns the second
    /// pipe's writer; replacing the slot or poll operand can therefore make
    /// the next physical probe depend on input from outside the guest.
    async fn proof_requests(case: &str, kernel_wait: bool, masked_ppoll: bool) -> Vec<Resources> {
        proof_requests_from(case, kernel_wait, masked_ppoll, false).await
    }

    async fn proof_requests_from(
        case: &str,
        kernel_wait: bool,
        masked_ppoll: bool,
        generic_fd_entry: bool,
    ) -> Vec<Resources> {
        use std::os::fd::AsRawFd;

        let (mut guest, kernel) = WaitGuest::new(Pid::from_raw(3), 0);
        guest.config.sequentialize_threads = true;
        guest.config.backend.kernel_signal_targets_are_predictable = false;
        guest.thread.dettid = DetTid::from_raw(3);
        guest.thread.detpid = Some(DetPid::from_raw(3));
        let _proc = scripted_proc(&kernel);
        let (internal, _internal_writer) =
            nix::unistd::pipe2(nix::fcntl::OFlag::O_NONBLOCK).unwrap();
        let (external, _external_writer) =
            nix::unistd::pipe2(nix::fcntl::OFlag::O_NONBLOCK).unwrap();
        let saved = nix::unistd::dup(&internal).unwrap();
        let fd = internal.as_raw_fd();
        let external_fd = external.as_raw_fd();
        for raw in [fd, external_fd] {
            guest
                .thread
                .add_fd(raw, nix::fcntl::OFlag::O_RDONLY, FdType::Pipe, None)
                .unwrap();
            guest
                .thread
                .with_detfd(raw, |entry| entry.set_physically_nonblocking())
                .unwrap();
        }
        let initially_held = !matches!(case, "unclaimed-dup" | "late-mark");
        if initially_held {
            guest
                .thread
                .with_detfd(fd, |entry| entry.set_guest_held())
                .unwrap();
        }
        if matches!(case, "dup-guest" | "unclaimed-dup") {
            guest
                .thread
                .with_detfd(external_fd, |entry| entry.set_guest_held())
                .unwrap();
        }
        guest
            .thread
            .dup_fd(fd, saved.as_raw_fd(), nix::fcntl::OFlag::empty())
            .unwrap();
        let original = guest
            .thread
            .with_detfd(fd, |entry| entry.open_file_id())
            .unwrap();
        let mut operands = [libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        }];
        let address = operands.as_mut_ptr() as usize;
        let (change, restore) = match case {
            "same" => (ProofAction::None, ProofAction::None),
            "noop-dup" => (ProofAction::Dup { from: fd, to: fd }, ProofAction::None),
            "dup" | "dup-guest" | "unclaimed-dup" => (
                ProofAction::Dup {
                    from: external_fd,
                    to: fd,
                },
                ProofAction::Dup {
                    from: saved.as_raw_fd(),
                    to: fd,
                },
            ),
            "operand" => (
                ProofAction::Operand {
                    address,
                    fd: external_fd,
                },
                ProofAction::Operand { address, fd },
            ),
            "mark" => (
                ProofAction::Mark { fd, held: false },
                ProofAction::Mark { fd, held: true },
            ),
            "late-mark" => (ProofAction::Mark { fd, held: true }, ProofAction::None),
            "unknown" => {
                guest.thread.remove_fd(fd);
                (ProofAction::None, ProofAction::None)
            }
            _ => panic!("unknown proof case {case}"),
        };
        let script = Arc::new(Mutex::new(ProofScript {
            actions: [ProofAction::None, change, restore, ProofAction::None].into(),
            ..Default::default()
        }));
        guest.proof_script = Some(script.clone());
        let mut resources = Resources::new(guest.thread.dettid);
        resources.insert(ResourceID::InternalIOPolling, Permission::W);
        if !generic_fd_entry {
            resources.polls_guest_state_only = true;
            resources.relies_on_guest_held_marks = true;
        }
        // Match the real unmasked poll/ppoll producers. Readv's generic
        // retry helper itself supplies its restart errno and task identity.
        if kernel_wait || matches!(case, "operand" | "unknown") {
            resources.set_signal_interrupt_errno(Errno::EINTR);
            resources.signal_state_task = guest_signal_state_task(&guest);
        }
        let mask = 0_u64;
        let zero_timeout = reverie::syscalls::Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        let mut byte = 0_u8;
        let iov = libc::iovec {
            iov_base: (&mut byte as *mut u8).cast(),
            iov_len: 1,
        };
        // The retry probe is poll on x86_64, ppoll on aarch64.
        #[cfg(target_arch = "x86_64")]
        let poll_probe = syscalls::Poll::new()
            .with_fds(AddrMut::from_raw(address))
            .with_nfds(1)
            .with_timeout(-1);
        #[cfg(target_arch = "aarch64")]
        let poll_probe = syscalls::Ppoll::new()
            .with_fds(AddrMut::from_raw(address))
            .with_nfds(1)
            // NULL timeout: ppoll's equivalent of poll(-1), an infinite wait.
            .with_timeout(None);
        let result = if generic_fd_entry {
            let tool = Detcore {
                detpid: guest.thread.detpid.unwrap(),
                cfg: guest.config.clone(),
                record_or_replay: crate::record_or_replay::NoopTool,
            };
            // The ordinary logically blocking pipe must enter through the
            // production classifier, without a pre-armed resource request.
            tool.execute_nonblockable_fd_syscall(
                &mut guest,
                syscalls::Readv::new()
                    .with_fd(fd)
                    .with_iov(Addr::from_raw(&iov as *const _ as usize))
                    .with_len(1),
            )
            .await
        } else if masked_ppoll {
            let tool = Detcore {
                detpid: guest.thread.detpid.unwrap(),
                cfg: guest.config.clone(),
                record_or_replay: crate::record_or_replay::NoopTool,
            };
            tool.masked_ppoll_probe_for_test(
                &mut guest,
                syscalls::Ppoll::new()
                    .with_fds(AddrMut::from_raw(address))
                    .with_nfds(1)
                    .with_timeout(AddrMut::from_raw(&zero_timeout as *const _ as usize))
                    .with_sigmask(Addr::from_raw(&mask as *const _ as usize))
                    .with_sigsetsize(KERNEL_SIGSET_SIZE),
                &mask as *const _ as usize,
                None,
            )
            .await
        } else if kernel_wait {
            retry_blocking_wait_under_mask(&mut guest, poll_probe, resources, None, None)
                .await
                .0
        } else if matches!(case, "operand" | "unknown") {
            retry_nonblocking_syscall_helper(
                &mut guest, poll_probe, resources, None, None, None, false,
            )
            .await
        } else {
            retry_nonblocking_syscall_helper(
                &mut guest,
                syscalls::Readv::new().with_fd(fd),
                resources,
                None,
                None,
                None,
                false,
            )
            .await
        };
        assert_eq!(result.unwrap(), 1, "retry syscall result is unchanged");
        let script = script.lock().unwrap();
        assert_eq!(script.probes, 4);
        assert_eq!(
            script
                .requests
                .iter()
                .map(|r| r.poll_attempt)
                .collect::<Vec<_>>(),
            [0, 1, 2, 3]
        );
        if case != "unknown" {
            assert_eq!(
                guest
                    .thread
                    .with_detfd(fd, |entry| entry.open_file_id())
                    .unwrap(),
                original
            );
            if case == "unclaimed-dup" {
                assert!(
                    !guest
                        .thread
                        .with_detfd(fd, |entry| entry.is_guest_held())
                        .unwrap()
                );
            } else {
                assert!(
                    guest
                        .thread
                        .with_detfd(fd, |entry| entry.is_guest_held())
                        .unwrap()
                );
            }
            assert_eq!(
                operands[0].fd, fd,
                "restored operands cannot restore a lost proof"
            );
        }
        script.requests.clone()
    }

    #[tokio::test]
    async fn a_pipe_readv_entry_retains_only_its_original_poll_identity() {
        for case in [
            "same",
            "noop-dup",
            "dup-guest",
            "dup",
            "mark",
            "unclaimed-dup",
            "late-mark",
        ] {
            let requests = proof_requests_from(case, false, false, true).await;
            let initially_held = !matches!(case, "unclaimed-dup" | "late-mark");
            let valid = matches!(case, "same" | "noop-dup");
            for request in &requests[..2] {
                assert_eq!(
                    request.polls_guest_state_only, initially_held,
                    "{case}: before replacement"
                );
                assert_eq!(
                    request.relies_on_guest_held_marks, initially_held,
                    "{case}: before replacement"
                );
            }
            for request in &requests[2..] {
                assert_eq!(
                    crate::scheduler::request_reports_idle_deadlock_for_test(request.clone()),
                    valid,
                    "{case}, attempt {}: actual entry's terminal verdict",
                    request.poll_attempt
                );
                assert_eq!(request.polls_guest_state_only, valid, "{case}");
                assert_eq!(request.relies_on_guest_held_marks, valid, "{case}");
            }
        }
    }

    #[tokio::test]
    async fn a_retried_descriptor_proof_does_not_survive_sibling_replacement() {
        for kernel_wait in [false, true] {
            for case in ["same", "noop-dup", "dup", "dup-guest", "mark"] {
                let requests = proof_requests(case, kernel_wait, false).await;
                let valid = matches!(case, "same" | "noop-dup");
                assert!(requests[0].polls_guest_state_only);
                assert!(requests[1].polls_guest_state_only);
                for request in &requests[2..] {
                    assert_eq!(
                        crate::scheduler::request_reports_idle_deadlock_for_test(request.clone()),
                        valid,
                        "{case}, kernel_wait={kernel_wait}: actual published request's terminal verdict"
                    );
                    assert_eq!(
                        request.polls_guest_state_only, valid,
                        "{case}, kernel_wait={kernel_wait}"
                    );
                    assert_eq!(
                        request.relies_on_guest_held_marks, valid,
                        "{case}, kernel_wait={kernel_wait}"
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn a_retried_poll_proof_does_not_survive_sibling_operand_replacement() {
        for kernel_wait in [false, true] {
            let requests = proof_requests("operand", kernel_wait, false).await;
            assert!(requests[0].polls_guest_state_only);
            assert!(requests[1].polls_guest_state_only);
            for request in &requests[2..] {
                assert!(
                    !crate::scheduler::request_reports_idle_deadlock_for_test(request.clone()),
                    "kernel_wait={kernel_wait}: replaced operand cannot prove terminal deadlock"
                );
                assert!(!request.polls_guest_state_only, "kernel_wait={kernel_wait}");
                assert!(
                    !request.relies_on_guest_held_marks,
                    "kernel_wait={kernel_wait}"
                );
            }
        }
    }

    #[tokio::test]
    async fn a_retried_descriptor_proof_requires_an_initial_identity() {
        for kernel_wait in [false, true] {
            for request in proof_requests("unknown", kernel_wait, false).await {
                if request.poll_attempt > 0 {
                    assert!(
                        !crate::scheduler::request_reports_idle_deadlock_for_test(request.clone()),
                        "kernel_wait={kernel_wait}: missing identity cannot prove terminal deadlock"
                    );
                }
                assert!(!request.polls_guest_state_only, "kernel_wait={kernel_wait}");
                assert!(
                    !request.relies_on_guest_held_marks,
                    "kernel_wait={kernel_wait}"
                );
            }
        }
    }

    #[tokio::test]
    async fn a_masked_ppoll_proof_does_not_survive_sibling_replacement() {
        for case in ["same", "noop-dup", "dup", "dup-guest", "operand", "mark"] {
            let requests = proof_requests(case, false, true).await;
            let valid = matches!(case, "same" | "noop-dup");
            assert!(requests[0].polls_guest_state_only);
            assert!(requests[1].polls_guest_state_only);
            for request in &requests[2..] {
                assert_eq!(
                    crate::scheduler::request_reports_idle_deadlock_for_test(request.clone()),
                    valid,
                    "{case}: masked ppoll's actual published request"
                );
                assert_eq!(request.polls_guest_state_only, valid);
                assert_eq!(request.relies_on_guest_held_marks, valid);
            }
        }
    }

    /// Protect the generic loop's first-turn call site, independently of
    /// turn_signals_with_block's internal mask-install condition. A signal
    /// arrives after its first empty snapshot and before the private read.
    #[tokio::test]
    async fn a_generic_reads_first_probe_keeps_a_late_signal_visible() {
        use std::os::fd::AsRawFd;

        let usr1 = kernel_sigset_bit(libc::SIGUSR1);
        for (sent, blocked) in [(true, false), (false, false), (true, true)] {
            let own_mask = guest_mask() | if blocked { usr1 } else { 0 };
            let (mut guest, kernel) = WaitGuest::new(Pid::from_raw(3), own_mask);
            guest.config.sequentialize_threads = true;
            guest.config.backend.kernel_signal_targets_are_predictable = true;
            guest.config.backend.kernel_signal_state_is_guests = true;
            guest.thread.dettid = DetTid::from_raw(3);
            guest.thread.detpid = Some(DetPid::from_raw(3));
            let (reader, _writer) = nix::unistd::pipe2(nix::fcntl::OFlag::O_NONBLOCK).unwrap();
            let fd = reader.as_raw_fd();
            guest
                .thread
                .add_fd(fd, nix::fcntl::OFlag::O_RDONLY, FdType::Pipe, None)
                .unwrap();
            guest
                .thread
                .with_detfd(fd, |entry| entry.set_physically_nonblocking())
                .unwrap();
            let script = Arc::new(Mutex::new(ProofScript::default()));
            guest.proof_script = Some(script.clone());
            {
                let mut kernel = kernel.lock().unwrap();
                kernel.caught = usr1;
                kernel.pending_repost = if sent { usr1 } else { 0 };
                kernel.stops_for_pending = true;
                kernel.empty_read_probes = Some(0);
                kernel.read_ready_after = Some(4);
                // A successful in-place setter remains available on every
                // probe and restoration, not just the first and final ones.
                kernel.setter.extend(std::iter::repeat_n(None, 8));
            }
            let _proc = scripted_proc(&kernel);
            let mut resources = Resources::new(guest.thread.dettid);
            resources.insert(ResourceID::InternalIOPolling, Permission::W);
            let result = retry_nonblocking_syscall_helper(
                &mut guest,
                syscalls::Read::new().with_fd(fd).with_len(1),
                resources,
                None,
                None,
                None,
                false,
            )
            .await
            .map_err(|error| error.into_errno().expect("guest errno"));
            let kernel = kernel.lock().unwrap();
            assert_eq!(
                kernel.blocked, own_mask,
                "the original guest mask is restored"
            );
            assert_eq!(
                result,
                if sent && !blocked {
                    Err(Errno::ERESTARTSYS)
                } else {
                    Ok(1)
                },
                "sent={sent}, blocked={blocked}, pending={:#x}, held={:?}, taken={:?}",
                kernel.pending,
                kernel.held_slot,
                kernel.taken
            );
            assert_eq!(kernel.held_slot, None);
            assert_eq!(kernel.pending, if sent { usr1 } else { 0 });
            assert_eq!(
                kernel.empty_read_probes,
                Some(if sent && !blocked { 2 } else { 4 })
            );
            assert_eq!(
                script.lock().unwrap().requests.len(),
                if sent && !blocked { 2 } else { 4 }
            );
        }
    }

    /// An already-expired socket timeout returns its expiry result after
    /// the first would-block attempt without taking a deliverable pending
    /// signal first: Linux with a zero timeo fails at once without looking
    /// at signals (`sock_alloc_send_pskb`'s `if (!timeo) goto failure`
    /// before its signal check, net/core/sock.c:2951-2956 at v6.17). The
    /// same scripted late signal that ends the untimed read above with
    /// ERESTARTSYS here stays pending, and exactly one probe runs. On the
    /// code before the immediate-expiry break this returned the interrupt
    /// errno instead, so this test discriminates where a guest with the
    /// signal blocked cannot.
    #[tokio::test]
    async fn an_immediate_expiry_precedes_a_deliverable_signal() {
        use std::os::fd::AsRawFd;

        let usr1 = kernel_sigset_bit(libc::SIGUSR1);
        let own_mask = guest_mask();
        let (mut guest, kernel) = WaitGuest::new(Pid::from_raw(3), own_mask);
        guest.config.sequentialize_threads = true;
        guest.config.backend.kernel_signal_targets_are_predictable = true;
        guest.config.backend.kernel_signal_state_is_guests = true;
        guest.thread.dettid = DetTid::from_raw(3);
        guest.thread.detpid = Some(DetPid::from_raw(3));
        let (reader, _writer) = nix::unistd::pipe2(nix::fcntl::OFlag::O_NONBLOCK).unwrap();
        let fd = reader.as_raw_fd();
        guest
            .thread
            .add_fd(fd, nix::fcntl::OFlag::O_RDONLY, FdType::Pipe, None)
            .unwrap();
        guest
            .thread
            .with_detfd(fd, |entry| entry.set_physically_nonblocking())
            .unwrap();
        let script = Arc::new(Mutex::new(ProofScript::default()));
        guest.proof_script = Some(script.clone());
        {
            let mut kernel = kernel.lock().unwrap();
            kernel.caught = usr1;
            // Pending and deliverable when the call begins, so its first
            // turn is a Signaled one: only the immediate-expiry break,
            // ahead of the signal checks, keeps the expiry result.
            kernel.pending = usr1;
            kernel.stops_for_pending = true;
            kernel.empty_read_probes = Some(0);
            kernel.read_ready_after = Some(4);
            kernel.setter.extend(std::iter::repeat_n(None, 8));
        }
        let _proc = scripted_proc(&kernel);
        let mut resources = Resources::new(guest.thread.dettid);
        resources.insert(ResourceID::InternalIOPolling, Permission::W);
        let result = retry_nonblocking_syscall_helper(
            &mut guest,
            syscalls::Read::new().with_fd(fd).with_len(1),
            resources,
            Some((LogicalTime::from_nanos(0), Err(Errno::EAGAIN))),
            None,
            Some(Errno::EINTR),
            true,
        )
        .await
        .map_err(|error| error.into_errno().expect("guest errno"));
        assert_eq!(result, Err(Errno::EAGAIN));
        let kernel = kernel.lock().unwrap();
        assert_eq!(kernel.pending, usr1, "the signal stays pending");
        assert_eq!(kernel.held_slot, None);
        assert_eq!(kernel.empty_read_probes, Some(1), "exactly one probe ran");
        assert_eq!(script.lock().unwrap().requests.len(), 1);
    }

    /// dh-ng607m (seat F2a): the retry loop itself, on KVM capabilities,
    /// with a copy pending before the poll's first request is published.
    /// The entry check takes it to the guarded settlement after exactly
    /// one probe; with the check disabled (mutant C in the seat review)
    /// every case instead runs to the scripted ready probe. Unreadable
    /// sets never signal the wait.
    #[cfg(target_arch = "x86_64")]
    #[tokio::test]
    async fn a_poll_pending_before_publication_reaches_settlement() {
        let bit = |signal: i32| 1u64 << (signal - 1);
        let alrm = bit(libc::SIGALRM);
        let usr1 = bit(libc::SIGUSR1);
        let term = bit(libc::SIGTERM);
        let sets_of = reverie::SignalSets::new;
        for (label, sets, unreadable, expected, probes) in [
            (
                "caught pending at entry ends with EINTR",
                Some(sets_of(alrm, 0, 0, 0, alrm)),
                false,
                Err(Errno::EINTR),
                1,
            ),
            (
                "default SIGTERM pending at entry reaches delivery",
                Some(sets_of(term, 0, 0, 0, 0)),
                false,
                Err(Errno::ERESTARTSYS),
                1,
            ),
            (
                "ignored first, caught behind reaches settlement",
                Some(sets_of(0, alrm | usr1, 0, usr1, alrm)),
                false,
                Err(Errno::ERESTARTSYS),
                1,
            ),
            (
                "blocked caught copy keeps waiting",
                Some(sets_of(alrm, 0, alrm, 0, alrm)),
                false,
                Ok(1),
                4,
            ),
            ("unreadable sets never signal", None, true, Ok(1), 4),
        ] {
            let (mut guest, kernel) = WaitGuest::new(Pid::from_raw(3), guest_mask());
            guest.config.backend.provides_process_signal_control = true;
            guest
                .config
                .backend
                .supports_blocked_wait_signal_interruption = false;
            guest.config.sequentialize_threads = true;
            guest.thread.dettid = DetTid::from_raw(3);
            guest.thread.detpid = Some(DetPid::from_raw(3));
            guest.sets = sets;
            if unreadable {
                kernel
                    .lock()
                    .unwrap()
                    .read_failures
                    .extend(std::iter::repeat_n(Errno::ENOSYS, 8));
            }
            let script = Arc::new(Mutex::new(ProofScript::default()));
            guest.proof_script = Some(script.clone());
            let mut resources = Resources::new(guest.thread.dettid);
            resources.insert(ResourceID::InternalIOPolling, Permission::W);
            resources.fyi("poll");
            resources.set_signal_interrupt_errno(Errno::EINTR);
            resources.set_signal_wake_contract(SignalWakeContract::Interruptible);
            let result = retry_nonblocking_syscall_helper(
                &mut guest,
                syscalls::Poll::new().with_nfds(0).with_timeout(-1),
                resources,
                None,
                None,
                None,
                false,
            )
            .await
            .map_err(|error| error.into_errno().expect("guest errno"));
            assert_eq!(result, expected, "{label}");
            assert_eq!(script.lock().unwrap().probes, probes, "{label}");
        }
    }

    /// dh-ng607m R1 (seat D1): a shared copy the scheduler claimed for
    /// another thread does not end this poller's wait at entry. With the
    /// eligibility answer scripted to exclude it, the same sets that
    /// settle above keep waiting like the blocked case. Deleting the
    /// poll loop's use of the eligibility answer makes this test settle
    /// ERESTARTSYS and fail.
    #[cfg(target_arch = "x86_64")]
    #[tokio::test]
    async fn a_poll_whose_shared_copy_is_claimed_for_another_keeps_waiting() {
        let bit = |signal: i32| 1u64 << (signal - 1);
        let alrm = bit(libc::SIGALRM);
        let usr1 = bit(libc::SIGUSR1);
        let (mut guest, _kernel) = WaitGuest::new(Pid::from_raw(3), guest_mask());
        guest.config.backend.provides_process_signal_control = true;
        guest
            .config
            .backend
            .supports_blocked_wait_signal_interruption = false;
        guest.config.sequentialize_threads = true;
        guest.thread.dettid = DetTid::from_raw(3);
        guest.thread.detpid = Some(DetPid::from_raw(3));
        // The same shared shape that reaches settlement in the table above.
        guest.sets = Some(reverie::SignalSets::new(0, alrm | usr1, 0, usr1, alrm));
        guest.eligible_shared = Some(0);
        let script = Arc::new(Mutex::new(ProofScript::default()));
        guest.proof_script = Some(script.clone());
        let mut resources = Resources::new(guest.thread.dettid);
        resources.insert(ResourceID::InternalIOPolling, Permission::W);
        resources.fyi("poll");
        resources.set_signal_interrupt_errno(Errno::EINTR);
        resources.set_signal_wake_contract(SignalWakeContract::Interruptible);
        let result = retry_nonblocking_syscall_helper(
            &mut guest,
            syscalls::Poll::new().with_nfds(0).with_timeout(-1),
            resources,
            None,
            None,
            None,
            false,
        )
        .await
        .map_err(|error| error.into_errno().expect("guest errno"));
        assert_eq!(result, Ok(1), "claimed copy must not settle this poll");
        assert_eq!(script.lock().unwrap().probes, 4);
    }

    /// Seat N8: a finite poll reads its deadline-keeping restart from the
    /// ORIGINAL call. With a default SIGTSTP pending at entry, the stop is
    /// deferred, so the wait keeps polling to its ready probe; reading the
    /// flag from the converted timeout=0 call instead left the wait for
    /// settlement on the first probe (the pre-fix behavior this pins).
    #[cfg(target_arch = "x86_64")]
    #[tokio::test]
    async fn a_finite_poll_defers_a_pending_default_stop_at_entry() {
        let (mut guest, _kernel) = WaitGuest::new(Pid::from_raw(3), guest_mask());
        guest.config.backend.provides_process_signal_control = true;
        guest
            .config
            .backend
            .supports_blocked_wait_signal_interruption = false;
        guest.config.sequentialize_threads = true;
        guest.thread.dettid = DetTid::from_raw(3);
        guest.thread.detpid = Some(DetPid::from_raw(3));
        guest.sets = Some(reverie::SignalSets::new(
            1u64 << (libc::SIGTSTP - 1),
            0,
            0,
            0,
            0,
        ));
        let script = Arc::new(Mutex::new(ProofScript::default()));
        guest.proof_script = Some(script.clone());
        let mut resources = Resources::new(guest.thread.dettid);
        resources.insert(ResourceID::InternalIOPolling, Permission::W);
        resources.fyi("poll");
        resources.set_signal_interrupt_errno(Errno::EINTR);
        resources.set_signal_wake_contract(SignalWakeContract::Interruptible);
        let result = retry_nonblocking_syscall_helper(
            &mut guest,
            syscalls::Poll::new().with_nfds(0).with_timeout(5000),
            resources,
            None,
            None,
            None,
            false,
        )
        .await
        .map_err(|error| error.into_errno().expect("guest errno"));
        assert_eq!(result, Ok(1), "the finite poll keeps waiting");
        assert_eq!(script.lock().unwrap().probes, 4);
    }

    /// Run the real generic read loop, including its retry TraceSchedEvent.
    /// A fourth ready probe bounds a broken implementation without a timeout.
    async fn read_observing_retry_masks(
        route_child: bool,
        late_signal: bool,
        setter: Vec<Option<MaskChangeRefused>>,
        outcomes: Vec<MaskOutcome>,
    ) -> (Result<i64, Error>, Kernel, Arc<Mutex<ProofScript>>) {
        use std::os::fd::AsRawFd;

        let own_mask = guest_mask();
        let (mut guest, kernel) = WaitGuest::new(Pid::from_raw(3), own_mask);
        guest.config.sequentialize_threads = true;
        guest.config.record_preemptions = true;
        guest.config.panic_on_unsupported_syscalls = false;
        guest.config.backend.kernel_signal_targets_are_predictable = true;
        guest.config.backend.kernel_signal_state_is_guests = true;
        guest.thread.dettid = DetTid::from_raw(3);
        guest.thread.detpid = Some(DetPid::from_raw(3));
        let (reader, _writer) = nix::unistd::pipe2(nix::fcntl::OFlag::O_NONBLOCK).unwrap();
        let fd = reader.as_raw_fd();
        guest
            .thread
            .add_fd(fd, nix::fcntl::OFlag::O_RDONLY, FdType::Pipe, None)
            .unwrap();
        guest
            .thread
            .with_detfd(fd, |entry| entry.set_physically_nonblocking())
            .unwrap();
        let script = Arc::new(Mutex::new(ProofScript {
            observe_retry_masks: true,
            route_child_on_retry: route_child,
            ..ProofScript::default()
        }));
        guest.proof_script = Some(script.clone());
        {
            let mut kernel = kernel.lock().unwrap();
            kernel.caught = kernel_sigset_bit(libc::SIGCHLD) | kernel_sigset_bit(libc::SIGUSR1);
            kernel.pending_repost = if late_signal {
                kernel_sigset_bit(libc::SIGUSR1)
            } else {
                0
            };
            kernel.stops_for_pending = true;
            kernel.empty_read_probes = Some(0);
            kernel.read_ready_after = Some(4);
            kernel.setter.extend(setter);
            kernel.outcomes.extend(outcomes);
        }
        let _proc = scripted_proc(&kernel);
        let mut resources = Resources::new(guest.thread.dettid);
        resources.insert(ResourceID::InternalIOPolling, Permission::W);
        let result = retry_nonblocking_syscall_helper(
            &mut guest,
            syscalls::Read::new().with_fd(fd).with_len(1),
            resources,
            None,
            None,
            None,
            false,
        )
        .await;
        (result, kernel, script)
    }

    /// Mutation M23 of the coord7 review of
    /// https://github.com/rrnewton/hermit/pull/5221 (finding 4): a woken
    /// `poll` with an end time keeps it in the thread's restart record, as a
    /// rerun record (`RestartCall::PollRerun`), on a backend that restarts a
    /// woken call only through `ERESTARTSYS` (KVM today), so the rerun ends when
    /// the first call would have (`do_restart_poll`, fs/select.c:1076-1090 at
    /// v6.17). A backend that hands the delivery a restart errno (ptrace, or
    /// KVM once N8a declares `supports_blocked_wait_signal_interruption`)
    /// keeps none: the kernel's restart block holds the end time there.
    #[cfg(target_arch = "x86_64")]
    #[tokio::test]
    async fn a_woken_poll_keeps_its_end_time_for_its_rerun() {
        let deadline = Some(LogicalTime::from_nanos(7_000_000));
        for (label, signal_control, restart_codes, kept) in [
            ("KVM", true, false, true),
            ("ptrace", false, true, false),
            ("KVM after N8a", true, true, false),
        ] {
            let (mut guest, _) = WaitGuest::live(0);
            guest.config.backend.provides_process_signal_control = signal_control;
            guest
                .config
                .backend
                .supports_blocked_wait_signal_interruption = restart_codes;
            guest.proof_script = Some(Arc::new(Mutex::new(ProofScript {
                observe_retry_masks: true,
                ..ProofScript::default()
            })));
            guest.thread.woken_wait = WokenWait::Poll {
                claimed_for_another: 0,
            };
            let call = syscalls::Poll::new().with_nfds(0).with_timeout(7);
            <crate::Detcore>::keep_deadline_for_rerun(&mut guest, &Ok(0), call, deadline).await;
            match guest.thread.restart_block {
                Some(RestartBlock {
                    deadline: kept_deadline,
                    host_deadline: None,
                    call: RestartCall::PollRerun(rerun),
                    ..
                }) if kept => {
                    assert_eq!(kept_deadline, deadline, "{label}");
                    assert_eq!(rerun, call, "{label}");
                }
                None if !kept => {}
                other => panic!("{label}: {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn a_generic_read_restores_its_mask_before_retry_yields() {
        for (route_child, late_signal) in [(true, false), (false, true), (false, false)] {
            let (result, kernel, script) =
                read_observing_retry_masks(route_child, late_signal, vec![None; 8], vec![]).await;
            let kernel = kernel.lock().unwrap();
            let script = script.lock().unwrap();
            assert_eq!(
                result.map_err(|error| error.into_errno().expect("guest errno")),
                if route_child || late_signal {
                    Err(Errno::ERESTARTSYS)
                } else {
                    Ok(1)
                },
                "route_child={route_child}, late_signal={late_signal}",
            );
            let attempts = if route_child || late_signal { 2 } else { 4 };
            assert_eq!(script.requests.len(), attempts);
            assert_eq!(kernel.empty_read_probes, Some(attempts));
            assert_eq!(
                kernel.read_probe_masks,
                vec![blocked_signal_mask() | guest_mask(); attempts]
            );
            assert_eq!(script.retry_boundaries.len(), attempts * 2 - 1);
            for (boundary, blocked, published) in &script.retry_boundaries {
                assert_eq!(
                    *blocked,
                    guest_mask(),
                    "{boundary} must see the guest's mask"
                );
                assert_eq!(
                    *published, None,
                    "{boundary} must not keep a private-mask publication"
                );
            }
            assert_eq!(
                script.publications,
                [Some(guest_mask()), None].repeat(attempts)
            );
            assert_eq!(kernel.blocked, guest_mask());
            assert_eq!(
                kernel.pending,
                if route_child {
                    kernel_sigset_bit(libc::SIGCHLD)
                } else if late_signal {
                    kernel_sigset_bit(libc::SIGUSR1)
                } else {
                    0
                }
            );
            assert_eq!(kernel.held_slot, None);
            assert!(kernel.taken.is_empty());
            assert!(kernel.lost.is_empty());
        }
    }

    #[tokio::test]
    async fn a_generic_read_does_not_retry_after_an_in_place_release_refusal() {
        for refused in [
            MaskChangeRefused::Unsupported,
            MaskChangeRefused::RestorePending {
                saved: guest_mask(),
                effective: blocked_signal_mask() | guest_mask(),
            },
            MaskChangeRefused::Failed {
                errno: Errno::EIO,
                mask_unknown: false,
            },
        ] {
            let (result, kernel, script) =
                read_observing_retry_masks(false, false, vec![None, Some(refused), None], vec![])
                    .await;
            assert!(matches!(
                diagnostic(result),
                BlockedWaitSignalError::MaskNotRestored { attempts: 1, .. }
            ));
            let kernel = kernel.lock().unwrap();
            let script = script.lock().unwrap();
            assert_eq!(kernel.empty_read_probes, Some(1));
            assert_eq!(script.requests.len(), 1);
            assert_eq!(
                script.retry_boundaries,
                vec![("request", guest_mask(), None)]
            );
            assert_eq!(
                kernel.blocked,
                guest_mask(),
                "final cleanup still restores the mask"
            );
            assert_eq!(script.publications, vec![Some(guest_mask()), None]);
            assert!(
                kernel.requested.is_empty(),
                "no injected restoration was needed"
            );
            assert_eq!(kernel.held_slot, None);
        }
    }

    #[tokio::test]
    async fn a_generic_read_stops_immediately_when_release_leaves_the_mask_unknown() {
        let (result, kernel, script) = read_observing_retry_masks(
            false,
            false,
            vec![
                None,
                Some(MaskChangeRefused::Failed {
                    errno: Errno::EIO,
                    mask_unknown: true,
                }),
            ],
            vec![],
        )
        .await;
        assert!(matches!(
            diagnostic(result),
            BlockedWaitSignalError::MaskNotRestored {
                attempts: 1,
                last_error: Some(Errno::EIO),
                ..
            }
        ));
        let kernel = kernel.lock().unwrap();
        let script = script.lock().unwrap();
        assert_eq!(kernel.empty_read_probes, Some(1));
        assert_eq!(script.requests.len(), 1);
        assert_eq!(
            script.retry_boundaries,
            vec![("request", guest_mask(), None)]
        );
        assert_eq!(
            kernel.set_calls.len(),
            2,
            "an unknown mask is not probed or restored speculatively"
        );
        assert!(kernel.requested.is_empty());
    }

    #[tokio::test]
    async fn a_generic_read_keeps_a_release_failure_fatal_after_loss_during_cleanup() {
        let (result, kernel, script) = read_observing_retry_masks(
            false,
            false,
            vec![
                None,
                Some(MaskChangeRefused::Unsupported),
                Some(MaskChangeRefused::Unsupported),
            ],
            vec![
                MaskOutcome::StoppedBy(libc::SIGUSR1),
                MaskOutcome::StoppedBy(libc::SIGUSR2),
                MaskOutcome::Apply,
            ],
        )
        .await;
        // allow-unsupported must not turn this failed atomic release into the
        // HeldSignalRefusal policy's transparent ERESTARTNOINTR retry.
        assert!(matches!(
            diagnostic(result),
            BlockedWaitSignalError::MaskNotRestored { attempts: 1, .. }
        ));
        let kernel = kernel.lock().unwrap();
        let script = script.lock().unwrap();
        assert_eq!(kernel.empty_read_probes, Some(1));
        assert_eq!(script.requests.len(), 1);
        assert_eq!(
            script.retry_boundaries,
            vec![("request", guest_mask(), None)]
        );
        assert_eq!(kernel.blocked, guest_mask());
        assert_eq!(kernel.requested, vec![guest_mask(); 3]);
        assert_eq!(kernel.lost, vec![libc::SIGUSR1]);
        assert_eq!(kernel.held_slot, Some(libc::SIGUSR2));
    }

    #[tokio::test]
    async fn a_scalar_write_keeps_its_pending_only_probe_mask_policy() {
        use std::os::fd::AsRawFd;

        let usr1 = kernel_sigset_bit(libc::SIGUSR1);
        for (sent, blocked) in [(false, false), (true, false), (true, true)] {
            let own_mask = guest_mask() | if blocked { usr1 } else { 0 };
            let (mut guest, kernel) = WaitGuest::new(Pid::from_raw(3), own_mask);
            guest.config.sequentialize_threads = true;
            guest.config.backend.kernel_signal_targets_are_predictable = true;
            guest.config.backend.kernel_signal_state_is_guests = true;
            guest.thread.dettid = DetTid::from_raw(3);
            guest.thread.detpid = Some(DetPid::from_raw(3));
            let (_reader, writer) = nix::unistd::pipe2(nix::fcntl::OFlag::O_NONBLOCK).unwrap();
            let fd = writer.as_raw_fd();
            guest
                .thread
                .add_fd(fd, nix::fcntl::OFlag::O_WRONLY, FdType::Pipe, None)
                .unwrap();
            let open_file = guest
                .thread
                .with_detfd(fd, |entry| {
                    entry.set_physically_nonblocking();
                    entry.open_file_id()
                })
                .unwrap();
            let script = Arc::new(Mutex::new(ProofScript::default()));
            guest.proof_script = Some(script.clone());
            {
                let mut kernel = kernel.lock().unwrap();
                kernel.caught = usr1;
                kernel.write_probe_masks = Some(vec![]);
                kernel.pending_after_first_write = if sent { usr1 } else { 0 };
                kernel.setter.extend([None, None]);
            }
            let _proc = scripted_proc(&kernel);
            let tool = Detcore {
                detpid: guest.thread.detpid.unwrap(),
                cfg: guest.config.clone(),
                record_or_replay: crate::record_or_replay::NoopTool,
            };
            let byte = 0u8;
            let result = tool
                .execute_blocking_pipe_write(
                    &mut guest,
                    syscalls::Write::new()
                        .with_fd(fd)
                        .with_buf(Addr::from_ptr(&byte))
                        .with_len(1),
                    open_file,
                )
                .await
                .map_err(|error| error.into_errno().expect("guest errno"));
            let kernel = kernel.lock().unwrap();
            let script = script.lock().unwrap();
            if sent && !blocked {
                assert_eq!(result, Err(Errno::ERESTARTSYS));
                assert_eq!(
                    kernel.write_probe_masks.as_deref(),
                    Some([own_mask, blocked_signal_mask() | own_mask].as_slice())
                );
                assert_eq!(
                    kernel.set_calls,
                    vec![blocked_signal_mask() | own_mask, own_mask]
                );
                assert_eq!(script.publications, vec![Some(own_mask), None]);
                assert_eq!(script.requests.len(), 1);
            } else {
                assert_eq!(result, Ok(1));
                assert_eq!(
                    kernel.write_probe_masks.as_deref(),
                    Some([own_mask; 3].as_slice()),
                    "sent={sent}, blocked={blocked}"
                );
                assert!(
                    kernel.set_calls.is_empty(),
                    "an empty or guest-blocked snapshot must not change the scalar writer's mask"
                );
                assert!(script.publications.is_empty());
                assert_eq!(script.requests.len(), 2);
            }
            assert_eq!(kernel.blocked, own_mask);
            assert_eq!(kernel.pending, if sent { usr1 } else { 0 });
            assert_eq!(kernel.held_slot, None);
            assert!(kernel.lost.is_empty());
        }
    }

    #[tokio::test]
    async fn a_generic_read_does_not_handoff_after_release_reports_exit() {
        let (result, kernel, script) = read_observing_retry_masks(
            false,
            false,
            vec![None, Some(MaskChangeRefused::Gone)],
            vec![],
        )
        .await;
        // read_wait_signal_state uses this same outcome for a confirmed
        // vanished thread; no thread observes it (threads.rs).
        assert_eq!(
            result.map_err(|error| error.into_errno().expect("gone-thread errno")),
            Err(Errno::ERESTARTNOINTR)
        );
        let kernel = kernel.lock().unwrap();
        let script = script.lock().unwrap();
        assert!(kernel.gone);
        assert_eq!(kernel.empty_read_probes, Some(1));
        assert_eq!(script.requests.len(), 1);
        assert_eq!(
            script.retry_boundaries,
            vec![("request", guest_mask(), None)]
        );
        assert_eq!(kernel.set_calls.len(), 2);
        assert!(kernel.requested.is_empty());
    }

    /// The guest's own mask in these tests.
    fn guest_mask() -> KernelSigset {
        kernel_sigset_bit(libc::SIGUSR2)
    }

    /// The diagnostic a result ends the run with.
    fn diagnostic<V: std::fmt::Debug>(result: Result<V, Error>) -> BlockedWaitSignalError {
        match result {
            Err(Error::Tool(error)) => *error
                .downcast_ref::<BlockedWaitSignalError>()
                .unwrap_or_else(|| panic!("not a blocked-wait diagnostic: {error:#}")),
            other => panic!("expected the run to end with a diagnostic, got {other:?}"),
        }
    }

    /// The held-signal refusal a result ends the wait with.
    fn refusal<V: std::fmt::Debug>(result: Result<V, Error>) -> HeldSignalRefusal {
        match result {
            Err(Error::Tool(error)) => *error
                .downcast_ref::<HeldSignalRefusal>()
                .unwrap_or_else(|| panic!("not a held-signal refusal: {error:#}")),
            other => panic!("expected the wait to end with a held-signal refusal, got {other:?}"),
        }
    }

    /// A wait whose guest mask `block` replaced with the all-blocked mask.
    async fn blocked_wait(guest: &mut WaitGuest, kernel: &Kernel) -> KernelSignalWait {
        let mut wait = KernelSignalWait::new(guest, 0, false, Errno::ERESTARTSYS);
        wait.block(guest, None).await.unwrap();
        assert!(!wait.needs_block());
        assert_eq!(kernel.lock().unwrap().blocked, blocked_signal_mask());
        wait
    }

    /// Each stopped attempt is a stop by a signal that `/proc` cannot identify,
    /// which the backend holds in place of the one before. `restore` used to
    /// return success here; the second stop drops the first unidentified one,
    /// which may matter, so the mask is still put back and the wait now ends
    /// with a `HeldSignalRefusal`, as a wait loop that meets two such stops
    /// does (round-11 High F1 on
    /// https://github.com/rrnewton/hermit/pull/3361).
    #[tokio::test]
    async fn restore_repeats_the_mask_change_until_the_kernel_reports_it() {
        let (mut guest, kernel) = WaitGuest::live(guest_mask());
        let _proc = scripted_proc(&kernel);
        let mut wait = blocked_wait(&mut guest, &kernel).await;
        kernel
            .lock()
            .unwrap()
            .outcomes
            .extend([MaskOutcome::StoppedBefore; 5]);

        let result = wait.restore(&mut guest, None).await;

        assert_eq!(
            refusal(result),
            HeldSignalRefusal {
                wait: None,
                held: None,
                replacing: None,
                loss: HeldSignalLoss::Restoration,
                unidentified: Some(UnidentifiedReason::BackendUnknown),
                stop_unidentified: Some(UnidentifiedReason::BackendUnknown),
            }
        );
        let kernel = kernel.lock().unwrap();
        assert_eq!(kernel.blocked, guest_mask());
        assert_eq!(
            kernel.requested.len(),
            1 + 6,
            "block, then five stopped attempts and one that ran"
        );
        assert!(
            kernel.requested[1..]
                .iter()
                .all(|&mask| mask == guest_mask())
        );
    }

    /// Proven backend stops during restoration don't refuse the next stop,
    /// even without a deadline: the call's result is already decided, so a
    /// stop that would end the wait is harmless here rather than precious.
    /// A real signal over that hold is then kept by name.
    #[tokio::test]
    async fn restoration_keeps_a_proven_backend_stop_harmless() {
        let perf = reverie::PERF_EVENT_SIGNAL as i32;
        let (mut guest, kernel) = WaitGuest::live(guest_mask());
        let _proc = scripted_proc(&kernel);
        let mut wait = blocked_wait(&mut guest, &kernel).await;
        {
            let mut kernel = kernel.lock().unwrap();
            kernel.reports_held = true;
            kernel.backend_own = kernel_sigset_bit(perf);
            kernel.caught = kernel_sigset_bit(libc::SIGCHLD);
            kernel.outcomes.extend([
                MaskOutcome::StoppedBy(perf),
                MaskOutcome::StoppedBy(perf),
                MaskOutcome::StoppedBy(libc::SIGCHLD),
            ]);
        }

        wait.restore(&mut guest, None).await.unwrap();

        assert_eq!(kernel.lock().unwrap().blocked, guest_mask());
        assert_eq!(kernel.lock().unwrap().held_slot, Some(libc::SIGCHLD));
        assert_eq!(
            wait.held.map(|held| (held.signal, held.kind)),
            Some((libc::SIGCHLD, HeldKind::Precious))
        );
    }

    /// A hold left by an injection outside the wait after its last probe is
    /// adopted before restoration, so a restoration stop over it refuses
    /// instead of dropping it silently.
    #[tokio::test]
    async fn restoration_adopts_an_out_of_band_hold() {
        let (mut guest, kernel) = WaitGuest::live(guest_mask());
        let _proc = scripted_proc(&kernel);
        let mut wait = blocked_wait(&mut guest, &kernel).await;
        {
            let mut kernel = kernel.lock().unwrap();
            kernel.reports_held = true;
            kernel.caught = kernel_sigset_bit(libc::SIGWINCH);
            kernel.hold(libc::SIGCHLD);
            kernel
                .outcomes
                .push_back(MaskOutcome::StoppedBy(libc::SIGWINCH));
        }

        let error = refusal(wait.restore(&mut guest, None).await);

        assert_eq!(
            (error.held, error.replacing, error.loss),
            (
                Some(libc::SIGCHLD),
                Some(libc::SIGWINCH),
                HeldSignalLoss::Restoration
            )
        );
        assert_eq!(kernel.lock().unwrap().blocked, guest_mask());
    }

    #[tokio::test]
    async fn a_mask_that_signals_keep_stopping_ends_the_run_instead_of_resuming_the_guest() {
        let (mut guest, kernel) = WaitGuest::live(guest_mask());
        let _proc = scripted_proc(&kernel);
        let mut wait = blocked_wait(&mut guest, &kernel).await;
        kernel
            .lock()
            .unwrap()
            .outcomes
            .extend([MaskOutcome::StoppedBefore; 64]);

        let error = diagnostic(wait.restore(&mut guest, None).await);

        assert_eq!(
            error,
            BlockedWaitSignalError::MaskNotRestored {
                pid: guest.pid,
                tid: guest.tid,
                attempts: 16,
                last_error: Some(Errno::ERESTARTNOINTR),
            }
        );
        let message = error.to_string();
        assert!(
            message.starts_with("cannot restore the signal mask of guest thread")
                && message.contains("(16 attempts, last error ")
                && message.contains("ERESTARTNOINTR")
                && message.ends_with("); it would resume with every signal blocked"),
            "{message}"
        );
        assert_eq!(kernel.lock().unwrap().requested.len(), 1 + 16);
    }

    #[tokio::test]
    async fn a_mask_change_that_cannot_run_ends_the_run_instead_of_resuming_the_guest() {
        let (mut guest, kernel) = WaitGuest::live(guest_mask());
        let _proc = scripted_proc(&kernel);
        let mut wait = blocked_wait(&mut guest, &kernel).await;
        kernel
            .lock()
            .unwrap()
            .outcomes
            .push_back(MaskOutcome::Fail(Errno::EFAULT));

        let error = diagnostic(wait.restore(&mut guest, None).await);

        assert_eq!(
            error,
            BlockedWaitSignalError::MaskNotRestored {
                pid: guest.pid,
                tid: guest.tid,
                attempts: 1,
                last_error: Some(Errno::EFAULT),
            }
        );
    }

    /// `block_in_place` blocks through `Guest::set_blocked_signals`, with no
    /// injection, and `restore` puts the guest's mask back the same way: no
    /// scratch memory is touched, so a stack with no room below it (a failing
    /// commit) changes nothing (Claude review of the R2b-2 design, M1).
    #[tokio::test]
    async fn an_in_place_block_and_its_restore_make_no_injection() {
        let (mut guest, kernel) = WaitGuest::live(guest_mask());
        let _proc = scripted_proc(&kernel);
        guest.commit_fails = true;
        kernel.lock().unwrap().setter.extend([None, None]);
        let mut wait = KernelSignalWait::new(&guest, 0, false, Errno::ERESTARTSYS);
        assert!(wait.block_in_place(&mut guest, 0).await.unwrap());
        assert_eq!(wait.effective_mask(), Some(guest_mask()));
        assert_eq!(
            kernel.lock().unwrap().blocked,
            blocked_signal_mask() | guest_mask()
        );
        wait.restore(&mut guest, None).await.unwrap();
        let kernel = kernel.lock().unwrap();
        assert_eq!(kernel.blocked, guest_mask());
        assert_eq!(
            kernel.set_calls,
            vec![blocked_signal_mask() | guest_mask(), guest_mask()]
        );
        assert!(
            kernel.requested.is_empty(),
            "no rt_sigprocmask was injected"
        );
        assert_eq!(wait.effective_mask(), None);
    }

    /// The in-place block holds the turn's host-timed signals until the call
    /// returns (`hold_until_return`), as `install_turn_mask` does for
    /// `writev`, so a fallback injected restoration that one of them stops
    /// holds it rather than counting it lost (Claude re-check of R2b-2 stage
    /// 2, F2).
    #[tokio::test]
    async fn an_in_place_block_holds_the_host_timed_signals() {
        let (mut guest, kernel) = WaitGuest::live(guest_mask());
        let _proc = scripted_proc(&kernel);
        kernel.lock().unwrap().setter.push_back(None);
        let host_timed = kernel_sigset_bit(libc::SIGIO) | kernel_sigset_bit(libc::SIGHUP);
        let mut wait = KernelSignalWait::new(&guest, 0, false, Errno::ERESTARTSYS);
        assert!(wait.block_in_place(&mut guest, host_timed).await.unwrap());
        assert_eq!(wait.held_until_return & host_timed, host_timed);
        assert_eq!(wait.host_timed & host_timed, host_timed);
    }

    /// A refused in-place block changes nothing: the wait goes on under the
    /// guest's own mask, does not try again (`needs_block`), and has nothing
    /// to restore.
    #[tokio::test]
    async fn a_refused_in_place_block_leaves_the_guest_mask() {
        let (mut guest, kernel) = WaitGuest::live(guest_mask());
        let _proc = scripted_proc(&kernel);
        kernel
            .lock()
            .unwrap()
            .setter
            .push_back(Some(MaskChangeRefused::RestorePending {
                saved: guest_mask(),
                effective: 0,
            }));
        let mut wait = KernelSignalWait::new(&guest, 0, false, Errno::ERESTARTSYS);
        assert!(!wait.block_in_place(&mut guest, 0).await.unwrap());
        assert!(!wait.needs_block());
        assert_eq!(wait.effective_mask(), None);
        wait.restore(&mut guest, None).await.unwrap();
        let kernel = kernel.lock().unwrap();
        assert_eq!(kernel.blocked, guest_mask());
        assert_eq!(kernel.set_calls.len(), 1);
        assert!(kernel.requested.is_empty());
    }

    /// A restore the setter refuses falls back to the injected restoration,
    /// which puts the guest's mask back (the reviews of
    /// https://github.com/rrnewton/reverie/pull/1083, F4).
    #[tokio::test]
    async fn a_refused_in_place_restore_falls_back_to_an_injection() {
        let (mut guest, kernel) = WaitGuest::live(guest_mask());
        let _proc = scripted_proc(&kernel);
        kernel
            .lock()
            .unwrap()
            .setter
            .extend([None, Some(MaskChangeRefused::Unsupported)]);
        let mut wait = KernelSignalWait::new(&guest, 0, false, Errno::ERESTARTSYS);
        assert!(wait.block_in_place(&mut guest, 0).await.unwrap());
        wait.restore(&mut guest, None).await.unwrap();
        let kernel = kernel.lock().unwrap();
        assert_eq!(kernel.blocked, guest_mask());
        assert_eq!(kernel.requested, vec![guest_mask()], "one injected restore");
    }

    /// A block or restore whose failure leaves the mask unknown ends the run
    /// before the guest resumes.
    #[tokio::test]
    async fn an_unknown_mask_after_an_in_place_change_ends_the_run() {
        let unknown = Some(MaskChangeRefused::Failed {
            errno: Errno::EIO,
            mask_unknown: true,
        });
        let (mut guest, kernel) = WaitGuest::live(guest_mask());
        let _proc = scripted_proc(&kernel);
        let not_restored = BlockedWaitSignalError::MaskNotRestored {
            pid: guest.pid,
            tid: guest.tid,
            attempts: 1,
            last_error: Some(Errno::EIO),
        };
        kernel.lock().unwrap().setter.push_back(unknown);
        let mut wait = KernelSignalWait::new(&guest, 0, false, Errno::ERESTARTSYS);
        assert_eq!(
            diagnostic(wait.block_in_place(&mut guest, 0).await),
            not_restored
        );

        kernel.lock().unwrap().setter.extend([None, unknown]);
        let mut wait = KernelSignalWait::new(&guest, 0, false, Errno::ERESTARTSYS);
        assert!(wait.block_in_place(&mut guest, 0).await.unwrap());
        assert_eq!(
            diagnostic(wait.restore(&mut guest, None).await),
            not_restored
        );
        assert!(kernel.lock().unwrap().requested.is_empty());
    }

    /// A thread gone when an ignored-signal shield is lowered needs no
    /// restore: `lower` succeeds on `MaskChangeRefused::Gone`.
    #[tokio::test]
    async fn a_shield_lowered_for_a_gone_thread_succeeds() {
        let (mut guest, kernel) = WaitGuest::live(guest_mask());
        kernel
            .lock()
            .unwrap()
            .setter
            .push_back(Some(MaskChangeRefused::Gone));
        let shield = IgnoredSignalShield {
            guest_mask: Some(guest_mask()),
        };
        shield.lower(&mut guest).await.unwrap();
        assert_eq!(kernel.lock().unwrap().set_calls.len(), 1);
    }

    /// A thread that is gone when the mask goes back has nothing to restore.
    #[tokio::test]
    async fn a_gone_thread_needs_no_restore() {
        let (mut guest, kernel) = WaitGuest::live(guest_mask());
        let _proc = scripted_proc(&kernel);
        kernel
            .lock()
            .unwrap()
            .setter
            .extend([None, Some(MaskChangeRefused::Gone)]);
        let mut wait = KernelSignalWait::new(&guest, 0, false, Errno::ERESTARTSYS);
        assert!(wait.block_in_place(&mut guest, 0).await.unwrap());
        wait.restore(&mut guest, None).await.unwrap();
        assert!(kernel.lock().unwrap().requested.is_empty());
    }

    #[tokio::test]
    async fn an_unreadable_signal_state_of_a_live_thread_ends_the_run() {
        let (mut guest, kernel) = WaitGuest::live(guest_mask());
        let _proc = scripted_proc(&kernel);
        let (pid, tid) = (guest.pid, guest.tid);
        let expected = |errno| BlockedWaitSignalError::StateUnreadable { pid, tid, errno };

        // The turn's check, before the mask is set.
        let mut wait = KernelSignalWait::new(&guest, 0, false, Errno::ERESTARTSYS);
        kernel.lock().unwrap().read_failures.push_back(Errno::EIO);
        assert_eq!(diagnostic(wait.interrupted()), expected(Errno::EIO));

        // `block`'s read of the guest's mask.
        kernel.lock().unwrap().read_failures.push_back(Errno::ESRCH);
        assert_eq!(
            diagnostic(wait.block(&mut guest, None).await),
            expected(Errno::ESRCH)
        );
        assert!(kernel.lock().unwrap().requested.is_empty());

        // `restore`'s read, with every signal blocked.
        wait.block(&mut guest, None).await.unwrap();
        kernel.lock().unwrap().read_failures.push_back(Errno::ESRCH);
        assert_eq!(
            diagnostic(wait.restore(&mut guest, None).await),
            expected(Errno::ESRCH)
        );
        let error = expected(Errno::EIO).to_string();
        assert!(
            error.starts_with("cannot read the signal state of guest thread"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn a_thread_that_no_longer_exists_ends_its_wait_with_erestartnointr() {
        // SAFETY: gettid has no preconditions.
        let exited = std::thread::spawn(|| unsafe { libc::gettid() })
            .join()
            .unwrap();
        // `join` returns when the kernel clears the thread's TID word, early in
        // its exit; the thread stays in `/proc` and answers `tgkill` until the
        // kernel releases it a moment later. Measured on the development host,
        // 62 of 20000 joined threads were still listed right after `join`, and
        // a GitHub-hosted run read such a thread's status here
        // (https://github.com/rrnewton/hermit/actions/runs/37683205050). So wait
        // for the release. The path is in this process's own task directory, so
        // no other process's thread can appear under it, and Linux hands out
        // TIDs cyclically, so this one is not reissued here before the counter
        // wraps.
        let task = format!("/proc/self/task/{exited}");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::path::Path::new(&task).exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "thread {exited} is still in /proc 10 s after it was joined"
            );
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let (guest, _kernel) = WaitGuest::new(Pid::from_raw(exited), guest_mask());
        // No script: the read goes to the real `/proc`, where the thread is gone.

        let wait = KernelSignalWait::new(&guest, 0, false, Errno::ERESTARTSYS);
        assert!(matches!(
            wait.interrupted(),
            Err(Error::Errno(Errno::ERESTARTNOINTR))
        ));
        assert!(matches!(
            read_wait_signal_state(guest.pid, guest.tid),
            Err(Error::Errno(Errno::ERESTARTNOINTR))
        ));
    }

    /// SIGSHARE S3a: on a backend whose guest threads are not host tasks
    /// (KVM), a blocked wait reads its thread's state from the backend
    /// (`Guest::signal_sets`) at every read, and never host `/proc`, which
    /// would describe an unrelated host task. Host reads are refused here
    /// (the latch) and the `/proc` seam panics, so a wait that kept its
    /// `/proc` read fails. A thread the backend no longer knows ends the call
    /// with `ERESTARTNOINTR`, and any other failure ends the run, as for the
    /// `/proc` read.
    #[tokio::test]
    async fn a_kvm_wait_reads_its_backend_and_never_host_proc() {
        let (mut guest, kernel) = WaitGuest::live(guest_mask());
        guest.config = Config {
            sequentialize_threads: true,
            ..Config::default().with_backend(|backend| {
                *backend = reverie::BackendCapabilities::KVM;
            })
        };
        crate::syscalls::refuse_host_signal_state_reads(&reverie::BackendCapabilities::KVM);
        let _proc = signal_state_read_seam::install(|pid, tid| {
            panic!("a KVM wait read host /proc of {pid}/{tid}")
        });
        let wait = KernelSignalWait::new(&guest, 0, false, Errno::ERESTARTSYS);
        {
            let mut kernel = kernel.lock().unwrap();
            kernel.caught = kernel_sigset_bit(libc::SIGUSR1) | kernel_sigset_bit(libc::SIGUSR2);
            kernel.pending = kernel_sigset_bit(libc::SIGUSR2);
        }
        let (interrupted, state) = wait.interrupted_with_state(&guest).unwrap();
        assert!(!interrupted, "SIGUSR2 is blocked");
        assert_eq!(state.blocked, guest_mask());
        // The signals that could end the wait: the caught SIGUSR1, never the
        // blocked SIGUSR2.
        let observable = wait.observable_now(&guest).unwrap();
        assert_ne!(observable & kernel_sigset_bit(libc::SIGUSR1), 0);
        assert_eq!(observable & kernel_sigset_bit(libc::SIGUSR2), 0);
        kernel.lock().unwrap().pending = kernel_sigset_bit(libc::SIGUSR1);
        assert!(
            wait.interrupted_with_state(&guest).unwrap().0,
            "SIGUSR1 is not blocked"
        );
        assert_eq!(
            crate::syscalls::read_guest_group_wait_signal_state(&guest)
                .unwrap()
                .pending,
            kernel_sigset_bit(libc::SIGUSR1)
        );

        kernel.lock().unwrap().read_failures.push_back(Errno::EIO);
        assert_eq!(
            diagnostic(crate::syscalls::read_guest_group_wait_signal_state(&guest)),
            BlockedWaitSignalError::StateUnreadable {
                pid: guest.pid,
                tid: guest.tid,
                errno: Errno::EIO,
            }
        );
        kernel.lock().unwrap().gone = true;
        assert!(matches!(
            crate::syscalls::read_guest_group_wait_signal_state(&guest),
            Err(Error::Errno(Errno::ERESTARTNOINTR))
        ));
        assert!(matches!(
            wait.interrupted_with_state(&guest),
            Err(Error::Errno(Errno::ERESTARTNOINTR))
        ));
        assert_eq!(
            crate::syscalls::read_guest_task_signal_state(&guest, guest.pid, guest.tid),
            Err(Errno::ESRCH)
        );
    }

    #[tokio::test]
    async fn a_stack_with_no_scratch_room_leaves_the_wait_under_the_guest_mask() {
        let (mut guest, kernel) = WaitGuest::live(guest_mask());
        guest.commit_fails = true;
        let _proc = scripted_proc(&kernel);
        let mut wait = KernelSignalWait::new(&guest, 0, false, Errno::ERESTARTSYS);

        wait.block(&mut guest, None).await.unwrap();

        assert!(!wait.needs_block(), "block must not be tried again");
        assert_eq!(kernel.lock().unwrap().blocked, guest_mask());
        assert!(kernel.lock().unwrap().requested.is_empty());

        // Later turns classify against the guest's own mask, read each turn.
        {
            let mut kernel = kernel.lock().unwrap();
            kernel.caught = kernel_sigset_bit(libc::SIGUSR1) | kernel_sigset_bit(libc::SIGUSR2);
            kernel.pending = kernel_sigset_bit(libc::SIGUSR2);
        }
        assert!(!wait.interrupted().unwrap(), "SIGUSR2 is blocked");
        kernel.lock().unwrap().pending = kernel_sigset_bit(libc::SIGUSR1);
        assert!(wait.interrupted().unwrap(), "SIGUSR1 is not blocked");

        wait.restore(&mut guest, None).await.unwrap();
        assert!(
            kernel.lock().unwrap().requested.is_empty(),
            "nothing to put back"
        );
        assert_eq!(kernel.lock().unwrap().blocked, guest_mask());
    }

    /// A guest whose injections a pending signal outside the mask stops, as on
    /// ptrace, with `pending` queued and `ignored` set to `SIG_IGN`.
    fn stopping_guest(pending: KernelSigset, ignored: KernelSigset) -> (WaitGuest, Kernel) {
        let (guest, kernel) = WaitGuest::live(guest_mask());
        {
            let mut kernel = kernel.lock().unwrap();
            kernel.stops_for_pending = true;
            kernel.pending = pending;
            kernel.ignored = ignored;
        }
        (guest, kernel)
    }

    /// Inject a mask change to `mask` through `wait.inject_absorbing`.
    async fn inject_mask_absorbing(
        wait: &mut KernelSignalWait,
        guest: &mut WaitGuest,
        mask: KernelSigset,
    ) -> Result<Result<i64, Errno>, Error> {
        let mut stack = guest.stack().await;
        let cell = stack.push(mask);
        let _guard = stack.commit().unwrap();
        wait.inject_absorbing(guest, set_signal_mask_call(cell))
            .await
    }

    /// An ignored signal that was already pending stops the mask change of
    /// `block`, which used to end the wait with a restart (review finding F2 on
    /// https://github.com/rrnewton/hermit/pull/3361). Linux would not end the
    /// wait for it, so the stop is absorbed: the backend holds the signal, the
    /// change runs again, and the held signal does not interrupt the wait.
    #[tokio::test]
    async fn an_ignored_signal_that_stops_the_mask_change_does_not_end_the_wait() {
        let usr1 = kernel_sigset_bit(libc::SIGUSR1);
        let (mut guest, kernel) = stopping_guest(usr1, usr1);
        let _proc = scripted_proc(&kernel);
        let mut wait = KernelSignalWait::new(&guest, 0, false, Errno::ERESTARTSYS);

        wait.block(&mut guest, None).await.unwrap();

        assert!(!wait.needs_block());
        let all_blocked = blocked_signal_mask() | guest_mask();
        {
            let kernel = kernel.lock().unwrap();
            assert_eq!(kernel.taken, vec![libc::SIGUSR1]);
            assert_eq!(kernel.requested, vec![all_blocked, all_blocked]);
            assert_eq!(kernel.blocked, all_blocked);
        }
        assert_eq!(
            wait.held,
            Some(HeldSignal {
                signal: libc::SIGUSR1,
                queue: Some(SignalQueue::Thread),
                kind: HeldKind::Harmless,
            })
        );
        assert!(
            !wait.interrupted().unwrap(),
            "an ignored signal does not end the wait"
        );
        wait.restore(&mut guest, None).await.unwrap();
        assert_eq!(kernel.lock().unwrap().blocked, guest_mask());
    }

    /// A default-ignored signal that stops an injection is held the same way,
    /// and the injection then returns its own result (review finding F2 on
    /// https://github.com/rrnewton/hermit/pull/3361).
    #[tokio::test]
    async fn a_default_ignored_signal_that_stops_an_injection_is_held() {
        let (mut guest, kernel) = stopping_guest(kernel_sigset_bit(libc::SIGWINCH), 0);
        let _proc = scripted_proc(&kernel);
        let mut wait = KernelSignalWait::new(&guest, 0, false, Errno::ERESTARTSYS);

        let result = inject_mask_absorbing(&mut wait, &mut guest, guest_mask()).await;

        assert!(matches!(result, Ok(Ok(0))), "{result:?}");
        assert_eq!(kernel.lock().unwrap().taken, vec![libc::SIGWINCH]);
        assert_eq!(kernel.lock().unwrap().requested.len(), 2);
        assert_eq!(wait.held.map(|held| held.kind), Some(HeldKind::Harmless));
        assert!(!wait.interrupted().unwrap());
    }

    /// A pending signal that would end the wait natively ends it before any
    /// injection, with the restart errno, and stays queued for the guest.
    #[tokio::test]
    async fn a_pending_caught_signal_ends_the_wait_before_the_injection() {
        let usr1 = kernel_sigset_bit(libc::SIGUSR1);
        let (mut guest, kernel) = stopping_guest(usr1, 0);
        kernel.lock().unwrap().caught = usr1;
        let _proc = scripted_proc(&kernel);
        let mut wait = KernelSignalWait::new(&guest, 0, false, Errno::ERESTARTSYS);

        let result = inject_mask_absorbing(&mut wait, &mut guest, guest_mask()).await;

        assert!(
            matches!(result, Err(Error::Errno(Errno::ERESTARTSYS))),
            "{result:?}"
        );
        let kernel = kernel.lock().unwrap();
        assert!(kernel.requested.is_empty(), "nothing is injected");
        assert_eq!(kernel.pending, usr1);
        assert_eq!(wait.held, None);
    }

    /// The backend holds one signal. Once it holds one whose loss would matter,
    /// a `SIGCHLD` here, an injection that a different pending signal would stop
    /// is not made. The wait used to end with `ERESTARTNOINTR`, a transparent
    /// restart; it now ends with a `HeldSignalRefusal`, which its caller turns
    /// into the unsupported-operation refusal (round-10 High 1 on
    /// https://github.com/rrnewton/hermit/pull/3361).
    #[tokio::test]
    async fn a_held_sigchld_is_never_replaced_by_another_stop() {
        let (mut guest, kernel) = stopping_guest(
            kernel_sigset_bit(libc::SIGCHLD) | kernel_sigset_bit(libc::SIGWINCH),
            0,
        );
        let _proc = scripted_proc(&kernel);
        let mut wait = KernelSignalWait::new(&guest, 0, false, Errno::ERESTARTSYS);

        let result = inject_mask_absorbing(&mut wait, &mut guest, guest_mask()).await;

        assert_eq!(
            refusal(result),
            HeldSignalRefusal {
                wait: None,
                held: Some(libc::SIGCHLD),
                replacing: Some(libc::SIGWINCH),
                loss: HeldSignalLoss::Replaced,
                unidentified: None,
                stop_unidentified: None,
            }
        );
        let kernel = kernel.lock().unwrap();
        assert_eq!(kernel.taken, vec![libc::SIGCHLD]);
        assert_eq!(
            kernel.requested.len(),
            1,
            "the second injection is not made"
        );
        assert_eq!(kernel.pending, kernel_sigset_bit(libc::SIGWINCH));
        assert_eq!(wait.held.map(|held| held.kind), Some(HeldKind::Precious));
    }

    /// A wait whose `block` was stopped by a default `SIGCHLD`, which the
    /// backend holds as a signal whose loss matters (`HeldKind::Precious`).
    async fn wait_holding_sigchld(guest: &mut WaitGuest, kernel: &Kernel) -> KernelSignalWait {
        let mut wait = KernelSignalWait::new(&*guest, 0, false, Errno::ERESTARTSYS);
        wait.block(guest, None).await.unwrap();
        assert_eq!(
            wait.held.map(|held| (held.signal, held.kind)),
            Some((libc::SIGCHLD, HeldKind::Precious))
        );
        let kernel = kernel.lock().unwrap();
        assert_eq!(kernel.blocked, blocked_signal_mask() | guest_mask());
        assert_eq!(kernel.held_slot, Some(libc::SIGCHLD));
        wait
    }

    /// A signal that `/proc` never showed, a `SIGSTOP` sent from outside here,
    /// stops the injection that puts the guest's mask back before it runs, and
    /// the next attempt runs. The backend holds one signal, so the `SIGSTOP`
    /// replaced the held `SIGCHLD`, and `restore` used to return success, so
    /// the guest resumed without its `SIGCHLD` (round-11 High F1 on
    /// https://github.com/rrnewton/hermit/pull/3361). The mask is still put
    /// back, and the wait now ends with a `HeldSignalRefusal`.
    #[tokio::test]
    async fn a_stop_of_the_mask_restoration_that_replaces_a_held_sigchld_is_refused() {
        let (mut guest, kernel) = stopping_guest(kernel_sigset_bit(libc::SIGCHLD), 0);
        let _proc = scripted_proc(&kernel);
        let mut wait = wait_holding_sigchld(&mut guest, &kernel).await;
        kernel
            .lock()
            .unwrap()
            .outcomes
            .push_back(MaskOutcome::StoppedBy(libc::SIGSTOP));

        let result = wait.restore(&mut guest, None).await;

        {
            let kernel = kernel.lock().unwrap();
            assert_eq!(kernel.blocked, guest_mask(), "the guest's mask is back");
            assert_eq!(
                kernel.requested[2..],
                [guest_mask(), guest_mask()],
                "one stopped restoration attempt and one that ran"
            );
            assert_eq!(kernel.held_slot, Some(libc::SIGSTOP));
            assert_eq!(kernel.lost, vec![libc::SIGCHLD]);
        }
        let refused = refusal(result);
        assert_eq!(
            refused,
            HeldSignalRefusal {
                wait: None,
                held: Some(libc::SIGCHLD),
                replacing: None,
                loss: HeldSignalLoss::Restoration,
                unidentified: None,
                stop_unidentified: Some(UnidentifiedReason::BackendUnknown),
            }
        );
        let message = refused.to_string();
        assert!(
            message.contains(
                "a signal that could not be identified (the backend can't name its hold) \
                 stopped the injection"
            ),
            "{message}"
        );
    }

    /// The same with a signal that `/proc` shows before the restoration and
    /// that the all-blocked mask leaves unblocked: signal 32, which the C
    /// library reserves and leaves out of the blockable set. The refusal names
    /// it.
    #[tokio::test]
    async fn an_identified_stop_of_the_mask_restoration_that_replaces_a_held_sigchld_is_refused() {
        const RESERVED: i32 = 32;
        assert_eq!(blocked_signal_mask() & kernel_sigset_bit(RESERVED), 0);
        let (mut guest, kernel) = stopping_guest(kernel_sigset_bit(libc::SIGCHLD), 0);
        let _proc = scripted_proc(&kernel);
        let mut wait = wait_holding_sigchld(&mut guest, &kernel).await;
        kernel.lock().unwrap().pending = kernel_sigset_bit(RESERVED);

        let result = wait.restore(&mut guest, None).await;

        {
            let kernel = kernel.lock().unwrap();
            assert_eq!(kernel.blocked, guest_mask(), "the guest's mask is back");
            assert_eq!(kernel.taken, vec![libc::SIGCHLD, RESERVED]);
            assert_eq!(kernel.held_slot, Some(RESERVED));
            assert_eq!(kernel.lost, vec![libc::SIGCHLD]);
        }
        let refused = refusal(result);
        assert_eq!(
            refused,
            HeldSignalRefusal {
                wait: None,
                held: Some(libc::SIGCHLD),
                replacing: Some(RESERVED),
                loss: HeldSignalLoss::Restoration,
                unidentified: None,
                stop_unidentified: None,
            }
        );
        let message = refused.to_string();
        assert!(
            message.starts_with(
                "unsupported: the a blocking wait cannot keep the held signal SIGCHLD: signal 32 \
                 stopped the injection that puts the guest's signal mask back and replaced it"
            ),
            "{message}"
        );
    }

    /// A refusal from the mask restoration replaces the wait's result, whether
    /// that is a value or an errno, unless the wait already ended with a refusal
    /// of its own, which came first. A mask that could not be put back still
    /// ends the run.
    #[test]
    fn a_restoration_refusal_replaces_the_result_unless_the_wait_refused_first() {
        let tool = |refusal: HeldSignalRefusal| Error::Tool(anyhow::Error::new(refusal));
        let restoration = HeldSignalRefusal {
            wait: None,
            held: Some(libc::SIGCHLD),
            replacing: None,
            loss: HeldSignalLoss::Restoration,
            unidentified: None,
            stop_unidentified: Some(UnidentifiedReason::BackendUnknown),
        };
        let replaced = HeldSignalRefusal {
            wait: None,
            held: Some(libc::SIGCHLD),
            replacing: Some(libc::SIGUSR1),
            loss: HeldSignalLoss::Replaced,
            unidentified: None,
            stop_unidentified: None,
        };
        let not_restored = BlockedWaitSignalError::MaskNotRestored {
            pid: Pid::from_raw(1),
            tid: Pid::from_raw(1),
            attempts: 16,
            last_error: Some(Errno::ERESTARTNOINTR),
        };

        assert_eq!(result_after_restore(Ok(()), Ok(3)).unwrap().unwrap(), 3);
        assert_eq!(
            refusal(result_after_restore(Err(tool(restoration)), Ok(3)).unwrap()),
            restoration
        );
        assert_eq!(
            refusal(
                result_after_restore(Err(tool(restoration)), Err(Errno::ERESTARTSYS.into()))
                    .unwrap()
            ),
            restoration
        );
        assert_eq!(
            refusal(result_after_restore(Err(tool(restoration)), Err(tool(replaced))).unwrap()),
            replaced
        );
        assert_eq!(
            diagnostic(result_after_restore(
                Err(Error::Tool(anyhow::Error::new(not_restored))),
                Ok(3)
            )),
            not_restored
        );
    }

    /// A guest whose next `stops` injections are stopped by a signal that
    /// `/proc` never shows, as one that arrives after the read before an
    /// injection and that the backend then holds: nothing leaves a queue, so the
    /// stop cannot be identified.
    fn unidentified_stops_guest(stops: usize) -> (WaitGuest, Kernel) {
        let (guest, kernel) = WaitGuest::live(guest_mask());
        kernel.lock().unwrap().outcomes =
            std::iter::repeat_n(MaskOutcome::StoppedBefore, stops).collect();
        (guest, kernel)
    }

    /// A stop that cannot be identified, such as a default-ignored `SIGCHLD`
    /// that arrives after the read, used to end the wait with `ERESTARTNOHAND`
    /// for a call whose restart code is not a kernel restart code. With no
    /// handler to run, the call then restarted, and a relative `poll` timeout
    /// or a timed polling `FUTEX_WAIT` started again with a fresh deadline
    /// (round-8 High 1 on https://github.com/rrnewton/hermit/pull/3361). The
    /// stop is now held and the injection runs again, so the wait goes on with
    /// its absolute deadline, as the blind retry before this machinery did.
    #[tokio::test]
    async fn a_stop_that_cannot_be_identified_keeps_a_timed_wait_and_its_deadline() {
        for deadline in [true, false] {
            let (mut guest, kernel) = unidentified_stops_guest(1);
            let _proc = scripted_proc(&kernel);
            let mut wait = KernelSignalWait::new(&guest, 0, true, Errno::ERESTARTNOHAND)
                .with_deadline(deadline);

            let result = inject_mask_absorbing(&mut wait, &mut guest, guest_mask()).await;

            assert!(
                matches!(result, Ok(Ok(0))),
                "deadline={deadline}: {result:?}"
            );
            assert_eq!(
                kernel.lock().unwrap().requested.len(),
                2,
                "deadline={deadline}"
            );
            assert_eq!(wait.held, None, "deadline={deadline}");
        }
    }

    /// A wait with a deadline absorbs stops without the bound that ends any
    /// other wait after `MAX_ABSORBED_STOPS`, because a restart would start its
    /// timeout again (round-8 High 1 on
    /// https://github.com/rrnewton/hermit/pull/3361). A wait without one still
    /// ends at the bound, and, while the backend holds only a signal whose loss
    /// does not matter (an ignored `SIGUSR1` sent again and again here), with
    /// `ERESTARTNOINTR`: it is not refused.
    #[tokio::test]
    async fn only_a_wait_without_a_deadline_ends_after_the_absorbed_stop_bound() {
        let stops = 100;
        let usr1 = kernel_sigset_bit(libc::SIGUSR1);
        let (mut guest, kernel) = stopping_guest(usr1, usr1);
        kernel.lock().unwrap().repost_after_take = stops - 1;
        let _proc = scripted_proc(&kernel);
        let mut wait =
            KernelSignalWait::new(&guest, 0, true, Errno::ERESTARTNOHAND).with_deadline(true);
        let result = inject_mask_absorbing(&mut wait, &mut guest, guest_mask()).await;
        assert!(matches!(result, Ok(Ok(0))), "{result:?}");
        assert_eq!(kernel.lock().unwrap().requested.len(), stops + 1);
        assert_eq!(wait.held.map(|held| held.kind), Some(HeldKind::Harmless));

        let (mut guest, kernel) = stopping_guest(usr1, usr1);
        kernel.lock().unwrap().repost_after_take = stops - 1;
        let _proc = scripted_proc(&kernel);
        let mut wait = KernelSignalWait::new(&guest, 0, true, Errno::ERESTARTNOHAND);
        let result = inject_mask_absorbing(&mut wait, &mut guest, guest_mask()).await;
        assert!(
            matches!(result, Err(Error::Errno(Errno::ERESTARTNOINTR))),
            "{result:?}"
        );
        assert_eq!(kernel.lock().unwrap().requested.len(), 65);
    }

    /// At the same bound, a wait without a deadline whose backend holds a
    /// signal whose loss matters (a default `SIGCHLD`, sent again and again)
    /// used to end with `ERESTARTNOINTR` too. It now ends with a
    /// `HeldSignalRefusal` (round-10 High 1 on
    /// https://github.com/rrnewton/hermit/pull/3361).
    #[tokio::test]
    async fn a_wait_that_reaches_the_stop_bound_holding_a_sigchld_is_refused() {
        let (mut guest, kernel) = stopping_guest(kernel_sigset_bit(libc::SIGCHLD), 0);
        kernel.lock().unwrap().repost_after_take = 100;
        let _proc = scripted_proc(&kernel);
        let mut wait = KernelSignalWait::new(&guest, 0, false, Errno::ERESTARTSYS);

        let result = inject_mask_absorbing(&mut wait, &mut guest, guest_mask()).await;

        assert_eq!(
            refusal(result),
            HeldSignalRefusal {
                wait: None,
                held: Some(libc::SIGCHLD),
                replacing: None,
                loss: HeldSignalLoss::StopBound,
                unidentified: None,
                stop_unidentified: None,
            }
        );
        assert_eq!(kernel.lock().unwrap().requested.len(), 65);
    }

    /// At the same bound, a stop that cannot be identified, after stops by a
    /// signal whose loss does not matter (an ignored `SIGUSR1` sent again and
    /// again), used to end a wait without a deadline with `ERESTARTNOINTR`,
    /// which let the backend deliver the unidentified signal, possibly a
    /// `SIGCHLD`, at a moment host timing could set. It now ends with a
    /// `HeldSignalRefusal`; a wait with a deadline, which has no bound, goes on
    /// (round-10 High 1 on https://github.com/rrnewton/hermit/pull/3361).
    #[tokio::test]
    async fn an_unidentified_stop_at_the_stop_bound_is_refused() {
        let usr1 = kernel_sigset_bit(libc::SIGUSR1);
        for deadline in [false, true] {
            let (mut guest, kernel) = stopping_guest(usr1, usr1);
            {
                let mut kernel = kernel.lock().unwrap();
                // 64 identified stops, the bound, then one that `/proc` never
                // shows.
                kernel.repost_after_take = 63;
                kernel.outcomes = VecDeque::from([MaskOutcome::StoppedBefore]);
            }
            let _proc = scripted_proc(&kernel);
            let mut wait = KernelSignalWait::new(&guest, 0, true, Errno::ERESTARTNOHAND)
                .with_deadline(deadline);

            let result = inject_mask_absorbing(&mut wait, &mut guest, guest_mask()).await;

            if deadline {
                assert!(matches!(result, Ok(Ok(0))), "{result:?}");
                assert_eq!(kernel.lock().unwrap().requested.len(), 66);
                assert!(wait.held_unidentified.is_some());
            } else {
                assert_eq!(
                    refusal(result),
                    HeldSignalRefusal {
                        wait: None,
                        held: None,
                        replacing: None,
                        loss: HeldSignalLoss::StopBound,
                        unidentified: Some(UnidentifiedReason::BackendUnknown),
                        stop_unidentified: None,
                    }
                );
                assert_eq!(kernel.lock().unwrap().requested.len(), 65);
            }
            assert_eq!(
                kernel.lock().unwrap().taken.len(),
                64,
                "deadline={deadline}"
            );
        }
    }

    /// A stop-bound refusal whose known held signal replaced an unidentified
    /// one prints that earlier reason. No wait-level case reaches this state
    /// today, because the replacement guard refuses first, so the text is
    /// pinned directly rather than through a scripted kernel that can't
    /// produce it.
    #[test]
    fn the_stop_bound_names_the_unidentified_hold_it_replaced() {
        let error = HeldSignalRefusal {
            wait: None,
            held: Some(libc::SIGUSR1),
            replacing: None,
            loss: HeldSignalLoss::StopBound,
            unidentified: Some(UnidentifiedReason::BackendUnknown),
            stop_unidentified: None,
        };
        assert!(
            error
                .to_string()
                .contains("the backend can't name its hold"),
            "{error}"
        );
    }

    /// A stop that cannot be identified while the backend holds a `SIGCHLD`
    /// replaced the `SIGCHLD` in the backend's one slot. The wait used to go on
    /// and lose it; it now ends with a `HeldSignalRefusal`, with or without a
    /// deadline (round-10 High 1 on https://github.com/rrnewton/hermit/pull/3361).
    #[tokio::test]
    async fn an_unidentified_stop_over_a_held_sigchld_is_refused() {
        for deadline in [true, false] {
            let (mut guest, kernel) = stopping_guest(kernel_sigset_bit(libc::SIGCHLD), 0);
            kernel.lock().unwrap().outcomes = VecDeque::from([MaskOutcome::StoppedBefore]);
            let _proc = scripted_proc(&kernel);
            let mut wait =
                KernelSignalWait::new(&guest, 0, false, Errno::ERESTARTSYS).with_deadline(deadline);

            let result = inject_mask_absorbing(&mut wait, &mut guest, guest_mask()).await;

            assert_eq!(
                refusal(result),
                HeldSignalRefusal {
                    wait: None,
                    held: Some(libc::SIGCHLD),
                    replacing: None,
                    loss: HeldSignalLoss::UnidentifiedStop,
                    unidentified: None,
                    stop_unidentified: Some(UnidentifiedReason::BackendUnknown),
                },
                "deadline={deadline}"
            );
            let kernel = kernel.lock().unwrap();
            assert_eq!(kernel.requested.len(), 2, "deadline={deadline}");
            assert_eq!(kernel.taken, vec![libc::SIGCHLD], "deadline={deadline}");
        }
    }

    /// A second stop that cannot be identified replaced a first one, which may
    /// have been a signal whose loss matters. The wait used to go on; it now
    /// ends with a `HeldSignalRefusal`, with or without a deadline (round-10
    /// High 1 on https://github.com/rrnewton/hermit/pull/3361).
    #[tokio::test]
    async fn a_second_unidentified_stop_is_refused() {
        for deadline in [true, false] {
            let (mut guest, kernel) = unidentified_stops_guest(2);
            let _proc = scripted_proc(&kernel);
            let mut wait = KernelSignalWait::new(&guest, 0, true, Errno::ERESTARTNOHAND)
                .with_deadline(deadline);

            let result = inject_mask_absorbing(&mut wait, &mut guest, guest_mask()).await;

            assert_eq!(
                refusal(result),
                HeldSignalRefusal {
                    wait: None,
                    held: None,
                    replacing: None,
                    loss: HeldSignalLoss::UnidentifiedStop,
                    unidentified: Some(UnidentifiedReason::BackendUnknown),
                    stop_unidentified: Some(UnidentifiedReason::BackendUnknown),
                },
                "deadline={deadline}"
            );
            assert_eq!(
                kernel.lock().unwrap().requested.len(),
                2,
                "deadline={deadline}"
            );
        }
    }

    /// A `SIGCHLD` that arrives after the read before an injection stops it in a
    /// way that cannot be identified, and a second one, pending at the next
    /// read, would stop the injection made again and replace the first in the
    /// backend's one slot. The first may have been a signal whose loss matters,
    /// so the wait is refused before that injection, with or without a
    /// deadline (round-10 High 1 on https://github.com/rrnewton/hermit/pull/3361),
    /// and the backend still holds the first signal. This is the refusal a
    /// flood of external `SIGCHLD` racing a timed futex wait's first injections
    /// met on hermit main ccbe5ae8 (`external_signal_interrupt`'s test of the
    /// flood, now
    /// `ptrace_timed_futex_wait_and_poll_keep_their_deadline_after_a_sigchld_flood`,
    /// which sends its flood before the wait starts).
    #[tokio::test]
    async fn a_sigchld_after_an_unidentified_stop_is_refused_before_it_replaces_it() {
        let chld = kernel_sigset_bit(libc::SIGCHLD);
        for deadline in [true, false] {
            let (mut guest, kernel) = stopping_guest(0, 0);
            {
                let mut kernel = kernel.lock().unwrap();
                // Pending only after the first read: the injection's stop is not
                // identified. Sent once more, so it is pending again at the read
                // before the injection made again.
                kernel.pending_repost = chld;
                kernel.repost_after_take = 1;
            }
            let _proc = scripted_proc(&kernel);
            let mut wait = KernelSignalWait::new(&guest, 0, true, Errno::ERESTARTNOHAND)
                .with_deadline(deadline);

            let result = inject_mask_absorbing(&mut wait, &mut guest, guest_mask()).await;

            let refused = refusal(result);
            assert_eq!(
                refused,
                HeldSignalRefusal {
                    wait: None,
                    held: None,
                    replacing: Some(libc::SIGCHLD),
                    loss: HeldSignalLoss::Replaced,
                    unidentified: Some(UnidentifiedReason::BackendUnknown),
                    stop_unidentified: None,
                },
                "deadline={deadline}"
            );
            let message = HeldSignalRefusal {
                wait: Some(Sysno::futex),
                ..refused
            }
            .to_string();
            assert!(
                message.starts_with(
                    "unsupported: the futex wait cannot keep a held signal that could not be \
                     identified (the backend can't name its hold): the pending SIGCHLD would stop the next injection and replace it"
                ),
                "deadline={deadline}: {message}"
            );
            assert!(wait.held_unidentified.is_some(), "deadline={deadline}");
            let kernel = kernel.lock().unwrap();
            assert_eq!(
                kernel.requested.len(),
                1,
                "deadline={deadline}: the second injection is not made"
            );
            assert_eq!(kernel.taken, vec![libc::SIGCHLD], "deadline={deadline}");
            assert_eq!(kernel.held_slot, Some(libc::SIGCHLD), "deadline={deadline}");
            assert!(kernel.lost.is_empty(), "deadline={deadline}");
            assert_eq!(kernel.pending, chld, "deadline={deadline}");
        }
    }

    /// A stop by the backend's own preemption signal, arriving after the read
    /// before an injection, is named by the backend itself
    /// (`Guest::injection_held_signal`) and kept as harmless, so a real signal
    /// pending at the next read does not refuse the wait. Without that record
    /// the stop stayed unidentified and precious forever, and a long terminal
    /// poll that collected one refused when the resize's `SIGWINCH` arrived.
    /// A backend that cannot name its hold keeps the old refusal, which the
    /// test above pins.
    #[tokio::test]
    async fn a_backend_named_preemption_stop_does_not_refuse_the_next_signal() {
        let winch = kernel_sigset_bit(libc::SIGWINCH);
        let (mut guest, kernel) = WaitGuest::live(guest_mask());
        {
            let mut kernel = kernel.lock().unwrap();
            kernel.reports_held = true;
            kernel.backend_own = kernel_sigset_bit(reverie::PERF_EVENT_SIGNAL as i32);
            kernel.stops_for_pending = true;
            kernel.caught = winch;
            kernel.outcomes = VecDeque::from([
                MaskOutcome::StoppedBy(reverie::PERF_EVENT_SIGNAL as i32),
                MaskOutcome::StoppedBy(libc::SIGWINCH),
            ]);
            // Pending only after the first read, as a resize during the wait is.
        }
        let _proc = scripted_proc(&kernel);
        let mut wait =
            KernelSignalWait::new(&guest, 0, true, Errno::ERESTARTNOHAND).with_deadline(true);
        wait.hold_until_return(winch);

        let result = inject_mask_absorbing(&mut wait, &mut guest, guest_mask()).await;

        assert!(matches!(result, Ok(Ok(0))), "{result:?}");
        assert!(wait.held_unidentified.is_none());
        assert_eq!(
            wait.held.map(|held| (held.signal, held.queue, held.kind)),
            Some((libc::SIGWINCH, None, HeldKind::Precious)),
            "the resize took the slot from the backend's own stop"
        );
        assert_eq!(
            kernel.lock().unwrap().lost,
            vec![reverie::PERF_EVENT_SIGNAL as i32]
        );
        assert_eq!(kernel.lock().unwrap().held_slot, Some(libc::SIGWINCH));
    }

    /// Two stops that can't be identified, for different reasons. The refusal
    /// names each one's own, so neither can stand in for the other.
    #[tokio::test]
    async fn two_unidentified_stops_each_keep_their_own_reason() {
        let (mut guest, kernel) = unidentified_stops_guest(1);
        let _proc = scripted_proc(&kernel);
        let mut wait =
            KernelSignalWait::new(&guest, 0, true, Errno::ERESTARTNOHAND).with_deadline(true);
        let first = inject_mask_absorbing(&mut wait, &mut guest, guest_mask()).await;
        assert!(matches!(first, Ok(Ok(0))), "{first:?}");
        {
            let mut kernel = kernel.lock().unwrap();
            kernel.reports_held = true;
            kernel.outcomes = VecDeque::from([MaskOutcome::StoppedBefore]);
        }

        let result = inject_mask_absorbing(&mut wait, &mut guest, guest_mask()).await;

        let error = refusal(result);
        assert_eq!(
            (error.unidentified, error.stop_unidentified),
            (
                Some(UnidentifiedReason::BackendUnknown),
                Some(UnidentifiedReason::BackendHoldsNothing)
            )
        );
        assert!(
            error.to_string().contains(
                "(the backend can't name its hold): a signal stop that cannot be identified \
                 (the backend reports no hold)"
            ),
            "{error}"
        );
    }

    /// A tracking backend, as ptrace is, still holds the `SIGCHLD` of an earlier
    /// stop, unchanged, after a stop it took no signal for. The refusal that
    /// follows names that arm in the text a human reads.
    #[tokio::test]
    async fn a_tracking_backend_whose_hold_did_not_change_names_it_in_the_refusal() {
        let (mut guest, kernel) = stopping_guest(kernel_sigset_bit(libc::SIGCHLD), 0);
        {
            let mut kernel = kernel.lock().unwrap();
            kernel.reports_held = true;
            kernel.outcomes = VecDeque::from([MaskOutcome::StoppedBefore]);
        }
        let _proc = scripted_proc(&kernel);
        let mut wait =
            KernelSignalWait::new(&guest, 0, false, Errno::ERESTARTSYS).with_deadline(true);
        let result = inject_mask_absorbing(&mut wait, &mut guest, guest_mask()).await;
        let error = refusal(result);
        assert_eq!(
            error.stop_unidentified,
            Some(UnidentifiedReason::GenerationUnchanged)
        );
        assert!(
            error
                .to_string()
                .contains("the backend's hold didn't change"),
            "{error}"
        );
    }

    /// A backend-named late stop over a precious hold refuses in the probe
    /// path, in both verdicts: naming the stop must not move it out of the arm
    /// that refused it when it was anonymous.
    #[tokio::test]
    async fn a_backend_named_late_stop_over_a_precious_hold_is_refused() {
        for late in [libc::SIGWINCH, libc::SIGUSR1] {
            let (mut guest, kernel) = WaitGuest::live(guest_mask());
            {
                let mut kernel = kernel.lock().unwrap();
                kernel.reports_held = true;
                kernel.caught = kernel_sigset_bit(libc::SIGCHLD) | kernel_sigset_bit(late);
                kernel.outcomes = VecDeque::from([
                    MaskOutcome::StoppedBy(libc::SIGCHLD),
                    MaskOutcome::StoppedBy(late),
                ]);
            }
            let _proc = scripted_proc(&kernel);
            let mut wait =
                KernelSignalWait::new(&guest, 0, true, Errno::ERESTARTNOHAND).with_deadline(true);
            wait.hold_until_return(
                kernel_sigset_bit(libc::SIGCHLD) | kernel_sigset_bit(libc::SIGWINCH),
            );
            let result = inject_mask_absorbing(&mut wait, &mut guest, guest_mask()).await;
            let error = refusal(result);
            assert_eq!(
                (error.held, error.replacing),
                (Some(libc::SIGCHLD), Some(late)),
                "late={late}"
            );
            assert_eq!(
                kernel.lock().unwrap().lost,
                vec![libc::SIGCHLD],
                "late={late}"
            );
        }
    }

    /// A second stop by the backend's own signal differs from the first by its
    /// generation, so it doesn't degrade to unidentified and refuse the next
    /// real signal.
    #[tokio::test]
    async fn a_second_backend_stop_is_named_by_its_generation() {
        let perf = reverie::PERF_EVENT_SIGNAL as i32;
        let (mut guest, kernel) = WaitGuest::live(guest_mask());
        {
            let mut kernel = kernel.lock().unwrap();
            kernel.reports_held = true;
            kernel.backend_own = kernel_sigset_bit(perf);
            kernel.caught = kernel_sigset_bit(libc::SIGWINCH);
            kernel.outcomes = VecDeque::from([
                MaskOutcome::StoppedBy(perf),
                MaskOutcome::StoppedBy(perf),
                MaskOutcome::StoppedBy(libc::SIGWINCH),
            ]);
        }
        let _proc = scripted_proc(&kernel);
        let mut wait =
            KernelSignalWait::new(&guest, 0, true, Errno::ERESTARTNOHAND).with_deadline(true);
        wait.hold_until_return(kernel_sigset_bit(libc::SIGWINCH));
        let result = inject_mask_absorbing(&mut wait, &mut guest, guest_mask()).await;
        assert!(matches!(result, Ok(Ok(0))), "{result:?}");
        assert!(wait.held_unidentified.is_none());
        assert_eq!(kernel.lock().unwrap().held_slot, Some(libc::SIGWINCH));
    }

    /// The timer number without the backend's proof stays precious, as a guest
    /// `kill` of it must: the next real signal refuses rather than drop it.
    #[tokio::test]
    async fn an_unproven_timer_number_stays_precious() {
        let perf = reverie::PERF_EVENT_SIGNAL as i32;
        let (mut guest, kernel) = WaitGuest::live(guest_mask());
        {
            let mut kernel = kernel.lock().unwrap();
            kernel.reports_held = true;
            kernel.caught = kernel_sigset_bit(libc::SIGWINCH);
            kernel.outcomes = VecDeque::from([
                MaskOutcome::StoppedBy(perf),
                MaskOutcome::StoppedBy(libc::SIGWINCH),
            ]);
        }
        let _proc = scripted_proc(&kernel);
        let mut wait =
            KernelSignalWait::new(&guest, 0, true, Errno::ERESTARTNOHAND).with_deadline(true);
        wait.hold_until_return(kernel_sigset_bit(libc::SIGWINCH));
        let result = inject_mask_absorbing(&mut wait, &mut guest, guest_mask()).await;
        let error = refusal(result);
        assert_eq!(
            (error.held, error.replacing),
            (Some(perf), Some(libc::SIGWINCH))
        );
        assert_eq!(kernel.lock().unwrap().lost, vec![perf]);
    }

    /// The cross-check withholds identification where the sources disagree,
    /// where a second signal left a queue, where the mask changed, and where
    /// a tracking backend's hold didn't change at all.
    #[test]
    fn identified_stop_cross_checks_the_backend_against_proc() {
        let held = |number, generation| {
            reverie::HeldInjectionSignal::new(number, generation, None, false).map_or(
                reverie::InjectionHeldSignal::Unknown,
                reverie::InjectionHeldSignal::Held,
            )
        };
        let state = |thread, shared, blocked| KernelSignalState {
            pending: thread | shared,
            thread_pending: thread,
            shared_pending: shared,
            blocked,
            ..Default::default()
        };
        let winch = kernel_sigset_bit(libc::SIGWINCH);
        let chld = kernel_sigset_bit(libc::SIGCHLD);
        // Proc names SIGWINCH, the backend holds SIGCHLD: disagreement.
        assert!(
            identified_stop(
                &state(winch, 0, 0),
                &state(0, 0, 0),
                reverie::InjectionHeldSignal::None,
                held(libc::SIGCHLD, 1)
            ) == Err(UnidentifiedReason::ProcDisagreesWithBackend)
        );
        // A second signal left a queue beside the held one.
        assert!(
            identified_stop(
                &state(winch | chld, 0, 0),
                &state(0, 0, 0),
                reverie::InjectionHeldSignal::None,
                held(libc::SIGWINCH, 1)
            ) == Err(UnidentifiedReason::SecondSignalDeparted)
        );
        // The mask changed around the stop.
        assert!(
            identified_stop(
                &state(0, 0, 0),
                &state(0, 0, winch),
                reverie::InjectionHeldSignal::None,
                held(libc::SIGWINCH, 1)
            ) == Err(UnidentifiedReason::MaskOrDispositionsChanged)
        );
        // A tracking backend whose hold didn't change took no signal.
        assert!(
            identified_stop(
                &state(winch, 0, 0),
                &state(0, 0, 0),
                held(libc::SIGWINCH, 1),
                held(libc::SIGWINCH, 1)
            ) == Err(UnidentifiedReason::GenerationUnchanged)
        );
        // A hold that was there before the injection and isn't after it.
        assert!(
            identified_stop(
                &state(0, 0, 0),
                &state(0, 0, 0),
                held(libc::SIGWINCH, 1),
                reverie::InjectionHeldSignal::None
            ) == Err(UnidentifiedReason::HoldVanished)
        );
        // A changed mask is named before a disagreement.
        assert!(
            identified_stop(
                &state(chld, 0, 0),
                &state(0, 0, winch),
                reverie::InjectionHeldSignal::None,
                held(libc::SIGWINCH, 1)
            ) == Err(UnidentifiedReason::MaskOrDispositionsChanged)
        );
        // A backend that holds nothing, and one that can't name its hold.
        assert!(
            identified_stop(
                &state(winch, 0, 0),
                &state(0, 0, 0),
                reverie::InjectionHeldSignal::None,
                reverie::InjectionHeldSignal::None
            ) == Err(UnidentifiedReason::BackendHoldsNothing)
        );
        assert!(
            identified_stop(
                &state(0, 0, 0),
                &state(0, 0, 0),
                reverie::InjectionHeldSignal::Unknown,
                reverie::InjectionHeldSignal::Unknown
            ) == Err(UnidentifiedReason::BackendUnknown)
        );
        // Agreement supplies the queue.
        let stop = identified_stop(
            &state(winch, 0, 0),
            &state(0, 0, 0),
            reverie::InjectionHeldSignal::None,
            held(libc::SIGWINCH, 1),
        )
        .expect("agreed stop");
        assert_eq!(
            (stop.signal, stop.queue),
            (libc::SIGWINCH, Some(SignalQueue::Thread))
        );
    }

    /// A masked ppoll whose temporary mask blocks a pending private signal
    /// refuses at every ending that resumes the guest, however that ending
    /// arrived, and keeps every ending the kernel provably owned. Each case
    /// drives `wait_on_masked_ppoll_probe` through the fake kernel, so the
    /// caller's signal-ending set, its own-mask capture, its re-read and its
    /// pass-through for a ready descriptor and a timeout all run; deleting
    /// the check in `io.rs` turns this red.
    ///
    /// The guest state at the centre is one state -- a child's `SIGCHLD`,
    /// admitted by both masks, beside a private `SIGUSR2` only the temporary
    /// mask blocks -- and host timing used to choose among a held stop this
    /// wait could identify (which completed, with the `SIGUSR2` handler
    /// nested inside the `SIGCHLD` handler), one it couldn't (which refused),
    /// and the kernel ending the probe itself.
    #[tokio::test]
    async fn a_masked_ppoll_keeps_a_blocked_signal_only_where_the_kernel_owned_the_ending() {
        use std::os::fd::AsRawFd;

        let chld = kernel_sigset_bit(libc::SIGCHLD);
        let usr2 = kernel_sigset_bit(libc::SIGUSR2);
        let winch = kernel_sigset_bit(libc::SIGWINCH);
        let trap = kernel_sigset_bit(libc::SIGTRAP);
        let stkflt = kernel_sigset_bit(reverie::PERF_EVENT_SIGNAL as i32);
        let usr1 = kernel_sigset_bit(libc::SIGUSR1);
        let timed = Some(LogicalTime::from_nanos(2_000_000_000));

        struct Case {
            name: &'static str,
            own: KernelSigset,
            temporary: KernelSigset,
            pending: KernelSigset,
            caught: KernelSigset,
            deadline: Option<LogicalTime>,
            permissive: bool,
            read_failure_after: Option<(usize, Errno)>,
            backend_own: KernelSigset,
            reports_held: bool,
            outcomes: Vec<PpollOutcome>,
            refused: bool,
            errno: Option<Errno>,
            value: Option<i64>,
        }
        let base = |name| Case {
            name,
            own: 0,
            temporary: usr2,
            pending: chld | usr2,
            caught: chld | usr2,
            deadline: timed,
            permissive: false,
            read_failure_after: None,
            backend_own: 0,
            reports_held: true,
            outcomes: Vec::new(),
            refused: true,
            errno: None,
            value: None,
        };
        let stopped = |signal, co_departed| PpollOutcome::Stopped {
            signal,
            co_departed,
        };
        let cases = vec![
            Case {
                outcomes: vec![stopped(libc::SIGCHLD, 0)],
                ..base("identified held stop")
            },
            Case {
                pending: chld | usr2 | trap,
                outcomes: vec![stopped(libc::SIGCHLD, trap)],
                ..base("unidentified stop, a second signal left a queue")
            },
            Case {
                outcomes: vec![PpollOutcome::KernelEnded],
                ..base("kernel-ended probe, both masks admit the SIGCHLD")
            },
            Case {
                pending: usr2,
                outcomes: vec![PpollOutcome::WouldBlock { arrives: chld }],
                ..base("SIGCHLD arrived between the probe and the turn's check")
            },
            Case {
                outcomes: vec![PpollOutcome::Ready],
                refused: false,
                value: Some(1),
                ..base("ready descriptor beside the same pending set")
            },
            Case {
                pending: usr2,
                deadline: Some(LogicalTime::from_nanos(500_000_000)),
                outcomes: vec![PpollOutcome::WouldBlock { arrives: 0 }],
                refused: false,
                value: Some(0),
                ..base("timeout with the blocked signal pending")
            },
            Case {
                pending: usr2 | stkflt,
                caught: usr2 | stkflt,
                deadline: None,
                outcomes: vec![stopped(reverie::PERF_EVENT_SIGNAL as i32, 0)],
                ..base("infinite wait, a guest-sent timer number restarts it")
            },
            Case {
                own: winch,
                pending: winch | usr2,
                caught: usr2,
                outcomes: vec![PpollOutcome::KernelEnded],
                refused: false,
                errno: Some(Errno::ERESTARTNOHAND),
                ..base("ignored signal the kernel ended the probe for")
            },
            Case {
                own: chld,
                outcomes: vec![PpollOutcome::KernelEnded],
                refused: false,
                errno: Some(Errno::ERESTARTNOHAND),
                ..base("signal only the temporary mask lets in")
            },
            Case {
                own: chld,
                pending: usr2 | winch,
                caught: chld | usr2,
                outcomes: vec![
                    stopped(libc::SIGWINCH, 0),
                    PpollOutcome::WouldBlock { arrives: chld },
                ],
                ..base("held harmless signal, then a late own-blocked SIGCHLD")
            },
            Case {
                temporary: 0,
                pending: chld,
                permissive: true,
                outcomes: vec![PpollOutcome::KernelEnded],
                refused: false,
                errno: Some(Errno::ERESTARTNOINTR),
                ..base("empty temporary mask keeps the older refusal and its restart")
            },
            Case {
                permissive: true,
                outcomes: vec![stopped(libc::SIGCHLD, 0)],
                refused: false,
                errno: Some(Errno::ERESTARTNOHAND),
                ..base("opt-in ends the call, because ppoll never restarts")
            },
            Case {
                outcomes: vec![PpollOutcome::KernelEndedHolding(libc::SIGCHLD)],
                ..base("single-stepped probe, the backend holds the ending SIGCHLD")
            },
            Case {
                own: chld,
                outcomes: vec![PpollOutcome::KernelEndedHolding(libc::SIGCHLD)],
                refused: false,
                errno: Some(Errno::ERESTARTNOHAND),
                ..base("single-stepped probe, only the temporary mask lets it in")
            },
            Case {
                own: winch,
                pending: winch | usr2,
                caught: usr2,
                outcomes: vec![PpollOutcome::KernelEndedHolding(libc::SIGWINCH)],
                refused: false,
                errno: Some(Errno::ERESTARTNOHAND),
                ..base("single-stepped probe, the backend holds an ignored signal")
            },
            Case {
                pending: usr2,
                deadline: Some(LogicalTime::from_nanos(500_000_000)),
                outcomes: vec![PpollOutcome::WouldBlockHolding(libc::SIGCHLD)],
                ..base("would-block probe took the SIGCHLD, deadline already passed")
            },
            Case {
                pending: usr2,
                deadline: None,
                outcomes: vec![PpollOutcome::WouldBlockHolding(libc::SIGCHLD)],
                ..base("infinite wait, would-block probe took the SIGCHLD")
            },
            Case {
                pending: chld | usr2 | trap,
                permissive: true,
                outcomes: vec![stopped(libc::SIGCHLD, trap)],
                refused: false,
                errno: Some(Errno::ERESTARTNOHAND),
                ..base("opt-in names the masked delivery, not the older refusal")
            },
            // Nothing is temporary-blocked in the replacement cases, so the
            // masked decision can't mask a lost precious hold.
            Case {
                own: chld,
                temporary: 0,
                pending: usr1 | chld,
                caught: usr1 | chld,
                outcomes: vec![
                    stopped(libc::SIGUSR1, 0),
                    PpollOutcome::KernelEndedHolding(libc::SIGCHLD),
                ],
                ..base("kernel-ended probe replaced a precious hold, empty mask")
            },
            Case {
                own: chld,
                temporary: 0,
                pending: usr1 | chld,
                caught: usr1 | chld,
                permissive: true,
                outcomes: vec![
                    stopped(libc::SIGUSR1, 0),
                    PpollOutcome::KernelEndedHolding(libc::SIGCHLD),
                ],
                refused: false,
                errno: Some(Errno::ERESTARTNOINTR),
                ..base("opt-in restarts a replacement, which isn't a masked delivery")
            },
            Case {
                own: chld,
                temporary: 0,
                pending: usr1 | chld,
                caught: usr1 | chld,
                outcomes: vec![
                    stopped(libc::SIGUSR1, 0),
                    PpollOutcome::ReadyHolding(libc::SIGCHLD),
                ],
                ..base("ready probe replaced a precious hold, empty mask")
            },
            Case {
                own: chld,
                temporary: 0,
                pending: usr1 | chld,
                caught: usr1 | chld,
                outcomes: vec![
                    stopped(libc::SIGUSR1, 0),
                    PpollOutcome::ErrorHolding(Errno::EBADF, libc::SIGCHLD),
                ],
                ..base("error probe replaced a precious hold, empty mask")
            },
            Case {
                own: chld,
                temporary: 0,
                pending: usr1,
                caught: usr1,
                backend_own: stkflt,
                outcomes: vec![
                    stopped(libc::SIGUSR1, 0),
                    PpollOutcome::WouldBlockHolding(reverie::PERF_EVENT_SIGNAL as i32),
                ],
                ..base("backend notification replaced a precious hold")
            },
            Case {
                temporary: 0,
                pending: chld,
                caught: chld,
                outcomes: vec![PpollOutcome::ReadyHolding(libc::SIGCHLD)],
                refused: false,
                value: Some(1),
                ..base("ready probe took a signal, nothing was held")
            },
            Case {
                temporary: 0,
                pending: chld,
                caught: chld,
                outcomes: vec![PpollOutcome::ErrorHolding(Errno::EBADF, libc::SIGCHLD)],
                refused: false,
                errno: Some(Errno::EBADF),
                ..base("error probe took a signal, nothing was held")
            },
            // The unknown flag is the only clause that can refuse either of
            // these: the first took the ending signal off every queue, and
            // the second differs from the lets-in case above in reports_held
            // alone.
            Case {
                reports_held: false,
                outcomes: vec![PpollOutcome::KernelEndedHolding(libc::SIGCHLD)],
                ..base("kernel-ended probe took a signal no backend record names")
            },
            Case {
                own: chld,
                reports_held: false,
                outcomes: vec![PpollOutcome::KernelEnded],
                ..base("lets-in ending on a backend that can't name its hold")
            },
            Case {
                own: chld,
                temporary: 0,
                pending: winch | chld,
                caught: chld,
                backend_own: stkflt,
                outcomes: vec![
                    stopped(libc::SIGWINCH, 0),
                    PpollOutcome::WouldBlockHolding(reverie::PERF_EVENT_SIGNAL as i32),
                    PpollOutcome::ReadyHolding(libc::SIGCHLD),
                ],
                refused: false,
                value: Some(1),
                ..base("backend notification clears a harmless hold")
            },
            Case {
                read_failure_after: Some((3, Errno::EIO)),
                outcomes: vec![stopped(libc::SIGCHLD, 0)],
                ..base("unreadable state at the ending fails closed")
            },
        ];

        for case in cases {
            // A live thread, so an unreadable state isn't read as a thread
            // that's gone.
            let (mut guest, kernel) = WaitGuest::live(case.own);
            guest.config.sequentialize_threads = true;
            guest.config.backend.kernel_signal_targets_are_predictable = false;
            guest.config.panic_on_unsupported_syscalls = !case.permissive;
            guest.config.exit_on_unsupported_syscall = true;
            guest.config.shutdown_on_unsupported_syscall = false;
            guest.thread.dettid = DetTid::from_raw(guest.tid.as_raw());
            guest.thread.detpid = Some(DetPid::from_raw(guest.pid.as_raw()));
            guest.proof_script = Some(Arc::new(Mutex::new(ProofScript::default())));
            let _proc = scripted_proc(&kernel);
            {
                let mut kernel = kernel.lock().unwrap();
                kernel.pending = case.pending;
                kernel.shared = case.pending & chld;
                kernel.caught = case.caught;
                kernel.reports_held = case.reports_held;
                kernel.backend_own = case.backend_own;
                kernel.read_failure_after = case.read_failure_after;
                kernel.ppoll_outcomes = case.outcomes.into();
            }
            let (reader, _writer) = nix::unistd::pipe2(nix::fcntl::OFlag::O_NONBLOCK).unwrap();
            let fd = reader.as_raw_fd();
            guest
                .thread
                .add_fd(fd, nix::fcntl::OFlag::O_RDONLY, FdType::Pipe, None)
                .unwrap();
            guest
                .thread
                .with_detfd(fd, |entry| entry.set_physically_nonblocking())
                .unwrap();
            let mut operands = [libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            }];
            let zero_timeout = reverie::syscalls::Timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            let tool = Detcore {
                detpid: guest.thread.detpid.unwrap(),
                cfg: guest.config.clone(),
                record_or_replay: crate::record_or_replay::NoopTool,
            };
            let result = tool
                .masked_ppoll_probe_for_test(
                    &mut guest,
                    syscalls::Ppoll::new()
                        .with_fds(AddrMut::from_raw(operands.as_mut_ptr() as usize))
                        .with_nfds(1)
                        .with_timeout(AddrMut::from_raw(&zero_timeout as *const _ as usize))
                        .with_sigmask(Addr::from_raw(&case.temporary as *const _ as usize))
                        .with_sigsetsize(KERNEL_SIGSET_SIZE),
                    &case.temporary as *const _ as usize,
                    case.deadline,
                )
                .await;
            if case.refused {
                assert!(
                    matches!(&result, Err(Error::Tool(_))),
                    "{}: expected a named refusal, got {result:?}",
                    case.name
                );
            } else if let Some(errno) = case.errno {
                assert!(
                    matches!(&result, Err(Error::Errno(actual)) if *actual == errno),
                    "{}: expected {errno:?}, got {result:?}",
                    case.name
                );
            } else {
                assert_eq!(result.unwrap(), case.value.unwrap(), "{}", case.name);
            }
        }
    }

    /// A hold an injection outside the wait left in the slot is adopted, so a
    /// pending signal can't replace it silently.
    #[tokio::test]
    async fn an_unaccounted_hold_is_adopted_before_the_guard() {
        let (mut guest, kernel) = stopping_guest(kernel_sigset_bit(libc::SIGWINCH), 0);
        {
            let mut kernel = kernel.lock().unwrap();
            kernel.reports_held = true;
            kernel.caught = kernel_sigset_bit(libc::SIGWINCH);
            kernel.hold(libc::SIGCHLD);
        }
        let _proc = scripted_proc(&kernel);
        let mut wait =
            KernelSignalWait::new(&guest, 0, true, Errno::ERESTARTNOHAND).with_deadline(true);
        wait.hold_until_return(kernel_sigset_bit(libc::SIGWINCH));
        let result = inject_mask_absorbing(&mut wait, &mut guest, guest_mask()).await;
        let error = refusal(result);
        assert_eq!(
            (error.held, error.replacing),
            (Some(libc::SIGCHLD), Some(libc::SIGWINCH))
        );
        assert!(kernel.lock().unwrap().lost.is_empty());
        assert_eq!(kernel.lock().unwrap().held_slot, Some(libc::SIGCHLD));
    }

    /// In a wait with a deadline, a held `SIGCHLD` that would not end the wait
    /// is not dropped when another pending signal would stop the next
    /// injection. The injection used to be made, and the stop replaced the held
    /// signal, as the blind retry allowed (round-8 High 1 on
    /// https://github.com/rrnewton/hermit/pull/3361); a restart would start the
    /// timeout again. The wait now ends with a `HeldSignalRefusal` before the
    /// injection (round-10 High 1 on the same pull request).
    #[tokio::test]
    async fn a_timed_wait_refuses_to_let_another_stop_replace_a_held_sigchld() {
        let (mut guest, kernel) = stopping_guest(
            kernel_sigset_bit(libc::SIGCHLD) | kernel_sigset_bit(libc::SIGWINCH),
            0,
        );
        let _proc = scripted_proc(&kernel);
        let mut wait =
            KernelSignalWait::new(&guest, 0, false, Errno::ERESTARTNOHAND).with_deadline(true);

        let result = inject_mask_absorbing(&mut wait, &mut guest, guest_mask()).await;

        assert_eq!(
            refusal(result),
            HeldSignalRefusal {
                wait: None,
                held: Some(libc::SIGCHLD),
                replacing: Some(libc::SIGWINCH),
                loss: HeldSignalLoss::Replaced,
                unidentified: None,
                stop_unidentified: None,
            }
        );
        let kernel = kernel.lock().unwrap();
        assert_eq!(kernel.taken, vec![libc::SIGCHLD]);
        assert_eq!(
            kernel.requested.len(),
            1,
            "the second injection is not made"
        );
        assert_eq!(kernel.pending, kernel_sigset_bit(libc::SIGWINCH));
    }

    /// In a wait with a deadline, a held signal that would end the wait natively
    /// ends it with the restart errno before another stop can replace it, as
    /// Linux ends the wait for that signal.
    #[tokio::test]
    async fn a_timed_wait_ends_for_a_held_signal_that_would_end_it() {
        let usr1 = kernel_sigset_bit(libc::SIGUSR1);
        let (mut guest, kernel) = stopping_guest(usr1 | kernel_sigset_bit(libc::SIGWINCH), 0);
        let _proc = scripted_proc(&kernel);
        let mut wait =
            KernelSignalWait::new(&guest, 0, false, Errno::ERESTARTNOHAND).with_deadline(true);
        wait.held = Some(HeldSignal {
            signal: libc::SIGUSR1,
            queue: Some(SignalQueue::Thread),
            kind: HeldKind::Precious,
        });
        kernel.lock().unwrap().pending = kernel_sigset_bit(libc::SIGWINCH);
        kernel.lock().unwrap().caught = usr1;

        let result = inject_mask_absorbing(&mut wait, &mut guest, guest_mask()).await;

        assert!(
            matches!(result, Err(Error::Errno(Errno::ERESTARTNOHAND))),
            "{result:?}"
        );
        assert!(
            kernel.lock().unwrap().requested.is_empty(),
            "nothing is injected"
        );
    }

    /// In a wait without a deadline, a held signal that would end the wait
    /// natively also ends it with the restart errno before another stop can
    /// replace it, as Linux ends the wait for that signal. It used to end with
    /// `ERESTARTNOINTR`, which restarted the call after the handler ran
    /// (round-10 High 1 on https://github.com/rrnewton/hermit/pull/3361).
    #[tokio::test]
    async fn a_wait_without_a_deadline_ends_for_a_held_signal_that_would_end_it() {
        let usr1 = kernel_sigset_bit(libc::SIGUSR1);
        let (mut guest, kernel) = stopping_guest(kernel_sigset_bit(libc::SIGWINCH), 0);
        kernel.lock().unwrap().caught = usr1;
        let _proc = scripted_proc(&kernel);
        let mut wait = KernelSignalWait::new(&guest, 0, false, Errno::ERESTARTSYS);
        wait.held = Some(HeldSignal {
            signal: libc::SIGUSR1,
            queue: Some(SignalQueue::Thread),
            kind: HeldKind::Precious,
        });

        let result = inject_mask_absorbing(&mut wait, &mut guest, guest_mask()).await;

        assert!(
            matches!(result, Err(Error::Errno(Errno::ERESTARTSYS))),
            "{result:?}"
        );
        assert!(
            kernel.lock().unwrap().requested.is_empty(),
            "nothing is injected"
        );
    }

    /// A signal that a wait without a deadline consumes and that stops an
    /// injection is delivered rather than returned. One whose loss does not
    /// matter still ends the wait with `ERESTARTNOINTR`, and is not refused;
    /// a `SIGCHLD`, which the wait holds until the call returns, used to end it
    /// the same way and now ends it with a `HeldSignalRefusal` (round-10 High 1
    /// on https://github.com/rrnewton/hermit/pull/3361).
    #[tokio::test]
    async fn a_consumed_sigchld_that_stops_an_injection_is_refused() {
        let usr1 = kernel_sigset_bit(libc::SIGUSR1);
        let (mut guest, kernel) = stopping_guest(usr1, 0);
        let _proc = scripted_proc(&kernel);
        let mut wait = KernelSignalWait::new(&guest, usr1, false, Errno::ERESTARTSYS);
        let result = inject_mask_absorbing(&mut wait, &mut guest, guest_mask()).await;
        assert!(
            matches!(result, Err(Error::Errno(Errno::ERESTARTNOINTR))),
            "{result:?}"
        );
        assert_eq!(kernel.lock().unwrap().taken, vec![libc::SIGUSR1]);
        drop(_proc);

        let chld = kernel_sigset_bit(libc::SIGCHLD);
        let (mut guest, kernel) = stopping_guest(chld, 0);
        let _proc = scripted_proc(&kernel);
        let mut wait = KernelSignalWait::new(&guest, chld, false, Errno::ERESTARTSYS);
        let result = inject_mask_absorbing(&mut wait, &mut guest, guest_mask()).await;
        assert_eq!(
            refusal(result),
            HeldSignalRefusal {
                wait: None,
                held: None,
                replacing: Some(libc::SIGCHLD),
                loss: HeldSignalLoss::Consumed,
                unidentified: None,
                stop_unidentified: None,
            }
        );
        assert_eq!(kernel.lock().unwrap().taken, vec![libc::SIGCHLD]);
    }

    /// A stop by a signal outside every class above, such as the backend's own
    /// preemption signal, still ends a wait without a deadline with
    /// `ERESTARTNOINTR`: the backend holds nothing whose loss matters, so it is
    /// not refused.
    #[tokio::test]
    async fn a_stop_by_the_preemption_signal_still_restarts_a_wait_without_a_deadline() {
        let signal = reverie::PERF_EVENT_SIGNAL as i32;
        let (mut guest, kernel) = stopping_guest(kernel_sigset_bit(signal), 0);
        let _proc = scripted_proc(&kernel);
        let mut wait = KernelSignalWait::new(&guest, 0, false, Errno::ERESTARTSYS);

        let result = inject_mask_absorbing(&mut wait, &mut guest, guest_mask()).await;

        assert!(
            matches!(result, Err(Error::Errno(Errno::ERESTARTNOINTR))),
            "{result:?}"
        );
        assert_eq!(kernel.lock().unwrap().taken, vec![signal]);
    }

    /// A wait that ends with a `HeldSignalRefusal` is refused through the
    /// unsupported-operation policy that `refuse_unserviceable_operation`
    /// applies: a run that is not fail-closed gets the `ERESTARTNOINTR` restart
    /// it got before, and a fail-closed one with `exit_on_unsupported_syscall`
    /// ends with the typed `UnsupportedSyscallError` for the wait's call. Every
    /// other result passes through, and the message names the wait, the
    /// signals and the pull request.
    #[tokio::test]
    async fn a_held_signal_refusal_follows_the_unsupported_operation_policy() {
        // Any wait will do; aarch64 has ppoll, not poll.
        #[cfg(target_arch = "x86_64")]
        const WAIT: Sysno = Sysno::poll;
        #[cfg(not(target_arch = "x86_64"))]
        const WAIT: Sysno = Sysno::ppoll;
        let refused = || {
            Err::<i64, Error>(Error::Tool(anyhow::Error::new(HeldSignalRefusal {
                wait: None,
                held: Some(libc::SIGCHLD),
                replacing: Some(libc::SIGWINCH),
                loss: HeldSignalLoss::Replaced,
                unidentified: None,
                stop_unidentified: None,
            })))
        };
        let (mut guest, _kernel) = WaitGuest::live(guest_mask());
        guest.config.panic_on_unsupported_syscalls = false;
        let result = refuse_held_signal_loss(&mut guest, WAIT, refused()).await;
        assert!(
            matches!(result, Err(Error::Errno(Errno::ERESTARTNOINTR))),
            "{result:?}"
        );
        let result = refuse_held_signal_loss(&mut guest, WAIT, Ok(3)).await;
        assert!(matches!(result, Ok(3)), "{result:?}");
        let result =
            refuse_held_signal_loss(&mut guest, WAIT, Err(Errno::ERESTARTSYS.into())).await;
        assert!(
            matches!(result, Err(Error::Errno(Errno::ERESTARTSYS))),
            "{result:?}"
        );

        guest.config.panic_on_unsupported_syscalls = true;
        guest.config.exit_on_unsupported_syscall = true;
        guest.config.shutdown_on_unsupported_syscall = false;
        let result = refuse_held_signal_loss(&mut guest, WAIT, refused()).await;
        match result {
            Err(Error::Tool(error)) => assert!(
                matches!(
                    error.downcast_ref::<crate::UnsupportedSyscallError>(),
                    Some(crate::UnsupportedSyscallError(WAIT))
                ),
                "{error:#}"
            ),
            other => panic!("expected the typed refusal, got {other:?}"),
        }

        let message = HeldSignalRefusal {
            wait: Some(WAIT),
            held: Some(libc::SIGCHLD),
            replacing: Some(libc::SIGWINCH),
            loss: HeldSignalLoss::Replaced,
            unidentified: None,
            stop_unidentified: None,
        }
        .to_string();
        for part in [
            "poll",
            "SIGCHLD",
            "SIGWINCH",
            "https://github.com/rrnewton/hermit/pull/3361",
        ] {
            assert!(message.contains(part), "{part} missing from: {message}");
        }
    }

    /// A guest with a caught `SIGCHLD` pending, outside its mask. With
    /// `gated_backend`, its configuration is the one under which the scheduler
    /// models signal targets: serialized threads and a backend that reports the
    /// kernel's signal state.
    fn caught_sigchld_guest(gated_backend: bool) -> (WaitGuest, Kernel) {
        let (mut guest, kernel) = WaitGuest::live(guest_mask());
        guest.config.sequentialize_threads = gated_backend;
        detcore_model::config::set_kernel_signal_facts(&mut guest.config.backend, gated_backend);
        {
            let mut kernel = kernel.lock().unwrap();
            kernel.pending = kernel_sigset_bit(libc::SIGCHLD);
            kernel.caught = kernel_sigset_bit(libc::SIGCHLD);
        }
        (guest, kernel)
    }

    /// A caught `SIGCHLD` pending outside the guest's mask, which the scheduler
    /// did not commit in this turn (`admit`), never ends a gated
    /// wait, on any backend and whoever sent it: `/proc` cannot tell a
    /// `SIGCHLD` a guest or the scheduler sent at a deterministic point from the
    /// one the kernel posts for a child event at a moment set by host timing
    /// (https://github.com/rrnewton/hermit/issues/3146). The signal stays queued
    /// and is delivered when the call returns. The waits of `select` and
    /// `pselect6` hold nothing and end for it, as Linux ends them for any caught
    /// signal (`core_sys_select`).
    #[tokio::test]
    async fn a_pending_caught_sigchld_ends_a_select_wait_but_no_gated_wait() {
        for gated_backend in [false, true] {
            let (guest, kernel) = caught_sigchld_guest(gated_backend);
            let _proc = scripted_proc(&kernel);

            let gated = KernelSignalWait::new(&guest, 0, false, Errno::ERESTARTNOHAND);
            assert!(
                !gated.interrupted().unwrap(),
                "a pending caught SIGCHLD does not end a gated wait \
                 (gated_backend={gated_backend})"
            );

            let select = KernelSignalWait::for_select(&guest);
            assert!(
                select.interrupted().unwrap(),
                "the pending caught SIGCHLD ends a select wait (gated_backend={gated_backend})"
            );
            assert_eq!(
                kernel.lock().unwrap().pending,
                kernel_sigset_bit(libc::SIGCHLD),
                "the signal stays queued for the guest's handler"
            );
        }
    }

    /// A caught `SIGCHLD` the scheduler committed to the thread ends a gated
    /// wait, but only in the turn whose resume names it
    /// (`KernelSignalWait::admit`), and never when a host-timed
    /// source a guest armed can post `SIGCHLD` too: that copy could arrive at a
    /// moment host timing sets (https://github.com/rrnewton/hermit/issues/4005).
    #[tokio::test]
    async fn a_committed_sigchld_ends_a_gated_wait_unless_a_host_timed_source_can_post_it() {
        let chld = kernel_sigset_bit(libc::SIGCHLD);
        let (guest, kernel) = caught_sigchld_guest(true);
        let _proc = scripted_proc(&kernel);

        let mut wait = KernelSignalWait::new(&guest, 0, false, Errno::ERESTARTNOHAND);
        assert!(
            !wait.interrupted().unwrap(),
            "an uncommitted SIGCHLD is held"
        );
        wait.admit(chld, 0);
        assert!(
            wait.interrupted().unwrap(),
            "a committed SIGCHLD ends the wait"
        );
        wait.admit(0, 0);
        assert!(
            !wait.interrupted().unwrap(),
            "the next turn's resume names nothing, so the SIGCHLD is held again"
        );

        let mut host_timed = KernelSignalWait::new(&guest, 0, false, Errno::ERESTARTNOHAND);
        host_timed.hold_until_return(chld);
        host_timed.admit(chld, 0);
        assert!(
            !host_timed.interrupted().unwrap(),
            "a SIGCHLD a host-timed source can post stays held although committed"
        );
    }

    /// A `SIGCHLD` a guest sent this thread, which the schedule recorded in its
    /// private queue and the turn admits (`KernelSignalWait::admit`), ends a
    /// gated wait from the thread's own queue only: one pending only on the
    /// shared queue, which a host-timed child event can fill, decides nothing.
    /// It is admitted for the turn alone, and never when a host-timed source
    /// can post `SIGCHLD` (R2b-2 stage 3,
    /// https://github.com/rrnewton/hermit/issues/4273).
    #[tokio::test]
    async fn an_admitted_private_sigchld_ends_a_gated_wait_from_the_threads_own_queue_only() {
        let chld = kernel_sigset_bit(libc::SIGCHLD);
        let (guest, kernel) = caught_sigchld_guest(true);
        let _proc = scripted_proc(&kernel);

        let mut wait = KernelSignalWait::new(&guest, 0, false, Errno::ERESTARTNOHAND);
        wait.admit(0, chld);
        assert!(
            wait.interrupted().unwrap(),
            "the thread's own copy ends the wait"
        );
        assert!(
            wait.interrupts_only_by_committed(
                &read_wait_signal_state(guest.pid(), guest.tid()).unwrap()
            ),
            "only the admitted copy ends it, so the turn's probe runs first"
        );
        kernel.lock().unwrap().shared = chld;
        assert!(
            !wait.interrupted().unwrap(),
            "a SIGCHLD pending only on the shared queue is held"
        );
        kernel.lock().unwrap().shared = 0;
        wait.admit(0, 0);
        assert!(!wait.interrupted().unwrap(), "the next turn holds it again");

        let mut host_timed = KernelSignalWait::new(&guest, 0, false, Errno::ERESTARTNOHAND);
        host_timed.hold_until_return(chld);
        host_timed.admit(0, chld);
        assert!(
            !host_timed.interrupted().unwrap(),
            "a SIGCHLD a host-timed source can post stays held"
        );
    }

    /// An admitted private `SIGCHLD` that only the wait mask lets in is
    /// delivered under that mask (`interrupts_only_under_wait_mask`), as a
    /// committed one is: an `epoll_pwait` whose temporary mask unblocks a
    /// `SIGCHLD` the thread's own mask blocks (R2b-2 stage 3).
    #[tokio::test]
    async fn an_admitted_private_sigchld_that_only_the_wait_mask_lets_in_is_delivered_under_it() {
        let chld = kernel_sigset_bit(libc::SIGCHLD);
        let (guest, kernel) = caught_sigchld_guest(true);
        let _proc = scripted_proc(&kernel);
        kernel.lock().unwrap().blocked |= chld;
        let mut wait =
            KernelSignalWait::new(&guest, 0, false, Errno::EINTR).with_wait_mask(Some(0));
        let state = read_wait_signal_state(guest.pid(), guest.tid()).unwrap();
        assert!(
            !wait.interrupts_only_under_wait_mask(&state),
            "held while not admitted"
        );
        wait.admit(0, chld);
        assert!(wait.interrupts_only_under_wait_mask(&state));
    }

    /// `admit_under_block` keeps a recorded private `SIGCHLD` only once every
    /// blockable signal is blocked in place, and only if the thread's own
    /// queue holds `SIGCHLD`, read after the block. A turn that admits nothing
    /// makes no request; a refused setter keeps the wait's fallback, the
    /// injected `block` after the first probe; a wait whose earlier injected
    /// `block` failed (`unblockable`, no `saved_mask`) keeps nothing (R2b-2
    /// stage 3, M3c of the rev5 review).
    #[tokio::test]
    async fn a_recorded_private_sigchld_is_kept_only_under_a_block_in_place() {
        let chld = kernel_sigset_bit(libc::SIGCHLD);
        // The block publishes the guest's own mask, already published here,
        // so no request leaves the test (`publish_wait_mask`).
        let mut published = PublishedWaitMask(Some(guest_mask()));

        let (mut guest, kernel) = caught_sigchld_guest(true);
        let _proc = scripted_proc(&kernel);
        kernel.lock().unwrap().setter.push_back(None);
        let mut wait = KernelSignalWait::new(&guest, 0, false, Errno::ERESTARTNOHAND);
        assert_eq!(
            wait.admit_under_block(&mut guest, 0, chld, 0, &mut published)
                .await
                .unwrap(),
            chld,
            "blocked in place, and the thread's own queue holds it"
        );
        assert!(wait.blocked_in_place);
        wait.restore(&mut guest, None).await.unwrap();
        drop(_proc);

        let (mut guest, kernel) = caught_sigchld_guest(true);
        let _proc = scripted_proc(&kernel);
        let mut wait = KernelSignalWait::new(&guest, 0, false, Errno::ERESTARTNOHAND);
        assert_eq!(
            wait.admit_under_block(&mut guest, 0, 0, 0, &mut published)
                .await
                .unwrap(),
            0
        );
        assert!(
            kernel.lock().unwrap().set_calls.is_empty(),
            "nothing admitted, no request"
        );
        assert_eq!(
            wait.admit_under_block(&mut guest, 0, chld, chld, &mut published)
                .await
                .unwrap(),
            0,
            "a SIGCHLD a host-timed source can post is not admitted"
        );
        assert!(kernel.lock().unwrap().set_calls.is_empty());
        drop(_proc);

        let (mut guest, kernel) = caught_sigchld_guest(true);
        let _proc = scripted_proc(&kernel);
        kernel.lock().unwrap().shared = chld;
        kernel.lock().unwrap().setter.push_back(None);
        let mut wait = KernelSignalWait::new(&guest, 0, false, Errno::ERESTARTNOHAND);
        assert_eq!(
            wait.admit_under_block(&mut guest, 0, chld, 0, &mut published)
                .await
                .unwrap(),
            0,
            "only on the shared queue: not the recorded copy"
        );
        wait.restore(&mut guest, None).await.unwrap();
        drop(_proc);

        let (mut guest, kernel) = caught_sigchld_guest(true);
        let _proc = scripted_proc(&kernel);
        let mut wait = KernelSignalWait::new(&guest, 0, false, Errno::ERESTARTNOHAND);
        assert_eq!(
            wait.admit_under_block(&mut guest, 0, chld, 0, &mut published)
                .await
                .unwrap(),
            0,
            "the setter refuses (no answer queued)"
        );
        assert!(
            wait.needs_block(),
            "the injected block after the first probe stays"
        );
        drop(_proc);

        let (mut guest, kernel) = caught_sigchld_guest(true);
        let _proc = scripted_proc(&kernel);
        let mut wait = KernelSignalWait::new(&guest, 0, false, Errno::ERESTARTNOHAND);
        wait.unblockable = true;
        assert_eq!(
            wait.admit_under_block(&mut guest, 0, chld, 0, &mut published)
                .await
                .unwrap(),
            0,
            "an earlier injected block failed: no block, no private copy"
        );
        assert!(kernel.lock().unwrap().set_calls.is_empty());
    }

    /// A host signal can arrive after a pipe turn read an empty pending set.
    /// The private probe must not take it into the backend's held slot and
    /// retry to EAGAIN: later /proc reads cannot see that slot, and the guest
    /// cannot run its handler until the polling call returns. This uses the
    /// real Guest::inject_with_retry, with the ptrace outcome modeled by
    /// WaitGuest: the first stopped attempt holds the signal and returns
    /// ERESTARTSYS; a retried empty probe returns EAGAIN.
    #[tokio::test]
    async fn a_signal_after_an_empty_pipe_turn_snapshot_still_interrupts() {
        let usr1 = kernel_sigset_bit(libc::SIGUSR1);
        for (sent, blocked) in [(true, false), (false, false), (true, true)] {
            let own_mask = guest_mask() | if blocked { usr1 } else { 0 };
            let (mut guest, kernel) = WaitGuest::new(Pid::from_raw(1), own_mask);
            {
                let mut kernel = kernel.lock().unwrap();
                kernel.caught = usr1;
                kernel.pending_repost = if sent { usr1 } else { 0 };
                kernel.stops_for_pending = true;
                kernel.empty_read_probes = Some(0);
                kernel.private_record = Some((0, 0));
                kernel.setter.extend([None, None]);
            }
            let _proc = scripted_proc(&kernel);
            let mut wait = Some(KernelSignalWait::new(&guest, 0, false, Errno::ERESTARTSYS));
            let mut published = PublishedWaitMask(Some(own_mask));
            let read = syscalls::Read::new()
                .with_fd(3)
                .with_buf(AddrMut::from_raw(guest.arena.as_mut_ptr() as usize))
                .with_len(1);
            let first = turn_signals_with_block(
                &mut guest,
                &mut wait,
                ProbeMaskPolicy::PrivateProbe,
                0,
                false,
                &mut published,
            )
            .await
            .unwrap();
            assert!(!first.ends(false), "the snapshot preceded the signal");
            assert_eq!(
                guest.inject_with_retry(read).await,
                Err(Errno::EAGAIN),
                "an empty nonblocking read transfers no bytes"
            );
            let next = turn_signals_with_block(
                &mut guest,
                &mut wait,
                ProbeMaskPolicy::PrivateProbe,
                0,
                false,
                &mut published,
            )
            .await
            .unwrap();
            wait.as_mut()
                .unwrap()
                .restore(&mut guest, None)
                .await
                .unwrap();
            let kernel = kernel.lock().unwrap();
            assert_eq!(kernel.blocked, own_mask, "the guest's mask is restored");
            assert_eq!(kernel.empty_read_probes, Some(1));
            assert_eq!(
                next.ends(false),
                sent && !blocked,
                "sent={sent}, blocked={blocked}, pending={:#x}, held={:?}, taken={:?}",
                kernel.pending,
                kernel.held_slot,
                kernel.taken
            );
            assert_eq!(kernel.pending, if sent { usr1 } else { 0 });
            assert_eq!(kernel.held_slot, None, "the signal stays kernel-pending");
        }
    }

    /// A pipe turn (`turn_signals_with_block`) counts the recorded private
    /// `SIGCHLD` only where the gate holds, a block is in force and the
    /// thread's own queue holds it. Not on the scalar writer's first attempt,
    /// the guest's own write, which blocks nothing (`ProbeMaskPolicy::Guest`): an
    /// injection of that turn could take the copy into the backend's single
    /// held slot. Not without the gate, as on a socket. Not from the shared
    /// queue alone (R2b-2 stage 3).
    #[tokio::test]
    async fn a_pipe_turn_counts_a_recorded_private_sigchld_only_under_a_block_in_place() {
        let chld = kernel_sigset_bit(libc::SIGCHLD);
        let turn = |may_block: bool, gate: bool, shared: bool| async move {
            // Thread 1, the thread state's own number, so a request may leave.
            let (mut guest, kernel) = WaitGuest::new(Pid::from_raw(1), guest_mask());
            {
                let mut kernel = kernel.lock().unwrap();
                kernel.pending = chld;
                kernel.caught = chld;
                kernel.shared = if shared { chld } else { 0 };
                kernel.setter.push_back(None);
                kernel.private_record = Some((0, chld));
            }
            let _proc = scripted_proc(&kernel);
            let mut wait = Some(KernelSignalWait::new(&guest, 0, false, Errno::ERESTARTSYS));
            let mut published = PublishedWaitMask(Some(guest_mask()));
            let pending = turn_signals_with_block(
                &mut guest,
                &mut wait,
                if may_block {
                    ProbeMaskPolicy::PendingSignals
                } else {
                    ProbeMaskPolicy::Guest
                },
                0,
                gate,
                &mut published,
            )
            .await
            .unwrap()
            .pending;
            if let Some(wait) = wait.as_mut() {
                wait.restore(&mut guest, None).await.unwrap();
            }
            let blocked_in_place = !kernel.lock().unwrap().set_calls.is_empty();
            (pending & chld, blocked_in_place)
        };
        assert_eq!(
            turn(true, true, false).await,
            (chld, true),
            "blocked in place: admitted"
        );
        assert_eq!(
            turn(false, true, false).await,
            (0, false),
            "the writer's first attempt blocks nothing: held"
        );
        assert_eq!(turn(true, false, false).await, (0, true), "no gate: held");
        assert_eq!(
            turn(true, true, true).await,
            (0, true),
            "the shared queue alone: held"
        );
    }

    /// The pipe path's hold leaves out an admitted private `SIGCHLD`
    /// (`turn_signals_before_discard`'s `private`): it counts in the turn's
    /// `pending`, where without it the hold keeps it out (R2b-2 stage 3).
    #[test]
    fn a_pipe_turn_counts_an_admitted_private_sigchld() {
        let chld = kernel_sigset_bit(libc::SIGCHLD);
        let state = KernelSignalState {
            pending: chld,
            thread_pending: chld,
            caught: chld,
            ..KernelSignalState::default()
        };
        assert_eq!(
            turn_signals_before_discard(&state, 0, 0, 0, NamedRealTime::Woken, 0).pending,
            0,
            "held"
        );
        assert_eq!(
            turn_signals_before_discard(&state, 0, 0, 0, NamedRealTime::Woken, chld).pending,
            chld,
            "admitted"
        );
    }

    /// The same `SIGCHLD` ends a select wait before an injection that is not a
    /// probe (`inject_absorbing`: the change of mask that blocks signals for the
    /// wait), with `ERESTARTNOHAND`, which the handler's run turns into `EINTR`.
    /// The waits of `select` and `pselect6` make every probe with
    /// `inject_first_probe`. A gated wait makes the injection, and the `SIGCHLD`
    /// that stops it is held until the call returns.
    #[tokio::test]
    async fn a_pending_caught_sigchld_ends_a_select_wait_before_the_injection() {
        let (mut guest, kernel) = caught_sigchld_guest(true);
        kernel.lock().unwrap().stops_for_pending = true;
        let _proc = scripted_proc(&kernel);

        let mut select = KernelSignalWait::for_select(&guest);
        let result = inject_mask_absorbing(&mut select, &mut guest, guest_mask()).await;
        assert!(
            matches!(result, Err(Error::Errno(Errno::ERESTARTNOHAND))),
            "{result:?}"
        );
        {
            let kernel = kernel.lock().unwrap();
            assert!(kernel.requested.is_empty(), "nothing is injected");
            assert_eq!(kernel.pending, kernel_sigset_bit(libc::SIGCHLD));
        }
        assert_eq!(select.held, None);

        let mut gated = KernelSignalWait::new(&guest, 0, false, Errno::ERESTARTNOHAND);
        let result = inject_mask_absorbing(&mut gated, &mut guest, guest_mask()).await;
        assert!(matches!(result, Ok(Ok(0))), "{result:?}");
        {
            let kernel = kernel.lock().unwrap();
            assert_eq!(kernel.taken, vec![libc::SIGCHLD]);
            assert_eq!(kernel.requested.len(), 2, "stopped once, then ran");
        }
        assert_eq!(gated.held.map(|held| held.kind), Some(HeldKind::Precious));
    }

    /// The kernel's next dequeue: the private queue before the shared one, a
    /// synchronous signal first, then the lowest number, outside the mask.
    #[test]
    fn next_dequeued_follows_the_kernel_order() {
        let bit = kernel_sigset_bit;
        let state = KernelSignalState {
            thread_pending: bit(libc::SIGUSR2) | bit(libc::SIGSEGV),
            shared_pending: bit(libc::SIGHUP),
            ..KernelSignalState::default()
        };
        assert_eq!(
            state.next_dequeued(0),
            Some((libc::SIGSEGV, SignalQueue::Thread))
        );
        assert_eq!(
            state.next_dequeued(bit(libc::SIGSEGV)),
            Some((libc::SIGUSR2, SignalQueue::Thread))
        );
        assert_eq!(
            state.next_dequeued(bit(libc::SIGSEGV) | bit(libc::SIGUSR2)),
            Some((libc::SIGHUP, SignalQueue::Shared))
        );
        assert_eq!(state.next_dequeued(!0), None);
    }

    /// A stop is identified only when exactly the predicted signal left its
    /// queue and the mask and dispositions are unchanged; arrivals do not matter.
    #[test]
    fn a_stop_is_identified_only_by_exactly_its_signal() {
        let bit = kernel_sigset_bit;
        let before = KernelSignalState {
            thread_pending: bit(libc::SIGUSR1) | bit(libc::SIGWINCH),
            shared_pending: bit(libc::SIGHUP),
            ..KernelSignalState::default()
        };
        let took = |after: KernelSignalState, signal, queue| {
            stop_took_only(&before, &after, signal, queue)
        };
        let after = KernelSignalState {
            thread_pending: bit(libc::SIGWINCH) | bit(libc::SIGUSR2),
            ..before
        };
        assert!(took(after, libc::SIGUSR1, SignalQueue::Thread));
        assert!(
            !took(after, libc::SIGWINCH, SignalQueue::Thread),
            "SIGWINCH is still queued"
        );
        let two_left = KernelSignalState {
            thread_pending: 0,
            ..before
        };
        assert!(!took(two_left, libc::SIGUSR1, SignalQueue::Thread));
        let shared_left = KernelSignalState {
            thread_pending: bit(libc::SIGWINCH),
            shared_pending: 0,
            ..before
        };
        assert!(!took(shared_left, libc::SIGUSR1, SignalQueue::Thread));
        let mask_changed = KernelSignalState {
            blocked: bit(libc::SIGUSR2),
            ..after
        };
        assert!(!took(mask_changed, libc::SIGUSR1, SignalQueue::Thread));
        let disposition_changed = KernelSignalState {
            ignored: bit(libc::SIGWINCH),
            ..after
        };
        assert!(!took(
            disposition_changed,
            libc::SIGUSR1,
            SignalQueue::Thread
        ));
    }

    /// A select wait with a pselect6 temporary mask (`with_wait_mask`) holds a
    /// caught signal that the temporary mask blocks, and the guest's own mask
    /// does not, when it stops an injection before `block` takes effect, as
    /// Linux keeps it pending for the whole call; without the temporary mask
    /// the same stop ends the wait, and a signal only the temporary mask
    /// unblocks ends it too (review of
    /// https://github.com/rrnewton/hermit/pull/4051).
    #[test]
    fn a_signal_the_temporary_mask_blocks_is_held_not_ended() {
        let bit = kernel_sigset_bit;
        let (guest, _kernel) = WaitGuest::live(guest_mask());
        let before = KernelSignalState {
            pending: bit(libc::SIGALRM),
            thread_pending: bit(libc::SIGALRM),
            blocked: guest_mask(),
            caught: bit(libc::SIGALRM) | bit(libc::SIGUSR2),
            ..KernelSignalState::default()
        };
        let plain = KernelSignalWait::for_select(&guest);
        assert_eq!(
            plain.stop_verdict(&before, libc::SIGALRM, false),
            StopVerdict::End(Errno::ERESTARTNOHAND)
        );
        let masked = KernelSignalWait::for_select(&guest).with_wait_mask(Some(bit(libc::SIGALRM)));
        assert_eq!(
            masked.stop_verdict(&before, libc::SIGALRM, false),
            StopVerdict::Absorb(HeldKind::Precious)
        );
        let unblocking = KernelSignalWait::for_select(&guest).with_wait_mask(Some(0));
        assert_eq!(
            unblocking.stop_verdict(&before, libc::SIGUSR2, false),
            StopVerdict::End(Errno::ERESTARTNOHAND)
        );
    }

    /// <https://github.com/rrnewton/hermit/issues/4929> (the Codex review of
    /// slice 2, round 4, finding A): the errno a woken `poll` answered where
    /// its wait ended is settled again at the handler's last step, from the
    /// signal sets as they stand there, and that answer is what the call
    /// returns. Between the two, other threads may have run and taken the
    /// caught copy (EINTR becomes ERESTARTSYS, and the deadline kept for the
    /// rerun stays), or sent one (ERESTARTSYS becomes EINTR, the kept deadline
    /// is dropped, and the delivery's record of the result follows). A call
    /// that did not end that way, a result that is not one of the two, or
    /// sets the backend does not report, leave the result as it is.
    // x86_64 only: the restart block is poll's; ppoll has none.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn a_woken_wait_is_settled_again_at_its_return() {
        let bit = |signal: i32| 1u64 << (signal - 1);
        let alrm = bit(libc::SIGALRM);
        let caught_copy = reverie::SignalSets::new(0, alrm, 0, 0, alrm);
        let taken = reverie::SignalSets::new(0, 0, 0, 0, alrm);
        let kept = || RestartBlock {
            rip: 0x1234,
            deadline: Some(LogicalTime::from_nanos(4567)),
            host_deadline: None,
            call: RestartCall::PollRerun(reverie::syscalls::Poll::new().with_timeout(100)),
        };
        let erestartsys = || Err::<i64, Error>(Errno::ERESTARTSYS.into());
        let eintr = || Err::<i64, Error>(Errno::EINTR.into());
        let errno_of = |res: &Result<i64, Error>| match res {
            Err(Error::Errno(errno)) => Some(*errno),
            _ => None,
        };
        for (label, flagged, claimed, sets, res, settled, keeps_restart) in [
            (
                "sent",
                true,
                0,
                Some(caught_copy),
                erestartsys(),
                Some(Errno::EINTR),
                false,
            ),
            (
                "taken",
                true,
                0,
                Some(taken),
                eintr(),
                Some(Errno::ERESTARTSYS),
                true,
            ),
            (
                "unchanged",
                true,
                0,
                Some(caught_copy),
                eintr(),
                Some(Errno::EINTR),
                false,
            ),
            (
                "not flagged",
                false,
                0,
                Some(caught_copy),
                erestartsys(),
                Some(Errno::ERESTARTSYS),
                true,
            ),
            (
                "no sets",
                true,
                0,
                None,
                erestartsys(),
                Some(Errno::ERESTARTSYS),
                true,
            ),
            ("a result", true, 0, Some(caught_copy), Ok(1), None, true),
            // The only caught copy stands claimed for another thread, so
            // this poll restarts rather than failing on it.
            (
                "claimed for another",
                true,
                alrm,
                Some(caught_copy),
                eintr(),
                Some(Errno::ERESTARTSYS),
                true,
            ),
        ] {
            let (mut guest, _) = WaitGuest::live(guest_mask());
            guest.sets = sets;
            guest.thread.woken_wait = if flagged {
                WokenWait::Poll {
                    claimed_for_another: claimed,
                }
            } else {
                WokenWait::None
            };
            guest.thread.restart_block = Some(kept());
            guest.thread.delivery_interruption = Some(reverie::Interruption::Return {
                syscall: Sysno::poll as i64,
                result: errno_of(&res).map_or(1, |errno| -i64::from(errno.into_raw())),
            });
            let Settlement::Return(res) = settle_woken_wait_at_return(&mut guest, Sysno::poll, res)
            else {
                panic!("{label}: a poll's settlement refused");
            };
            assert_eq!(errno_of(&res), settled, "{label}");
            // Kept for the return's deliveries only where it was settled.
            assert_eq!(
                matches!(guest.thread.woken_wait, WokenWait::Settled(_)),
                flagged && sets.is_some() && settled.is_some(),
                "{label}"
            );
            assert_eq!(
                guest.thread.restart_block.is_some(),
                keeps_restart,
                "{label}"
            );
            if let Some(settled) = settled {
                assert_eq!(
                    guest.thread.delivery_interruption,
                    Some(reverie::Interruption::Return {
                        syscall: Sysno::poll as i64,
                        result: -i64::from(settled.into_raw()),
                    }),
                    "{label}"
                );
            }
        }
    }

    /// A recorded send's ERESTARTSYS is admitted again at its return: a
    /// signal with an effect there refuses the run, and only ignored copies
    /// keep the restart, settled for the return's deliveries.
    #[test]
    fn a_recorded_sends_restart_is_admitted_again_at_its_return() {
        let alrm = 1u64 << (libc::SIGALRM - 1);
        for (label, sets, refused) in [
            (
                "ignored",
                reverie::SignalSets::new(0, alrm, 0, alrm, 0),
                false,
            ),
            (
                "caught",
                reverie::SignalSets::new(0, alrm, 0, 0, alrm),
                true,
            ),
            ("default", reverie::SignalSets::new(0, alrm, 0, 0, 0), true),
        ] {
            let (mut guest, _) = WaitGuest::live(guest_mask());
            guest.sets = Some(sets);
            guest.thread.woken_wait = WokenWait::Send;
            let settlement = settle_woken_wait_at_return(
                &mut guest,
                Sysno::sendto,
                Err(Errno::ERESTARTSYS.into()),
            );
            assert_eq!(
                matches!(settlement, Settlement::Refuse(_)),
                refused,
                "{label}"
            );
            assert_eq!(
                matches!(guest.thread.woken_wait, WokenWait::Settled(_)),
                !refused,
                "{label}"
            );
        }
    }
}

#[cfg(test)]
mod woken_return_tests {
    use super::*;

    fn bit(signal: i32) -> u64 {
        1u64 << (signal - 1)
    }

    fn settled(send: bool, errno: Errno, pending: u64) -> SettledWait {
        SettledWait {
            send,
            sysno: if send {
                Sysno::sendto
            } else {
                #[cfg(target_arch = "x86_64")]
                {
                    Sysno::poll
                }
                #[cfg(target_arch = "aarch64")]
                {
                    Sysno::ppoll
                }
            },
            errno,
            pending,
            handler_seen: false,
        }
    }

    /// <https://github.com/rrnewton/hermit/issues/4929> (the Codex review of
    /// slice 2, round 5, findings 1 and 2, Claude's round-5 finding 1, and
    /// both round-6 reviews): each delivery at the return of a woken wait is
    /// checked against its settlement, and refused where the backend would
    /// settle the call as Linux never does. A poll settled EINTR is refused at
    /// the delivery that ends its return with no handler run: one that runs no
    /// handler (a sibling ignored the signal during the delivery's turn) and
    /// after which nothing the mask leaves unblocked is pending, not while
    /// another signal is left for the return to deliver next, and not when the
    /// default action ends the process. A poll settled ERESTARTSYS whose
    /// handler has SA_RESTART is refused while a signal that was pending at
    /// the settlement, behind the one with no handler, with a handler, is that
    /// signal or still pending; without SA_RESTART the backend's protocol fails
    /// the call with EINTR, which drops the record kept for its rerun, and for
    /// a signal that came later, with no such signal left, it restarts the
    /// call. A recorded send settled ERESTARTSYS is refused for a handler
    /// without SA_RESTART, which would fail it with EINTR. An unread flag
    /// refuses, and is taken as no SA_RESTART for the record.
    #[test]
    fn each_delivery_at_a_woken_return_is_checked_against_its_settlement() {
        let alrm = bit(libc::SIGALRM);
        let usr1 = bit(libc::SIGUSR1);
        let term = bit(libc::SIGTERM);
        // SignalSets::new(pending, shared_pending, blocked, ignored, caught).
        let caught = reverie::SignalSets::new(0, 0, 0, usr1, alrm);
        let ignored_now = reverie::SignalSets::new(0, 0, 0, usr1 | alrm, 0);
        let handler_left = reverie::SignalSets::new(0, term, 0, usr1 | alrm, term);
        let fatal_left = reverie::SignalSets::new(0, term, 0, usr1 | alrm, 0);
        let ignored_left = reverie::SignalSets::new(usr1, 0, 0, usr1 | alrm, 0);
        let blocked_left = reverie::SignalSets::new(0, term, term, usr1 | alrm, term);
        let default_now = reverie::SignalSets::new(0, 0, 0, usr1, 0);
        let pending_handler_left = reverie::SignalSets::new(0, term, 0, usr1, alrm | term);
        let pending_handler_taken = reverie::SignalSets::new(0, 0, 0, usr1, alrm | term);
        use WokenRefusal::*;
        for (label, settled, delivered, sets, sa_restart, refusal, eintr) in [
            // A poll settled EINTR.
            (
                "eintr, handler",
                settled(false, Errno::EINTR, alrm),
                true,
                caught,
                None,
                None,
                false,
            ),
            (
                "eintr, ignored meanwhile, nothing left",
                settled(false, Errno::EINTR, alrm),
                true,
                ignored_now,
                None,
                Some(EintrWithoutHandler),
                false,
            ),
            (
                "eintr, ignored meanwhile, a handler left",
                settled(false, Errno::EINTR, alrm),
                true,
                handler_left,
                None,
                None,
                false,
            ),
            (
                "eintr, ignored meanwhile, a fatal default left",
                settled(false, Errno::EINTR, alrm),
                true,
                fatal_left,
                None,
                None,
                false,
            ),
            (
                "eintr, ignored meanwhile, an ignored copy left",
                settled(false, Errno::EINTR, alrm),
                true,
                ignored_left,
                None,
                None,
                false,
            ),
            (
                "eintr, ignored meanwhile, only a blocked handler left",
                settled(false, Errno::EINTR, alrm),
                true,
                blocked_left,
                None,
                Some(EintrWithoutHandler),
                false,
            ),
            (
                "eintr, dropped",
                settled(false, Errno::EINTR, alrm),
                false,
                caught,
                None,
                Some(EintrWithoutHandler),
                false,
            ),
            (
                "eintr, the default ends the process",
                settled(false, Errno::EINTR, alrm),
                true,
                default_now,
                None,
                None,
                false,
            ),
            // A poll settled ERESTARTSYS.
            (
                "erestartsys, SA_RESTART, pending",
                settled(false, Errno::ERESTARTSYS, usr1 | alrm),
                true,
                caught,
                Some(true),
                Some(RestartAfterHandler),
                false,
            ),
            (
                "erestartsys, no SA_RESTART, pending",
                settled(false, Errno::ERESTARTSYS, usr1 | alrm),
                true,
                caught,
                Some(false),
                None,
                true,
            ),
            (
                "erestartsys, SA_RESTART, came later",
                settled(false, Errno::ERESTARTSYS, usr1),
                true,
                caught,
                Some(true),
                None,
                false,
            ),
            (
                "erestartsys, SA_RESTART, came later, a pending handler left",
                settled(false, Errno::ERESTARTSYS, usr1 | term),
                true,
                pending_handler_left,
                Some(true),
                Some(RestartAfterHandler),
                false,
            ),
            (
                "erestartsys, SA_RESTART, came later, the pending handler taken",
                settled(false, Errno::ERESTARTSYS, usr1 | term),
                true,
                pending_handler_taken,
                Some(true),
                None,
                false,
            ),
            (
                "erestartsys, no SA_RESTART, came later",
                settled(false, Errno::ERESTARTSYS, usr1),
                true,
                caught,
                Some(false),
                None,
                true,
            ),
            (
                "erestartsys, flag unread",
                settled(false, Errno::ERESTARTSYS, usr1 | alrm),
                true,
                caught,
                None,
                Some(RestartAfterHandler),
                true,
            ),
            (
                "erestartsys, ignored",
                settled(false, Errno::ERESTARTSYS, usr1 | alrm),
                true,
                ignored_now,
                None,
                None,
                false,
            ),
            // A recorded send.
            (
                "send, no SA_RESTART",
                settled(true, Errno::ERESTARTSYS, usr1),
                true,
                caught,
                Some(false),
                Some(SendEintr),
                false,
            ),
            (
                "send, SA_RESTART",
                settled(true, Errno::ERESTARTSYS, usr1),
                true,
                caught,
                Some(true),
                None,
                false,
            ),
            (
                "send, ignored",
                settled(true, Errno::ERESTARTSYS, usr1),
                true,
                ignored_now,
                None,
                None,
                false,
            ),
        ] {
            let delivery = WokenDelivery::new(libc::SIGALRM, delivered, Some(sets));
            assert_eq!(delivery.refusal(&settled, sa_restart), refusal, "{label}");
            assert_eq!(
                delivery.fails_with_eintr(&settled, sa_restart),
                eintr,
                "{label}"
            );
        }
    }
}

#[cfg(test)]
mod turn_signal_tests {
    use super::*;

    fn bit(signal: libc::c_int) -> KernelSigset {
        kernel_sigset_bit(signal)
    }

    fn state(
        pending: KernelSigset,
        caught: KernelSigset,
        blocked: KernelSigset,
    ) -> KernelSignalState {
        KernelSignalState {
            pending,
            thread_pending: pending,
            caught,
            blocked,
            ..Default::default()
        }
    }

    /// Rule 3 of R2b-1 (https://github.com/rrnewton/hermit/issues/4273): with
    /// no progress only a pending copy ends the call; after progress a named
    /// wake does too.
    #[test]
    fn a_named_wake_ends_a_call_only_after_progress() {
        let named = TurnSignals {
            named: bit(libc::SIGUSR1),
            pending: 0,
        };
        assert!(!named.ends(false));
        assert!(named.ends(true));
        let pending = TurnSignals {
            named: 0,
            pending: bit(libc::SIGUSR1),
        };
        assert!(pending.ends(false));
        assert!(pending.ends(true));
        assert!(!TurnSignals::default().ends(true));
    }

    /// A caught SIGCHLD pending at a poll's turn is held unless the scheduler
    /// committed it, and a host-timed signal is held even then (arm A8).
    #[test]
    fn the_hold_leaves_out_an_uncommitted_sigchld_and_every_host_timed_signal() {
        let chld = bit(libc::SIGCHLD);
        let hup = bit(libc::SIGHUP);
        let s = state(chld | hup, chld | hup, 0);
        assert_eq!(
            turn_signals_before_discard(&s, 0, hup, 0, NamedRealTime::Woken, 0).pending,
            0
        );
        assert_eq!(
            turn_signals_before_discard(&s, 0, hup, chld, NamedRealTime::Woken, 0).pending,
            chld
        );
        assert_eq!(
            turn_signals_before_discard(&s, 0, hup, chld | hup, NamedRealTime::Woken, 0).pending,
            chld
        );
    }

    /// A named signal counts only if the call's mask leaves it unblocked
    /// (rule 2). A real-time one counts only if its disposition delivers it
    /// for `writev`, which the drain never filters (rule 2), and as woken for
    /// the generic poll and the scalar writer, whose drain already tested it
    /// (rule 1), so a flush after the wake does not undo it (the Claude
    /// implementation review of R2b-1, F1).
    #[test]
    fn a_named_signal_counts_only_unblocked_and_a_real_time_one_by_its_call() {
        use NamedRealTime::ByDisposition;
        use NamedRealTime::Woken;
        let usr1 = bit(libc::SIGUSR1);
        let rt = bit(libc::SIGRTMIN());
        let s = state(0, usr1, usr1);
        for real_time in [Woken, ByDisposition] {
            assert_eq!(
                turn_signals_before_discard(&s, usr1, 0, usr1, real_time, 0).named,
                0
            );
            assert_eq!(
                turn_signals_before_discard(&s, 0, 0, usr1, real_time, 0).named,
                usr1
            );
        }
        let ignored_rt = KernelSignalState {
            ignored: rt,
            ..state(0, 0, 0)
        };
        assert_eq!(
            turn_signals_before_discard(&ignored_rt, 0, 0, rt, ByDisposition, 0).named,
            0
        );
        assert_eq!(
            turn_signals_before_discard(&ignored_rt, 0, 0, rt, Woken, 0).named,
            rt
        );
        assert_eq!(
            turn_signals_before_discard(&ignored_rt, rt, 0, rt, Woken, 0).named,
            0
        );
        let caught_rt = state(0, rt, 0);
        assert_eq!(
            turn_signals_before_discard(&caught_rt, 0, 0, rt, ByDisposition, 0).named,
            rt
        );
    }
}

/// The mask a thread is stopped under where its blocking call returned, until
/// its continuation turn (`continuation_mask`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ContinuationMask {
    /// The call's temporary mask: the call ran and a signal ended it.
    Temporary,
    /// Not known to the scheduler, in record and replay alike.
    Unknown,
    /// The thread's own mask, which the kernel restored before the call
    /// returned and holds in record and replay alike (with the signals it
    /// ignores blocked over it until after the continuation, when the call
    /// raised an `IgnoredSignalShield`).
    Restored,
}

/// The mask `call`, having returned `result`, leaves its thread stopped under,
/// decided from what the kernel did, which the raw result tells and replay
/// serves as recorded:
/// - pselect6 and ppoll that a signal ended return `-ERESTARTNOHAND`, or the
///   `-EINTR` that `poll_select_finish` can still turn it into after keeping
///   the mask (a timeout write-back that faults, or the STICKY_TIMEOUTS
///   personality); epoll_pwait and epoll_pwait2 return `-EINTR`. Linux then
///   delivers the signal under the temporary mask and `rt_sigreturn` restores
///   the saved one (`restore_saved_sigmask_unless`, fs/select.c, fs/eventpoll.c
///   and kernel/signal.c at v6.9): `Temporary`.
/// - Their normal return: Linux restored the saved mask before returning. Their
///   `-ERESTARTSYS`, which the host reports when the signal reached the thread
///   before the call ran: the kernel never installed the mask, and the
///   recording holds that result. Either way `Restored`.
/// - rt_sigsuspend: `Unknown`, whatever its result. Whether it ran is not
///   recorded: record injects it live, where a signal arriving first yields a
///   host-timed `-ERESTARTSYS` (the kernel never installed the mask), and
///   replay re-injects it with retry, which never shows that. A rule on its
///   result would differ between the two (the Claude review of d1b9404c), and
///   a known temporary mask would claim one the kernel may not have installed
///   (the Codex review of da662bb2). The scheduler treats an unknown mask
///   alike in both: no `SIGCHLD` taker or signal target, no discard.
/// - Any other call: `Restored`; it installed no temporary mask.
pub(crate) fn continuation_mask(call: Syscall, result: &Result<i64, Error>) -> ContinuationMask {
    let ended_by = |errno: Errno| matches!(result, Err(Error::Errno(error)) if *error == errno);
    let kept = match call {
        Syscall::RtSigsuspend(_) => return ContinuationMask::Unknown,
        Syscall::Pselect6(_) | Syscall::Ppoll(_) => {
            ended_by(Errno::ERESTARTNOHAND) || ended_by(Errno::EINTR)
        }
        Syscall::EpollPwait(_) | Syscall::Other(Sysno::epoll_pwait2, _) => ended_by(Errno::EINTR),
        _ => false,
    };
    if kept {
        ContinuationMask::Temporary
    } else {
        ContinuationMask::Restored
    }
}

#[cfg(test)]
mod temporary_mask_tests {
    use super::*;

    /// The continuation mask follows what the kernel did: the temporary mask
    /// for an interrupted pselect6 or ppoll (`-ERESTARTNOHAND`, or the `-EINTR`
    /// it can become after the kernel kept the mask) and an interrupted
    /// epoll_pwait or epoll_pwait2 (`-EINTR`); the restored own mask for their
    /// normal return, a call the signal reached before it ran (`-ERESTARTSYS`)
    /// or another errno; unknown for every rt_sigsuspend, whose `-ERESTARTSYS`
    /// is host-timed in record and absent in replay; restored for a call
    /// without a temporary mask.
    #[test]
    fn the_continuation_mask_follows_what_the_kernel_did() {
        let restart = Err(Error::Errno(Errno::ERESTARTNOHAND));
        let eintr = Err(Error::Errno(Errno::EINTR));
        let pselect = Syscall::Pselect6(syscalls::Pselect6::new());
        let ppoll = Syscall::Ppoll(syscalls::Ppoll::new());
        let epoll = Syscall::EpollPwait(syscalls::EpollPwait::new());
        let epoll2 = Syscall::Other(
            Sysno::epoll_pwait2,
            reverie::syscalls::SyscallArgs::new(0, 0, 0, 0, 0, 0),
        );
        let before_entry = Err(Error::Errno(Errno::ERESTARTSYS));
        let sigsuspend = Syscall::RtSigsuspend(syscalls::RtSigsuspend::new());
        let read = Syscall::Read(syscalls::Read::new());
        let ebadf = Err(Error::Errno(Errno::EBADF));
        use ContinuationMask::*;
        for call in [pselect, ppoll] {
            assert_eq!(continuation_mask(call, &restart), Temporary, "{call:?}");
            assert_eq!(continuation_mask(call, &eintr), Temporary, "{call:?}");
            assert_eq!(continuation_mask(call, &before_entry), Restored, "{call:?}");
            assert_eq!(continuation_mask(call, &ebadf), Restored, "{call:?}");
            assert_eq!(continuation_mask(call, &Ok(1)), Restored, "{call:?}");
        }
        for result in [&restart, &eintr, &before_entry, &Ok(0)] {
            assert_eq!(continuation_mask(sigsuspend, result), Unknown, "{result:?}");
        }
        for call in [epoll, epoll2] {
            assert_eq!(continuation_mask(call, &eintr), Temporary, "{call:?}");
            assert_eq!(continuation_mask(call, &restart), Restored, "{call:?}");
            assert_eq!(continuation_mask(call, &before_entry), Restored, "{call:?}");
            assert_eq!(continuation_mask(call, &Ok(0)), Restored, "{call:?}");
        }
        assert_eq!(continuation_mask(read, &restart), Restored);
    }
}

#[cfg(test)]
mod tool_decided_injection_tests {
    use super::*;

    fn refusal(operation: reverie::UnsupportedOperation) -> Option<reverie::UnsupportedRefusal> {
        Some(reverie::UnsupportedRefusal::new(
            operation,
            Errno::ENOSYS,
            "KVM leaves this call to the Tool",
        ))
    }

    /// Only a `ToolDecided` refusal of an injected call is a Detcore defect;
    /// no refusal, or a refusal another call site owns (flock, process
    /// groups, a signal), is not judged here.
    #[test]
    fn only_a_tool_decided_refusal_is_an_internal_failure() {
        // Any injected call will do; aarch64 has getpgid, not getpgrp.
        #[cfg(target_arch = "x86_64")]
        let (sysno, name) = (Sysno::getpgrp, "getpgrp");
        #[cfg(not(target_arch = "x86_64"))]
        let (sysno, name) = (Sysno::getpgid, "getpgid");
        let dettid = DetTid::from_raw(7);
        let failure = tool_decided_injection_failure(
            refusal(reverie::UnsupportedOperation::ToolDecided),
            dettid,
            sysno,
        )
        .expect("a ToolDecided refusal is an internal failure");
        assert!(
            failure.starts_with(&format!(
                "HERMIT_INTERNAL_FAILURE class=tool-decided-injection dtid=7 syscall={name}"
            )),
            "{failure}"
        );
        assert!(
            failure.contains("KVM leaves this call to the Tool"),
            "{failure}"
        );
        assert_eq!(tool_decided_injection_failure(None, dettid, sysno), None);
        for operation in [
            reverie::UnsupportedOperation::Flock,
            reverie::UnsupportedOperation::ProcessGroups,
            reverie::UnsupportedOperation::Signal,
            reverie::UnsupportedOperation::NonLeaderExec,
        ] {
            assert_eq!(
                tool_decided_injection_failure(refusal(operation), dettid, sysno),
                None,
                "{operation:?}"
            );
        }
    }
}

#[cfg(test)]
mod backend_refusal_tests {
    use reverie::Pid;
    use reverie::Tool;

    use super::*;
    use crate::config::Config;
    use crate::record_or_replay::NoopTool;
    use crate::syscall_hot_path_tests::InjectGuest;

    const DIAGNOSTIC: &str = "this backend does not implement the call";

    /// A fail-closed tool whose policy returns the typed error rather than
    /// ending the process, and a guest whose last injection the backend
    /// refused with `refusal`.
    fn fail_closed(
        refusal: Option<reverie::UnsupportedRefusal>,
    ) -> (
        Detcore<crate::SeededMode>,
        InjectGuest<crate::SeededMode<NoopTool>>,
    ) {
        let config = Config {
            panic_on_unsupported_syscalls: true,
            exit_on_unsupported_syscall: true,
            shutdown_on_unsupported_syscall: false,
            ..Config::default()
        };
        let tool = <Detcore<crate::SeededMode> as Tool>::new(Pid::from_raw(4242), &config);
        let mut guest = InjectGuest::<crate::SeededMode>::new(Ok(0));
        guest.config = config;
        if let Some(refusal) = refusal {
            guest = guest.with_refusal(refusal);
        }
        (tool, guest)
    }

    fn refusal(operation: reverie::UnsupportedOperation) -> reverie::UnsupportedRefusal {
        reverie::UnsupportedRefusal::new(operation, Errno::ENOSYS, DIAGNOSTIC)
    }

    const CALLS: [(Sysno, reverie::UnsupportedOperation); 4] = [
        (
            Sysno::pkey_alloc,
            reverie::UnsupportedOperation::ProtectionKeys,
        ),
        (
            Sysno::pkey_mprotect,
            reverie::UnsupportedOperation::ProtectionKeys,
        ),
        (
            Sysno::pkey_free,
            reverie::UnsupportedOperation::ProtectionKeys,
        ),
        (
            Sysno::userfaultfd,
            reverie::UnsupportedOperation::Userfaultfd,
        ),
    ];

    /// The backend's refusal of the call is refused by policy under the
    /// call's name, fail-closed: the guest never sees the backend's ENOSYS,
    /// and the call counts as refused.
    #[test]
    fn the_calls_own_refusal_is_refused_by_policy() {
        futures::executor::block_on(async {
            for (sysno, operation) in CALLS {
                let (tool, mut guest) = fail_closed(Some(refusal(operation)));
                let result = tool
                    .report_backend_refusal(&mut guest, sysno, operation, Err(Errno::ENOSYS.into()))
                    .await;
                match result {
                    Err(Error::Tool(error)) => assert_eq!(
                        error
                            .downcast_ref::<crate::UnsupportedSyscallError>()
                            .expect("the policy's named refusal")
                            .0,
                        sysno
                    ),
                    other => panic!("{sysno}: expected the typed refusal, got {other:?}"),
                }
                assert!(guest.thread_state().stats.syscall_refused, "{sysno}");
                assert!(
                    guest.injected().is_empty(),
                    "{sysno}: nothing more is injected"
                );
            }
        })
    }

    /// Anything else keeps the call's own result: a success (the refusal is
    /// left for the event's end), an errno the backend did not explain, and a
    /// refusal of another operation or with another errno than the call's.
    #[test]
    fn anything_else_keeps_the_calls_result() {
        futures::executor::block_on(async {
            for (sysno, operation) in CALLS {
                let (tool, mut guest) = fail_closed(Some(refusal(operation)));
                let result = tool
                    .report_backend_refusal(&mut guest, sysno, operation, Ok(3))
                    .await;
                assert!(matches!(result, Ok(3)), "{sysno}: {result:?}");
                assert!(
                    guest.take_unsupported_refusal().is_some(),
                    "{sysno}: a success leaves the refusal in place"
                );

                let (tool, mut guest) = fail_closed(None);
                let result = tool
                    .report_backend_refusal(&mut guest, sysno, operation, Err(Errno::ENOSYS.into()))
                    .await;
                assert!(
                    matches!(result, Err(Error::Errno(Errno::ENOSYS))),
                    "{sysno}: {result:?}"
                );
                assert!(!guest.thread_state().stats.syscall_refused, "{sysno}");

                let other = if operation == reverie::UnsupportedOperation::Userfaultfd {
                    reverie::UnsupportedOperation::ProtectionKeys
                } else {
                    reverie::UnsupportedOperation::Userfaultfd
                };
                for (backend, errno) in [
                    (refusal(other), Errno::ENOSYS),
                    (
                        reverie::UnsupportedRefusal::new(operation, Errno::EINVAL, DIAGNOSTIC),
                        Errno::ENOSYS,
                    ),
                ] {
                    let (tool, mut guest) = fail_closed(Some(backend));
                    let result = tool
                        .report_backend_refusal(&mut guest, sysno, operation, Err(errno.into()))
                        .await;
                    assert!(
                        matches!(result, Err(Error::Errno(Errno::ENOSYS))),
                        "{sysno}: {result:?}"
                    );
                    // Judged as the event's last refusal: counted, not answered.
                    assert!(guest.thread_state().stats.syscall_refused, "{sysno}");
                }
            }
        })
    }
}

#[cfg(test)]
mod turn_decision_tests {
    use super::turn_decides_interruption;
    use crate::config::Config;

    /// A poller decides interruption at its turn only where the pending sets
    /// it reads are the kernel's (ptrace). KVM keeps the discarded-at-send
    /// record since SIGSHARE S3b, but its shared queue goes to the thread the
    /// tool reserves a permit for, so the backend's polled-read observation
    /// keeps deciding there; otherwise the first poller after a POSIX timer's
    /// expiry takes the SIGUSR1 Linux leaves to a `sigtimedwait` waiter
    /// (revastra2 delta F3, `posix-sigwait`).
    #[test]
    fn only_a_backend_whose_kernel_state_is_the_guests_decides_at_the_turn() {
        for (name, backend, sequentialize_threads, expected) in [
            ("ptrace", reverie::BackendCapabilities::PTRACE, true, true),
            (
                "ptrace unsequentialized",
                reverie::BackendCapabilities::PTRACE,
                false,
                false,
            ),
            ("kvm", reverie::BackendCapabilities::KVM, true, false),
        ] {
            let cfg = Config {
                sequentialize_threads,
                ..Config::default().with_backend(|b| *b = backend)
            };
            if name == "kvm" {
                assert!(
                    crate::scheduler::discarded_at_send::records(&cfg),
                    "KVM keeps the record since S3b"
                );
            }
            assert_eq!(turn_decides_interruption(&cfg), expected, "{name}");
        }
    }
}

/// What [`report_refusal_reason`] does with a refusal's text: an error event for a
/// subscriber, and, where the run ends, one line on stderr. The tests of the
/// refusals themselves assert the text handed to the reporter (`REFUSAL_MESSAGES`,
/// which only the reporter writes), because a subscriber that a test sets for its
/// own thread can miss the event if another test is the first to reach the
/// logging callsite. What the reporter then does with that text is asserted here,
/// apart, for each policy, in a process of its own, where no other test can be the
/// first to reach the callsite.
#[cfg(test)]
mod refusal_reporter_tests {
    use std::io::Write;
    use std::sync::Arc;
    use std::sync::Mutex;

    use super::REFUSAL_MESSAGES;
    use super::report_refusal_reason;

    /// The reason these tests report: one line, as every refusal's reason is.
    const REASON: &str = "/proc/locks: the reporter's test refusal names its own reason";

    /// Where a subscriber of these tests writes what it formats.
    #[derive(Clone)]
    struct Writer(Arc<Mutex<Vec<u8>>>);

    impl Write for Writer {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Writer {
        type Writer = Self;

        fn make_writer(&'a self) -> Self {
            self.clone()
        }
    }

    /// Whether `stdout` is what libtest prints for a run of the one test `test`
    /// that passed, by complete lines: `running 1 test`, the test's own line
    /// `test <name> ... ok`, and the summary of one passed test
    /// ([`is_the_summary_of_one_passed_test`]). A run of other tests, of none, or
    /// of more than one does not show it, and neither does a run of eleven, whose
    /// summary holds the text `1 passed`.
    fn shows_only_this_test_passed(test: &str, stdout: &str) -> bool {
        let lines: Vec<&str> = stdout.lines().collect();
        let own_line = format!("test {test} ... ok");
        lines.contains(&"running 1 test")
            && lines.contains(&own_line.as_str())
            && lines
                .iter()
                .any(|line| is_the_summary_of_one_passed_test(line))
    }

    /// The summary line of a run of one test that passed, whole: `test result: ok.
    /// 1 passed; 0 failed; 0 ignored; 0 measured; <n> filtered out; finished in
    /// <t>s`, with a count for `<n>` and a time for `<t>`.
    fn is_the_summary_of_one_passed_test(line: &str) -> bool {
        let fields: Vec<&str> = line.split("; ").collect();
        let &[passed, failed, ignored, measured, filtered, finished] = fields.as_slice() else {
            return false;
        };
        passed == "test result: ok. 1 passed"
            && failed == "0 failed"
            && ignored == "0 ignored"
            && measured == "0 measured"
            && filtered
                .strip_suffix(" filtered out")
                .is_some_and(|count| count.parse::<u32>().is_ok())
            && finished
                .strip_prefix("finished in ")
                .and_then(|seconds| seconds.strip_suffix('s'))
                .is_some_and(|seconds| seconds.parse::<f64>().is_ok())
    }

    /// How many times `stderr` holds the reporter's line, `hermit: ` and
    /// `reason`, as a complete line of its own: from its first byte to its
    /// newline. A line that only ends with it, or only begins with it, is not it.
    fn reporter_lines(stderr: &str, reason: &str) -> usize {
        let line = format!("hermit: {reason}\n");
        stderr
            .split_inclusive('\n')
            .filter(|candidate| *candidate == line)
            .count()
    }

    /// Run test `name` of this module again in a process of its own, as the
    /// repository's other process-isolated tests do
    /// (`detlog::root_lifecycle_record_tests`). In that process this returns `None`
    /// and the test goes on to its assertions; in the parent it returns the child's
    /// output, after checking that the child's own report is that this one test ran
    /// and passed ([`shows_only_this_test_passed`]). A child has one test thread
    /// and no neighbour, so its subscriber is the first and only one that the
    /// logging callsite meets.
    fn in_a_process_of_its_own(name: &str) -> Option<std::process::Output> {
        const CHILD: &str = "HERMIT_REFUSAL_REPORTER_CHILD";
        let test = format!(
            "{}::{name}",
            module_path!()
                .split_once("::")
                .expect("a module below the crate")
                .1
        );
        if std::env::var_os(CHILD).as_deref() == Some(std::ffi::OsStr::new(&test)) {
            return None;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test.as_str(), "--nocapture", "--test-threads=1"])
            .env(CHILD, &test)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && shows_only_this_test_passed(&test, &stdout),
            "the child {test} did not pass alone: {:?}\nstdout:\n{stdout}\nstderr:\n{stderr}",
            output.status
        );
        Some(output)
    }

    /// What a real subscriber of this thread formats when `REASON` is reported
    /// under `fail_closed`, and what the reporter handed to the test-only list.
    fn the_log_of_one_report(fail_closed: bool) -> (String, Vec<String>) {
        REFUSAL_MESSAGES.with(|messages| messages.borrow_mut().clear());
        let output = Writer(Arc::new(Mutex::new(Vec::new())));
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::TRACE)
            .with_writer(output.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            report_refusal_reason(fail_closed, REASON)
        });
        let log = String::from_utf8(output.0.lock().unwrap().clone()).unwrap();
        let reported = REFUSAL_MESSAGES.with(|messages| messages.borrow().clone());
        (log, reported)
    }

    /// The log holds one event, an error, carrying the reason whole.
    fn assert_one_error_event(log: &str) {
        assert_eq!(log.lines().count(), 1, "the log:\n{log}");
        assert!(log.starts_with("ERROR "), "not an error event:\n{log}");
        assert!(
            log.trim_end().ends_with(REASON),
            "the reason is not whole:\n{log}"
        );
    }

    /// A refusal that ends the run (`fail_closed`, the setting
    /// `panic_on_unsupported_syscalls`): the reporter logs it as an error event and
    /// writes `hermit: ` and the reason as one line on stderr, once. The parent
    /// reads the child's stderr, the stderr of a run that ends with a refusal,
    /// and finds that line once, as a complete line, and the reason nowhere else.
    #[test]
    fn a_refusal_that_ends_the_run_is_logged_as_an_error_and_written_to_stderr() {
        let Some(output) = in_a_process_of_its_own(
            "a_refusal_that_ends_the_run_is_logged_as_an_error_and_written_to_stderr",
        ) else {
            let (log, reported) = the_log_of_one_report(true);
            assert_one_error_event(&log);
            assert_eq!(reported, [REASON]);
            return;
        };
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            reporter_lines(&stderr, REASON),
            1,
            "stderr of the run that ended:\n{stderr}"
        );
        assert_eq!(
            stderr.matches(REASON).count(),
            1,
            "stderr of the run that ended:\n{stderr}"
        );
    }

    /// A refusal that lets the run go on: the reporter logs it as an error event
    /// and does not write the reason to stderr, which on a backend whose tool runs
    /// inside the guest process is the guest's own descriptor 2. The parent checks
    /// that the reason is nowhere on the child's stderr; it does not examine
    /// anything else that stderr holds.
    #[test]
    fn a_refusal_that_lets_the_run_go_on_is_logged_as_an_error_and_not_written_to_stderr() {
        let Some(output) = in_a_process_of_its_own(
            "a_refusal_that_lets_the_run_go_on_is_logged_as_an_error_and_not_written_to_stderr",
        ) else {
            let (log, reported) = the_log_of_one_report(false);
            assert_one_error_event(&log);
            assert_eq!(reported, [REASON]);
            return;
        };
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !stderr.contains(REASON),
            "stderr of the run that went on:\n{stderr}"
        );
    }

    /// The check that a parent makes of its child's report, tried on output made
    /// up for the purpose, so that it is seen to refuse what it is there to
    /// refuse: the report must be that this one test ran and passed.
    #[test]
    fn the_parents_check_of_its_child_wants_the_complete_report_of_one_test() {
        const NAME: &str = "syscalls::helpers::refusal_reporter_tests::the_test";
        let alone = format!(
            "\nrunning 1 test\ntest {NAME} ... ok\n\ntest result: ok. 1 passed; 0 failed; 0 \
             ignored; 0 measured; 4538 filtered out; finished in 0.01s\n\n"
        );
        assert!(shows_only_this_test_passed(NAME, &alone));
        // Eleven tests that passed: their summary holds the text `1 passed`, so a
        // search for that text would take the run for the one.
        let eleven = alone
            .replace("running 1 test", "running 11 tests")
            .replace("ok. 1 passed", "ok. 11 passed");
        assert!(eleven.contains("1 passed"));
        assert!(!shows_only_this_test_passed(NAME, &eleven));
        // One test passed, but another than the one named.
        let other = alone.replace("::the_test ...", "::another_test ...");
        assert!(other.contains("1 passed"));
        assert!(!shows_only_this_test_passed(NAME, &other));
        // No test ran.
        let none = "\nrunning 0 tests\n\ntest result: ok. 0 passed; 0 failed; 0 ignored; 0 \
                    measured; 4539 filtered out; finished in 0.00s\n\n";
        assert!(!shows_only_this_test_passed(NAME, none));
        // The one test failed.
        let failed = alone
            .replace("... ok", "... FAILED")
            .replace("ok. 1 passed; 0 failed", "FAILED. 0 passed; 1 failed");
        assert!(!shows_only_this_test_passed(NAME, &failed));
        // A summary that goes on after its last field is not the whole of one.
        let longer = alone.replace("finished in 0.01s", "finished in 0.01s, and more");
        assert!(!shows_only_this_test_passed(NAME, &longer));
    }

    /// The count of the reporter's line that the terminating parent makes, tried
    /// on output made up for the purpose: a complete line counts, and a line that
    /// only ends with it, only begins with it, or has no newline does not.
    #[test]
    fn the_parents_count_of_the_reporters_line_wants_a_complete_line() {
        let line = format!("hermit: {REASON}\n");
        assert_eq!(reporter_lines(&line, REASON), 1);
        assert_eq!(reporter_lines(&format!("one\n{line}two\n"), REASON), 1);
        assert_eq!(reporter_lines(&format!("{line}{line}"), REASON), 2);
        // A line that ends with the reporter's, behind other bytes: a search for
        // the text would count it.
        let prefixed = format!("x{line}");
        assert!(prefixed.contains(&line));
        assert_eq!(reporter_lines(&prefixed, REASON), 0);
        // A line that begins with it and goes on.
        let longer = format!("hermit: {REASON} and more\n");
        assert!(longer.contains(REASON));
        assert_eq!(reporter_lines(&longer, REASON), 0);
        // The same bytes without the newline that ends a line, and no bytes.
        assert_eq!(reporter_lines(line.trim_end(), REASON), 0);
        assert_eq!(reporter_lines("", REASON), 0);
    }
}
