/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! A logical parked request can use several single-use RPC responses. Only the
//! scheduler daemon moves its queue entry; RPC handlers post bounded intents.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;

use reverie::CallbackSignalSite;
use reverie::ChildExitCompletion;
use reverie::ChildExitPublicationResult;
use reverie::ExitStatus;
use reverie::ParkedObservationLease;
use reverie::PendingDomain;
use reverie::PreparedSignalToken;
use reverie::ProcessSignalPublicationResult;
use reverie::SignalDeliveryPermit;
use reverie::SignalEvent;
use reverie::SignalProcessId;
use reverie::SignalTarget;
use serde::Deserialize;
use serde::Serialize;

use super::RealTimeFate;
use super::SchedRequest;
use super::SchedResponse;
use super::Scheduler;
use super::ThreadNextTurn;
use super::kernel_signal_bit;
use super::real_timer::TimerFailure;
use super::runqueue::SuspendedRunQueueEntry;
use super::sleep_signal::SleeperStateUnreadable;
use super::timed_waiters;
use super::timed_waiters::SignalTimerId;
use crate::ivar::Ivar;
use crate::resources::Permission;
use crate::resources::ResourceID;
use crate::resources::Resources;
use crate::syscalls::KernelSignalState;
use crate::tool_global::ResumeStatus;
use crate::types::ChildWaitExitClass;
use crate::types::ChildWaitSpec;
use crate::types::DetPid;
use crate::types::DetTid;
use crate::types::LogicalTime;
use crate::types::MmId;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ParkedWaitPolicy {
    NanosleepNoHandlerRestart { absolute_deadline: LogicalTime },
    PauseNoHandlerRestart,
}
#[derive(
    Clone,
    Copy,
    Debug,
    Eq,
    PartialEq,
    Ord,
    PartialOrd,
    Serialize,
    Deserialize
)]
pub struct ContinuationId {
    pub dettid: DetTid,
    pub nonce: u64,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) enum RpcOrigin {
    DirectRequestResources,
    ResumeParkedRequest {
        continuation: ContinuationId,
        cycle: u64,
    },
    ParentContinue,
    TraceSchedEvent,
    FutexAction,
    ThreadStart,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ControlCapability {
    None,
    ParkedWait {
        policy: ParkedWaitPolicy,
        site: CallbackSignalSite,
    },
    /// A witnessed EAGAIN from the exact original scalar read, with no bytes transferred.
    PolledRead {
        site: CallbackSignalSite,
    },
    /// A serial terminal wait whose complete selector remains scheduler-owned.
    ChildWait {
        site: CallbackSignalSite,
    },
    PublishOnly {
        lease: ParkedObservationLease,
        site: CallbackSignalSite,
    },
}
impl ControlCapability {
    fn site(self) -> Option<CallbackSignalSite> {
        match self {
            Self::None => None,
            Self::ParkedWait { site, .. }
            | Self::PolledRead { site }
            | Self::ChildWait { site }
            | Self::PublishOnly { site, .. } => Some(site),
        }
    }
}
/// How a thread can take a SIGALRM pending in its process's shared queue, if
/// it is the thread Linux's `complete_signal` chooses, read from the
/// scheduler's committed state (`Scheduler::alarm_reach`,
/// <https://github.com/rrnewton/hermit/issues/4929>).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum AlarmReach {
    /// Parked at a controlled site: a `pause` or a `nanosleep` whose deadline
    /// is ahead ends in its own turn at the front of its band
    /// (`Scheduler::end_parked_sleep_for_signal`); a polled read or a child
    /// wait is observed.
    Parked,
    /// Polling a call whose probe never ends for a pending signal (`poll`, an
    /// unmasked `ppoll`, `epoll_wait`, a receive, `rt_sigtimedwait`): it is
    /// woken (`Scheduler::wake_polling_alarm_receiver`).
    Poll,
    /// Polling a call whose probe takes a pending signal itself, under the
    /// call's own temporary mask (`select`, `pselect6`, and a `ppoll` with a
    /// temporary mask, whose requests carry the EINTR marker, as a `poll`'s
    /// and an unmasked `ppoll`'s also do): its next probe takes the copy.
    TakesAtItsProbe,
    /// Queued to run with a request filed: step 3 resumes it first.
    Queued,
    /// A vfork parent: Linux cannot wake it either, so the copy waits for it.
    VforkParent,
    /// Parked in an `rt_sigsuspend` the backend's own call serves
    /// (`Scheduler::backend_suspend_mask`, SIGSHARE S2b): the step-2 drain's
    /// `wake_backend_signal_waits` ends that wait for a signal its temporary
    /// mask lets in, after this generation, as Linux's interruptible sleep
    /// under the call's mask ends (`sys_rt_sigsuspend`). Nothing is done here.
    BackendSuspend,
    /// Waiting where this backend cannot interrupt the wait: a futex wait, a
    /// call outside the schedule, or another wait outside the run queue that
    /// neither the observation protocol nor the step-2 drain ends (not a
    /// backend-served `rt_sigsuspend`, `BackendSuspend`). Passed over (D1).
    OutOfReach,
}
/// Which threads a SIGALRM receiver choice counts as able to take the copy
/// (`Scheduler::alarm_wants`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum AlarmReachRule {
    /// Those this backend can give it to: the choice that is made.
    Backend,
    /// Also those waiting where this backend cannot interrupt the wait, which
    /// Linux wakes for the signal: the choice Linux makes, computed only to
    /// name where it differs (D1, `Scheduler::note_alarm_generation`).
    Linux,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ResourceOrigin {
    pub rpc: RpcOrigin,
    pub mm: MmId,
    pub control: ControlCapability,
}
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum NextTurnOwner {
    #[default]
    Ordinary,
    Observation {
        wait: ContinuationId,
        lease: ParkedObservationLease,
    },
    ReturningCaught {
        completed_wait: ContinuationId,
    },
}
/// Created only by the daemon's real request replacement, never by an RPC.
/// The original positive polling request remains the zero-effect read witness.
#[derive(Clone, Debug)]
struct ReadyPolledRead {
    request: Ivar<SchedRequest>,
    response: Ivar<SchedResponse>,
    origin: ResourceOrigin,
    epoch: u64,
    original: Resources,
}
impl ReadyPolledRead {
    fn matches(&self, turn: &ThreadNextTurn, resources: &Resources) -> bool {
        let expected = self.original.upgraded_to_runnable();
        self.original.poll_attempt > 0
            && self.request == turn.req
            && self.response == turn.resp
            && Some(self.origin) == turn.protocol.origin
            && self.epoch == turn.protocol.epoch
            && expected == *resources
    }
}
#[derive(Clone, Debug, Default)]
pub(crate) struct TurnProtocol {
    pub epoch: u64,
    pub owner: NextTurnOwner,
    pub origin: Option<ResourceOrigin>,
    ready_read: Option<ReadyPolledRead>,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RequestKey {
    pub dettid: DetTid,
    pub mm: MmId,
    pub epoch: u64,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AlarmControl {
    pub continuation: ContinuationId,
    pub request: RequestKey,
    pub site: CallbackSignalSite,
    pub lease: ParkedObservationLease,
    pub permit: SignalDeliveryPermit,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ResumeTicket {
    pub continuation: ContinuationId,
    pub cycle: u64,
    pub next_epoch: u64,
    pub site: CallbackSignalSite,
    pub nonce: u64,
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ResourceReply {
    Grant(ResumeStatus),
    ObserveSignal(Box<AlarmControl>),
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ObservationFinish {
    ResumeSameWait,
    /// The observation selected a caught signal: the syscall is interrupted.
    /// `dequeue` is the removal that selection made, as the observation's
    /// `Caught` step names it, so the scheduler can tell whether the signal
    /// that interrupts the wait has a recorded due time (a timer's
    /// publication or a guest-sent claimed copy;
    /// `ParkedRequests::observed_due_dequeues`).
    InterruptForCaught {
        selection: PreparedSignalToken,
        dequeue: Option<reverie::DequeueId>,
    },
    Terminate {
        selection: PreparedSignalToken,
    },
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum FinishAck {
    AwaitResume(ResumeTicket),
    Interrupted,
    Terminate,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ProtocolFailure {
    Identity,
    Phase,
    Unsupported,
    Overflow,
    UnexpectedControl,
    Timer(TimerFailure),
    Observation(reverie::SignalObservationFailure),
    /// A backend-forced frame-failure exit of a child that has (or had)
    /// more than one thread: refused by name, because the
    /// schedule-ordered mark for a synthesized death is proven only for
    /// single-threaded children.
    MultithreadedForcedChildExit,
}
impl From<TimerFailure> for ProtocolFailure {
    fn from(value: TimerFailure) -> Self {
        Self::Timer(value)
    }
}
#[derive(Clone, Debug)]
enum SavedMembership {
    Queued(SuspendedRunQueueEntry),
    ChildWait { parent: DetPid, spec: ChildWaitSpec },
}
#[derive(Clone, Copy, Debug)]
enum ContinuationPhase {
    Waiting,
    AwaitingResumeRegistration(ResumeTicket),
    Observing(ParkedObservationLease),
}
#[derive(Clone, Debug)]
pub(super) struct OwnedRequest {
    id: ContinuationId,
    request: Ivar<SchedRequest>,
    response: Ivar<SchedResponse>,
    resources: Resources,
    origin: ResourceOrigin,
    ready_read: Option<ReadyPolledRead>,
    membership: Option<SavedMembership>,
    cycle: u64,
    phase: ContinuationPhase,
}
#[derive(Clone, Debug)]
pub(crate) enum ControlIntent {
    Finish {
        wait: ContinuationId,
        lease: ParkedObservationLease,
        site: CallbackSignalSite,
        finish: ObservationFinish,
        ack: Ivar<Result<FinishAck, ProtocolFailure>>,
    },
    Resume {
        ticket: ResumeTicket,
        site: CallbackSignalSite,
        response: Ivar<SchedResponse>,
    },
}
#[derive(Debug, Default)]
pub(super) struct ParkedRequests {
    pub(super) nonce: u64,
    pub(super) requests: BTreeMap<ContinuationId, OwnedRequest>,
    intents: VecDeque<ControlIntent>,
    wake: Ivar<()>,
    pub failure: Option<ProtocolFailure>,
    pub control: Option<reverie::BackendSignalControl>,
    /// Each thread's outstanding delivery permit, at most one per thread.
    /// Threads of one process hold theirs independently, as Linux delivers
    /// each thread's signals on its own return to user mode.
    pub permits: BTreeMap<DetTid, SignalDeliveryPermit>,
    /// Per process, the queued thread that is to take the SIGALRM pending in
    /// its shared queue, as Linux's `complete_signal` chooses it
    /// (`Scheduler::select_parked_alarm`); step 3 resumes it before any other
    /// (`Scheduler::first_alarm_taker_entry`). Derived anew at every selection
    /// pass.
    pub alarm_takers: BTreeMap<DetPid, DetTid>,
    /// The process whose alarm taker step 3 last resumed by alarm priority,
    /// with no selection of the run queue's own since. While it is set, step
    /// 3 resumes no alarm taker by that priority, and no polling receiver is
    /// woken, so the run queue makes at least one choice of its own between
    /// any two alarm grants, for the same process or another
    /// (`Scheduler::alarm_priority_available`,
    /// <https://github.com/rrnewton/hermit/issues/4929>). One exception: a
    /// reserved SIGALRM poll probe (dh-ru056 slice 1,
    /// `Scheduler::reserved_probe_to_resume`) sets it, spending the alarm
    /// priority, but is itself selected whether or not that priority is
    /// available. Like a SIGCHLD taker it is exempt from the bound, which
    /// holds it to one probe grant per due entry instead, under the runtime's
    /// contract to deliver the entry at the read's completion. `Completed` is
    /// not checked further, so a completion that skips the delivery, followed
    /// by a polling read on another descriptor, can be probed again for the
    /// same entry; the thread's own grants come between the two probes, so
    /// there is no livelock.
    pub alarm_priority_served: Option<DetPid>,
    /// The pollers `Scheduler::wake_polling_alarm_receiver` woke, until step 3
    /// next resumes each: their substituted request is a signal delivery the
    /// alarm priority still serves (`Scheduler::takes_alarm_priority`).
    pub alarm_woken: BTreeSet<DetTid>,
    pub exit_fences: BTreeMap<DetTid, ExitBoundaryFence>,
    pub child_exit_reservations: BTreeMap<ProcessGeneration, ChildExitReservation>,
    pub completed_child_exits: BTreeMap<ProcessGeneration, CompletedChildExit>,
    /// Final processes without a live parent have no child-publication callback.
    /// Keep their descriptor cleanup fenced after the terminal boundary has
    /// cancelled peer RPCs, until the backend reports successful retirement.
    pub process_retirements: BTreeMap<ProcessGeneration, reverie::BackendProcessRetirement>,
    pub completed_process_retirements:
        BTreeMap<ProcessGeneration, reverie::BackendProcessRetirement>,
    pub terminal_processes: BTreeMap<ProcessGeneration, TerminalProcess>,
    pub completed: BTreeMap<DetTid, reverie::SignalBoundaryReceipt>,
    pub running: Option<DetTid>,
    pub failures: Vec<reverie::SignalProcessId>,
    pub failure_wakes: Vec<futures::channel::oneshot::Sender<()>>,
    /// Timer expirations published through the control and not yet dequeued,
    /// with the time each was due: the instant Linux sends the signal
    /// (`publish_real_expiry`, `publish_posix_timer_expiry`, through
    /// `note_timer_publication`). A coalesced publication, whose standard
    /// signal was already pending, keeps the pending event's entry and its
    /// first due time, and adds none.
    pub(super) timer_publications: Vec<TimerPublication>,
    /// For a thread observing a parked wait, the removal of a timer's
    /// published signal or a guest-sent claimed copy that its observation
    /// made, with when that copy was due
    /// (`Scheduler::apply_signal_dequeue`). The observation's finish takes it:
    /// a caught interruption of a `nanosleep` by exactly that removal notes the
    /// due time for the sleep's remaining time
    /// (https://github.com/rrnewton/hermit/issues/4931).
    pub(super) observed_due_dequeues: BTreeMap<DetTid, ObservedDueDequeue>,
    /// The parent-death signals (a kernel sigset) Detcore published to each
    /// live process through the control (`publish_parent_death_signal`),
    /// which `select_parked_alarm` asks the backend's recipients for, beside
    /// `SIGALRM`, so that one interrupts a parked wait as a timer's does.
    /// Kept until the process's last thread leaves: a signal no longer
    /// pending has no recipients.
    pub published_parent_death_signals: BTreeMap<DetPid, u64>,
    /// New parent-death copies whose generation step hasn't run yet, in
    /// publication order. Publication happens in the flush that opens the
    /// drain, but `note_signal_generation` judges run-queue reach and
    /// temporary masks, so it waits for the settled point after the
    /// sigkill fence, the run-queue drains and the step2a barriers, where
    /// a timer's signal is sent (`note_parent_death_generations`). Host
    /// timing can't choose which thread takes the signal meanwhile.
    pub(super) parent_death_generations: Vec<(DetPid, libc::c_int)>,
    /// The signals other than `SIGALRM` (a kernel sigset) of the new POSIX
    /// timer copies Detcore published to each live process
    /// (`publish_posix_timer_expiry`), each of which `select_parked_alarm`
    /// gives to the thread Linux's `complete_signal` chooses
    /// (`select_timer_signal_receivers`). Kept until the process's last
    /// thread leaves, as the parent-death set is: a signal no longer pending
    /// has no recipients.
    pub published_timer_signals: BTreeMap<DetPid, u64>,
    /// For each thread, the standard signals other than `SIGALRM` whose new
    /// POSIX timer copy Linux's `complete_signal` chose it for at generation
    /// (`Scheduler::note_signal_generation`). Like a guest-send claim, this
    /// records a wake choice rather than reserving the shared-queue entry: a
    /// thread whose pending flag Linux recalculates, as after it unblocks the
    /// signal, may still take the copy at its own return. What the claim
    /// stops is the scheduler ending or probing another thread's wait for
    /// that copy first. `SIGALRM` keeps `alarm_takers`, whose priority bound
    /// a periodic timer needs, and real-time signals stay out because the
    /// selection pass serves only standard signals.
    pub(super) timer_claims: BTreeMap<DetTid, u64>,
    /// The exits whose orphans a placing backend has been asked to place
    /// (`Scheduler::place_orphans_in_backend`), each once.
    pub placed_exits: BTreeSet<ProcessGeneration>,
    /// For each thread a pass woke for a copy -- a parked sleep it ended
    /// (`Scheduler::end_parked_sleep_for_signal`) or a poller it woke for a
    /// SIGALRM (`Scheduler::wake_polling_alarm_receiver`, always the
    /// process's copy) -- the copy it was woken for: its signal and the
    /// queue that holds it. Read while the thread still waits to take it, so
    /// that only a process-queue copy makes a sleep that copy's taker
    /// (`Scheduler::woken_signal_taker`) and no process wake is read as a
    /// wake for a private copy; `Scheduler::select_parked_alarm` drops the
    /// entry once neither holds.
    pub(super) woken_copies: BTreeMap<DetTid, WokenCopy>,
}

/// The queue that holds a copy a parked sleep is ended for. Linux keeps a
/// thread's own pending signals apart from its process's shared ones, and
/// dequeues its own first (`dequeue_signal`, kernel/signal.c:618-640 at
/// v6.17).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum CopyQueue {
    /// The process's shared queue: a timer's expiry, a published parent-death
    /// signal, or any other process-directed SIGALRM.
    Process,
    /// The woken thread's own queue.
    Thread,
}

/// The copy a parked sleep is ended for
/// (`Scheduler::end_parked_sleep_for_signal`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct WokenCopy {
    pub signo: libc::c_int,
    pub queue: CopyQueue,
    /// When the copy was sent or fell due, filled in where the sleep ends.
    /// It lives in this record so it can't outlive the wake it dates.
    pub due: Option<LogicalTime>,
    /// The commit point that ended the sleep. A send can't come after its
    /// wake, so this bounds an untimed copy's send from above.
    pub committed_at: Option<LogicalTime>,
}

/// A timer expiration published through the control and not yet dequeued.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct TimerPublication {
    pub pid: DetPid,
    pub process: SignalProcessId,
    pub event: SignalEvent,
    pub due: LogicalTime,
}

/// The removal of a timer's published signal or a guest-sent claimed copy
/// by an observing thread, with when the copy was due.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct ObservedDueDequeue {
    pub wait: ContinuationId,
    pub lease: ParkedObservationLease,
    pub dequeue: reverie::DequeueId,
    pub due: LogicalTime,
}

/// What `Scheduler::end_parked_sleep_for_signal` did with a thread's parked
/// call for a signal.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ParkedSleepEnd {
    /// The call is not a parked `pause` or `nanosleep` whose request is filed
    /// and unanswered under its parked-wait capability: the observation
    /// serves it, if it can. A sleep with an empty request, an answered one
    /// or no such capability is not observable either
    /// (`Scheduler::parked_alarm_observable` reads the same three facts), so
    /// a parked sleep is never observed.
    NotASleep,
    /// The sleep ended for the signal, in its own turn.
    Ended,
    /// The sleep stays parked, and is never observed: a `nanosleep` whose
    /// deadline was reached when the signal was sent, which completes at its
    /// own pop and takes the signal as the call returns; or a sleep whose
    /// wake `Scheduler::force_unblock_thread_at` refuses (its thread is held
    /// at a happens-before gate, or its consumed alarm owns its
    /// continuation), which keeps its place; or one whose wake failed, which
    /// ends the run by name (`Scheduler::fail_parked`); or a copy the process
    /// ignores now or Linux discarded as it was sent, an unreadable signal
    /// state, or a sleep whose exit or exec is in flight.
    LeftParked,
}

impl ParkedRequests {
    /// Records a timer publication due at `due`, from the backend's receipt.
    ///
    /// A publication that installed its event (`coalesced` false) is recorded
    /// with its due time, replacing an identical event's entry, which can only
    /// be stale since no identical event was pending. A coalesced one
    /// installed nothing: the kernel keeps the first pending event, so an
    /// identical entry keeps its first due time, and with none tracked (the
    /// pending signal is not a timer's this ledger saw) no entry is made.
    /// A publication that did not commit records nothing.
    fn note_timer_publication(
        &mut self,
        pid: DetPid,
        process: SignalProcessId,
        event: SignalEvent,
        due: LogicalTime,
        outcome: &ProcessSignalPublicationResult,
    ) {
        let ProcessSignalPublicationResult::Committed(receipt) = outcome else {
            return;
        };
        if receipt.coalesced {
            return;
        }
        self.timer_publications
            .retain(|p| !(p.pid == pid && p.process == process && p.event == event));
        self.timer_publications.push(TimerPublication {
            pid,
            process,
            event,
            due,
        });
    }

    /// Drops `pid`'s timer entries for `signal` at a flush of its pending
    /// copies (a disposition Linux ignores, or job control): the copies are
    /// gone, so a later caught copy of the same signal is not a timer's and
    /// takes no old due time.
    pub(super) fn flush_timer_publications(&mut self, pid: DetPid, signal: libc::c_int) {
        self.timer_publications
            .retain(|p| !(p.pid == pid && p.event.signal() == signal));
    }

    /// Drops a retired process's undequeued publications.
    pub(super) fn forget_timer_publications(&mut self, pid: DetPid) {
        self.timer_publications.retain(|p| p.pid != pid);
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct ExitBoundaryFence {
    pub permit: SignalDeliveryPermit,
    pub process: DetPid,
    pub mm: MmId,
    pub group: bool,
}

/// Exact backend process lifetime used as a deterministic map key.
///
/// `SignalProcessId` deliberately does not promise ordering.  The scheduler
/// needs ordered iteration for diagnostics and duplicate handling, so retain
/// the same identity in an orderable representation rather than keying on the
/// reusable numeric pid alone.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(super) struct ProcessGeneration {
    pub pid: DetPid,
    pub generation: u64,
}

impl ProcessGeneration {
    pub(super) fn from_backend(process: SignalProcessId) -> Self {
        Self {
            pid: DetPid::from_raw(process.tgid.as_raw()),
            generation: process.generation,
        }
    }
}

/// Scheduler classification at the final logical process transition.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum FinalProcessClass {
    Root,
    DirectParentTerminal { parent: SignalProcessId },
    LiveParent { parent: SignalProcessId },
}

/// Exact terminal process record retained after timer/task retirement.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct TerminalProcess {
    pub process: SignalProcessId,
    pub class: FinalProcessClass,
    pub status: ExitStatus,
}

/// State of the distinct stage-2 child-publication transaction.
///
/// The exit-boundary permit above is stage 1.  This state survives its
/// consumption and keeps the daemon fenced until the exact-generation child
/// status has either committed (with a typed receipt), failed after commit
/// (with that same receipt and errno), or been rejected before mutation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ChildExitReservationPhase {
    AwaitingTerminalStatus,
    AwaitingPublication {
        status: ExitStatus,
    },
    Published {
        completion: ChildExitCompletion,
        result: ChildExitPublicationResult,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct ChildExitReservation {
    pub child: SignalProcessId,
    pub parent: SignalProcessId,
    pub phase: ChildExitReservationPhase,
}

/// Terminal stage-2 outcome for one exact child generation.
///
/// Retaining rejected errors as well as committed receipts makes every exact
/// duplicate terminal: it can be acknowledged without publishing again, and a
/// failed-after-commit operation can never be forwarded twice.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct CompletedChildExit {
    pub completion: ChildExitCompletion,
    pub result: ChildExitPublicationResult,
}

/// Preserve the owner of an operation before a recipient has been selected.
/// In particular, process-wide recipient discovery has no failed task identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct SelectionFailure {
    pub pid: DetPid,
    pub tid: Option<DetTid>,
    pub failure: ProtocolFailure,
}

/// Test only: the controlled turn loop's pause at an open observation gate
/// (`Scheduler::observation_gate_pause_due`). It sleeps in 1 ms steps until
/// `release` is set, for at most 10 s. A plain `std::thread::sleep` keeps it
/// free of thread-local state; the caller holds no scheduler lock.
#[cfg(test)]
pub(super) fn pause_until_released(release: &std::sync::atomic::AtomicBool) {
    for _ in 0..10_000 {
        if release.load(std::sync::atomic::Ordering::Acquire) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

impl Scheduler {
    pub(crate) fn fail_parked(&mut self, tid: DetTid, failure: ProtocolFailure) {
        let pid = self
            .thread_tree
            .thread_to_leader
            .get(&tid)
            .copied()
            .unwrap_or(tid);
        self.fail_parked_location(pid, Some(tid), failure, "KVM parked signal protocol");
    }

    pub(super) fn fail_parked_selection(&mut self, error: SelectionFailure) {
        self.fail_parked_location(
            error.pid,
            error.tid,
            error.failure,
            if error.tid.is_some() {
                "KVM parked signal observation"
            } else {
                "KVM parked signal process selection"
            },
        );
    }

    /// End the run by name where acting on `tid`, a thread of `pid`, for a
    /// signal of the process's shared queue could take a copy another
    /// process sent and the admission claimed for a different thread
    /// (`contested_guest_send_claim`).
    fn refuse_contested_guest_send_claim(&self, pid: DetPid, tid: DetTid) {
        if let Some(refusal) = self.contested_guest_send_claim(pid, tid) {
            super::exit_on_scheduler_refusal(&refusal);
        }
    }

    fn fail_parked_location(
        &mut self,
        pid: DetPid,
        tid: Option<DetTid>,
        failure: ProtocolFailure,
        phase: &'static str,
    ) {
        if self.parked.failure.is_none() {
            tracing::error!(
                "KVM parked signal protocol failed for process {}, task {:?}: {:?}",
                pid,
                tid,
                failure
            );
            self.parked.failure = Some(failure);
        }
        self.real_timers.fail(
            pid,
            match failure {
                ProtocolFailure::Timer(f) => f,
                _ => TimerFailure::Unsupported,
            },
        );
        self.blocked
            .timed_waiters
            .remove_controlled_real_timer_deadline(pid);
        if let Some(wake) = self.report_backend_failure_location(super::BackendFailureLocation {
            pid: reverie::Pid::from_raw(pid.as_raw()),
            tid: tid.map(|tid| reverie::Tid::from_raw(tid.as_raw())),
            phase,
        }) {
            self.parked.failure_wakes.push(wake);
            self.parked.wake.try_put(());
        }
    }

    pub(crate) fn install_resource_origin(
        &mut self,
        tid: DetTid,
        origin: ResourceOrigin,
    ) -> Result<(), ProtocolFailure> {
        let turn = self.next_turns.get(&tid).ok_or(ProtocolFailure::Identity)?;
        if !self.rpc_incarnation_matches(tid, origin.mm) {
            return Err(ProtocolFailure::Identity);
        }
        // A control site exists only when the Reverie backend returned one, so
        // the site itself is the capability. `validate_site` still refuses a
        // site whose process and task were never bound to the real-timer table.
        if let Some(site) = origin.control.site() {
            let pid = *self
                .thread_tree
                .thread_to_leader
                .get(&tid)
                .ok_or(ProtocolFailure::Identity)?;
            self.real_timers.validate_site(pid, tid, origin.mm, site)?;
            match (origin.control, turn.protocol.owner) {
                (
                    ControlCapability::ParkedWait { .. }
                    | ControlCapability::PolledRead { .. }
                    | ControlCapability::ChildWait { .. },
                    NextTurnOwner::Ordinary | NextTurnOwner::ReturningCaught { .. },
                ) => {}
                (
                    ControlCapability::PublishOnly { lease, .. },
                    NextTurnOwner::Observation {
                        lease: expected, ..
                    },
                ) if lease == expected => {}
                _ => return Err(ProtocolFailure::Identity),
            }
        }
        let turn = self
            .next_turns
            .get_mut(&tid)
            .ok_or(ProtocolFailure::Identity)?;
        if turn.req.is_full() {
            // Existing legacy signal merging must retain its installed origin.
            if turn.protocol.origin != Some(origin) {
                return Err(ProtocolFailure::Phase);
            }
        } else {
            turn.protocol.origin = Some(origin);
            turn.protocol.ready_read = None;
        }
        Ok(())
    }

    pub(crate) fn post_control(
        &mut self,
        tid: DetTid,
        mm: MmId,
        intent: ControlIntent,
    ) -> Result<(), ProtocolFailure> {
        if !self.rpc_incarnation_matches(tid, mm) || self.backend_failed() {
            return Err(ProtocolFailure::Identity);
        }
        let expected_tid = match &intent {
            ControlIntent::Finish { wait, .. } => wait.dettid,
            ControlIntent::Resume { ticket, .. } => ticket.continuation.dettid,
        };
        if tid != expected_tid {
            return Err(ProtocolFailure::Identity);
        }
        self.parked.intents.push_back(intent);
        self.parked.wake.try_put(());
        Ok(())
    }

    pub(crate) fn registered_process(&self, tid: DetTid) -> Option<DetPid> {
        self.thread_tree.thread_to_leader.get(&tid).copied()
    }

    pub(crate) fn complete_signal_exec(
        &mut self,
        pid: DetPid,
        tid: DetTid,
        previous_mm: MmId,
        current_mm: MmId,
        identity: reverie::SignalTaskIdentity,
    ) -> Result<(), ProtocolFailure> {
        if self.registered_process(tid) != Some(pid)
            || self.parked.requests.keys().any(|wait| wait.dettid == tid)
        {
            return Err(ProtocolFailure::Identity);
        }
        self.real_timers
            .rebind_after_exec(pid, tid, previous_mm, current_mm, identity)?;
        self.exec_incarnations.insert(tid, current_mm);
        Ok(())
    }

    pub(crate) fn parked_resume_resources(
        &self,
        ticket: ResumeTicket,
        tid: DetTid,
        mm: MmId,
        site: CallbackSignalSite,
    ) -> Result<(DetPid, Resources), ProtocolFailure> {
        let owned = self
            .parked
            .requests
            .get(&ticket.continuation)
            .ok_or(ProtocolFailure::Identity)?;
        if owned.id.dettid != tid
            || owned.origin.mm != mm
            || ticket.site != site
            || !matches!(owned.phase, ContinuationPhase::AwaitingResumeRegistration(expected) if expected == ticket)
        {
            return Err(ProtocolFailure::Identity);
        }
        Ok((
            *self
                .thread_tree
                .thread_to_leader
                .get(&tid)
                .ok_or(ProtocolFailure::Identity)?,
            owned.resources.clone(),
        ))
    }

    /// Acknowledges the backend's dequeue of a pending signal of `pid`. A
    /// dequeue of the process's `ITIMER_REAL` copy does not restart the timer
    /// here: the restart waits for the next reconcile point
    /// (`reconcile_controlled_real_timer`), where the traced path restarts its
    /// own (<https://github.com/rrnewton/hermit/issues/4929>).
    pub(crate) fn apply_signal_dequeue(
        &mut self,
        pid: DetPid,
        tid: DetTid,
        dequeue: reverie::SignalDequeue,
    ) -> Result<super::real_timer::DequeueAck, TimerFailure> {
        if self.backend_failed() {
            self.real_timers.fail(pid, TimerFailure::Unsupported);
        }
        let ack = self.real_timers.dequeue(pid, dequeue)?;
        // The removal of a copy with a recorded due time: a timer's
        // published signal (matched by its exact event), or a guest-sent
        // copy claimed for this thread (matched by signal and queue).
        // Made by a thread observing a parked wait, it may be the signal that
        // interrupts that wait; the observation's finish decides
        // (`finish_observation`). A timer's exact event is judged first:
        // a guest copy coalesced with a pending timer copy queues nothing
        // new, so the removal is the timer's.
        let mut due = None;
        if dequeue.domain == PendingDomain::Process
            && let Some(index) = self.parked.timer_publications.iter().position(|p| {
                p.pid == pid && p.process == dequeue.process && p.event == dequeue.event
            })
        {
            due = Some(self.parked.timer_publications.remove(index).due);
        }
        if due.is_none() && self.sigchld_process(tid) == pid {
            due = self
                .guest_send_claims
                .get(&tid)
                .and_then(|claim| claim.due_for(dequeue.domain, dequeue.event.signal()));
        }
        if let Some(due) = due
            && let Some(NextTurnOwner::Observation { wait, lease }) =
                self.next_turns.get(&tid).map(|turn| turn.protocol.owner)
        {
            self.parked.observed_due_dequeues.insert(
                tid,
                ObservedDueDequeue {
                    wait,
                    lease,
                    dequeue: dequeue.id(),
                    due,
                },
            );
        }
        Ok(ack)
    }

    /// Restarts `pid`'s controlled real timer at reconcile point `t` if its
    /// last copy was dequeued, on its grid after `t`, and queues the new
    /// deadline. The reconcile points are the traced path's
    /// (`reconcile_alarm`, `reconcile_inactive_alarms`): the process's
    /// `getitimer` or `setitimer` (O1), the end of a signalfd read or
    /// `rt_sigtimedwait` that may have consumed the copy (O2), each at the
    /// caller's current time, and every quiesced boundary (O3), at the
    /// committed time. So a copy taken at a return to user mode restarts
    /// the timer after the turn that took it has been charged, as on the
    /// traced path, rather than at the backend's earlier dequeue instant.
    /// Returns the new deadline. A restart that does not fit fails the run.
    pub(super) fn reconcile_controlled_real_timer(
        &mut self,
        pid: DetPid,
        t: LogicalTime,
    ) -> Option<LogicalTime> {
        match self.real_timers.reconcile(pid, t) {
            Ok(Some(deadline)) => {
                self.blocked
                    .timed_waiters
                    .insert_controlled_real_timer_deadline(deadline, pid);
                tracing::debug!(
                    "[dpid {}] SIGALRM left the shared queue; ITIMER_REAL restarted at {:?}.",
                    pid,
                    deadline
                );
                Some(deadline)
            }
            Ok(None) => None,
            Err(failure) => {
                self.fail_parked_location(
                    pid,
                    None,
                    ProtocolFailure::Timer(failure),
                    "KVM controlled ITIMER_REAL restart",
                );
                None
            }
        }
    }

    /// O3 for the controlled real timers: restart, at committed time `t`,
    /// every one whose copy was dequeued since the last reconcile point.
    pub(super) fn reconcile_dequeued_real_timers(&mut self, t: LogicalTime) {
        for pid in self.real_timers.dequeued_processes() {
            self.reconcile_controlled_real_timer(pid, t);
        }
    }

    /// The period of `pid`'s controlled real timer, when it is periodic.
    pub(super) fn controlled_real_timer_period(&self, pid: DetPid) -> Option<LogicalTime> {
        self.real_timers.interval(pid)
    }

    /// Replaces the process's `ITIMER_REAL`.
    ///
    /// The installed control decides which timer model serves it: with a
    /// control, the real timer follows the backend's acknowledged dequeues;
    /// without one, Detcore's own alarm model in the timed waiters serves it.
    /// A backend whose guest is reached only through the control never runs a
    /// sequentialized guest without one: Detcore reports that need through
    /// [`reverie::Tool::requires_signal_control`], and reverie-kvm refuses the
    /// run before any guest code, with ENOSYS from the runner that has no
    /// control to offer and EINVAL from a runner whose offer was not taken.
    #[allow(
        clippy::too_many_arguments,
        reason = "timer registration mirrors the RPC variants' flat fields"
    )]
    pub(crate) fn replace_real_timer(
        &mut self,
        pid: DetPid,
        tid: DetTid,
        now: LogicalTime,
        duration: LogicalTime,
        interval: LogicalTime,
        signal: nix::sys::signal::Signal,
        host_deadline: Option<u64>,
    ) -> Result<(LogicalTime, LogicalTime), TimerFailure> {
        if !self.signal_control_installed() {
            return Ok(self.register_alarm(
                pid,
                tid,
                now,
                duration,
                interval,
                signal,
                host_deadline,
            ));
        }
        // The controlled model keeps virtual deadlines; a host-clock arming
        // there is refused by name (future KVM work), never silently kept
        // virtual. Ptrace, the reference backend, uses the traced model above.
        if host_deadline.is_some() {
            return Err(TimerFailure::HostClockArming);
        }
        if signal != nix::sys::signal::Signal::SIGALRM {
            return Err(TimerFailure::Unsupported);
        }
        let (old, next) = self
            .real_timers
            .replace(pid, tid, now, duration, interval)?;
        self.blocked
            .timed_waiters
            .remove_controlled_real_timer_deadline(pid);
        if let Some(deadline) = next {
            self.blocked
                .timed_waiters
                .insert_controlled_real_timer_deadline(deadline, pid);
        }
        Ok((old.remaining, old.interval))
    }

    pub(crate) fn itimer_snapshot(
        &self,
        pid: DetPid,
        now: LogicalTime,
    ) -> Result<super::real_timer::ItimerSnapshot, TimerFailure> {
        if self.signal_control_installed() {
            return self.real_timers.snapshot(pid, now);
        }
        Ok(match self.blocked.timed_waiters.alarm_state(pid) {
            Some((_, interval)) => super::real_timer::ItimerSnapshot {
                remaining: self.alarm_remaining(pid, now),
                interval,
            },
            None => super::real_timer::ItimerSnapshot::default(),
        })
    }

    pub(super) fn control_waiter(&self) -> Ivar<()> {
        self.parked.wake.clone()
    }

    pub(super) fn wake_control_waiter(&mut self) {
        self.parked.wake.try_put(());
    }

    pub(super) fn control_barrier(&self) -> bool {
        !self.parked.exit_fences.is_empty()
            || !self.parked.child_exit_reservations.is_empty()
            || !self.parked.process_retirements.is_empty()
            || self
                .parked
                .requests
                .values()
                .any(|r| matches!(r.phase, ContinuationPhase::AwaitingResumeRegistration(_)))
    }

    /// The release flag of the test-only `observation_gate_pause`, while it is
    /// not yet released and a parked observation is open: some thread's turn
    /// is still owned by its observation, whose finish is not yet drained.
    #[cfg(test)]
    pub(super) fn observation_gate_pause_due(
        &self,
    ) -> Option<std::sync::Arc<std::sync::atomic::AtomicBool>> {
        let release = self.observation_gate_pause.as_ref()?;
        let open = self
            .next_turns
            .values()
            .any(|turn| matches!(turn.protocol.owner, NextTurnOwner::Observation { .. }));
        (open && !release.load(std::sync::atomic::Ordering::Acquire)).then(|| release.clone())
    }

    /// Both timed pop sites dispatch before any host-capable signal operation.
    /// While it runs, `signal_sent_at` is the event's own time: a pass pops
    /// one due event, so committed time may already be past later deadlines,
    /// and a sleep the signal reaches is judged by when the signal was due
    /// (`wake_signaled_guest_as`).
    pub(super) fn dispatch_timed_signal(
        &mut self,
        deadline: LogicalTime,
        id: SignalTimerId,
        target: timed_waiters::SignalTarget,
        signal: timed_waiters::TimerSignal,
        normal_due: bool,
        observed_now: LogicalTime,
    ) {
        let previous = self.signal_sent_at.replace(deadline);
        self.dispatch_timed_signal_at(deadline, id, target, signal, normal_due, observed_now);
        self.signal_sent_at = previous;
    }

    fn dispatch_timed_signal_at(
        &mut self,
        deadline: LogicalTime,
        id: SignalTimerId,
        target: timed_waiters::SignalTarget,
        signal: timed_waiters::TimerSignal,
        normal_due: bool,
        observed_now: LogicalTime,
    ) {
        let tid = target.tid();
        let signal = match signal {
            timed_waiters::TimerSignal::Send(signal) => signal,
            // Detcore does not deliver a timer's real-time signal. An expiration Linux
            // discards, or queues where nothing can yet observe it, changes
            // nothing, and the run goes on; any other stops it by name
            // (https://github.com/rrnewton/hermit/issues/3893,
            // https://github.com/rrnewton/hermit/issues/4089). Only a fail-closed
            // run registers such an expiration (`Detcore::handle_timer_settime`);
            // a permissive one never arms it.
            timed_waiters::TimerSignal::RefuseRealTime(signo) => {
                match self.real_time_expiration_fate(id.process(), target, signo) {
                    RealTimeFate::Discarded => return,
                    RealTimeFate::Queued => {
                        *self
                            .pending_real_time_expirations
                            .entry(id.process())
                            .or_default() |= kernel_signal_bit(signo);
                        super::note_real_time_expiration_kept_pending();
                        tracing::debug!(
                            "[scheduler] real-time signal {} of a timer of process {} expired while every thread blocked it; pending",
                            signo,
                            id.process()
                        );
                        return;
                    }
                    RealTimeFate::Deliverable => super::refuse_real_time_expiration(signo),
                }
            }
        };
        if let timed_waiters::SignalTarget::Thread(thread) = target {
            if matches!(id, SignalTimerId::Posix(..)) {
                self.fire_posix_timer(deadline, id, target, signal);
            } else {
                self.fire_thread_timer(id, thread, signal);
            }
        } else if self.signal_control_installed() && matches!(id, SignalTimerId::Alarm(_)) {
            if let Err(failure) = self.publish_real_expiry(id.process(), deadline) {
                self.fail_parked(tid, failure);
            }
        } else if self.signal_control_installed()
            && let SignalTimerId::Posix(process, timer) = id
        {
            // A controlled backend's guest tasks are reached only through the
            // control: the physical send below would hit a host process.
            if let Err(failure) = self.publish_posix_timer_expiry(process, timer, signal) {
                self.fail_parked(tid, failure);
            }
        } else if normal_due && matches!(id, SignalTimerId::ChildExit { .. }) {
            let parent = id.process();
            // Where the scheduler models signal targets, the thread that takes
            // this send is marked when it does (`dequeue_sigchld`); a mark for
            // the process, its leader's id, would let any thread's delivery of
            // any copy take it. Where the send window is not used, the mark
            // is the process's, as before it.
            let leader_marked = (!self.models_signal_targets
                || !self.sigchld_window_usable(parent))
                && self.blocked.sigchld_ready.insert(parent);
            if let Some(deferred) = self.deferred_child_exit_sigchld(parent, tid) {
                // That thread already dequeued a `SIGCHLD` of this process (the
                // kernel's own, raised when the tracer released the child), and
                // its delivery was deferred. A standard signal coalesces, so
                // that delivery stands for this exit: commit it now instead of
                // sending a second one, which would also find the thread in no
                // pool at all.
                self.undefer_sigchld(deferred);
                self.blocked.sigchld_ready.insert(deferred);
                self.readmit_ready_thread(deferred);
                if let SignalTimerId::ChildExit { child, .. } = id {
                    self.child_exit_sigchld.stand_in(parent, child);
                }
            } else {
                // Where the scheduler models signal targets, send to the thread
                // the kernel gives this shared-queue `SIGCHLD`
                // (`fire_child_exit_alarm`): the child's creator (`tid`) if it
                // does not block the signal and no `rt_sigsuspend` sibling the
                // kernel would wake instead exists, otherwise the next thread
                // that does not. Only if that thread sleeps outside the
                // schedule is it woken (`arm_signaled_background`); a gated
                // wait holds `SIGCHLD` until its call returns
                // (https://github.com/rrnewton/hermit/issues/3146).
                let SignalTimerId::ChildExit { child, .. } = id else {
                    unreachable!("matched a ChildExit timer");
                };
                let receiver = match self.send_child_exit_sigchld(parent, tid, child) {
                    super::child_exit_sigchld::ChildExitSend::NotOwned => self
                        .sending_controlled_child_exit(child, |s| {
                            s.fire_child_exit_alarm(parent, tid, None, None)
                        }),
                    super::child_exit_sigchld::ChildExitSend::Nothing => {
                        // No copy will take the process's mark set above.
                        // Without publication, nothing would clear it before a
                        // later, host-timed SIGCHLD delivery to the leader took
                        // it and skipped its deferral.
                        if leader_marked && self.child_exit_publication().is_err() {
                            self.blocked.sigchld_ready.remove(&parent);
                        }
                        None
                    }
                    super::child_exit_sigchld::ChildExitSend::Sent(receiver) => receiver,
                };
                // A receiver armed for the release barrier carries its own
                // mark (`arm_signaled_background`) and takes this signal at a
                // fixed point, so the process's mark set above would outlive
                // it and could later let another, host-timed `SIGCHLD`
                // delivery to the leader skip its deferral (the Codex review
                // of https://github.com/rrnewton/hermit/commit/2f046e41b49d4b24b1bec605f269e3c3afde5895).
                if leader_marked
                    && receiver.is_some_and(|receiver| {
                        receiver != parent && self.blocked.signaled_background.contains(&receiver)
                    })
                {
                    self.blocked.sigchld_ready.remove(&parent);
                }
            }
        } else if !self.divert_in_guest_fatal_alarm(deadline, id, tid, signal, observed_now) {
            if matches!(id, SignalTimerId::Posix(..)) {
                self.fire_posix_timer(deadline, id, target, signal);
            } else if let SignalTimerId::Alarm(process) = id {
                self.fire_itimer_real(deadline, process, tid, signal);
            } else {
                // Without publication reports, a timer dispatched here (an empty
                // run queue's wake) takes the child-exit ledger's decision too:
                // it records the scheduler's send, or sends nothing where the
                // kernel's copy was delivered first.
                let nothing_to_send = self.child_exit_publication().is_err()
                    && match id {
                        SignalTimerId::ChildExit { child, parent } => {
                            self.child_exit_sigchld.timer(parent, child)
                                == Some(super::child_exit_sigchld::TimerSend::Nothing)
                        }
                        _ => false,
                    };
                if !nothing_to_send {
                    match id {
                        // A controlled child exit's send is its publication's
                        // effect (`child_exit_sink`).
                        SignalTimerId::ChildExit { child, .. } => self
                            .sending_controlled_child_exit(child, |s| {
                                s.fire_alarm(id.process(), tid, signal)
                            }),
                        _ => self.fire_alarm(id.process(), tid, signal),
                    }
                }
            }
        }
    }

    /// What Linux does with an expiration of a timer of `process` that
    /// notifies with real-time signal `signo` (`target`: armed by this thread,
    /// or notifying exactly this one), as far as the guest could tell
    /// (https://github.com/rrnewton/hermit/issues/4089). The threads below are
    /// the process's live threads, or for a thread-directed timer only its
    /// named thread, if live: Linux queues that expiration on the thread's own
    /// queue and drops it once the thread is gone
    /// (https://github.com/rrnewton/hermit/issues/4164). A thread-directed
    /// expiration kept pending is recorded for the whole process, so a call of
    /// any thread that could observe it refuses: more refusals than Linux
    /// would justify, never a silent difference.
    ///
    /// - [`RealTimeFate::Discarded`]: nobody can see it. The process has no
    ///   live thread, or the signal is ignored and a thread that does not block
    ///   it takes it, which discards it at delivery (or at generation,
    ///   `sig_ignored`).
    /// - [`RealTimeFate::Queued`]: every live thread blocks it, so Linux queues
    ///   it, and nothing can observe it yet: no signalfd the process created or
    ///   inherited reads it (`signalfd_masks`), no handler return may unblock it
    ///   (`handler_restore_unblocked`), and no thread of the process has made a
    ///   call outside the schedule (`background_call_processes`). Kept in
    ///   `pending_real_time_expirations`.
    /// - [`RealTimeFate::Deliverable`]: anything else, including whatever this
    ///   cannot decide; the run refuses as before.
    ///
    /// Each mask is the one the schedule fixes (`thread_signal_mask_for`, or the
    /// guest's own mask for a thread Detcore holds under a private one,
    /// `saved_guest_sigmasks`). A thread in a call outside the schedule makes
    /// the expiration deliverable: its live mask is host-timed, and its
    /// recorded one is the call's temporary mask, while the mask restored
    /// when the call returns may not block the signal. The dispositions are
    /// read from a thread stopped at a request. Called only at the two timed
    /// pops, where no guest thread holds the turn.
    ///
    /// Without signal-target modelling (`models_signal_targets`) none of those
    /// masks is recorded, and the arming thread's state decides as before.
    pub(super) fn real_time_expiration_fate(
        &self,
        process: DetPid,
        target: timed_waiters::SignalTarget,
        signo: i32,
    ) -> RealTimeFate {
        let bit = kernel_signal_bit(signo);
        if !self.models_signal_targets {
            return match self.read_sleeper_signal_state(target.tid()) {
                Ok(state) if state.discarded_at_generation() & bit != 0 => RealTimeFate::Discarded,
                Err(SleeperStateUnreadable::Gone) => RealTimeFate::Discarded,
                _ => RealTimeFate::Deliverable,
            };
        }
        let mut threads = self.process_signal_targets(process);
        if let timed_waiters::SignalTarget::Thread(named) = target {
            threads.retain(|thread| *thread == named);
        }
        if threads.is_empty() {
            return RealTimeFate::Discarded;
        }
        let mut every_thread_blocks = true;
        let mut outside_the_schedule = false;
        let mut ignored = None;
        for &thread in &threads {
            if self.blocked.out_of_scheduler_masks.contains_key(&thread) {
                outside_the_schedule = true;
                continue;
            }
            let mask = match self.saved_guest_sigmasks.get(&thread) {
                Some(mask) => *mask,
                None => match self.thread_signal_mask_for(thread, signo) {
                    Some(mask) => mask,
                    None => return RealTimeFate::Deliverable,
                },
            };
            if mask & bit == 0 {
                every_thread_blocks = false;
            }
            if ignored.is_none() {
                match self.read_sleeper_signal_state(thread) {
                    Ok(state) => ignored = Some(state.ignored & bit != 0),
                    Err(_) => return RealTimeFate::Deliverable,
                }
            }
        }
        let Some(ignored) = ignored else {
            // Every thread is outside the schedule.
            return RealTimeFate::Deliverable;
        };
        if ignored && !every_thread_blocks {
            return RealTimeFate::Discarded;
        }
        let recorded =
            |map: &BTreeMap<DetPid, u64>| map.get(&process).is_some_and(|mask| mask & bit != 0);
        if outside_the_schedule
            || !every_thread_blocks
            || self.background_call_processes.contains(&process)
            || recorded(&self.signalfd_masks)
            || recorded(&self.handler_restore_unblocked)
        {
            return RealTimeFate::Deliverable;
        }
        RealTimeFate::Queued
    }

    /// A new process inherits what its creator recorded about signalfds and
    /// handler returns (`signalfd_masks`, `handler_restore_unblocked`): a fork
    /// copies the descriptor table, and a fork inside a handler returns from it
    /// in the child too. Copied at creation, so a later re-parenting changes
    /// nothing.
    pub(crate) fn inherit_real_time_records(&mut self, creator: DetPid, child: DetPid) {
        for map in [
            &mut self.signalfd_masks,
            &mut self.handler_restore_unblocked,
        ] {
            if let Some(mask) = map.get(&creator).copied() {
                *map.entry(child).or_default() |= mask;
            }
        }
    }

    /// Record that a handler's return in `process` restores a mask leaving
    /// `unblocked` (real-time signals, a kernel sigset) unblocked
    /// (`handler_restore_unblocked`).
    pub(crate) fn record_handler_restore_unblocked(&mut self, process: DetPid, unblocked: u64) {
        *self.handler_restore_unblocked.entry(process).or_default() |= unblocked;
    }

    /// Record that `process` created a signalfd for `mask` (a kernel sigset),
    /// so a real-time timer expiration it could read is never kept pending
    /// (`real_time_expiration_fate`).
    pub(crate) fn register_signalfd(&mut self, process: DetPid, mask: u64) {
        *self.signalfd_masks.entry(process).or_default() |= mask;
        // Its description may be shared with any process.
        self.note_replay_take_cover(None, mask);
        // The call may have changed the mask of a descriptor a background read
        // already holds (`signalfd4` on an existing descriptor, whose
        // description any process may share), so a read out now may read
        // SIGCHLD whatever its descriptor read when it began
        // (`outside_call_may_take_sigchld`).
        if mask & super::kernel_signal_bit(libc::SIGCHLD) != 0 {
            for read in self.background_reads.values_mut() {
                if matches!(read.signals, super::BackgroundReadSignals::Signalfd(_)) {
                    read.signals = super::BackgroundReadSignals::Unknown;
                }
            }
        }
        // Its reads are not observed by the fallback's records
        // (`thread_timer_copies`), and its description may be shared with any
        // process (`signalfd_may_read`), so every process's records of a
        // covered signal go.
        self.thread_timer_copies
            .retain(|(_, signo), _| mask & super::kernel_signal_bit(*signo) == 0);
    }

    /// The real-time signals pending for `process` from timer expirations
    /// that every thread blocked (`pending_real_time_expirations`).
    pub(crate) fn pending_real_time_expirations(&self, process: DetPid) -> u64 {
        self.pending_real_time_expirations
            .get(&process)
            .copied()
            .unwrap_or(0)
    }

    /// Discard `signals` from `process`'s pending real-time expirations, as
    /// Linux flushes a pending signal whose disposition becomes `SIG_IGN`.
    pub(crate) fn discard_pending_real_time_expirations(&mut self, process: DetPid, signals: u64) {
        if let Some(pending) = self.pending_real_time_expirations.get_mut(&process) {
            *pending &= !signals;
            if *pending == 0 {
                self.pending_real_time_expirations.remove(&process);
            }
        }
    }

    /// The thread of `process` whose deferred `SIGCHLD` delivery
    /// (`blocked.sigchld_deferred`) a child-exit timer of `process` commits.
    /// Where the scheduler models signal targets, any thread of the process may
    /// have dequeued the shared-queue signal: the child's creator (`creator`)
    /// first, as the kernel prefers it, then the others in thread-ID order.
    /// Otherwise the timer targets the leader, so only the leader is looked up,
    /// as before.
    pub(super) fn deferred_child_exit_sigchld(
        &self,
        process: DetPid,
        creator: DetTid,
    ) -> Option<DetTid> {
        if !self.models_signal_targets {
            // A delivery the child-exit ledger matched to another child's exit
            // stands for that one (`ChildExitSigchldLedger::attributed`),
            // where publication is not reported (with it, as before).
            return (self.blocked.sigchld_deferred.contains(&process)
                && (self.child_exit_publication().is_ok()
                    || !self.child_exit_sigchld.attributed.contains(&process)))
            .then_some(process);
        }
        // A delivery the child-exit ledger matched to another child's exit
        // stands for that one, not this (`ChildExitSigchldLedger::attributed`).
        let stands_in = |thread: &DetTid| {
            self.sigchld_process(*thread) == process
                && !self.child_exit_sigchld.attributed.contains(thread)
        };
        if self.blocked.sigchld_deferred.contains(&creator) && stands_in(&creator) {
            return Some(creator);
        }
        self.blocked
            .sigchld_deferred
            .iter()
            .copied()
            .find(|thread| stands_in(thread))
    }

    fn publish_real_expiry(
        &mut self,
        pid: DetPid,
        deadline: LogicalTime,
    ) -> Result<(), ProtocolFailure> {
        let process = self.real_timers.process_identity(pid)?;
        let control = self
            .parked
            .control
            .clone()
            .ok_or(ProtocolFailure::Identity)?;
        let siginfo = super::discarded_at_send::itimer_real_siginfo();
        let event = SignalEvent::new(
            libc::SIGALRM,
            siginfo,
            SignalTarget::Process { pid: process.tgid },
        )
        .map_err(|_| ProtocolFailure::Identity)?;
        // Linux sends the expiry to the leader (`it_real_fn` names
        // `leader_pid`), and `prepare_signal` drops it there when the leader
        // leaves SIGALRM unblocked and ignores it
        // (<https://github.com/rrnewton/hermit/issues/4929>): nothing is
        // queued, so nothing is published, and the timer waits for a
        // shared-queue SIGALRM dequeue, as the traced model's does
        // (`leader_ignores_sigalrm`).
        let leader = DetTid::from_raw(pid.as_raw());
        if self.discarded_when_sent_to(leader, libc::SIGALRM, None) {
            tracing::info!(
                "[dpid {}] SIGALRM expired while its leader ignores it; discarded at generation, the timer waits for a dequeue.",
                pid
            );
            self.real_timers.discard_expiry(pid, deadline)?;
            return Ok(());
        }
        let expiry = self.real_timers.expire(pid, deadline)?;
        // No await/unlock between publication and consuming this exact causal
        // expiry. Standard-signal coalescing is not used as a retry mechanism.
        let outcome = control.process.publish_alarm(process, event);
        if matches!(
            outcome,
            ProcessSignalPublicationResult::FailedAfterCommit { .. }
        ) {
            self.parked.failures.push(process);
        }
        self.parked
            .note_timer_publication(pid, process, event, deadline, &outcome);
        self.real_timers.publication(expiry, outcome)?;
        // A new copy in the shared queue: Linux's `complete_signal` chooses the
        // thread it wakes for it now, and moves the process's `curr_target`
        // when its walk chose that thread. A copy the queue already held
        // chooses nothing (`legacy_queue`).
        if let ProcessSignalPublicationResult::Committed(receipt) = outcome
            && !receipt.coalesced
        {
            self.note_alarm_generation(pid)?;
        }
        Ok(())
    }

    /// Publishes one expiration of `process`'s process-directed POSIX timer
    /// `timer` through the installed control, as Linux queues a
    /// `SIGEV_SIGNAL` timer's signal on the process's shared queue with
    /// `SI_TIMER` and the timer's id. The expiration was popped at its
    /// virtual-time deadline (`dispatch_timed_signal`), and the publication
    /// commits under the same scheduler lock, so what is pending after it is a
    /// function of the schedule. Linux runs `complete_signal` for a new copy
    /// of any signal it queues (`posixtimer_queue_sigqueue`,
    /// kernel/signal.c:1942-1952 and 963 at v7.1.3), so a new copy goes
    /// through the generation step an `ITIMER_REAL` expiration's does, with
    /// its own signal (`note_signal_generation`); a waiter it should
    /// interrupt is found as that expiration's is, among the recipients the
    /// backend reports for the pending signal (`select_parked_alarm`): the
    /// thread the same rule chooses, for a SIGALRM by the SIGALRM step and
    /// for any other signal from `published_timer_signals`. A copy Linux
    /// discards when it is sent, one the leader leaves unblocked and ignores,
    /// is not published at all, and chooses no thread.
    ///
    /// `si_overrun` is 0, as `timer_getoverrun` reports; the timer's
    /// `sigev_value` is not retained by `timer_create`, so `si_value` is 0.
    // TODO-HUMAN-REVIEW(PR-1019): Review routing POSIX timer expirations
    // through the backend's ProcessSignalControl::publish_timer_expiry.
    fn publish_posix_timer_expiry(
        &mut self,
        pid: DetPid,
        timer: i32,
        signal: nix::sys::signal::Signal,
    ) -> Result<(), ProtocolFailure> {
        let process = self.real_timers.process_identity(pid)?;
        let control = self
            .parked
            .control
            .clone()
            .ok_or(ProtocolFailure::Identity)?;
        let signo = signal as libc::c_int;
        // Linux's `send_sigqueue` checks the signal against the leader
        // (`pid_task` of the timer's process; no thread of it runs where the
        // scheduler publishes the expiry), and `prepare_signal` drops it there
        // when the leader leaves it unblocked and ignores it (`sig_ignored`,
        // kernel/signal.c:104-123 and 1966-2030 at v6.12): nothing is queued,
        // `complete_signal` chooses no thread and `curr_target` stays where it
        // was. So nothing is published, as for an `ITIMER_REAL` expiry
        // (`publish_real_expiry`), and no SIGALRM receiver is chosen for it
        // (the Claude review of <https://github.com/rrnewton/hermit/issues/4929>,
        // slice 2, round 4). The timer itself rearms as before. Named at DEBUG,
        // not INFO: the traced model records no such line, and a KVM-only INFO
        // record would lower the parity credit of every cell where it appears
        // (`note_alarm_generation`).
        let leader = DetTid::from_raw(pid.as_raw());
        if self.discarded_when_sent_to(leader, signo, None) {
            tracing::debug!(
                "[dpid {}] POSIX timer {} expired with signal {} while its leader ignores it; discarded at generation.",
                pid,
                timer,
                signo
            );
            return Ok(());
        }
        let mut siginfo = [0; 128];
        siginfo[..4].copy_from_slice(&signo.to_ne_bytes());
        siginfo[8..12].copy_from_slice(&libc::SI_TIMER.to_ne_bytes());
        // `si_timerid`, the first field of the kernel's `_timer` member.
        siginfo[16..20].copy_from_slice(&timer.to_ne_bytes());
        let event = SignalEvent::new(signo, siginfo, SignalTarget::Process { pid: process.tgid })
            .map_err(|_| ProtocolFailure::Identity)?;
        let outcome = control.process.publish_timer_expiry(process, event);
        // Due at the expiration being dispatched (`signal_sent_at`).
        let due = self.signal_sent_at();
        self.parked
            .note_timer_publication(pid, process, event, due, &outcome);
        match outcome {
            ProcessSignalPublicationResult::Committed(receipt) => {
                // A new copy, of SIGALRM or of any other signal: Linux's
                // `complete_signal` runs for it, so the walk chooses its
                // thread and moves `curr_target`, D1 is named, and a fatal
                // copy D1 leaves with no receiver is refused
                // (`note_signal_generation`,
                // <https://github.com/rrnewton/hermit/issues/4929>). A copy of
                // another signal is recorded too, so that the selection gives
                // it to the thread the same rule chooses, parked or not
                // (`select_timer_signal_receivers`).
                //
                // A copy the backend reports coalesced chooses nothing. Where
                // the timer's own earlier copy is still queued, that is
                // Linux's rule: the timer adds an overrun instead
                // (TRACE_SIGNAL_ALREADY_PENDING, kernel/signal.c:2060-2064 at
                // v7.1.3). Where only another source's copy of the signal is
                // pending, Linux queues the timer's own entry beside it and
                // runs `complete_signal` (line 2079), but the backend reports
                // that copy coalesced too, so no thread is chosen for it here:
                // a gap this shares with SIGALRM.
                if !receipt.coalesced {
                    self.note_signal_generation(pid, signo, true)?;
                    if signo != libc::SIGALRM {
                        *self.parked.published_timer_signals.entry(pid).or_default() |=
                            kernel_signal_bit(signo);
                    }
                }
                Ok(())
            }
            ProcessSignalPublicationResult::FailedAfterCommit { .. } => {
                self.parked.failures.push(process);
                Ok(())
            }
            outcome @ ProcessSignalPublicationResult::RejectedBeforeCommit(_) => {
                Err(TimerFailure::Publication(outcome).into())
            }
        }
    }

    /// Publishes a parent-death signal that Detcore decided where a thread
    /// left (`Scheduler::deliver_parent_death_signals`), through the installed
    /// control, at the drain that sends it (`flush_parent_death_signals`). It
    /// goes to the whole child process as Linux's `forget_original_parent`
    /// sends it, with `group_send_sig_info(SEND_SIG_NOINFO, PIDTYPE_TGID)`:
    /// `SI_USER`, `si_pid` the thread group of the thread that left, and
    /// `si_uid` that thread's real user ID, which is 0 for every guest task.
    /// The publication commits under the scheduler lock at a fixed point of
    /// the schedule, and a parked waiter it should interrupt is found as a
    /// timer expiration's is, by the recipients the backend reports for the
    /// pending signal (`select_parked_alarm`). A refused publication ends the
    /// run as a backend failure; one that failed after committing is
    /// forwarded (`flush_signal_failures`).
    pub(super) fn publish_parent_death_signal(&mut self, pending: super::PendingParentDeathSignal) {
        if let Err(failure) = self.try_publish_parent_death_signal(pending) {
            tracing::error!(
                "[scheduler] publishing parent-death signal {} to process {} failed: {:?}",
                pending.signal,
                pending.child,
                failure
            );
            if let Some(wake) =
                self.report_backend_failure_location(super::BackendFailureLocation {
                    pid: reverie::Pid::from_raw(pending.child.as_raw()),
                    tid: None,
                    phase: "KVM parent-death signal publication",
                })
            {
                self.parked.failure_wakes.push(wake);
                self.parked.wake.try_put(());
            }
        }
    }

    fn try_publish_parent_death_signal(
        &mut self,
        pending: super::PendingParentDeathSignal,
    ) -> Result<(), ProtocolFailure> {
        let process = self.real_timers.process_identity(pending.child)?;
        let control = self
            .parked
            .control
            .clone()
            .ok_or(ProtocolFailure::Identity)?;
        let signo = pending.signal as libc::c_int;
        let mut siginfo = [0; 128];
        siginfo[..4].copy_from_slice(&signo.to_ne_bytes());
        siginfo[8..12].copy_from_slice(&libc::SI_USER.to_ne_bytes());
        // `si_pid` and `si_uid`, the fields of the kernel's `_kill` member.
        siginfo[16..20].copy_from_slice(&pending.sender.as_raw().to_ne_bytes());
        siginfo[20..24].copy_from_slice(&0_u32.to_ne_bytes());
        let event = SignalEvent::new(signo, siginfo, SignalTarget::Process { pid: process.tgid })
            .map_err(|_| ProtocolFailure::Identity)?;
        let outcome = control.process.publish_parent_death_signal(process, event);
        match outcome {
            ProcessSignalPublicationResult::Committed(receipt) => {
                // A new copy runs Linux's `complete_signal` as a timer's
                // does, so the walk moves `curr_target`, D1 is named, and a
                // fatal copy whose only receiver waits where this backend
                // cannot interrupt it is refused by name rather than left
                // pending for ever. A coalesced copy chooses nothing
                // (`legacy_queue`).
                // The generation step itself waits for the settled point
                // (`parent_death_generations`), and a copy the leader
                // ignores isn't noted at all, since Linux discards it in
                // `prepare_signal` before `complete_signal`.
                if !receipt.coalesced
                    && !self.discarded_when_sent_to(
                        DetTid::from_raw(pending.child.as_raw()),
                        signo,
                        None,
                    )
                {
                    self.parked
                        .parent_death_generations
                        .push((pending.child, signo));
                }
            }
            ProcessSignalPublicationResult::FailedAfterCommit { .. } => {
                self.parked.failures.push(process);
            }
            ProcessSignalPublicationResult::RejectedBeforeCommit(_) => {
                return Err(ProtocolFailure::Identity);
            }
        }
        *self
            .parked
            .published_parent_death_signals
            .entry(pending.child)
            .or_default() |= kernel_signal_bit(signo);
        Ok(())
    }

    /// Called by the daemon only after the quiescent due-event drain. Backend
    /// membership is intersected with ordered scheduler admission and actual
    /// operation capabilities; host callback arrival is never a tie breaker.
    ///
    /// For each process with a SIGALRM pending in its shared queue that some
    /// thread can take (the backend's `alarm_recipients`), one thread is
    /// chosen, by Linux's `complete_signal` rule (`alarm_receiver`), and only
    /// it is acted on, by how it can take the copy (`alarm_reach`,
    /// <https://github.com/rrnewton/hermit/issues/4929>):
    /// - parked in a `pause`, or a `nanosleep` whose deadline is ahead, its
    ///   sleep ends in its own turn at the front of its band, as ptrace's
    ///   scheduler ends a parked sleep for its signal
    ///   (`end_parked_sleep_for_signal`), and step 3 resumes it first, so it
    ///   takes the copy at the call's return boundary; while it waits to, no
    ///   later call chooses or wakes another thread for the same copy
    ///   (`woken_signal_taker`);
    /// - parked in a polled read or a child wait, it is observed, as before;
    /// - queued to run, with a filed ordinary request, step 3 resumes it
    ///   before any other thread (`alarm_takers`), so it is the thread that
    ///   takes the copy at its return to user mode, as the thread Linux wakes
    ///   for it does;
    /// - polling a call whose probe never takes a pending signal (`poll`,
    ///   `epoll_wait`, a receive, an `rt_sigtimedwait`), it is woken
    ///   (`wake_polling_alarm_receiver`) and resumed first, so its call
    ///   returns for the signal and it takes the copy at that return, as
    ///   Linux's `signal_wake_up` makes the call return;
    /// - polling a call whose probe takes the signal itself under the call's
    ///   own temporary mask (`select`, `pselect6`), or a vfork parent, which
    ///   Linux cannot wake either, nothing is done for it, and no other
    ///   thread is chosen in its place: Linux wakes the one thread, and this
    ///   one takes the copy at its own next probe or return to user mode.
    ///
    /// A thread this backend cannot give the copy to (a futex wait, a call
    /// outside the schedule) is never chosen (`alarm_wants`, the named KVM
    /// gap D1).
    ///
    /// Before any of this, a thread parked at a controlled site that has a
    /// signal of its own pending, which it neither blocks nor ignores, is
    /// woken for it, whether or not a SIGALRM is pending: a sleep ends in its
    /// own turn, and any other parked wait is observed
    /// (`observe_parked_thread_woken_by_its_own_signal`): Linux woke it when
    /// that signal was sent, so it is in no wait the receiver walk could pass
    /// over or choose.
    ///
    /// Before this choice, the first eligible parked recipient by thread ID was
    /// observed even where Linux gives the copy to a runnable leader that
    /// wants it, which interrupted a parked sibling's wait that Linux leaves
    /// asleep; and a runnable recipient was never scheduled for the copy, so
    /// a thread that blocks SIGALRM could run on with the copy pending and
    /// the timer stopped, for as long as an uncapped slice lasts.
    ///
    /// The takers are derived anew at every call: the last call before a
    /// selection, the empty-queue step's and the selection's own, sees the
    /// state step 3 then selects from. A taker holds its priority only until
    /// its return to user mode takes the copy: that empties the shared queue,
    /// so the next call chooses nothing, and the turn after it is the run
    /// queue's own choice. Between any two grants by alarm priority, step 3
    /// makes at least one choice of the run queue's own
    /// (`alarm_priority_available`): two processes whose recurring timers fall
    /// due again within each other's grants, or one process whose POSIX timer
    /// rearms whether or not its copy was taken, could otherwise keep their
    /// takers first for ever, and no other runnable thread would run. And the
    /// priority never serves a delivery that is not a sigreturn continuation,
    /// nor a `sched_yield` (`takes_alarm_priority`).
    ///
    /// Where the SIGALRM choice began no observation of the process, each
    /// other signal of its POSIX timers' new copies (`published_timer_signals`)
    /// goes, in signal order, to the thread the same `complete_signal` rule
    /// chooses for it, parked or not (`select_timer_signal_receivers`).
    ///
    /// Where neither began one, the copies a guest sent to it are asked about
    /// next, on the receiver each send's admission chose
    /// (`select_guest_sent_receiver`), and only then the parent-death signals
    /// Detcore published to it (`published_parent_death_signals`), in signal
    /// order: the backend reports the threads that could take each one now,
    /// and the first eligible parked one, in that order, is woken to take it.
    /// Where the guest-sent receiver and a parent-death taker are different
    /// threads, this fixed order decides which thread is observed first;
    /// Linux permits either wake order there, and the next pass serves the
    /// other.
    pub(super) fn select_parked_alarm(&mut self) -> Result<(), SelectionFailure> {
        let Some(control) = self.parked.control.clone() else {
            return Ok(());
        };
        // A copy another process sent, claimed for a thread that now waits
        // where it cannot take it, ends the run by name
        // (`guest_send_admission`).
        if let Some(refusal) = self.audit_guest_send_claims() {
            super::exit_on_scheduler_refusal(&refusal);
        }
        self.audit_timer_claims();
        self.parked.alarm_takers.clear();
        // A woken poller leaves `alarm_woken` when step 3 resumes it; one
        // that left the run queue another way (it was killed) leaves here.
        let run_queue = &self.run_queue;
        self.parked
            .alarm_woken
            .retain(|thread| run_queue.contains_tid(*thread));
        // A woken thread's copy is kept while it still waits to take it: a
        // sleep in `woken_sleeps`, which its grant or its exit leaves, or a
        // poller woken for the copy, still queued holding its
        // `InboundSignal`. Dropping the poller's record here would let a
        // later pass read that process wake as a wake for a private copy.
        let woken_sleeps = &self.blocked.woken_sleeps;
        let run_queue = &self.run_queue;
        let next_turns = &self.next_turns;
        self.parked.woken_copies.retain(|thread, copy| {
            woken_sleeps.contains(thread)
                || (run_queue.contains_tid(*thread)
                    && next_turns.get(thread).is_some_and(|turn| {
                        turn.req.try_read().is_some_and(|request| {
                            request.is_ok_and(|request| {
                                request.resources.get(&ResourceID::InboundSignal(
                                    crate::types::SigWrapper(copy.signo),
                                )) == Some(&Permission::W)
                            })
                        })
                    }))
        });
        for pid in self.real_timers.live_processes() {
            let process_failure = |failure| SelectionFailure {
                pid,
                tid: None,
                failure,
            };
            let process = self
                .real_timers
                .process_identity(pid)
                .map_err(|failure| process_failure(failure.into()))?;
            // One observation of a process at a time. An observation selects
            // from the process's shared queue on the observed thread's own
            // host thread, so a second one begun before the first selected
            // could race it for the same pending signal. The scheduler cannot
            // reach this pass while an observed thread's request is still
            // empty (`are_all_quiesced`); this keeps the rule local to the
            // selection as well. An ordinary boundary permit (`site` None)
            // does not count: its holder selected inside its own serial grant,
            // before it filed the request that let this pass run, and Linux
            // wakes a parked thread for a process signal while a sibling is
            // still on its way to deliver its own.
            if self
                .parked
                .permits
                .values()
                .any(|p| p.task.process == process && p.site.is_some())
            {
                continue;
            }
            if self.observe_parked_thread_woken_by_its_own_signal(pid)? {
                continue;
            }
            if self.select_alarm_receiver(&control, pid, process)? {
                continue;
            }
            if self.select_timer_signal_receivers(&control, pid, process)? {
                continue;
            }
            if self.select_guest_sent_receiver(pid)? {
                continue;
            }
            let published = self
                .parked
                .published_parent_death_signals
                .get(&pid)
                .copied()
                .unwrap_or(0);
            let signals = (1..=31).filter(|signal| {
                *signal != libc::SIGALRM && published & kernel_signal_bit(*signal) != 0
            });
            'signals: for signal in signals {
                let recipients = control
                    .process
                    .signal_recipients(process, signal)
                    .map_err(|_| process_failure(ProtocolFailure::Identity))?;
                if recipients.is_empty() {
                    continue;
                }
                // A sleep an earlier pass ended for this copy still waits to
                // take it (`woken_signal_taker`).
                if self.woken_signal_taker(pid, signal).is_some() {
                    continue;
                }
                // A child wait that a ready child or ECHILD completes is
                // admitted so that ordinary completion can win, whichever
                // thread the signal goes to.
                for recipient in &recipients {
                    let tid = DetTid::from_raw(recipient.task.tid.as_raw());
                    if self.timer_claim_contested_by(tid) {
                        continue;
                    }
                    // A child wait that a ready child or ECHILD completes is
                    // admitted so that ordinary completion can win.
                    self.admit_completed_child_wait(pid, tid, recipient.task)?;
                }
                // The copy goes to the thread Linux's `complete_signal`
                // chooses, by the timer step's one rule
                // (`signal_receiver_and_walk`), not to the first parked
                // recipient the backend lists. Walking the recipients
                // instead woke a parked sibling for a copy whose receiver
                // was queued to run -- a leader woken for a signal of its
                // own among them, which the timer and SIGALRM steps keep
                // the copy for -- so the three published families disagreed
                // on one scheduler state. A receiver that isn't parked
                // takes the copy at its own boundary or probe, and nothing
                // is done for it here.
                let Some(chosen) = self
                    .signal_receiver_and_walk(pid, &recipients, AlarmReachRule::Backend, signal)
                    .0
                else {
                    continue;
                };
                if self.timer_claim_contested_by(chosen) {
                    continue;
                }
                let Some((_, chosen_task)) = self.real_timers.task_identity(pid, chosen) else {
                    continue;
                };
                if self.alarm_reach_for(pid, chosen, chosen_task, signal, false)
                    != AlarmReach::Parked
                {
                    continue;
                }
                for recipient in recipients
                    .into_iter()
                    .filter(|r| DetTid::from_raw(r.task.tid.as_raw()) == chosen)
                {
                    let tid = chosen;
                    // A parked sleep ends in its own turn for the published
                    // signal, as for a SIGALRM (`end_parked_sleep_for_signal`),
                    // or stays parked to complete at its own pop.
                    let copy = WokenCopy {
                        signo: signal,
                        queue: CopyQueue::Process,
                        due: None,
                        committed_at: None,
                    };
                    match self.end_parked_sleep_for_signal(pid, tid, copy) {
                        ParkedSleepEnd::Ended => {
                            self.refuse_contested_guest_send_claim(pid, tid);
                            break 'signals;
                        }
                        // The copy's receiver is this thread, which is
                        // runnable as far as Linux is concerned (its deadline
                        // passed, or only a gate holds it), so
                        // `complete_signal` chose it and woke no other: no
                        // other recipient is woken for the copy. The next
                        // published signal is asked about.
                        ParkedSleepEnd::LeftParked => continue 'signals,
                        ParkedSleepEnd::NotASleep => {}
                    }
                    if self.parked_alarm_observable(
                        pid,
                        tid,
                        recipient.task,
                        self.committed_time,
                    )? {
                        self.refuse_contested_guest_send_claim(pid, tid);
                        // Other wait families remain pending for their
                        // existing return boundary; this does not claim that
                        // their interruption works.
                        self.begin_alarm_observation(pid, tid, recipient.task)
                            .map_err(|failure| SelectionFailure {
                                pid,
                                tid: Some(tid),
                                failure,
                            })?;
                        break 'signals;
                    }
                }
            }
        }
        Ok(())
    }

    /// Ends `tid`'s parked `pause`, or `nanosleep` whose deadline is still
    /// ahead, for `copy`, as ptrace's scheduler ends a parked sleep for its
    /// signal (`signal_guest`, its parked-sleep and queued-sleep branches): a
    /// requeue at the front of its band holding `InboundSignal` for the copy's
    /// signal with write permission (`force_unblock_thread_at`, which retires
    /// the parked-wait capability with the request it replaces, and first
    /// takes a sleep step 3 has not yet chosen out of the run queue), granted
    /// at once (`woken_sleeps`), with the copy recorded (`woken_copies`). The
    /// signal stays pending in the backend's queue: the sleep's own turn finds
    /// it pending and returns its restart code, and the delivery follows at
    /// the call's return boundary. A sleep is never observed: any other parked
    /// wait is left to the observation (`ParkedSleepEnd::NotASleep`).
    ///
    /// The signal was sent when ptrace's scheduler would have sent it
    /// (`signal_sent_at`): a timer's published copy at the timer's due time
    /// (`timer_publications`, a coalesced one at the pending event's first),
    /// any other signal at this commit point. The publication is looked for in
    /// the copy's own queue only, so a thread's own signal takes no due time
    /// from a timer's copy pending in its process's queue. A `nanosleep` whose
    /// deadline was reached by then is left to complete at its own pop
    /// (`ParkedSleepEnd::LeftParked`), as is a sleep whose wake
    /// `force_unblock_thread_at` refuses. One a timer's copy ends has that due
    /// time noted as its interruption, which its remaining time is read from;
    /// a guest-sent claimed copy likewise notes the sender's committed time
    /// from its claim (the earlier of the two where they coalesced); any
    /// other send notes none and leaves the remaining time to the sleep's
    /// own reading (`timed_sleep_interruption`).
    ///
    /// Once the wake has succeeded, and only for a timer's copy in the
    /// process's queue, the expiry's INFO line is written (`log_alarm_fired`),
    /// as ptrace's scheduler writes it only where it sends a timer's expiry
    /// (`fire_alarm_at`): a thread's own signal, a published parent-death
    /// signal and a refused wake write none, and a wake a gate held back
    /// writes it once, at the pass that ends the sleep.
    pub(super) fn end_parked_sleep_for_signal(
        &mut self,
        pid: DetPid,
        tid: DetTid,
        copy: WokenCopy,
    ) -> ParkedSleepEnd {
        let Some(policy) = self.parked_sleep(tid) else {
            return ParkedSleepEnd::NotASleep;
        };
        // A sleep whose exit or exec is in flight is still a sleep: never
        // observed, and ended by nothing until its state settles.
        if !self.reads_settled_signal_state(tid) {
            return ParkedSleepEnd::LeftParked;
        }
        // A process copy the process ignores now, or that Linux discarded
        // as it was sent, ends no sleep: a SIG_IGN SIGALRM the leader
        // blocks is queued and its walk chooses a worker, and a published
        // parent-death signal can be ignored too. Linux discards such a
        // copy as it dequeues it and no handler runs. An own-queue copy
        // already passed this filter (`own_signals_to_take`).
        if copy.queue == CopyQueue::Process {
            let bit = kernel_signal_bit(copy.signo);
            let (_, shared_discarded) = self.discarded_bits(tid);
            // Fail closed: an unreadable state ends no sleep, as the
            // own-signal path takes nothing on one.
            let Ok(state) = self.read_guest_signal_state(tid) else {
                return ParkedSleepEnd::LeftParked;
            };
            let ignored = state.ignored_at_generation();
            if (ignored | shared_discarded) & bit != 0 {
                return ParkedSleepEnd::LeftParked;
            }
        }
        let identity = self.real_timers.process_identity(pid).ok();
        let timer_due = self
            .parked
            .timer_publications
            .iter()
            .find(|p| {
                p.pid == pid
                    && identity == Some(p.process)
                    && p.event.signal() == copy.signo
                    && match (copy.queue, p.event.target()) {
                        (CopyQueue::Process, reverie::SignalTarget::Process { .. }) => true,
                        (CopyQueue::Thread, reverie::SignalTarget::Thread { tid: target, .. }) => {
                            target.as_raw() == tid.as_raw()
                        }
                        _ => false,
                    }
            })
            .map(|p| p.due);
        // A copy a guest sent was due at the sender's committed time,
        // recorded on its claim; a coalesced timer copy keeps whichever
        // came first, since Linux ended the sleep then.
        let guest_due = self.guest_send_claims.get(&tid).and_then(|claim| {
            claim.due_for(
                match copy.queue {
                    CopyQueue::Process => reverie::PendingDomain::Process,
                    CopyQueue::Thread => reverie::PendingDomain::Thread,
                },
                copy.signo,
            )
        });
        let due = [timer_due, guest_due].into_iter().flatten().min();
        let interruption = match policy {
            ParkedWaitPolicy::PauseNoHandlerRestart => None,
            ParkedWaitPolicy::NanosleepNoHandlerRestart { absolute_deadline } => {
                if absolute_deadline <= due.unwrap_or(self.committed_time) {
                    return ParkedSleepEnd::LeftParked;
                }
                due
            }
        };
        let mut rsrcs = Resources::new(tid);
        rsrcs.insert(
            ResourceID::InboundSignal(crate::types::SigWrapper(copy.signo)),
            Permission::W,
        );
        if !self.force_unblock_thread_at(tid, rsrcs, true) {
            return ParkedSleepEnd::LeftParked;
        }
        if copy.queue == CopyQueue::Process && timer_due.is_some() {
            Self::log_alarm_fired(tid, crate::types::SigWrapper(copy.signo));
        }
        self.note_sleep_interruption(tid, interruption);
        self.blocked.woken_sleeps.insert(tid);
        self.parked.woken_copies.insert(
            tid,
            WokenCopy {
                due,
                committed_at: Some(self.committed_time),
                ..copy
            },
        );
        ParkedSleepEnd::Ended
    }

    /// The policy of `tid`'s parked `pause` or `nanosleep`, checking
    /// exactly this: settled signal state (no exit or exec in flight), its
    /// request filed and unanswered, and its own parked-wait capability
    /// naming the sleep. Exact task identity and site are the callers'
    /// recipient facts, not checked here.
    fn parked_sleep_policy(&self, tid: DetTid) -> Option<ParkedWaitPolicy> {
        if !self.reads_settled_signal_state(tid) {
            return None;
        }
        self.parked_sleep(tid)
    }

    /// `parked_sleep_policy` without the settled check, so an unsettled
    /// sleep is still recognised and never observed.
    fn parked_sleep(&self, tid: DetTid) -> Option<ParkedWaitPolicy> {
        let turn = self.next_turns.get(&tid)?;
        if turn.req.is_empty() || turn.resp.is_full() {
            return None;
        }
        match turn.protocol.origin?.control {
            ControlCapability::ParkedWait { policy, .. } => Some(policy),
            _ => None,
        }
    }

    /// The thread of `pid` whose parked sleep a pass ended for the process's
    /// own copy of `signo`, in its shared queue (`end_parked_sleep_for_signal`,
    /// `woken_copies`), and that still waits in the run queue to take it,
    /// holding `InboundSignal(signo)` (`woken_sleeps`). Linux's
    /// `complete_signal` chooses one thread per generated copy, so while that
    /// thread waits, the copy has its receiver: no later pass wakes another
    /// thread's sleep for it. A sleep ended for the thread's own copy of the
    /// same signal isn't recorded here, since Linux keeps the two queues
    /// apart and only a process wake binds this copy to a thread. That
    /// thread can still be chosen for the process copy, though: it was
    /// woken at a committed point and hasn't run since, so the signal it
    /// was woken for doesn't make it busy, as on ptrace
    /// (`kernel_sent_wants`, `signal_wants`).
    fn woken_signal_taker(&self, pid: DetPid, signo: libc::c_int) -> Option<DetTid> {
        let inbound = ResourceID::InboundSignal(crate::types::SigWrapper(signo));
        // Every thread woken for the copy, a poller as well as a sleep:
        // its request was already substituted with the wake, so another
        // thread taking the copy would leave it a spurious EINTR.
        self.parked
            .woken_copies
            .iter()
            .filter(|(_, held)| held.signo == signo && held.queue == CopyQueue::Process)
            .map(|(thread, _)| *thread)
            .find(|thread| {
                self.registered_process(*thread) == Some(pid)
                    && self.run_queue.contains_tid(*thread)
                    && self
                        .next_turns
                        .get(thread)
                        .and_then(|turn| turn.req.try_read())
                        .is_some_and(|request| {
                            request.is_ok_and(|request| {
                                request.resources.get(&inbound) == Some(&Permission::W)
                            })
                        })
            })
    }

    /// The SIGALRM step of `select_parked_alarm` for `pid`, whose exact
    /// identity is `process`: the thread Linux's `complete_signal` chooses
    /// (`alarm_receiver`) is acted on by how it can take the copy
    /// (`alarm_reach`). Returns whether it began an observation of the
    /// process, which then admits no other one in this pass.
    fn select_alarm_receiver(
        &mut self,
        control: &reverie::BackendSignalControl,
        pid: DetPid,
        process: reverie::SignalProcessId,
    ) -> Result<bool, SelectionFailure> {
        let recipients =
            control
                .process
                .alarm_recipients(process)
                .map_err(|_| SelectionFailure {
                    pid,
                    tid: None,
                    failure: ProtocolFailure::Identity,
                })?;
        if recipients.is_empty() {
            return Ok(false);
        }
        // A child wait that a ready child or ECHILD completes is admitted
        // so that ordinary completion can win, whichever thread the signal
        // goes to.
        for recipient in &recipients {
            let tid = DetTid::from_raw(recipient.task.tid.as_raw());
            self.admit_completed_child_wait(pid, tid, recipient.task)?;
        }
        // A thread whose sleep an earlier pass ended for the copy still waits
        // to take it: it stays the process's alarm taker, and no other thread
        // is chosen or woken for the same copy (`woken_signal_taker`).
        if let Some(taker) = self.woken_signal_taker(pid, libc::SIGALRM) {
            self.parked.alarm_takers.insert(pid, taker);
            return Ok(false);
        }
        let Some(tid) = self.alarm_receiver(pid, &recipients) else {
            return Ok(false);
        };
        // Returning this thread could take a timer copy Linux chose
        // another thread for, so the alarm waits for that claimant's turn
        // rather than ending this wait first. Deferral, not the guest-send
        // refusal: a timer receiver waiting where it can't take its copy
        // is ordinary behaviour.
        if self.timer_claim_contested_by(tid) {
            return Ok(false);
        }
        let Some((_, task)) = self.real_timers.task_identity(pid, tid) else {
            return Ok(false);
        };
        match self.alarm_reach(pid, tid, task) {
            AlarmReach::Parked => {
                let Some(recipient) = recipients
                    .iter()
                    .find(|r| DetTid::from_raw(r.task.tid.as_raw()) == tid)
                else {
                    return Ok(false);
                };
                // A parked `pause`, or a `nanosleep` whose deadline is still
                // ahead, ends in its own turn at the front of its band, as
                // ptrace's scheduler ends a parked sleep for its signal. It
                // is then a queued receiver, the process's alarm taker, and
                // takes the copy at the call's return boundary under an
                // ordinary permit, as the `Queued` arm below arranges.
                let copy = WokenCopy {
                    signo: libc::SIGALRM,
                    queue: CopyQueue::Process,
                    due: None,
                    committed_at: None,
                };
                match self.end_parked_sleep_for_signal(pid, tid, copy) {
                    ParkedSleepEnd::Ended => {
                        self.refuse_contested_guest_send_claim(pid, tid);
                        // Woken for the copy, as a polling receiver is
                        // (`wake_polling_alarm_receiver`): its InboundSignal
                        // turn keeps the alarm priority
                        // (`takes_alarm_priority`).
                        self.parked.alarm_woken.insert(tid);
                        self.parked.alarm_takers.insert(pid, tid);
                        return Ok(false);
                    }
                    ParkedSleepEnd::LeftParked => return Ok(false),
                    ParkedSleepEnd::NotASleep => {}
                }
                if self.parked_alarm_observable(pid, tid, recipient.task, self.committed_time)? {
                    self.refuse_contested_guest_send_claim(pid, tid);
                    // Other wait families remain pending for their
                    // existing return boundary; this does not claim that
                    // their interruption works.
                    self.begin_alarm_observation(pid, tid, recipient.task)
                        .map_err(|failure| SelectionFailure {
                            pid,
                            tid: Some(tid),
                            failure,
                        })?;
                    return Ok(true);
                }
            }
            AlarmReach::Queued => {
                if self.next_turns.get(&tid).is_some_and(|turn| {
                    turn.protocol.owner == NextTurnOwner::Ordinary
                        && !turn.req.is_empty()
                        && !turn.resp.is_full()
                }) {
                    self.refuse_contested_guest_send_claim(pid, tid);
                    // A thread woken for a signal of its own, a sleep or a
                    // poller alike, keeps the alarm priority for this copy,
                    // as one this
                    // pass ended does above: without it the unmarked
                    // InboundSignal turn waits behind the run queue's own
                    // choice, which could take the copy first, and step 3
                    // serves no taker at all (`takes_alarm_priority`).
                    // A recorded wake, not the bare request: an unmarked
                    // delivery files the same write-only shape in the tests
                    // that pin it waiting its place.
                    if self.blocked.woken_sleeps.contains(&tid)
                        || self.parked.woken_copies.contains_key(&tid)
                    {
                        self.parked.alarm_woken.insert(tid);
                    }
                    self.parked.alarm_takers.insert(pid, tid);
                }
            }
            AlarmReach::Poll => {
                // Linux wakes the thread it chose (`signal_wake_up`,
                // kernel/signal.c:1032 at v6.17), and its call returns for
                // the signal. This one's probe never takes a pending
                // signal (`poll`, `epoll_wait`, a receive), so it is woken
                // here, and resumed first. Not while the alarm priority is
                // spent: woken then, it would wait behind the run queue's
                // own choice, which could take the copy first.
                if self.alarm_priority_available() {
                    self.refuse_contested_guest_send_claim(pid, tid);
                    if self.wake_polling_alarm_receiver(tid) {
                        self.parked.alarm_takers.insert(pid, tid);
                    }
                }
            }
            // A backend-served `rt_sigsuspend` is woken for the copy by the
            // step-2 drain after this generation (`wake_backend_signal_waits`).
            AlarmReach::TakesAtItsProbe
            | AlarmReach::BackendSuspend
            | AlarmReach::VforkParent
            | AlarmReach::OutOfReach => {}
        }
        Ok(false)
    }

    /// The step of `select_parked_alarm` for the signals other than SIGALRM
    /// of `pid`'s new POSIX timer copies (`published_timer_signals`), in
    /// signal order, for the process whose exact identity is `process`. Each
    /// copy goes to the thread Linux's `complete_signal` chooses for it,
    /// parked or not (kernel/signal.c:963-997 at v7.1.3): the SIGALRM step's
    /// rule with this signal's number (`signal_receiver_and_walk`), among the
    /// backend's recipients for it.
    /// - A parked `pause`, or a `nanosleep` whose deadline is still ahead, is
    ///   ended for the copy in its own turn (`end_parked_sleep_for_signal`)
    ///   only when it is that thread.
    /// - A parked wait the observation serves is observed only when it is
    ///   that thread; that observation then admits no other one of the
    ///   process in this pass (the return value).
    /// - Any other receiver, one queued to run among them, takes the copy at
    ///   its own return to user mode, as the thread Linux wakes does, and
    ///   nothing is done for it here. Step 3 gives a queued claimant the
    ///   bounded alarm slot (`first_alarm_taker_entry`), while a polling claimant
    ///   takes the copy at its own probe, whose entry check leaves every
    ///   sibling asleep for it.
    ///
    /// A sleep an earlier pass ended for the same copy still waits to take it
    /// (`woken_signal_taker`), and no other thread is chosen for it.
    fn select_timer_signal_receivers(
        &mut self,
        control: &reverie::BackendSignalControl,
        pid: DetPid,
        process: reverie::SignalProcessId,
    ) -> Result<bool, SelectionFailure> {
        let published = self
            .parked
            .published_timer_signals
            .get(&pid)
            .copied()
            .unwrap_or(0);
        let signals = (1..=31).filter(|signal| {
            *signal != libc::SIGALRM && published & kernel_signal_bit(*signal) != 0
        });
        for signal in signals {
            let recipients = control
                .process
                .signal_recipients(process, signal)
                .map_err(|_| SelectionFailure {
                    pid,
                    tid: None,
                    failure: ProtocolFailure::Identity,
                })?;
            if recipients.is_empty() {
                continue;
            }
            // A child wait that a ready child or ECHILD completes is admitted
            // so that ordinary completion can win, whichever thread the
            // signal goes to.
            for recipient in &recipients {
                let tid = DetTid::from_raw(recipient.task.tid.as_raw());
                self.admit_completed_child_wait(pid, tid, recipient.task)?;
            }
            if self.woken_signal_taker(pid, signal).is_some() {
                continue;
            }
            // A standing claim is the choice Linux already made for this
            // copy, so the pass serves that thread rather than walking the
            // process again and choosing a sibling from later state.
            let Some(tid) = self.timer_claimant(pid, signal).or_else(|| {
                self.signal_receiver_and_walk(pid, &recipients, AlarmReachRule::Backend, signal)
                    .0
            }) else {
                continue;
            };
            if self.timer_claim_contested_by(tid) {
                continue;
            }
            let Some((_, task)) = self.real_timers.task_identity(pid, tid) else {
                continue;
            };
            if self.alarm_reach_for(pid, tid, task, signal, false) != AlarmReach::Parked {
                continue;
            }
            let Some(recipient) = recipients
                .iter()
                .find(|r| DetTid::from_raw(r.task.tid.as_raw()) == tid)
            else {
                continue;
            };
            let copy = WokenCopy {
                signo: signal,
                queue: CopyQueue::Process,
                due: None,
                committed_at: None,
            };
            match self.end_parked_sleep_for_signal(pid, tid, copy) {
                ParkedSleepEnd::Ended => {
                    self.refuse_contested_guest_send_claim(pid, tid);
                    continue;
                }
                ParkedSleepEnd::LeftParked => continue,
                ParkedSleepEnd::NotASleep => {}
            }
            if self.parked_alarm_observable(pid, tid, recipient.task, self.committed_time)? {
                self.refuse_contested_guest_send_claim(pid, tid);
                self.begin_alarm_observation(pid, tid, recipient.task)
                    .map_err(|failure| SelectionFailure {
                        pid,
                        tid: Some(tid),
                        failure,
                    })?;
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The guest-sent step of `select_parked_alarm` for `pid`: for each
    /// receiver of the process with a standing claimed copy
    /// (`guest_send_claims`, in thread-ID order, the order of step 3's
    /// process-signal takers), end the first parked sleep in its own turn
    /// or begin the observation on the first one parked in another
    /// observable wait. Returns whether it acted for the process, which
    /// then admits no other action in this pass.
    ///
    /// This is how a caught copy another guest process sent reaches a
    /// receiver parked in an emulated `pause`, `nanosleep`, polled read or
    /// child wait, whose wait Linux ends for the signal when it is sent
    /// (`signal_wake_up` on the chosen thread; section 6 of the KVM
    /// cross-process signal design). A chosen receiver that is not parked
    /// in an observable wait takes the copy at its next boundary instead,
    /// and this step does nothing for it. The tie at the pass is decided
    /// from committed state alone, as the other steps decide it: a child
    /// wait a ready child or ECHILD completes is admitted first, so
    /// ordinary completion wins, and a `nanosleep` is judged by when the
    /// send was due, the sender's committed time recorded on the claim,
    /// not by this pass's later time (`parked_alarm_observable`). An
    /// observation that could first take a copy claimed for another
    /// thread of the process is refused until the opportunity rule, as at
    /// the other steps (`refuse_contested_guest_send_claim`), so this step
    /// decides no contested order. Every claimed copy carries its due
    /// time from construction, so every candidate below has one.
    fn select_guest_sent_receiver(&mut self, pid: DetPid) -> Result<bool, SelectionFailure> {
        if self.guest_send_claims.is_empty() {
            return Ok(false);
        }
        let candidates: Vec<(DetTid, reverie::PendingDomain, i32, LogicalTime)> = self
            .guest_send_claims
            .iter()
            .filter(|(thread, claim)| {
                claim.shared() | claim.private() != 0 && self.sigchld_process(**thread) == pid
            })
            .filter_map(|(thread, claim)| {
                claim
                    .earliest_copy()
                    .map(|(domain, signo, due)| (*thread, domain, signo, due))
            })
            .collect();
        for (tid, domain, signo, due) in candidates {
            if self.timer_claim_contested_by(tid) {
                continue;
            }
            let Some((_, task)) = self.real_timers.task_identity(pid, tid) else {
                continue;
            };
            // A child wait that a ready child or ECHILD completes is
            // admitted so that ordinary completion can win.
            self.admit_completed_child_wait(pid, tid, task)?;
            // A parked sleep ends in its own turn, judged by the claim's due
            // time (`end_parked_sleep_for_signal`), and is never observed.
            let copy = WokenCopy {
                signo,
                queue: match domain {
                    reverie::PendingDomain::Process => CopyQueue::Process,
                    reverie::PendingDomain::Thread => CopyQueue::Thread,
                },
                due: None,
                committed_at: None,
            };
            match self.end_parked_sleep_for_signal(pid, tid, copy) {
                ParkedSleepEnd::Ended => {
                    self.refuse_contested_guest_send_claim(pid, tid);
                    return Ok(true);
                }
                ParkedSleepEnd::LeftParked => continue,
                ParkedSleepEnd::NotASleep => {}
            }
            if self.parked_alarm_observable(pid, tid, task, due)? {
                self.refuse_contested_guest_send_claim(pid, tid);
                self.begin_alarm_observation(pid, tid, task)
                    .map_err(|failure| SelectionFailure {
                        pid,
                        tid: Some(tid),
                        failure,
                    })?;
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Wake the first thread of `pid`, in thread-ID order, that is parked at a
    /// controlled site and has a signal of its own pending that it neither
    /// blocks nor ignores: a `pause`, or a `nanosleep` whose deadline is
    /// ahead, ends in its own turn for that signal
    /// (`end_parked_sleep_for_signal`); a polled read or a child wait is
    /// observed (`parked_alarm_observable`). Returns whether it woke one,
    /// which then admits no other action for the process in this pass.
    ///
    /// Linux never leaves such a thread asleep. A thread-directed send names
    /// its target, and `complete_signal` wakes it (`wants_signal`, then
    /// `signal_wake_up`, kernel/signal.c:946-961 and 1033 at v6.17,
    /// <https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/tree/kernel/signal.c?h=v6.17#n1033>),
    /// which ends its interruptible wait; a thread that reaches `pause` with a
    /// signal already pending returns at once (`sys_pause`, lines 4822-4829).
    /// The woken thread dequeues its private queue before the shared one
    /// (`dequeue_signal`, lines 618-640), so it takes that signal first, as
    /// the observation delivers it. This backend does not wake a parked wait
    /// for a thread-directed signal of its own accord, so without this the
    /// thread slept until a pending SIGALRM's observation happened to reach
    /// it, or for ever (<https://github.com/rrnewton/hermit/issues/4929>);
    /// and it must not steer the SIGALRM receiver walk, which would pass it
    /// over as busy and give every copy to a sibling Linux does not choose.
    ///
    /// Read at the quiesced point where the receiver is chosen, from the
    /// scheduler's committed state and the one signal-state reader, as the
    /// walk reads it (`alarm_wants`): a thread whose exit or exec is in flight
    /// is not read (`reads_settled_signal_state`), and a temporary mask comes
    /// from committed state (`controlled_temporary_mask`). An ignored pending
    /// copy, which Linux would have dropped as it was sent, does not count.
    fn observe_parked_thread_woken_by_its_own_signal(
        &mut self,
        pid: DetPid,
    ) -> Result<bool, SelectionFailure> {
        for tid in self.process_signal_targets(pid) {
            let Some((_, task)) = self.real_timers.task_identity(pid, tid) else {
                continue;
            };
            // A parked sleep ends in its own turn for its own signal, as for a
            // SIGALRM (`end_parked_sleep_for_signal`), or stays parked to
            // complete at its own pop. It is never observed, whatever is
            // pending for it.
            if self.parked_sleep(tid).is_some() && !self.reads_settled_signal_state(tid) {
                continue;
            }
            if let Some(policy) = self.parked_sleep_policy(tid) {
                let Some(signo) = self.own_signal_to_end_sleep(tid, policy) else {
                    continue;
                };
                let copy = WokenCopy {
                    signo,
                    queue: CopyQueue::Thread,
                    due: None,
                    committed_at: None,
                };
                match self.end_parked_sleep_for_signal(pid, tid, copy) {
                    ParkedSleepEnd::Ended => return Ok(true),
                    // `NotASleep` cannot follow the policy just read; either
                    // way the sleep is not observed.
                    ParkedSleepEnd::LeftParked | ParkedSleepEnd::NotASleep => continue,
                }
            }
            if !self.parked_alarm_observable(pid, tid, task, self.committed_time)?
                || !self.has_own_signal_to_take(tid)
            {
                continue;
            }
            self.begin_alarm_observation(pid, tid, task)
                .map_err(|failure| SelectionFailure {
                    pid,
                    tid: Some(tid),
                    failure,
                })?;
            return Ok(true);
        }
        Ok(false)
    }

    /// The signals `thread` would take of its own now
    /// (`own_signals_to_take`), with the signal state they were read from:
    /// read at the quiesced point from the one signal-state reader, under a
    /// temporary mask from committed state where one is installed
    /// (`controlled_temporary_mask`). `None` for a thread whose exit or exec
    /// is in flight (`reads_settled_signal_state`), or whose state or
    /// temporary mask cannot be read.
    fn own_signal_state(&self, thread: DetTid) -> Option<(KernelSignalState, u64)> {
        if !self.reads_settled_signal_state(thread) {
            return None;
        }
        let temporary = self.controlled_temporary_mask(thread).ok()?;
        let state = self.read_guest_signal_state(thread).ok()?;
        let mask = temporary.unwrap_or(state.blocked);
        let bits = self.own_signals_to_take(thread, &state, mask);
        Some((state, bits))
    }

    /// The lowest-numbered signal of `thread`'s own (`own_signal_state`) that
    /// ends its parked sleep under `policy`. A default job-control stop or
    /// SIGSTOP ends a `pause` but not a `nanosleep`, which Linux restarts
    /// after the stop with its remaining time, as ptrace's drain decides
    /// (`sleep_interrupting_signals`).
    fn own_signal_to_end_sleep(
        &self,
        thread: DetTid,
        policy: ParkedWaitPolicy,
    ) -> Option<libc::c_int> {
        let (state, bits) = self.own_signal_state(thread)?;
        let bits = match policy {
            ParkedWaitPolicy::PauseNoHandlerRestart => bits,
            ParkedWaitPolicy::NanosleepNoHandlerRestart { .. } => {
                bits & !(state.default_job_control_stops() | kernel_signal_bit(libc::SIGSTOP))
            }
        };
        (bits != 0).then(|| bits.trailing_zeros() as libc::c_int + 1)
    }

    /// Which of `own`, the signals pending for `thread` alone, end its
    /// parked `pause` or `nanosleep`: every one for a `pause`, and for a
    /// `nanosleep` every one but a default job-control stop or SIGSTOP,
    /// which Linux restarts the sleep after (`own_signal_to_end_sleep`).
    /// Empty where the thread holds no parked sleep.
    fn sleep_ending_own_signals(&self, thread: DetTid, state: &KernelSignalState, own: u64) -> u64 {
        match self.parked_sleep_policy(thread) {
            Some(ParkedWaitPolicy::PauseNoHandlerRestart) => own,
            Some(ParkedWaitPolicy::NanosleepNoHandlerRestart { absolute_deadline })
                if absolute_deadline > self.committed_time =>
            {
                own & !(state.default_job_control_stops() | kernel_signal_bit(libc::SIGSTOP))
            }
            Some(ParkedWaitPolicy::NanosleepNoHandlerRestart { .. }) | None => 0,
        }
    }

    /// Which of `shared`'s bits a scheduler-published copy still leaves
    /// `tid` eligible for, in `pid`: a copy Linux's `complete_signal`
    /// chooses another thread for is subtracted, so this thread's poll
    /// retry cannot consume it (`Scheduler::shared_pending_eligible`).
    ///
    /// Linux wakes one thread per generated copy and leaves the rest
    /// asleep, so a waiter in `poll` never returns for a timer copy the
    /// running leader takes. Hermit revisits that poll in turns of its
    /// own, and each retry checks the pending sets as an entry would, so
    /// without this the waiter ran the handler whenever its retry came
    /// before the leader's next boundary. The choice is re-derived here
    /// from committed state, as every selection pass derives it
    /// (`signal_receiver_and_walk`), rather than recorded at the
    /// generation: a receiver that blocks or exits meanwhile leaves the
    /// copy to the next thread that wants it, as in Linux.
    ///
    /// The caller is in that walk, as the polling candidate it is
    /// (`alarm_reach_for`), judged by its own mask, busyness and exit
    /// state like every sibling. The caller is explicit because
    /// correctness shouldn't hang on an empty request slot. Step 6 has
    /// usually requeued the granted thread with its request consumed,
    /// and that queued representation was inert rather than wrong: it
    /// put the caller in the walk, judged by its own state, so the
    /// ordinary retry already got the right answer. Only queue absence
    /// could change it. An absent caller read as out of reach, so two
    /// pollers for one copy would each see the walk name the other and
    /// suppress each other for ever. Nobody has established that a
    /// production route reaches the absent state, so the absent-caller
    /// unit case guards this function rather than a hang anyone was
    /// shown to hit; `twopoll` is the end-to-end liveness case, and it
    /// would have passed before this change. With the caller counted,
    /// the walk names the same thread whichever retry runs first, and
    /// that thread's retry takes the copy.
    ///
    /// Two committed facts come before the re-derived walk, because the
    /// walk alone does not hold history. A sleep an earlier pass ended
    /// for this copy already owns it (`woken_signal_taker`, as both
    /// selection steps treat it), so no retry takes it in that thread's
    /// place. A copy claimed for the caller itself never reaches here:
    /// `shared_pending_eligible` exempts it, since a guest send can
    /// reuse a signal a timer or a parent death once published, and the
    /// judged sets below are kept for the process's whole life. A
    /// receiver that only became busy meanwhile has no such record: a
    /// runnable one takes the copy at its boundary before a polling band
    /// runs, and a parked sleep is the woken taker above, so what remains
    /// is a sibling poller another turn made busy, which this
    /// re-derivation passes over where Linux had already woken it.
    /// Recording the generation choice would need the retargeting rules
    /// the re-derivation avoids, and that shape is unprobed: nobody has
    /// run a guest in which a runnable leader keeps the polling band
    /// waiting while a later thread-directed timer makes the chosen
    /// poller busy, so a divergence there would still need a pin or a
    /// named refusal.
    ///
    /// Where the choice cannot be named, this retry keeps waiting. An
    /// unknown temporary mask chooses nothing in the selection pass, so
    /// it must not deliver here either; a failed identity or recipients
    /// read is that pass's protocol failure at its next run, and
    /// guessing a receiver in the meantime could run the handler on the
    /// wrong thread. A copy no thread wants now is a different answer:
    /// Linux leaves it in the shared queue for the first thread that can
    /// take it, so nothing is subtracted, and a caller that blocks it
    /// still does not return for it, since its own mask decides that.
    ///
    /// Only the copies the scheduler publishes itself are judged: SIGALRM,
    /// a POSIX timer's other signals, and a parent-death signal. A guest
    /// send carries its claim already, and a SIGCHLD names its creator,
    /// not the leader this walk names.
    pub(super) fn published_copies_eligible(&self, pid: DetPid, tid: DetTid, shared: u64) -> u64 {
        let Some(control) = self.parked.control.clone() else {
            return shared;
        };
        let published = kernel_signal_bit(libc::SIGALRM)
            | self
                .parked
                .published_timer_signals
                .get(&pid)
                .copied()
                .unwrap_or(0)
            | self
                .parked
                .published_parent_death_signals
                .get(&pid)
                .copied()
                .unwrap_or(0);
        let mut judged = shared & published;
        if judged == 0 {
            return shared;
        }
        let Ok(process) = self.real_timers.process_identity(pid) else {
            // The selection pass owns this protocol failure; until it
            // runs, no judged copy is this retry's to take.
            return shared & !judged;
        };
        let mut eligible = shared;
        while judged != 0 {
            let signo = judged.trailing_zeros() as libc::c_int + 1;
            judged &= judged - 1;
            // A sleep an earlier pass ended for this copy owns it, as at
            // both selection steps, whatever the walk would name now.
            if let Some(taker) = self.woken_signal_taker(pid, signo) {
                if taker != tid {
                    eligible &= !kernel_signal_bit(signo);
                }
                continue;
            }
            let recipients = if signo == libc::SIGALRM {
                control.process.alarm_recipients(process)
            } else {
                control.process.signal_recipients(process, signo)
            };
            let Ok(recipients) = recipients else {
                eligible &= !kernel_signal_bit(signo);
                continue;
            };
            // No recipients is not skipped: a temporary mask can admit a
            // copy the backend's set does not hold, and the walk reads it.
            let (choice, _) = self.signal_choice_and_walk(
                pid,
                &recipients,
                AlarmReachRule::Backend,
                signo,
                Some(tid),
            );
            use super::process_signal_receiver::ProcessSignalReceiver;
            match choice {
                ProcessSignalReceiver::Thread { thread, .. } if thread == tid => {}
                ProcessSignalReceiver::Thread { .. } | ProcessSignalReceiver::UnknownMask(_) => {
                    eligible &= !kernel_signal_bit(signo);
                }
                // The shared queue keeps the copy for the first thread
                // that can take it. `complete_signal` returns nothing
                // else today; any other outcome keeps this retry
                // waiting rather than failing open.
                ProcessSignalReceiver::SharedQueue => {}
                ProcessSignalReceiver::OutOfSchedule(_)
                | ProcessSignalReceiver::TakenOutOfTurn(_)
                | ProcessSignalReceiver::SenderTakesIt
                | ProcessSignalReceiver::AlreadyQueued
                | ProcessSignalReceiver::ExecInFlight
                | ProcessSignalReceiver::NotModeled
                | ProcessSignalReceiver::ScheduleRunsFirst { .. } => {
                    eligible &= !kernel_signal_bit(signo);
                }
            }
        }
        eligible
    }

    /// Whether `thread` has a signal pending for it alone that it neither
    /// blocks nor ignores (Linux's `task_sigpending` after `prepare_signal`
    /// dropped the ignored ones), read as `alarm_wants` reads a busy thread
    /// (`own_signal_state`).
    pub(super) fn has_own_signal_to_take(&self, thread: DetTid) -> bool {
        self.own_signal_state(thread)
            .is_some_and(|(_, bits)| bits != 0)
    }

    /// The signals pending for `thread` alone (`state`, the reader's) that it
    /// takes under `mask`: not blocked, not ignored now, and not a copy Linux
    /// discarded as it was sent (`discarded_bits`). An unblocked signal the
    /// thread ignored when it was sent was never queued
    /// (`prepare_signal` returns `!sig_ignored`, and `__send_signal_locked`
    /// returns before queueing, kernel/signal.c:935 and 1053-1054 at v6.17),
    /// so a handler installed afterwards never sees it (`sig_ignored`, lines
    /// 106-125). This backend keeps such a copy for the Tool to observe; read
    /// by the current disposition alone, it counted as caught once a handler
    /// was installed, and the observation interrupted a parked `waitid` for a
    /// `SIGURG` Linux had discarded (the Codex review of
    /// <https://github.com/rrnewton/hermit/pull/5259>, P1). A copy that was
    /// blocked when sent was queued, and keeps counting: the record keeps its
    /// bit clear (`DiscardedAtSend::note_send`).
    pub(super) fn own_signals_to_take(
        &self,
        thread: DetTid,
        state: &KernelSignalState,
        mask: u64,
    ) -> u64 {
        let (discarded, _) = self.discarded_bits(thread);
        state.thread_pending & !mask & !state.ignored_at_generation() & !discarded
    }

    /// The thread Linux's `complete_signal` wakes for a SIGALRM in `pid`'s
    /// shared queue (`process_signal_receiver::complete_signal`, the rule the
    /// traced model uses for a guest's process-directed send): the leader,
    /// which the expiry names (`it_real_fn` sends to `leader_pid`; a POSIX
    /// timer's `posixtimer_get_target` names the leader too, unless a thread
    /// of the process is running, and none runs where the scheduler publishes
    /// the expiry, between turns; kernel/signal.c:1966-1974 at v6.17), if it
    /// wants the signal, and otherwise the first thread that does, walking the
    /// thread list from the process's `curr_target`
    /// (<https://github.com/rrnewton/hermit/issues/4929>). `None` when no
    /// thread wants it: the copy then waits for the first thread that can
    /// take it, as in Linux.
    ///
    /// A thread wants the signal (`alarm_wants`) when its exit and its
    /// process's exec are not in flight, this backend can give it the copy
    /// (`alarm_reach`), its mask leaves SIGALRM unblocked (the backend's
    /// `recipients`, or a temporary mask, which the backend's set does not
    /// hold), and no other signal it leaves unblocked is pending for it alone
    /// (Linux's `task_sigpending`, read through the one signal-state reader).
    /// Read at a quiesced point, so every input is the schedule's.
    pub(super) fn alarm_receiver(
        &self,
        pid: DetPid,
        recipients: &[reverie::SignalRecipient],
    ) -> Option<DetTid> {
        self.alarm_receiver_and_walk(pid, recipients, AlarmReachRule::Backend)
            .0
    }

    /// [`Self::alarm_receiver`] under `rule`, with the thread the walk chose,
    /// which becomes the process's `curr_target` at the generation.
    pub(super) fn alarm_receiver_and_walk(
        &self,
        pid: DetPid,
        recipients: &[reverie::SignalRecipient],
        rule: AlarmReachRule,
    ) -> (Option<DetTid>, Option<DetTid>) {
        self.signal_receiver_and_walk(pid, recipients, rule, libc::SIGALRM)
    }

    /// The one rule of [`Self::alarm_receiver_and_walk`], for a copy of any
    /// signal `signo` in `pid`'s shared queue: the leader if it wants the
    /// signal, and otherwise the first thread that does on the walk from the
    /// process's `curr_target` (`signal_wants`), among `recipients`, the
    /// backend's for that signal; with the thread the walk chose.
    pub(super) fn signal_receiver_and_walk(
        &self,
        pid: DetPid,
        recipients: &[reverie::SignalRecipient],
        rule: AlarmReachRule,
        signo: libc::c_int,
    ) -> (Option<DetTid>, Option<DetTid>) {
        match self.signal_choice_and_walk(pid, recipients, rule, signo, None) {
            (
                super::process_signal_receiver::ProcessSignalReceiver::Thread { thread, .. },
                moved,
            ) => (Some(thread), moved),
            _ => (None, None),
        }
    }

    /// [`Self::signal_receiver_and_walk`] with Linux's whole answer kept,
    /// so a caller can tell a copy nobody wants from one whose choice an
    /// unknown mask leaves unknown, and with `polling_caller`, the thread
    /// asking in its own poll retry, counted as the polling candidate it
    /// is (`alarm_reach_for`). Every other thread, and every caller that
    /// passes `None`, keeps the reach its committed state gives it.
    fn signal_choice_and_walk(
        &self,
        pid: DetPid,
        recipients: &[reverie::SignalRecipient],
        rule: AlarmReachRule,
        signo: libc::c_int,
        polling_caller: Option<DetTid>,
    ) -> (
        super::process_signal_receiver::ProcessSignalReceiver,
        Option<DetTid>,
    ) {
        let leader = DetTid::from_raw(pid.as_raw());
        let threads = self.signal_wants(pid, recipients, rule, signo, polling_caller);
        let curr_target = self
            .signal_curr_targets
            .get(&pid)
            .copied()
            .unwrap_or(leader);
        super::process_signal_receiver::complete_signal(&threads, leader, curr_target)
    }

    /// Whether each live thread of `pid`, in thread-ID order, wants a copy of
    /// `signo` now (`signal_receiver_and_walk`; a SIGALRM for
    /// `alarm_receiver`), as Linux's `wants_signal` asks it
    /// (kernel/signal.c:946-961 at v7.1.3): not exiting, not blocking the
    /// signal, and no other unblocked signal pending for it alone. The
    /// recipients are the backend's for `signo`.
    ///
    /// The thread's state is decided first, from the scheduler's committed
    /// state (`alarm_reach`), and only then its mask, so a request filed at a
    /// moment host timing chooses is never read: the mask Linux's `blocked`
    /// holds now is a temporary mask where one is installed
    /// (`controlled_temporary_mask`, which the backend's set does not hold),
    /// and otherwise the thread's own, as the backend's `recipients` reflect
    /// it; either without the set an `rt_sigtimedwait` waits for
    /// (`sigtimedwait_sets`), which Linux unblocks for the wait
    /// (kernel/signal.c:3776-3777). An unknown temporary mask makes the
    /// choice unknown, and nothing is chosen.
    ///
    /// `polling_caller` is the thread asking in its own poll retry, if
    /// any: it reaches the walk as a poller (`alarm_reach_for`) and is
    /// then judged by its own mask, busyness and exit state below, as
    /// every sibling is. Nothing forces it to want the signal.
    ///
    /// Under `AlarmReachRule::Backend`, on a backend that cannot interrupt a
    /// blocked wait for a signal (`passes_over_waits_it_cannot_interrupt`),
    /// one more thread is passed over, which Linux would choose: one waiting
    /// where Linux interrupts the wait for the signal (`signal_wake_up`) but
    /// this backend cannot (`AlarmReach::OutOfReach`: a futex wait, a call
    /// outside the schedule, or another wait outside the run queue that
    /// neither the observation protocol nor the step-2 drain ends; a
    /// backend-served `rt_sigsuspend`, which the drain ends, is counted,
    /// `AlarmReach::BackendSuspend`). It cannot take the copy until
    /// that wait ends, so choosing it would leave the copy pending, and could
    /// leave the run without progress where the signal's handler is what ends
    /// the wait; passing it over, as Linux passes over a thread that cannot
    /// take a signal now (a stopped or traced one, lines 957-958), lets the
    /// walk reach a thread that can. This is the named KVM gap D1, until the
    /// backend can interrupt such a wait (N8a; tracked under
    /// <https://github.com/rrnewton/hermit/issues/4485>). The
    /// thread is decided first, before its request slot is read
    /// (`reads_settled_signal_state`). `AlarmReachRule::Linux` counts it, to
    /// name the difference and to refuse a fatal copy that would otherwise
    /// wait (`note_signal_generation`). A vfork parent is not passed over:
    /// Linux cannot wake it either (`wait_for_vfork_done` sleeps killable),
    /// so the copy waits for it there too.
    fn signal_wants(
        &self,
        pid: DetPid,
        recipients: &[reverie::SignalRecipient],
        rule: AlarmReachRule,
        signo: libc::c_int,
        polling_caller: Option<DetTid>,
    ) -> Vec<(DetTid, super::process_signal_receiver::Wants)> {
        use super::process_signal_receiver::Wants;
        let bit = kernel_signal_bit(signo);
        self.process_signal_targets(pid)
            .into_iter()
            .map(|thread| {
                let Some((_, identity)) = self.real_timers.task_identity(pid, thread) else {
                    return (thread, Wants::No);
                };
                // D1, keyed on the backend's capability: the pass-over ends when
                // the backend can interrupt such a wait (N8a).
                if rule == AlarmReachRule::Backend
                    && self.passes_over_waits_it_cannot_interrupt()
                    && self.alarm_reach_for(
                        pid,
                        thread,
                        identity,
                        signo,
                        polling_caller == Some(thread),
                    ) == AlarmReach::OutOfReach
                {
                    return (thread, Wants::No);
                }
                if !self.reads_settled_signal_state(thread) {
                    return (thread, Wants::No);
                }
                let Ok(temporary) = self.controlled_temporary_mask(thread) else {
                    return (thread, Wants::Unknown);
                };
                let recipient = recipients.iter().any(|r| r.task == identity);
                let waited = self.sigtimedwait_sets.get(&thread).copied().unwrap_or(0);
                let unblocked = waited & bit != 0
                    || match temporary {
                        Some(mask) => mask & bit == 0,
                        None => recipient,
                    };
                if !unblocked {
                    return (thread, Wants::No);
                }
                // A signal it ignores does not count: the control's pending
                // sets may hold one that Linux would have dropped as it was
                // sent (`signal_state_reader`). A thread running a call outside
                // the schedule is never busy: the backend can post a signal to
                // it alone when host timing completes that call (SIGPIPE for a
                // write that fails with EPIPE), so its pending set is not a
                // function of the schedule, and it is not read. While D1 passes
                // such a thread over, only the Linux rule reaches it, so this
                // decides only what DEBUG names and whether a fatal copy is
                // refused.
                // A vfork parent is read: no host timing ends its call or
                // posts it a signal (`Scheduler::kernel_sent_wants`).
                let outside = (self.blocked.external_io_blockers.contains_key(&thread)
                    || self.blocked.rt_sigsuspend_blockers.contains_key(&thread))
                    && !self.vfork_barriers.contains_key(&thread);
                // A wake the scheduler already committed for its own queue
                // doesn't make it busy (`busypause`, where the leader's pause
                // had ended for SIGUSR1 and the alarm went to the worker),
                // while a timer copy it was already chosen for does, since
                // Linux flagged it for that copy.
                let claimed = self.parked.timer_claims.get(&thread).copied().unwrap_or(0);
                // A signal Linux already woke this thread for does not make
                // it busy, as on ptrace (`kernel_sent_wants`): the thread
                // dequeues its own queue first and is running again before a
                // later copy is generated, so the later choice must not pass
                // it over for that copy. Here the wake has two committed
                // forms. The scheduler may have ended the sleep already and
                // queued the thread for its signal
                // (`committed_own_signal_wake`), which a later pass of the
                // same turn then reads; or the `pause` or `nanosleep` may
                // still be parked with the signal pending, because a timer
                // copy is published before the pass that ends the sleep
                // (`observe_parked_thread_woken_by_its_own_signal`). Linux
                // woke it at the send either way (`complete_signal`
                // names a thread-directed send's target), so the signals
                // that end that sleep are not busyness. A vfork parent and a
                // queued thread with a signal nobody woke it for stay busy:
                // Linux leaves the first asleep and passes over the second.
                // Linux's `wants_signal` takes SIGKILL whatever else is
                // pending (kernel/signal.c:954-955), which a POSIX timer
                // or a parent-death signal can publish.
                if bit == kernel_signal_bit(libc::SIGKILL) {
                    return (thread, Wants::Yes);
                }
                // A thread already chosen for another copy in the shared
                // queue has been woken for it, so Linux passes it over
                // (`signal_wake_up` sets `TIF_SIGPENDING`, as
                // `kernel_sent_wants` and `controlled_wants` read it): a
                // guest send's shared claim, a process-signal taker mark,
                // the SIGALRM step's taker, or a sleep or poller woken for
                // a process copy. The copy being judged doesn't count,
                // since its chosen thread is the receiver rather than a
                // busy bystander, and a private claim isn't listed because
                // the private pending set below already carries it, with
                // the committed-wake correction applied.
                let chosen = self
                    .process_signal_takers
                    .get(&thread)
                    .copied()
                    .unwrap_or(0)
                    | self
                        .guest_send_claims
                        .get(&thread)
                        .map_or(0, |claim| claim.shared())
                    | if self.parked.alarm_takers.get(&pid) == Some(&thread) {
                        kernel_signal_bit(libc::SIGALRM)
                    } else {
                        0
                    }
                    | match self.parked.woken_copies.get(&thread) {
                        Some(copy) if copy.queue == CopyQueue::Process => {
                            kernel_signal_bit(copy.signo)
                        }
                        _ => 0,
                    };
                // A record counts only where a copy still stands behind it.
                // A generation reads these tables before the pass that
                // cleans them up, so a copy dequeued into a delivery turn,
                // consumed through `SIG_IGN` or a wait set, or blocked
                // since the choice would otherwise make its thread busy for
                // a signal pending nowhere. That corrupted `curr_target`
                // and could end a run with a fatal refusal the leader would
                // have taken, or suppress one over an unreachable wait.
                let busy = !outside
                    && (claimed & !bit != 0
                        || self.read_guest_signal_state(thread).is_ok_and(|state| {
                            let mask = temporary.unwrap_or(state.blocked) & !waited;
                            if chosen & !bit & state.shared_pending & !mask != 0 {
                                return true;
                            }
                            let own = self.own_signals_to_take(thread, &state, mask);
                            let woken = self.committed_own_wake_on_controlled_backend(thread, bit)
                                | (self.sleep_ending_own_signals(thread, &state, own) & !bit);
                            own & !woken != 0
                        }));
                (thread, if busy { Wants::Busy } else { Wants::Yes })
            })
            .collect()
    }

    /// Whether the receiver choice passes over a thread waiting where this
    /// backend cannot interrupt the wait for a signal (D1,
    /// `AlarmReach::OutOfReach`): exactly while the backend lacks
    /// `supports_blocked_wait_signal_interruption`. N8a gives KVM that
    /// capability, and the choice then counts such a thread, as Linux does;
    /// N8a must also interrupt the wait then, or the copy waits for it
    /// (<https://github.com/rrnewton/hermit/issues/4929>).
    pub(super) fn passes_over_waits_it_cannot_interrupt(&self) -> bool {
        !self.backend.supports_blocked_wait_signal_interruption
    }

    /// How `tid`, a live thread of `pid` whose exact lifetime is `task`, can
    /// take a SIGALRM pending in its process's shared queue if it is the
    /// thread Linux's `complete_signal` chooses (`AlarmReach`).
    ///
    /// Decided from the scheduler's committed state: a vfork barrier, the
    /// pools of calls running outside the schedule, the parked request's
    /// origin, a backend-served `rt_sigsuspend`'s filed request, and run-queue
    /// membership. A thread outside the schedule files
    /// its rejoin when host timing finishes its call, so its request is not
    /// read. A queued thread's request is read, for which call it polls: it
    /// filed that request in its own turn.
    fn alarm_reach(
        &self,
        pid: DetPid,
        tid: DetTid,
        task: reverie::SignalTaskIdentity,
    ) -> AlarmReach {
        self.alarm_reach_for(pid, tid, task, libc::SIGALRM, false)
    }

    /// [`Self::alarm_reach`], with `polling_caller` set for the thread
    /// asking in its own poll retry (`published_copies_eligible`, whose
    /// only production route is the restartable `poll` or unmasked
    /// `ppoll` retry). That thread polls, whatever its queue
    /// representation says mid-turn: step 6 usually requeues a granted
    /// thread with its request consumed, so the empty slot read as
    /// queued work, and a caller absent from the queue read as out of
    /// reach, which is how two pollers could each see the walk name the
    /// other. Only the queue-absence and empty-request answers change.
    /// A vfork parent, a call outside the schedule, a parked wait, a
    /// backend-served suspend and a filed request all keep their own
    /// reach, a temporary mask without the EINTR marker included, so the
    /// caller is put back in the state it occupies rather than forced to
    /// want the signal.
    fn alarm_reach_for(
        &self,
        pid: DetPid,
        tid: DetTid,
        task: reverie::SignalTaskIdentity,
        signo: libc::c_int,
        polling_caller: bool,
    ) -> AlarmReach {
        if self.vfork_barriers.contains_key(&tid) {
            return AlarmReach::VforkParent;
        }
        if self.blocked.external_io_blockers.contains_key(&tid)
            || self.blocked.rt_sigsuspend_blockers.contains_key(&tid)
        {
            return AlarmReach::OutOfReach;
        }
        let Some(turn) = self.next_turns.get(&tid) else {
            return AlarmReach::OutOfReach;
        };
        if let Some(origin) = self.parked_alarm_origin(pid, tid, task)
            && matches!(
                origin.control,
                ControlCapability::ParkedWait { .. }
                    | ControlCapability::PolledRead { .. }
                    | ControlCapability::ChildWait { .. }
            )
            && !turn.req.is_empty()
            && !turn.resp.is_full()
        {
            return AlarmReach::Parked;
        }
        // S2b's park of an `rt_sigsuspend` the backend serves: an indefinite
        // sleep, held in the timed waiters, that the step-2 drain ends
        // (`wake_backend_signal_waits`). Linux sleeps interruptibly there under
        // the call's mask, so a signal that mask lets in ends the wait, and a
        // fatal one ends the process (`sigsuspend`, kernel/signal.c:4835-4846
        // at v7.1.3; `complete_signal`'s fatal path, lines 999-1027). Passed
        // over as out of reach, a default-action SIGALRM was refused (exit
        // 122) where Linux, ptrace and the base ended the process (the coord7
        // review of https://github.com/rrnewton/hermit/pull/5221, finding 1).
        if self.backend_suspend_mask(tid).is_some() {
            return AlarmReach::BackendSuspend;
        }
        if !polling_caller && !self.run_queue.contains_tid(tid) {
            return AlarmReach::OutOfReach;
        }
        let Some(Ok(request)) = turn.req.try_read() else {
            // The grant consumed the caller's retry, so its slot is empty
            // while its poll runs; any other queued thread with no filed
            // request is queued to run.
            return if polling_caller {
                AlarmReach::Poll
            } else {
                AlarmReach::Queued
            };
        };
        if request.resources.len() != 1
            || !request
                .resources
                .contains_key(&ResourceID::InternalIOPolling)
            || self.waitid_signal_request(tid).is_some()
        {
            return AlarmReach::Queued;
        }
        // A `poll` and an unmasked `ppoll` carry the EINTR marker too, as the
        // errno a handler gives them, for the idle-poller diagnosis
        // (`Scheduler::poller_may_run_external_handler`), but their probe
        // never ends for a pending signal, so they are woken below. The
        // request names its call (`Resources::fyi`). A `ppoll` under a
        // temporary mask polls here on KVM since SIGSHARE S2b
        // (`Detcore::backend_masked_ppoll_wait`): each probe carries the
        // call's mask, so the backend applies it inside the call and the probe
        // takes a pending signal that mask lets in, as `pselect6`'s does, and
        // its request files that mask (`blocked_signal_mask`). It is told from
        // an unmasked `ppoll` by that mask. Passed over below as out of reach,
        // a lone masked `ppoll` that Linux chooses would have had a fatal
        // SIGALRM refused (the coord7 review of
        // https://github.com/rrnewton/hermit/pull/5221, finding 5).
        let eintr =
            request.signal_interrupt_errno() == Some(reverie::syscalls::Errno::EINTR.into_raw());
        if eintr
            && (request.fyi.as_str() == "pselect6"
                || (request.fyi.as_str() == "ppoll" && request.blocked_signal_mask.is_some()))
        {
            return AlarmReach::TakesAtItsProbe;
        }
        // Raw `select` on this backend has no kernel signal state in its
        // probe (`handle_internal_select` reads it only where the backend
        // can interrupt a blocked wait), and a zero-timeout probe dequeues
        // nothing, so the probe never takes a pending copy. The SIGALRM
        // guest still progresses because the copy stays pending for the
        // thread's own boundary beside a sibling nobody woke, and changing
        // that established shape isn't this change's business. For another
        // published signal the same answer would suppress a reachable
        // `poll` sibling for ever, so the backend rule passes it over (D1).
        if eintr && request.fyi.as_str() == "select" {
            return if signo == libc::SIGALRM {
                AlarmReach::TakesAtItsProbe
            } else {
                AlarmReach::OutOfReach
            };
        }
        if request.blocked_signal_mask.is_some() || request.blocked_signal_mask_unknown {
            // No polled call carries a temporary mask without the EINTR
            // marker today. Waking one would drop the mask with its request,
            // so it is passed over rather than given a copy its probe may
            // never take.
            return AlarmReach::OutOfReach;
        }
        if signo == libc::SIGALRM {
            // The SIGALRM step wakes every such poller
            // (`wake_polling_alarm_receiver`).
            return AlarmReach::Poll;
        }
        // No step wakes a poller for another published signal. Only a
        // `poll` or unmasked `ppoll` retry reads the pending sets itself
        // (`entry_pending_interrupts` through `shared_pending_eligible`),
        // and an `rt_sigtimedwait` probe takes a copy of a signal in its
        // wait set and nothing else. An `epoll_wait`, an unmasked
        // `epoll_pwait`, a receive, a read or write retry and a
        // `rt_sigtimedwait` waiting for another signal therefore wait
        // where this backend cannot interrupt them for this copy. Counting
        // one as reachable chose it, did nothing for it, and subtracted
        // the copy from a `poll` sibling that could have taken it, which
        // hung both. D1 passes it over instead, and a sole fatal copy
        // reaches the named refusal in `note_signal_generation`.
        if self
            .sigtimedwait_sets
            .get(&tid)
            .is_some_and(|waited| waited & kernel_signal_bit(signo) != 0)
        {
            return AlarmReach::TakesAtItsProbe;
        }
        // The call's name, not its wake contract: `Interruptible` also
        // covers the epoll forms, whose retry never reads the pending sets.
        if eintr && matches!(request.fyi.as_str(), "poll" | "ppoll") {
            AlarmReach::Poll
        } else {
            AlarmReach::OutOfReach
        }
    }

    /// Wake `tid`, the receiver of a SIGALRM pending in its process's shared
    /// queue, which polls a call whose probe never ends for a pending signal
    /// (`AlarmReach::Poll`): replace its filed request with the signal and
    /// queue it at the front of its band, as the scheduler wakes a polling
    /// thread for a signal it sends (`wake_signaled_guest`). Its turn answers
    /// `Signaled`; the call makes its attempt and, if it would still block,
    /// ends with its interrupt errno: EINTR for `epoll_wait`; for a `poll` or
    /// an unmasked `ppoll`, EINTR where the first signal its return to user
    /// mode delivers has a handler, and ERESTARTSYS otherwise, decided again
    /// where that return is committed (`woken_poll_errno`,
    /// `settle_woken_wait_at_return`), the deliveries Linux would settle
    /// otherwise refused by name (`check_woken_wait_delivery`); for a
    /// receive, ERESTARTSYS, or EINTR
    /// where its socket has a finite receive timeout
    /// (`interrupt_errno_at_entry`); for a blocking send on a recorded socket,
    /// ERESTARTSYS where its return delivers only ignored copies and it sent
    /// nothing yet, and a refusal by name otherwise (`network_send_wait`). The
    /// backend restarts a call that ends with ERESTARTSYS where no handler
    /// runs, and the thread takes the copy at that return to user mode.
    /// Returns whether it woke the thread.
    fn wake_polling_alarm_receiver(&mut self, tid: DetTid) -> bool {
        let ordinary = self.next_turns.get(&tid).is_some_and(|turn| {
            turn.protocol.owner == NextTurnOwner::Ordinary
                && !turn.req.is_empty()
                && !turn.resp.is_full()
        });
        if !ordinary
            || !self.run_queue.contains_tid(tid)
            || self
                .happens_before
                .as_ref()
                .is_some_and(|hb| hb.parked.contains(&tid))
        {
            return false;
        }
        let removed = self.run_queue.remove_tid(tid);
        debug_assert!(removed, "a queued poller left the run queue");
        let mut request = Resources::new(tid);
        request.insert(
            ResourceID::InboundSignal(crate::types::SigWrapper(libc::SIGALRM)),
            Permission::W,
        );
        let woken = self.force_unblock_thread_at(tid, request, true);
        if woken {
            self.parked.alarm_woken.insert(tid);
            // The copy is the process's, recorded as a woken sleep's is, so
            // no later choice reads this wake as one for a private copy of
            // the same signal (`committed_own_signal_wake`) and the poller
            // stays busy for another signal meanwhile.
            self.parked.woken_copies.insert(
                tid,
                WokenCopy {
                    signo: libc::SIGALRM,
                    queue: CopyQueue::Process,
                    due: None,
                    committed_at: None,
                },
            );
        }
        woken
    }

    /// The signals a controlled backend's scheduler already woke `thread`
    /// for from its own queue, which don't make it busy for a timer copy
    /// beside them. Ptrace subtracts the whole wake in
    /// `kernel_sent_wants`: Linux's wake latency is far below the step
    /// between a send and the next expiry, so the woken thread has dequeued
    /// its own signal by the time this copy is generated.
    ///
    /// A KVM thread also holds `InboundSignal` where its sleep ended for a
    /// process copy and where a poller was woken for SIGALRM, so the filed
    /// request alone isn't enough here. `woken_copies` names the queue. A
    /// `WaitidSignals` request names every signal that ended a backend
    /// suspend, shared copies included, so subtracting it from the thread's
    /// own pending set can also subtract a private copy of a number the
    /// wake named as shared; no wake time stands beside it either.
    ///
    /// A timed sleep-end wake keys on when its copy was sent or fell due,
    /// compared with when this copy was generated (`signal_sent_at`), and no
    /// signal number enters it. An untimed one uses its commit point as an
    /// upper bound on the send, and the number rule where that proves
    /// nothing, so KVM differs from ptrace at the equal point for the same
    /// signal. A backend-suspend wake records no time at all. SIGALRM's
    /// receiver is chosen at the selection pass rather than at generation,
    /// where `signal_sent_at` is that pass's committed time, so two SIGALRM
    /// timers falling due together can still choose the woken thread where
    /// Linux gives the sibling.
    pub(super) fn committed_own_wake_on_controlled_backend(&self, thread: DetTid, bit: u64) -> u64 {
        let Some(woken_for) = self.committed_own_signal_wake(thread) else {
            return 0;
        };
        match self.parked.woken_copies.get(&thread) {
            Some(copy) if copy.queue == CopyQueue::Thread => {
                // The total rule where a due time stands: a copy sent or due
                // before this instant has had Linux's wake latency, whatever
                // its number, and one due now leaves the thread flagged.
                match copy.due {
                    Some(due) if due < self.signal_sent_at() => {
                        woken_for & kernel_signal_bit(copy.signo)
                    }
                    Some(_) => 0,
                    // No due time: a same-process send isn't admitted, so no
                    // claim records it, and a send-time map beside the queues
                    // would outlive a copy taken ordinarily. Other signals
                    // are subtracted, as `busypause` needs, and the same
                    // signal isn't, unless the wake's commit point is before
                    // this copy's generation: the send can't come after its
                    // wake, so that proves it arrived earlier.
                    None if copy
                        .committed_at
                        .is_some_and(|at| at < self.signal_sent_at()) =>
                    {
                        woken_for & kernel_signal_bit(copy.signo)
                    }
                    None => woken_for & kernel_signal_bit(copy.signo) & !bit,
                }
            }
            Some(_) => 0,
            None => {
                let own_set = self
                    .next_turns
                    .get(&thread)
                    .and_then(|turn| turn.req.try_read())
                    .and_then(Result::ok)
                    .is_some_and(|request| {
                        request
                            .resources
                            .keys()
                            .any(|rid| matches!(rid, ResourceID::WaitidSignals(_)))
                    });
                if own_set { woken_for & !bit } else { 0 }
            }
        }
    }

    /// The thread a new POSIX timer copy of `signo` chose in `pid`, while
    /// that claim stands (`timer_claims`).
    pub(super) fn timer_claimant(&self, pid: DetPid, signo: libc::c_int) -> Option<DetTid> {
        let bit = kernel_signal_bit(signo);
        self.process_signal_targets(pid).into_iter().find(|thread| {
            self.parked
                .timer_claims
                .get(thread)
                .is_some_and(|bits| bits & bit != 0)
        })
    }

    /// The timer-claimed signals of `thread`'s process that another thread
    /// was chosen for. A wait the scheduler ends or probes for `thread`
    /// mustn't take one of these first, since Linux didn't flag this thread
    /// for it.
    pub(super) fn timer_copies_claimed_for_another(&self, thread: DetTid) -> u64 {
        let Some(pid) = self.registered_process(thread) else {
            return 0;
        };
        self.process_signal_targets(pid)
            .into_iter()
            .filter(|other| *other != thread)
            .filter_map(|other| self.parked.timer_claims.get(&other).copied())
            .fold(0, |bits, claimed| bits | claimed)
    }

    /// Whether returning `thread` now could take a timer copy another
    /// thread was chosen for: one stands claimed, it's still in the shared
    /// queue, and this thread leaves it unblocked. An unreadable state
    /// doesn't contest anything, because the pass that would act for the
    /// thread reads the same state and decides nothing without it.
    pub(super) fn timer_claim_contested_by(&self, thread: DetTid) -> bool {
        // The progress order: a claimant always runs, and only a thread
        // holding no claim waits. Two claimants of different signals would
        // otherwise defer each other for good, since the busy rule makes
        // that cross-claim on purpose. A claimant's return may take the
        // other copy through its recalculated flag, which Linux allows, and
        // the audit then drops that claim. Every deferral therefore waits
        // on a claimant that progresses or whose claim drops, apart from a
        // vfork parent, which waits for its child as Linux suspends it.
        if self.parked.timer_claims.contains_key(&thread) {
            return false;
        }
        let claimed = self.timer_copies_claimed_for_another(thread);
        claimed != 0
            && self.read_guest_signal_state(thread).is_ok_and(|state| {
                let mask = self.controlled_mask(thread).unwrap_or(state.blocked);
                claimed & state.shared_pending & !mask != 0
            })
    }

    /// Drops every timer claim that no longer names a copy its thread can
    /// take: the copy left the shared queue, the thread blocked it, or the
    /// thread left its process. Unlike a guest-send claim, a timer claim
    /// never refuses the run. A claimant that enters a wait the backend
    /// can't interrupt is ordinary guest behaviour, so the copy retargets
    /// through the ordinary choice instead.
    pub(super) fn audit_timer_claims(&mut self) {
        let claims = std::mem::take(&mut self.parked.timer_claims);
        for (thread, bits) in claims {
            let Some(pid) = self.registered_process(thread) else {
                continue;
            };
            if !self.process_signal_targets(pid).contains(&thread)
                || self.logically_killed_threads.contains(&thread)
            {
                continue;
            }
            // A claimant that has since entered a wait this backend can't
            // interrupt would defer its siblings for as long as it waits,
            // so its copy retargets through the ordinary choice (D1).
            if self.passes_over_waits_it_cannot_interrupt()
                && self
                    .real_timers
                    .task_identity(pid, thread)
                    .is_some_and(|(_, task)| {
                        self.alarm_reach(pid, thread, task) == AlarmReach::OutOfReach
                    })
            {
                continue;
            }
            let standing = match self.read_guest_signal_state(thread) {
                Ok(state) => {
                    let mask = self.controlled_mask(thread).unwrap_or(state.blocked);
                    bits & state.shared_pending & !mask
                }
                // An unreadable claimant keeps its claim for a later pass,
                // as a guest-send claim does.
                Err(_) => bits,
            };
            if standing != 0 {
                self.parked.timer_claims.insert(thread, standing);
            }
        }
    }

    /// At a new copy of `pid`'s SIGALRM in its shared queue, published by the
    /// scheduler: Linux's `complete_signal` runs once per generated copy and
    /// moves the process's `curr_target` to the thread its walk chose
    /// (`alarm_receiver`, <https://github.com/rrnewton/hermit/issues/4929>).
    ///
    /// Where the thread Linux wakes waits where this backend cannot interrupt
    /// it (D1, `alarm_wants`), the difference is named at DEBUG, for every
    /// such copy. Not at INFO: the INFO stream is what `--verify-strict`
    /// compares between runs and what the parity post-pass compares between
    /// backends, and this record exists on KVM alone, so at INFO it would
    /// lower the parity credit of every cell where it appears, as a KVM-only
    /// request field did (`Scheduler::logged_polling_request`). It never
    /// reaches the guest.
    ///
    /// Where that copy's action is the default, which ends the process, and
    /// no thread the backend can give it to wants it, the run is refused by
    /// name (`fatal_alarm_refusal`), so a passed-over thread never delays a
    /// fatal signal.
    pub(super) fn note_alarm_generation(&mut self, pid: DetPid) -> Result<(), ProtocolFailure> {
        self.note_signal_generation(pid, libc::SIGALRM, true)
    }

    /// [`Self::note_alarm_generation`] for a new copy of any signal `signo` in
    /// `pid`'s shared queue that the scheduler published (a POSIX timer's
    /// expiry): Linux's `complete_signal` runs for it too, whatever its
    /// number, and moves the one `curr_target` the process's signals share.
    /// The walk is the one rule, with `signo`'s number, among the backend's
    /// recipients for `signo` (`signal_receiver_and_walk`); D1 and a fatal
    /// copy are named and refused as for a SIGALRM (`fatal_signal_refusal`).
    /// Runs the generation step for parent-death copies published since
    /// the last drain, at the settled point after every barrier. A failure
    /// is reported as a backend failure of that process, as a publication
    /// failure is.
    pub(super) fn note_parent_death_generations(&mut self) {
        for (pid, signo) in std::mem::take(&mut self.parked.parent_death_generations) {
            if let Err(failure) = self.note_signal_generation(pid, signo, false) {
                tracing::error!(
                    "[scheduler] noting parent-death signal {signo} for process {pid} failed: {failure:?}"
                );
                if let Some(wake) =
                    self.report_backend_failure_location(super::BackendFailureLocation {
                        pid: reverie::Pid::from_raw(pid.as_raw()),
                        tid: None,
                        phase: "KVM parent-death signal generation",
                    })
                {
                    self.parked.failure_wakes.push(wake);
                    self.parked.wake.try_put(());
                }
            }
        }
    }

    pub(super) fn note_signal_generation(
        &mut self,
        pid: DetPid,
        signo: libc::c_int,
        claims: bool,
    ) -> Result<(), ProtocolFailure> {
        let Some(control) = self.parked.control.clone() else {
            return Ok(());
        };
        let process = self.real_timers.process_identity(pid)?;
        let recipients = if signo == libc::SIGALRM {
            control.process.alarm_recipients(process)
        } else {
            control.process.signal_recipients(process, signo)
        }
        .map_err(|_| ProtocolFailure::Identity)?;
        // The timed pop runs before the selection pass, so claims haven't
        // been refreshed since a claimant may have taken its copy. Audit
        // first, then clear this signal across the process: a new copy of a
        // standard signal proves the shared bit was clear, so any claim on
        // it is stale, and the audit can't tell it from the new copy. That
        // leaves at most one claimant per process and signal, including
        // where this generation chooses nobody.
        self.audit_timer_claims();
        if claims && signo != libc::SIGALRM && (1..=31).contains(&signo) {
            let bit = kernel_signal_bit(signo);
            for thread in self.process_signal_targets(pid) {
                if let Some(bits) = self.parked.timer_claims.get_mut(&thread) {
                    *bits &= !bit;
                }
            }
            self.parked.timer_claims.retain(|_, bits| *bits != 0);
        }
        let (chosen, moved) =
            self.signal_receiver_and_walk(pid, &recipients, AlarmReachRule::Backend, signo);
        let linux = if chosen.is_none() || tracing::enabled!(tracing::Level::DEBUG) {
            self.signal_receiver_and_walk(pid, &recipients, AlarmReachRule::Linux, signo)
                .0
        } else {
            None
        };
        if let Some(linux) = linux
            && Some(linux) != chosen
        {
            tracing::debug!(
                "[dtid {}] {} for process {} goes to {}: Linux wakes this thread, \
                 which waits where this backend cannot interrupt the wait (a futex \
                 wait, a call outside the schedule, another wait outside the run \
                 queue, or a poller no selection step can wake for this signal; \
                 KVM gap D1 until N8a, \
                 https://github.com/rrnewton/hermit/issues/4929)",
                linux,
                crate::types::SigWrapper(signo),
                pid,
                chosen.map_or_else(|| "no thread yet".to_string(), |t| format!("dtid {t}")),
            );
            if chosen.is_none()
                && let Some(refusal) = self.fatal_signal_refusal(pid, linux, signo)
            {
                super::exit_on_scheduler_refusal(&refusal);
            }
        }
        if let Some(moved) = moved {
            self.signal_curr_targets.insert(pid, moved);
        }
        // The choice itself is the authority every later reader needs, so it
        // stands as a claim rather than ending with `curr_target`. A
        // coalesced copy never reaches here and a discarded one isn't
        // published, so neither claims anything.
        if claims
            && signo != libc::SIGALRM
            && (1..=31).contains(&signo)
            && let Some(chosen) = chosen
        {
            *self.parked.timer_claims.entry(chosen).or_default() |= kernel_signal_bit(signo);
        }
        Ok(())
    }

    /// The named refusal for a new SIGALRM copy in `pid`'s shared queue whose
    /// action is the default, which ends the process, when Linux gives it to
    /// `linux` but no thread this backend can give it to wants it now (D1,
    /// `note_alarm_generation`).
    ///
    /// For a fatal signal, Linux's `complete_signal` ends the whole thread
    /// group at once, whatever each thread waits in (`sig_fatal`: the group
    /// exit and a SIGKILL to every thread, kernel/signal.c:999-1027 at v6.17).
    /// This backend ends a process for a signal only through a thread that
    /// takes it, and `linux` waits where the backend cannot interrupt the wait,
    /// while every other thread blocks SIGALRM, so the copy would wait for
    /// that wait to end, or forever: an `alarm()` watchdog over a
    /// `pthread_join` would fire only once the join returned. The run is
    /// refused rather than let the passed-over thread delay the process's end.
    /// `None` for a copy a handler catches or one that is ignored, which the
    /// D1 pass-over leaves to the next thread that can take it, and for a
    /// state that cannot be read.
    #[cfg(test)]
    pub(super) fn fatal_alarm_refusal(&self, pid: DetPid, linux: DetTid) -> Option<String> {
        self.fatal_signal_refusal(pid, linux, libc::SIGALRM)
    }

    /// `fatal_alarm_refusal` for a new copy of any signal `signo`
    /// (`note_signal_generation`); for a SIGALRM, the same text.
    pub(super) fn fatal_signal_refusal(
        &self,
        pid: DetPid,
        linux: DetTid,
        signo: libc::c_int,
    ) -> Option<String> {
        let state = self.read_guest_signal_state(linux).ok()?;
        let signal = crate::types::SigWrapper(signo);
        state.default_action_ends_process(signo).then(|| {
            format!(
                "hermit: unsupported on the KVM backend: interrupting a futex wait, a call \
                 outside the schedule, another wait outside the run queue, or a poller no \
                 selection step can wake for this signal. \
                 A {signal} for process {pid}, whose action is the default, which ends the \
                 process, goes to dtid {linux}, which waits in such a wait, and no other \
                 thread can take it now; Linux ends the process at once, and here it would end \
                 only when that wait does, or never; refusing the run rather than delaying it \
                 (KVM gap D1 until N8a, https://github.com/rrnewton/hermit/issues/4929)"
            )
        })
    }

    /// [`Self::first_alarm_taker_entry`]'s thread, for the tests.
    #[cfg(test)]
    pub(super) fn first_alarm_taker(&self) -> Option<DetTid> {
        self.first_alarm_taker_entry().map(|(_, thread)| thread)
    }

    /// The thread step 3 resumes before any other because it is to take a
    /// timer copy pending in its process's shared queue, with its process,
    /// if any: a queued claimant of another standard signal first
    /// (`timer_claims`, in thread order), then the first SIGALRM taker in
    /// process order (`alarm_takers`), each still queued to run and served
    /// by the priority (`takes_alarm_priority`), while the priority is
    /// available (`alarm_priority_available`).
    ///
    /// A claimant shares the alarm bound rather than taking the unbounded
    /// process-taker slot, because a periodic POSIX timer rearms whether or
    /// not its copy was taken and would otherwise hold the queue exactly as
    /// a SIGALRM timer could. One grant by this priority, whichever signal
    /// it served, spends it until the run queue chooses for itself. A
    /// claimant whose filed request is `sched_yield` doesn't take the slot,
    /// since it gave its turn away; the entry and deferral readers keep its
    /// copy from a wait the scheduler ends or probes, which is what
    /// `mixedtaken` needs. They don't keep it from a runnable sibling whose
    /// own boundary comes first; that contested-boundary rule is the
    /// follow-up the guest-send module already names, and SIGALRM entry
    /// protection likewise reaches only the reaches that name a taker.
    /// A polling claimant isn't here either, because step 3 would skip its
    /// probe rather than commit it.
    pub(super) fn first_alarm_taker_entry(&self) -> Option<(DetPid, DetTid)> {
        if !self.alarm_priority_available() {
            return None;
        }
        let served = |thread: &DetTid| {
            self.run_queue.contains_non_polling_tid(*thread) && self.takes_alarm_priority(*thread)
        };
        self.parked
            .timer_claims
            .keys()
            .filter(|thread| served(thread))
            .find_map(|thread| self.registered_process(*thread).map(|pid| (pid, *thread)))
            .or_else(|| {
                self.parked
                    .alarm_takers
                    .iter()
                    .map(|(pid, thread)| (*pid, *thread))
                    .find(|(_, thread)| served(thread))
            })
    }

    /// Whether step 3 may resume an alarm taker by alarm priority now: not
    /// after a grant by that priority with no choice of the run queue's own
    /// since (`alarm_priority_served`), whichever process it served. Linux
    /// wakes a receiver for its signal; it never runs it ahead of every other
    /// runnable thread again and again. Two processes' takers, or one
    /// process's taker whose POSIX timer rearms whether or not its copy was
    /// taken, otherwise held the priority for ever while a runnable thread
    /// never ran (the Codex reviews of 4929 slice 2, rounds 1 and 2, P1).
    pub(super) fn alarm_priority_available(&self) -> bool {
        self.parked.alarm_priority_served.is_none()
    }

    /// Whether the alarm priority serves `thread`, a queued alarm taker, given
    /// the request it filed in its own turn. Not a signal delivery that does
    /// not continue its thread's own `rt_sigreturn`
    /// (`Resources::continues_sigreturn` unset): such a delivery waits its place
    /// behind the other runnable threads by design, after a stop that ended
    /// its slice, Linux's TIF_NEED_RESCHED case, or after
    /// `MAX_SIGRETURN_CONTINUATIONS` deliveries in a row, and the priority must
    /// not put it first again, which reset that count and let one process's
    /// handler run for ever. The delivery a poller woken for the copy filed
    /// for it (`alarm_woken`) is served. And not a `sched_yield`, by which
    /// the thread gave its turn to the other runnable threads.
    ///
    /// A thread whose slice ran out is served: a worker that computes between
    /// calls ends its turns only so, and taking its copy late kept a stopped
    /// `ITIMER_REAL` stopped through the next thread's slice (`mixedsample`
    /// 3 of 20 positive instead of 19).
    pub(super) fn takes_alarm_priority(&self, thread: DetTid) -> bool {
        if self.parked.alarm_woken.contains(&thread) {
            return true;
        }
        let Some(Some(Ok(request))) = self.next_turns.get(&thread).map(|turn| turn.req.try_read())
        else {
            return true;
        };
        let unmarked_delivery =
            Self::is_inbound_signal_turn(&request) && !request.continues_sigreturn;
        !unmarked_delivery && !request.resources.contains_key(&ResourceID::SchedYield)
    }

    /// Admit `tid`'s blocked child wait, if it is one that a ready child or
    /// ECHILD completes: a selector change can leave a blocked waiter without
    /// a matching child, and its original request must then be admitted so
    /// that ordinary completion can actually win. Selection and readiness are
    /// tested under the same scheduler lock, before reserving or dequeuing a
    /// signal.
    fn admit_completed_child_wait(
        &mut self,
        pid: DetPid,
        tid: DetTid,
        task: reverie::SignalTaskIdentity,
    ) -> Result<(), SelectionFailure> {
        let Some(origin) = self.parked_alarm_origin(pid, tid, task) else {
            return Ok(());
        };
        if !matches!(origin.control, ControlCapability::ChildWait { .. }) {
            return Ok(());
        }
        let Some(Ok(resources)) = self
            .next_turns
            .get(&tid)
            .and_then(|turn| turn.req.try_read())
        else {
            return Ok(());
        };
        let (parent, spec) = self
            .validate_child_wait_resources(tid, &resources)
            .map_err(|failure| SelectionFailure {
                pid,
                tid: Some(tid),
                failure,
            })?;
        self.validate_membership(tid, Some((parent, spec)))
            .map_err(|failure| SelectionFailure {
                pid,
                tid: Some(tid),
                failure,
            })?;
        if (self.ready_child_wait(parent, spec).is_some()
            || !self.has_child_wait_target(parent, spec))
            && self.blocked.child_waiters.remove(&tid).is_some()
        {
            self.runqueue_push_back(tid);
        }
        Ok(())
    }

    /// The origin of `tid`'s filed request, where `tid` is a live thread of
    /// `pid` whose exact lifetime is `task` and whose request the observation
    /// protocol could own: its incarnation current, not logically killed,
    /// holding no permit, and its turn ordinarily owned.
    fn parked_alarm_origin(
        &self,
        pid: DetPid,
        tid: DetTid,
        task: reverie::SignalTaskIdentity,
    ) -> Option<ResourceOrigin> {
        let (mm, identity) = self.real_timers.task_identity(pid, tid)?;
        if identity != task
            || !self.rpc_incarnation_matches(tid, mm)
            || self.thread_is_logically_killed(tid)
            || self.parked.permits.contains_key(&tid)
        {
            return None;
        }
        let turn = self.next_turns.get(&tid)?;
        if turn.protocol.owner != NextTurnOwner::Ordinary {
            return None;
        }
        turn.protocol.origin
    }

    /// Whether `tid`, a live thread of `pid` whose exact lifetime is `task`,
    /// is parked in a wait the observation protocol can interrupt for a
    /// pending signal: a `pause`, a `nanosleep` whose deadline is still ahead
    /// of `judged_at`, a polled read, or a child wait that no ready child or
    /// ECHILD completes; its request filed and not yet answered.
    ///
    /// `judged_at` is when the signal that would interrupt the wait was
    /// due: the pass's committed time for the signals Detcore publishes at
    /// the pass, and a guest-sent copy's due time, the sender's committed
    /// time at its send, for the guest-sent step
    /// (`select_guest_sent_receiver`), as a timed signal is judged by when
    /// it was due and not by the pass that pops it (`signal_sent_at`). A
    /// `nanosleep` whose deadline is at or before `judged_at` is left to
    /// finish, as the wake rule leaves it (deadline <= `signal_sent_at`).
    fn parked_alarm_observable(
        &self,
        pid: DetPid,
        tid: DetTid,
        task: reverie::SignalTaskIdentity,
        judged_at: LogicalTime,
    ) -> Result<bool, SelectionFailure> {
        let Some(origin) = self.parked_alarm_origin(pid, tid, task) else {
            return Ok(false);
        };
        let Some(turn) = self.next_turns.get(&tid) else {
            return Ok(false);
        };
        let deadline = match origin.control {
            ControlCapability::ParkedWait { policy, .. } => match policy {
                ParkedWaitPolicy::NanosleepNoHandlerRestart { absolute_deadline } => {
                    absolute_deadline
                }
                ParkedWaitPolicy::PauseNoHandlerRestart => LogicalTime::INDEFINITE,
            },
            ControlCapability::PolledRead { .. } => LogicalTime::INDEFINITE,
            ControlCapability::ChildWait { .. } => {
                let Some(Ok(resources)) = turn.req.try_read() else {
                    return Ok(false);
                };
                let (parent, spec) = self
                    .validate_child_wait_resources(tid, &resources)
                    .map_err(|failure| SelectionFailure {
                        pid,
                        tid: Some(tid),
                        failure,
                    })?;
                self.validate_membership(tid, Some((parent, spec)))
                    .map_err(|failure| SelectionFailure {
                        pid,
                        tid: Some(tid),
                        failure,
                    })?;
                if self.ready_child_wait(parent, spec).is_some()
                    || !self.has_child_wait_target(parent, spec)
                {
                    return Ok(false);
                }
                LogicalTime::INDEFINITE
            }
            _ => return Ok(false),
        };
        Ok(deadline > judged_at && !turn.req.is_empty() && !turn.resp.is_full())
    }

    fn validate_child_wait_resources(
        &self,
        tid: DetTid,
        resources: &Resources,
    ) -> Result<(DetPid, ChildWaitSpec), ProtocolFailure> {
        if resources.tid != tid || resources.poll_attempt != 0 || resources.resources.len() != 1 {
            return Err(ProtocolFailure::Unsupported);
        }
        let Some((ResourceID::WaitChild { parent, spec }, Permission::R)) =
            resources.resources.iter().next()
        else {
            return Err(ProtocolFailure::Unsupported);
        };
        if self.registered_process(tid) != Some(*parent)
            || spec.owner.is_some_and(|owner| owner != tid)
            || spec.exit_class != ChildWaitExitClass::Sigchld
        {
            return Err(ProtocolFailure::Identity);
        }
        Ok((*parent, *spec))
    }

    fn validate_membership(
        &self,
        tid: DetTid,
        child_wait: Option<(DetPid, ChildWaitSpec)>,
    ) -> Result<(), ProtocolFailure> {
        let timed = self.blocked.timed_waiters.thread_deadline(tid).is_some();
        let queued = self.run_queue.contains_tid(tid);
        if let Some(blocked) = self.blocked.child_waiters.get(&tid) {
            return if child_wait == Some(*blocked) && !timed && !queued {
                Ok(())
            } else {
                Err(ProtocolFailure::Phase)
            };
        }
        if child_wait.is_some() {
            // A child exit or another waiter can have just woken this request.
            return if queued && !timed {
                Ok(())
            } else {
                Err(ProtocolFailure::Phase)
            };
        }
        // The observation serves no wait with a timed membership: the sleeps
        // that filed one end in their own turn (`end_parked_sleep_for_signal`).
        match (timed, queued) {
            (false, true) => Ok(()),
            (true, true) => Err(ProtocolFailure::Phase),
            (true, false) | (false, false) => Err(ProtocolFailure::Unsupported),
        }
    }

    /// The daemon validates membership before changing the timer phase. It
    /// holds exclusive scheduler access through this infallible removal.
    fn take_validated_membership(&mut self, tid: DetTid) -> SavedMembership {
        if let Some((parent, spec)) = self.blocked.child_waiters.remove(&tid) {
            return SavedMembership::ChildWait { parent, spec };
        }
        let priority = self.get_priority(tid);
        self.run_queue
            .suspend(tid, priority)
            .map(SavedMembership::Queued)
            .expect("validated scheduler membership")
    }

    fn begin_alarm_observation(
        &mut self,
        pid: DetPid,
        tid: DetTid,
        identity: reverie::SignalTaskIdentity,
    ) -> Result<(), ProtocolFailure> {
        let turn = self
            .next_turns
            .get(&tid)
            .cloned()
            .ok_or(ProtocolFailure::Identity)?;
        let origin = turn.protocol.origin.ok_or(ProtocolFailure::Unsupported)?;
        let site = origin.control.site().ok_or(ProtocolFailure::Unsupported)?;
        if !matches!(
            origin.rpc,
            RpcOrigin::DirectRequestResources | RpcOrigin::ResumeParkedRequest { .. }
        ) {
            return Err(ProtocolFailure::UnexpectedControl);
        }
        self.real_timers.validate_site(pid, tid, origin.mm, site)?;
        let resources = turn
            .req
            .try_read()
            .ok_or(ProtocolFailure::Phase)?
            .map_err(|_| ProtocolFailure::Phase)?;
        if turn.resp.is_full() {
            return Err(ProtocolFailure::Phase);
        }
        if let ControlCapability::ParkedWait { policy, .. } = origin.control {
            let expected = match policy {
                ParkedWaitPolicy::NanosleepNoHandlerRestart { absolute_deadline } => {
                    absolute_deadline
                }
                ParkedWaitPolicy::PauseNoHandlerRestart => LogicalTime::INDEFINITE,
            };
            if resources.resources.len() != 1
                || !resources
                    .resources
                    .contains_key(&ResourceID::SleepUntil(expected))
            {
                return Err(ProtocolFailure::Unsupported);
            }
        }
        if matches!(origin.control, ControlCapability::PolledRead { .. })
            && (resources.resources.len() != 1
                || resources.resources.get(&ResourceID::InternalIOPolling) != Some(&Permission::W)
                || (resources.poll_attempt == 0
                    && !turn
                        .protocol
                        .ready_read
                        .as_ref()
                        .is_some_and(|witness| witness.matches(&turn, &resources))))
        {
            return Err(ProtocolFailure::Unsupported);
        }
        let child_wait = if matches!(origin.control, ControlCapability::ChildWait { .. }) {
            Some(self.validate_child_wait_resources(tid, &resources)?)
        } else {
            None
        };
        let existing = self
            .parked
            .requests
            .iter()
            .find_map(|(id, r)| (r.request == turn.req).then_some(*id));
        let continuation = match existing {
            Some(id) => {
                let r = &self.parked.requests[&id];
                if !matches!(r.phase, ContinuationPhase::Waiting)
                    || r.response != turn.resp
                    || r.origin != origin
                {
                    return Err(ProtocolFailure::Identity);
                }
                id
            }
            None => ContinuationId {
                dettid: tid,
                nonce: self
                    .parked
                    .nonce
                    .checked_add(1)
                    .ok_or(ProtocolFailure::Overflow)?,
            },
        };
        // Publication consumes the old response. Reserve enough transport
        // space to acknowledge it and register the next response before any
        // timer or queue ownership changes.
        turn.protocol
            .epoch
            .checked_add(2)
            .ok_or(ProtocolFailure::Overflow)?;
        existing
            .map(|id| self.parked.requests[&id].cycle)
            .unwrap_or(0)
            .checked_add(1)
            .ok_or(ProtocolFailure::Overflow)?;
        self.parked
            .nonce
            .checked_add(if existing.is_some() { 1 } else { 2 })
            .ok_or(ProtocolFailure::Overflow)?;
        self.validate_membership(tid, child_wait)?;
        let lease = ParkedObservationLease {
            nonce: self
                .parked
                .nonce
                .checked_add(2)
                .ok_or(ProtocolFailure::Overflow)?,
        };
        let permit = SignalDeliveryPermit {
            task: identity,
            sequence: lease.nonce,
            site: Some(site),
        };
        self.parked
            .control
            .as_ref()
            .ok_or(ProtocolFailure::Identity)?
            .process
            .reserve_delivery(permit)
            .map_err(|_| ProtocolFailure::Identity)?;
        self.parked.permits.insert(tid, permit);
        if existing.is_none() {
            self.parked.nonce = continuation.nonce;
        }
        let membership = self.take_validated_membership(tid);
        let control = AlarmControl {
            continuation,
            request: RequestKey {
                dettid: tid,
                mm: origin.mm,
                epoch: turn.protocol.epoch,
            },
            site,
            lease,
            permit,
        };
        let cycle = existing
            .map(|id| self.parked.requests[&id].cycle)
            .unwrap_or(0);
        self.parked.requests.insert(
            continuation,
            OwnedRequest {
                id: continuation,
                request: turn.req,
                response: turn.resp.clone(),
                resources,
                origin,
                ready_read: turn.protocol.ready_read.clone(),
                membership: Some(membership),
                cycle,
                phase: ContinuationPhase::Observing(lease),
            },
        );
        self.parked.nonce = lease.nonce;
        let current = self
            .next_turns
            .get_mut(&tid)
            .expect("validated observation owner");
        current.protocol.epoch += 1; // checked before committing the permit
        current.protocol.owner = NextTurnOwner::Observation {
            wait: continuation,
            lease,
        };
        current.protocol.origin = None;
        current.protocol.ready_read = None;
        current.req = Ivar::new();
        current.resp = Ivar::new();
        self.runqueue_push_back(tid);
        // The parked wait leaves the scheduler to observe the signal: other
        // threads may have run since it parked, as at a grant
        // (`Scheduler::granted`).
        self.granted.insert(tid);
        turn.resp
            .put(SchedResponse::ObserveSignal(Box::new(control)));
        Ok(())
    }

    fn prepare_resume_ticket(
        &self,
        owned: &OwnedRequest,
        site: CallbackSignalSite,
    ) -> Result<ResumeTicket, ProtocolFailure> {
        let cycle = owned
            .cycle
            .checked_add(1)
            .ok_or(ProtocolFailure::Overflow)?;
        let epoch = self
            .next_turns
            .get(&owned.id.dettid)
            .ok_or(ProtocolFailure::Identity)?
            .protocol
            .epoch;
        Ok(ResumeTicket {
            continuation: owned.id,
            cycle,
            next_epoch: epoch.checked_add(1).ok_or(ProtocolFailure::Overflow)?,
            site,
            nonce: self
                .parked
                .nonce
                .checked_add(1)
                .ok_or(ProtocolFailure::Overflow)?,
        })
    }

    fn install_resume_ticket(&mut self, owned: &mut OwnedRequest, ticket: ResumeTicket) {
        self.parked.nonce = ticket.nonce;
        owned.cycle = ticket.cycle;
        owned.phase = ContinuationPhase::AwaitingResumeRegistration(ticket);
    }

    fn resume_ticket(
        &mut self,
        owned: &mut OwnedRequest,
        site: CallbackSignalSite,
    ) -> Result<ResumeTicket, ProtocolFailure> {
        let ticket = self.prepare_resume_ticket(owned, site)?;
        self.install_resume_ticket(owned, ticket);
        Ok(ticket)
    }

    fn finish_observation(
        &mut self,
        wait: ContinuationId,
        lease: ParkedObservationLease,
        site: CallbackSignalSite,
        finish: ObservationFinish,
    ) -> Result<FinishAck, ProtocolFailure> {
        let mut owned = self
            .parked
            .requests
            .remove(&wait)
            .ok_or(ProtocolFailure::Identity)?;
        // Taken whatever the outcome: only a caught interruption by exactly
        // this removal uses it.
        let observed = self.parked.observed_due_dequeues.remove(&wait.dettid);
        let result = (|| {
            if !matches!(owned.phase, ContinuationPhase::Observing(expected) if expected == lease)
                || owned.origin.control.site() != Some(site)
            {
                return Err(ProtocolFailure::Identity);
            }
            let turn = self
                .next_turns
                .get(&wait.dettid)
                .ok_or(ProtocolFailure::Identity)?;
            if turn.protocol.owner != (NextTurnOwner::Observation { wait, lease })
                || turn.req.is_full()
                || turn.resp.is_full()
                || !self.run_queue.contains_tid(wait.dettid)
            {
                return Err(ProtocolFailure::Phase);
            }
            match finish {
                ObservationFinish::ResumeSameWait => {
                    let permit = self
                        .parked
                        .permits
                        .remove(&wait.dettid)
                        .ok_or(ProtocolFailure::Identity)?;
                    self.parked
                        .control
                        .as_ref()
                        .ok_or(ProtocolFailure::Identity)?
                        .process
                        .release_delivery(permit)
                        .map_err(|_| ProtocolFailure::Identity)?;
                    self.resume_ticket(&mut owned, site)
                        .map(FinishAck::AwaitResume)
                }
                ObservationFinish::InterruptForCaught { selection, dequeue } => {
                    if selection.site != site {
                        return Err(ProtocolFailure::Identity);
                    }
                    // A `nanosleep` interrupted by the caught signal its own
                    // observation removed, a timer's publication or a
                    // guest-sent claimed copy: Linux ends the sleep when
                    // that copy was due (the timer's expiry, or the sender's
                    // committed time at its send), so the sleep's remaining
                    // time is taken from there, however late the finish
                    // (https://github.com/rrnewton/hermit/issues/4931). Without
                    // it the remaining time would be read at the copyout,
                    // which can be past the deadline and report no time
                    // left for an interrupted sleep.
                    if let ControlCapability::ParkedWait {
                        policy: ParkedWaitPolicy::NanosleepNoHandlerRestart { absolute_deadline },
                        ..
                    } = owned.origin.control
                        && let Some(observed) = observed
                        && observed.wait == wait
                        && observed.lease == lease
                        && dequeue == Some(observed.dequeue)
                        && observed.due < absolute_deadline
                    {
                        self.blocked
                            .sleep_interruptions
                            .insert(wait.dettid, observed.due);
                    }
                    let turn = self
                        .next_turns
                        .get_mut(&wait.dettid)
                        .ok_or(ProtocolFailure::Identity)?;
                    turn.protocol.epoch = turn
                        .protocol
                        .epoch
                        .checked_add(1)
                        .ok_or(ProtocolFailure::Overflow)?;
                    turn.protocol.owner = NextTurnOwner::ReturningCaught {
                        completed_wait: wait,
                    };
                    turn.protocol.origin = None;
                    turn.protocol.ready_read = None;
                    // This empty, queued gate protects the real remaining-time
                    // copyout, posthook and frame delivery. No synthetic turn.
                    Ok(FinishAck::Interrupted)
                }
                ObservationFinish::Terminate { selection } => {
                    if selection.site != site {
                        return Err(ProtocolFailure::Identity);
                    }
                    // Keep the existing execution gate until the driver's real
                    // signal exit performs ordinary logical retirement.
                    Ok(FinishAck::Terminate)
                }
            }
        })();
        if matches!(result, Ok(FinishAck::AwaitResume(_))) || result.is_err() {
            self.parked.requests.insert(wait, owned);
        }
        result
    }

    fn resume_request(
        &mut self,
        ticket: ResumeTicket,
        site: CallbackSignalSite,
        response: Ivar<SchedResponse>,
    ) -> Result<(), ProtocolFailure> {
        let mut owned = self
            .parked
            .requests
            .remove(&ticket.continuation)
            .ok_or(ProtocolFailure::Identity)?;
        let result = (|| {
            if !matches!(owned.phase, ContinuationPhase::AwaitingResumeRegistration(expected) if expected == ticket)
                || ticket.site != site
                || response.is_full()
            {
                return Err(ProtocolFailure::Identity);
            }
            self.real_timers.validate_site(
                *self
                    .thread_tree
                    .thread_to_leader
                    .get(&owned.id.dettid)
                    .ok_or(ProtocolFailure::Identity)?,
                owned.id.dettid,
                owned.origin.mm,
                site,
            )?;
            let tid = owned.id.dettid;
            let before = self.next_turns.get(&tid).ok_or(ProtocolFailure::Identity)?;
            if before.protocol.epoch.checked_add(1) != Some(ticket.next_epoch) {
                return Err(ProtocolFailure::Identity);
            }
            let owner = NextTurnOwner::Ordinary;
            let membership = owned.membership.take().ok_or(ProtocolFailure::Phase)?;
            match membership {
                SavedMembership::Queued(entry) => {
                    let priority = self.get_priority(tid);
                    self.run_queue.suspend(tid, priority);
                    self.run_queue.restore(entry, priority);
                }
                SavedMembership::ChildWait { parent, spec } => {
                    if self.blocked.child_waiters.contains_key(&tid)
                        || self.blocked.timed_waiters.thread_deadline(tid).is_some()
                        || !self.run_queue.contains_tid(tid)
                    {
                        return Err(ProtocolFailure::Phase);
                    }
                    // Nested signal hooks can publish an exit, consume a child,
                    // or change group/owner matching while this waiter is an
                    // observation gate. Recheck the full selector before
                    // blocking again; that gate already supplies its wakeup.
                    if self.ready_child_wait(parent, spec).is_none()
                        && self.has_child_wait_target(parent, spec)
                    {
                        self.run_queue.remove_tid(tid);
                        self.blocked.child_waiters.insert(tid, (parent, spec));
                    }
                }
            }
            owned.origin.rpc = RpcOrigin::ResumeParkedRequest {
                continuation: owned.id,
                cycle: ticket.cycle,
            };
            let turn = self
                .next_turns
                .get_mut(&tid)
                .ok_or(ProtocolFailure::Identity)?;
            // Registration replaces only this response transport. Preserve the
            // daemon's ready-retry witness with the exact new transport/epoch.
            if let Some(witness) = owned.ready_read.as_mut() {
                witness.response = response.clone();
                witness.origin = owned.origin;
                witness.epoch = ticket.next_epoch;
            }
            turn.protocol.epoch = ticket.next_epoch;
            turn.protocol.origin = Some(owned.origin);
            turn.protocol.ready_read = owned.ready_read.clone();
            turn.protocol.owner = owner;
            turn.req = owned.request.clone();
            turn.resp = response.clone();
            owned.response = response;
            owned.phase = ContinuationPhase::Waiting;
            Ok(())
        })();
        self.parked.requests.insert(owned.id, owned);
        result
    }

    /// Called only by the daemon before tentative selection. An RPC may wake
    /// this boundary but never changes runqueue membership itself.
    pub(super) fn drain_control_intents(&mut self) {
        while let Some(intent) = self.parked.intents.pop_front() {
            let (tid, error) = match intent {
                ControlIntent::Finish {
                    wait,
                    lease,
                    site,
                    finish,
                    ack,
                } => {
                    let result = self.finish_observation(wait, lease, site, finish);
                    let error = result.as_ref().err().copied();
                    ack.put(result);
                    (wait.dettid, error)
                }
                ControlIntent::Resume {
                    ticket,
                    site,
                    response,
                } => (
                    ticket.continuation.dettid,
                    self.resume_request(ticket, site, response).err(),
                ),
            };
            if let Some(error) = error {
                self.fail_parked(tid, error);
                break;
            }
        }
        if self.parked.wake.is_full() {
            self.parked.wake = Ivar::new();
        }
    }

    pub(super) fn retire_parked_requests(&mut self, tid: DetTid) {
        // Cancellation is an ordinary lifecycle event. The runtime owns the
        // in-flight callback and consumes its permit before on_exit_thread.
        // A waiting operation with no selected effect can retire immediately.
        if !self.parked.permits.contains_key(&tid) {
            self.parked.requests.retain(|id, _| id.dettid != tid);
        }
        self.parked.wake.try_put(());
    }

    pub(super) fn clear_ready_polled_read(&mut self, tid: DetTid) {
        if let Some(turn) = self.next_turns.get_mut(&tid) {
            turn.protocol.ready_read = None;
        }
    }

    pub(super) fn settle_parked_grant(&mut self, tid: DetTid) {
        let Some(turn) = self.next_turns.get(&tid) else {
            return;
        };
        let req = turn.req.clone();
        self.parked.requests.retain(|_, owned| owned.request != req);
    }

    /// A real cross-task notification replaces a child-wait request with the
    /// legacy WaitidSignals grant. Its original capability cannot describe
    /// that replacement, and an ignored observation may have retained an owned
    /// request for the old transport. Retire only that exact waiting ownership.
    pub(super) fn retire_child_wait_signal_request(
        &mut self,
        tid: DetTid,
    ) -> Result<(), ProtocolFailure> {
        let Some(turn) = self.next_turns.get(&tid) else {
            return Ok(());
        };
        let Some(origin) = turn.protocol.origin else {
            return Ok(());
        };
        if !matches!(origin.control, ControlCapability::ChildWait { .. }) {
            return Ok(());
        }
        if turn.protocol.owner != NextTurnOwner::Ordinary
            || self.parked.permits.contains_key(&tid)
            || turn.resp.is_full()
        {
            return Err(ProtocolFailure::Phase);
        }
        let resources = turn
            .req
            .try_read()
            .ok_or(ProtocolFailure::Phase)?
            .map_err(|_| ProtocolFailure::Phase)?;
        let spec = self.validate_child_wait_resources(tid, &resources)?;
        if let Some(admission) = self.pending_run_queue_admissions.get(&tid) {
            // Signal notifications drain before queued admissions. A genuine
            // child wake can therefore be between its blocked and queued
            // states here; force_unblock_thread consumes this pending entry.
            if !matches!(admission, super::AdmitIntent::Fixed(super::AdmitSide::Back))
                || self.blocked.child_waiters.contains_key(&tid)
                || self.blocked.timed_waiters.thread_deadline(tid).is_some()
                || self.run_queue.contains_tid(tid)
            {
                return Err(ProtocolFailure::Phase);
            }
        } else {
            self.validate_membership(tid, Some(spec))?;
        }
        for owned in self
            .parked
            .requests
            .values()
            .filter(|owned| owned.request == turn.req)
        {
            if !matches!(owned.phase, ContinuationPhase::Waiting)
                || owned.response != turn.resp
                || owned.origin != origin
            {
                return Err(ProtocolFailure::Identity);
            }
        }
        self.settle_parked_grant(tid);
        let turn = self
            .next_turns
            .get_mut(&tid)
            .expect("validated child-wait owner");
        turn.protocol
            .origin
            .as_mut()
            .expect("validated child-wait origin")
            .control = ControlCapability::None;
        Ok(())
    }

    /// The scheduler is about to replace `tid`'s filed request with one it
    /// substitutes: a signal wake (`force_unblock_thread_at`), a signal batch
    /// merged into such a wake, a pause answered by a due SIGALRM, or a
    /// change point's empty request. The substitute ends the logical
    /// operation the old request stood for: the thread's next grant answers
    /// it, the parked call returns that answer (`capable_resource_request`
    /// returns on any grant), and a restarted or retried call files a new
    /// request with new ownership. Nothing reads the old ownership after the
    /// replacement:
    /// - an observation of the substitute is refused by the capability's
    ///   resource checks (`begin_alarm_observation`);
    /// - finish and resume intents need an Observing or
    ///   AwaitingResumeRegistration phase, which hold a permit or an empty
    ///   request, never the request being replaced;
    /// - only exec (`complete_signal_exec`) and the grant read it, and the
    ///   grant settles only ownership of the request it answers.
    ///
    /// So retire the exact waiting ownership of the old request, as
    /// `retire_child_wait_signal_request` does for a child wait, rather than
    /// rebinding it to a transport that no longer describes it, and drop the
    /// parked capability, which cannot describe the substitute either.
    /// Without this the grant left the ownership behind, and only the
    /// thread's next signal-boundary receipt removed it. reverie-kvm skips
    /// an empty boundary and sends no receipt there, so a later exec was
    /// refused.
    ///
    /// Ownership of the replaced request must be a plain waiting one: owner
    /// Ordinary, no permit, the response not yet answered, and the entry's
    /// phase, response and origin those of the turn. Anything else is a
    /// protocol failure, never silently retired. A request with no parked
    /// capability (every request on a backend without process signal
    /// control) is left untouched.
    pub(crate) fn retire_replaced_parked_request(
        &mut self,
        tid: DetTid,
    ) -> Result<(), ProtocolFailure> {
        let Some(turn) = self.next_turns.get(&tid) else {
            return Ok(());
        };
        let Some(origin) = turn.protocol.origin else {
            return Ok(());
        };
        if !matches!(
            origin.control,
            ControlCapability::ParkedWait { .. }
                | ControlCapability::PolledRead { .. }
                | ControlCapability::ChildWait { .. }
        ) {
            return Ok(());
        }
        let mut owned = self
            .parked
            .requests
            .values()
            .filter(|owned| owned.request == turn.req)
            .peekable();
        let retires = owned.peek().is_some();
        if retires
            && (turn.protocol.owner != NextTurnOwner::Ordinary
                || self.parked.permits.contains_key(&tid)
                || turn.resp.is_full())
        {
            return Err(ProtocolFailure::Phase);
        }
        for owned in owned {
            if !matches!(owned.phase, ContinuationPhase::Waiting)
                || owned.response != turn.resp
                || owned.origin != origin
            {
                return Err(ProtocolFailure::Identity);
            }
        }
        self.settle_parked_grant(tid);
        if retires {
            // At DEBUG, as the INFO stream is compared between runs and
            // backends, and only this backend's control owns parked
            // requests. KVM refuses an exec by any thread but the leader,
            // and a thread's exit retires what it owns, so an exec can
            // witness a stale ownership only on the leader; a test reads this
            // record to witness it on any thread
            // (`run_kvm_a_signal_ending_a_resumed_parked_read_retires_its_ownership`).
            tracing::debug!(
                "[dtid {}] retired the waiting parked ownership of the request a substitute replaced",
                tid
            );
        }
        let turn = self
            .next_turns
            .get_mut(&tid)
            .expect("checked request owner");
        turn.protocol
            .origin
            .as_mut()
            .expect("checked request origin")
            .control = ControlCapability::None;
        Ok(())
    }

    /// Normal polling replaces a request without completing its logical
    /// operation. Match the exact request, so a hook on the same task cannot
    /// change the suspended outer wait's ownership or resources.
    pub(super) fn rebind_parked_request(
        &mut self,
        tid: DetTid,
        previous: &Ivar<SchedRequest>,
        replacement: &Ivar<SchedRequest>,
        original: &Resources,
        resources: &Resources,
    ) {
        let turn = self
            .next_turns
            .get_mut(&tid)
            .expect("promoted request owner");
        let witness = turn.protocol.origin.and_then(|origin| {
            (matches!(origin.control, ControlCapability::PolledRead { .. })
                && matches!(
                    origin.rpc,
                    RpcOrigin::DirectRequestResources | RpcOrigin::ResumeParkedRequest { .. }
                )
                && original.poll_attempt > 0
                && original.resources.len() == 1
                && original.resources.get(&ResourceID::InternalIOPolling) == Some(&Permission::W)
                && matches!(previous.try_read(), Some(Ok(ref prior)) if prior == original)
                && turn.req == *replacement
                && turn.resp.is_empty())
            .then(|| ReadyPolledRead {
                request: replacement.clone(),
                response: turn.resp.clone(),
                origin,
                epoch: turn.protocol.epoch,
                original: original.clone(),
            })
        });
        turn.protocol.ready_read = witness.clone();
        for owned in self.parked.requests.values_mut() {
            if owned.request == *previous {
                owned.request = replacement.clone();
                owned.resources = resources.clone();
                owned.ready_read = witness.clone();
            }
        }
    }
}

/// How a test corrupts the waiting ownership of a thread's current request,
/// to reach each refusal of `retire_replaced_parked_request`.
#[cfg(test)]
#[derive(Clone, Copy, Debug)]
pub(crate) enum OwnedRequestCorruption {
    /// The entry is no longer in the Waiting phase.
    NotWaiting,
    /// The entry names another response transport than the turn's.
    ForeignResponse,
    /// The entry names another origin than the turn's.
    ForeignOrigin,
}

#[cfg(test)]
impl Scheduler {
    /// Corrupts the ownership of `tid`'s current request as `how` says.
    pub(crate) fn corrupt_owned_request_for_test(
        &mut self,
        tid: DetTid,
        how: OwnedRequestCorruption,
    ) {
        let request = self.next_turns[&tid].req.clone();
        let owned = self
            .parked
            .requests
            .values_mut()
            .find(|owned| owned.request == request)
            .expect("ownership of the current request");
        match how {
            OwnedRequestCorruption::NotWaiting => {
                owned.phase =
                    ContinuationPhase::Observing(ParkedObservationLease { nonce: u64::MAX });
            }
            OwnedRequestCorruption::ForeignResponse => owned.response = Ivar::new(),
            OwnedRequestCorruption::ForeignOrigin => {
                owned.origin.mm = MmId::initial(DetTid::from_raw(999_999));
            }
        }
    }

    /// Gives `tid`'s current request a waiting parked ownership again, with a
    /// PolledRead capability at `site`, so that the next substitution of that
    /// request (a merge in place, say) has live ownership to retire.
    pub(crate) fn own_current_request_for_test(&mut self, tid: DetTid, site: CallbackSignalSite) {
        let nonce = self.parked.nonce + 1;
        self.parked.nonce = nonce;
        let turn = self.next_turns.get_mut(&tid).expect("registered thread");
        let origin = turn.protocol.origin.as_mut().expect("filed request origin");
        origin.control = ControlCapability::PolledRead { site };
        let origin = *origin;
        let resources = turn
            .req
            .try_read()
            .expect("filed request")
            .expect("ordinary request");
        let id = ContinuationId { dettid: tid, nonce };
        let owned = OwnedRequest {
            id,
            request: turn.req.clone(),
            response: turn.resp.clone(),
            resources,
            origin,
            ready_read: None,
            membership: None,
            cycle: 0,
            phase: ContinuationPhase::Waiting,
        };
        self.parked.requests.insert(id, owned);
    }
}
