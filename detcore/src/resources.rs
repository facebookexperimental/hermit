/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Modeling resource types on which guest programs have side effects.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::fmt;
use std::hash::BuildHasherDefault;
use std::hash::DefaultHasher;
use std::path::PathBuf;

use reverie::Errno;
use reverie::syscalls::Syscall;
use serde::Deserialize;
use serde::Serialize;

use crate::types::ChildWaitSpec;
use crate::types::DetInode;
use crate::types::DetPid;
use crate::types::DetTid;
use crate::types::LogicalTime;
use crate::types::MmId;
use crate::types::RcbTimeMultiplier;
use crate::types::SigWrapper;

/// Identifies the strong one-turn yield issued before a task with a loopback peer performs
/// a zero-timeout poll, on a backend whose loopback pollers yield to their peers
/// (`BackendCapabilities::loopback_pollers_yield_to_peers`; today only SaBRe). The scheduler
/// keeps such a yield's one-turn exclusion even under chaos (`Scheduler::requeue_after`). The
/// log comparison counts these turns like any other.
pub(crate) const LOOPBACK_POLL_YIELD_FYI: &str = "sabre-loopback-poll-zero-timeout";

/// Identifies an emulated `pause` request (`SleepUntil(INDEFINITE)`), which a SIGALRM
/// ledger entry ends (`scheduler::sigalrm`), as does a cross-task signal that interrupts it
/// (`scheduler::sleep_signal`). A `nanosleep` whose deadline saturates files the same
/// resource, and is not a pause.
pub(crate) const PAUSE_FYI: &str = "pause";

/// Identifies an emulated `nanosleep` or `clock_nanosleep` request (`SleepUntil(deadline)`),
/// which a cross-task signal that interrupts it ends before its deadline
/// (`scheduler::sleep_signal`).
pub(crate) const NANOSLEEP_FYI: &str = "nanosleep";

/// Identifies the parked `rt_sigsuspend` of the in-guest delivery gate
/// (`SleepUntil(INDEFINITE)`; A5 step 3c.1d, design D39): the scheduler ends
/// it as it ends a `pause` (`scheduler::sleep_signal`), for a signal its
/// temporary mask, which the request publishes (`blocked_signal_mask`), lets
/// in. Phase 1's SIGALRM ledger never sees it: phase 1 refuses
/// `rt_sigsuspend` in a process that handles SIGALRM.
pub(crate) const RT_SIGSUSPEND_FYI: &str = "rt_sigsuspend";

/// The SIGALRM action read in the owner turn of an emulated in-guest sleep.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum SigalrmSleepDisposition {
    Default,
    Ignored,
    Handled,
}

/// Signal state attached to one exact emulated sleep, never a global cache:
/// the guest's actions and mask as its own owner turn read them
/// (`Detcore::in_guest_sleep_sigalrm_snapshot`). SIGALRM's are kept apart
/// for its virtual alarm; the sets hold every signal a scheduler send can
/// reach the sleep with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct InGuestSleepSigalrm {
    pub disposition: SigalrmSleepDisposition,
    pub blocked: bool,
    /// The guest's signal mask.
    pub mask: u64,
    /// The signals whose action is `SIG_IGN`.
    pub ignored: u64,
    /// The signals whose action is a handler.
    pub caught: u64,
}

impl InGuestSleepSigalrm {
    /// The snapshot for the guest's `mask` and the signals it ignores and
    /// catches, with SIGALRM's disposition and blocked bit taken from them.
    pub(crate) fn from_actions(mask: u64, ignored: u64, caught: u64) -> Self {
        let alarm = crate::syscalls::kernel_sigset_bit(libc::SIGALRM);
        let disposition = if caught & alarm != 0 {
            SigalrmSleepDisposition::Handled
        } else if ignored & alarm != 0 {
            SigalrmSleepDisposition::Ignored
        } else {
            SigalrmSleepDisposition::Default
        };
        Self {
            disposition,
            blocked: mask & alarm != 0,
            mask,
            ignored,
            caught,
        }
    }

    pub(crate) fn ends_process(self) -> bool {
        self.disposition == SigalrmSleepDisposition::Default && !self.blocked
    }

    /// Whether a `signal` the scheduler sends while the sleep waits leaves it
    /// asleep, as Linux leaves a `pause` or `nanosleep` for it: blocked, it
    /// stays pending and wakes nothing (`complete_signal` wakes only a task
    /// that `wants_signal`, kernel/signal.c:946-948 at v7.1.3); unblocked and
    /// ignored, `SIG_IGN` or `SIG_DFL` for SIGCHLD, SIGURG, SIGWINCH or
    /// SIGCONT, it is discarded as it is sent (`prepare_signal` returns
    /// `!sig_ignored`, :935; `sig_handler_ignored`, :77-82; `sig_ignored`,
    /// :106-125). Only a caught signal ends the sleep with EINTR; one whose
    /// default action ends or stops the process is left to those paths.
    pub(crate) fn send_leaves_asleep(self, signal: i32) -> bool {
        let bit = crate::syscalls::kernel_sigset_bit(signal);
        (self.mask | crate::syscalls::ignored_at_generation(self.ignored, self.caught)) & bit != 0
    }
}

// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(PR-1151)
/// An exact slowdown-factor transition recorded at a scheduler commit boundary.
#[derive(PartialEq, Debug, Eq, Clone, Copy, Serialize, Deserialize, Hash)]
pub struct ChaosEpochTransition {
    /// Per-thread absolute logical time at which the new epoch begins.
    pub logical_time: LogicalTime,
    /// Deterministic epoch number.
    pub epoch: u64,
    /// Exact fixed-point factor used for virtual-time progression.
    pub factor: RcbTimeMultiplier,
}

/// Where a chaos timeslice with `--chaos-instruction-offset` ends (defined
/// beside the schedule events, which record it too).
pub use detcore_model::schedule::InstructionOffset;

/// Identity of one syscall executing outside Hermit's serialized guest turns.
#[derive(
    PartialEq,
    Debug,
    Eq,
    Clone,
    Copy,
    Serialize,
    Deserialize,
    Hash,
    PartialOrd,
    Ord
)]
pub struct ExternalOpId {
    /// Thread that started the operation.
    pub tid: DetTid,
    /// Per-thread syscall sequence number.
    pub sequence: u64,
}

impl ExternalOpId {
    /// Construct an external operation identity.
    pub const fn new(tid: DetTid, sequence: u64) -> Self {
        Self { tid, sequence }
    }
}

/*
NOTE [Blocking Syscalls via Internal Polling]
---------------------------------------------

A system like hermit which sequentializes execution must have the ability to detect
blocking operations, so as not to deadlock the system. (This remains true irrespective of
whether sequentialization is relaxed to admit some parallelism.)

One option is for hermit to *precisely* model everything that may cause a syscall to
block, and run the syscall only when it is certain that it can complete.  This is the
approach with the precise implementation of futexes, for example, but it is tricky in
general and requires hermit recapitulate a lot of the logic in the Linux kernel.

Hence the need for this quick-and-dirty alternative of polling for internal blocking
operations. The idea is that many potentially-blocking syscalls have the option to be run
in a non-blocking fashion. This concept is captured by the `NonBlockableSyscall` trait.

The way the polling strategy works is that the handler inside the guest converts the
syscall to its nonblocking form (or ensures it runs nonblocking via file descriptor
configuration).  The handler executes the syscall in a loop, while increasing the
`poll_attempt` to make it visible to the scheduler that these are retries of a [logically]
blocking operation, rather than new operations.

The scheduler can then interleave these polling operations into the deterministic
linearization of all guest side effects, just like any other operations.  However, it is a
good idea to have some form of "backoff" when polling, because this strategy can
asymptotically increase the total number of syscalls performed. For example, there are a
large number of threads polling, and one thread productively running, we don't want to
poll every thread once for every step of productive work. Conversely, we want to guarantee
that no poller is starved indefinitely, because that could lead to live lock in the
presence of any kind of "busy waiting".

Determinism And linearization assumptions
-----------------------------------------

Why is this strategy deterministic?  How can we guarantee that on two separate executions,
the same syscall `S` will retry exactly `N` times at times `T_1 ... T_n`?

The assumption we make here is that all syscalls, even across multiple cores, act as
atomic operations on the kernel state --- from the guest's perspective.  That is, halfway
through executing a guest, we can describe the prior history of system as the linear
series of syscalls committed to the kernel. Does this actually hold for Linux?  It doesn't
seem to be documented anywhere, and Linux doesn't have anything like a formal semantics.
For most syscalls we treat their man pages as the spec, and they don't answer questions
like this.

If we execute a guest entirely on one core, then only a weaker form of the assumption
needs to hold.

The upshot is, because we make this "linearizability of syscalls" assumption, each polling
attempt for a given syscall is assumed to deterministically succeed or fail based on the
history of syscalls that committed before it.

The troublesome race
--------------------

One may wonder why not simply implement polling by *letting* the operation block,
backgrounding the thread, and then checking in at each polling point to see if the
operation has completed *without* incurring a user/kernel context switch and executing the
syscall again. This would indeed be great, but it would require an oracle that can answer
the question: "has thread X unblocked yet"?

### A non-solution dead-end:

We can recapture control flow immediately after any blocking syscall (in the handler), but
that "posthook" won't run until (1) the syscall unblocks, and (2) the OS gets around to
actually scheduling the thread.  Thus, inside the scheduler, we are racing with threads
like this that are unblocked and in the process of attempting to report for duty.  Such
threads can signal their readiness by tweaking the scheduler data structures, but those
updates arrive completely asynchronously.  For example, if a syscall unblocks on scheduler
turn 100 in one run, how can we know it won't arrive late at turn 101 on the next run?  We
can't determinize the point that the formerly-blocked thread rejoins the scheduler pool.
Not unless we do some huge (realtime) wait at each scheduler turn to ensure the OS has had
a chance to run any recently-unblocked threads!

### Future work: efficient oracle

This nondeterministic-rejoining-the-pool strategy is exactly what we do for *externally*
blocked syscalls.  But for internally-blocked ones that we want to determinize, then we
would need a more efficient "has-unblocked?" oracle.  For example, if we had a kernel
module exposing a safe predicate function that reveals this information to userspace. It's
possible that the /proc file system exposes enough information to synchronously poll a
threads status.

But solving this may be extremely difficult, or impossible.  If the syscall that ran
before us unblocked a thread, how long does that status update take to propogate through
the kernel itself?  If one futex wake syscall unblocks 1000 other threads, their status
would have to atomically change immediately by the time the futex wake returns to the
guest, or at least by the start of the next syscall (or oracle call).

This atomicity property seems hard to guarantee for the OS. Instead, the current polling
strategy that uses nonblocking syscalls is much more localized.  It doesn't treat the
kernel state as monolithic and require atomic updates from the guest perspective, but
rather it only requires atomic treatment of whatever state is relevant to syscalls
operating on that individual resource (futex, file descriptor etc) --- a much less
stringent requirement.

*/

/// Identify a resource which is subject to side effects by actions
/// (system calls) taken by the detcore guest.  Some actions may affect multiple resources.
///
/// Some resources may be entangled or aliased, as when address spaces share pages.
///
/// Resource requests may also be asking simply for permission to proceed, as with exit or
/// sleep.
#[derive(PartialEq, Debug, Eq, Clone, Serialize, Deserialize, Hash)]
pub enum ResourceID {
    /// File contents identified by inode.
    FileContents(DetInode),

    /// File and directory Metadata.  These correspond to inodes, because hardlinks to the same file
    /// still share metadata such as modtimes and permissions.
    FileMetadata(DetInode),

    /// Directory contents (entries) identified by inode.
    DirectoryContents(DetInode),

    /// Memory address space identified by process id.  Note that these may be
    /// connected/aliased via shared memory. TODO(T78055411)
    ///
    /// This resource is not typically released/returned, and rather is associated with
    /// the thread on each time slice it runs for the lifetime of the thread.  (However,
    /// it is in principle possible to support unmapping shared mappings that would
    /// dynamically *decrease* the conflicts for scheduling a given thread/process.)
    MemAddrSpace(DetPid),

    /// Permission to change the single resource at this path (file, directory, pipe etc), via
    /// renaming, unlinking etc.  Holding this resource does not grant permission to change the
    /// contents.  Read permission on the path is required just for resolving the path to inode
    /// mapping, but the global method `resolve_path` can be used to abstract this.
    Path(PathBuf),

    /// NB: unstable:
    ///
    /// Transitive permission to all paths underneath a given directory, i.e., all paths that share
    /// this path as a prefix.
    PathsTransitive(PathBuf),

    /// Permission to a device, which behaves like a predefined "inode".
    Device(Device),

    /// Wait for go-ahead to Exit or ExitGroup.  True indicates "group".
    /// Does not need to be released/returned once granted.
    Exit {
        /// Whether this is `exit_group` rather than `exit`.
        group: bool,
        /// Process whose lifecycle state is affected.
        process: DetPid,
        /// Address space used by clear-child-tid futex wakeups.
        mm: MmId,
    },

    /// A thread checks in with the scheduler before it continues executing after cloning
    /// a child thread.  This allows it to be prioritized correctly vis-a-vis its child
    /// thread.
    ParentContinue { parent: DetTid, child: DetTid },

    /// Wait for permission to wake up. This is parameterized by an *absolute* time
    /// (i.e. global time).
    SleepUntil(LogicalTime),

    /// A guest-internal internal IO op which is guaranteed to be nonblocking,
    /// i.e. converted into a polling strategy.
    InternalIOPolling,

    /// An internal event that is only used when implementing context switches under tracereplay.
    /// It should not bump global time.
    TraceReplay,

    /// A guest is blocking on a futex wait, which means it's out of the runqueue.
    FutexWait,

    /// Permission to perform blocking IO with an endpoint outside the deterministic container.
    /// In general these should be recorded if strict reproducibility is to be achieved.
    BlockingExternalIO(ExternalOpId),

    // TODO-HUMAN-REVIEW(PR-868): Review the vfork registration scheduler token.
    /// A `CLONE_VFORK` parent entering the kernel. The scheduler must not admit
    /// another guest turn until the child has registered or the clone has failed.
    BlockingVfork(ExternalOpId),

    // TODO-HUMAN-REVIEW(PR-1152): Review failed deferred-vfork cancellation.
    /// A clone operation governed by [`ResourceID::BlockingVfork`] failed before a child could
    /// register. This is a continuation outcome rather than a new blocking operation: it lets the
    /// scheduler cancel the pending vfork barrier, re-admit the parent, and preserve the original
    /// injected syscall error.
    VforkFailed(ExternalOpId),

    /// Permission to CONTINUE execution after returning from a potentially-blocking
    /// operation that reaches outside the container.
    BlockedExternalContinue(ExternalOpId),

    /// Permission to continue beyond a priority change point. Used for chaotic
    /// scheduling. Could also be considered less of a resource and more of a
    /// "request" to the scheduler to alter priority of the requesting thread.
    /// The contained value should be a random u64 from the deterministic PRNG.
    /// No guarantees are made about how it will be used.
    ///
    /// Also includes the local time at which the guest observed the preemption point.
    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(PR-1151)
    PriorityChangePoint(u64, LogicalTime, u64, Vec<ChaosEpochTransition>),

    /// Park until an exact or any-child process wait has a logical exit to reap.
    WaitChild {
        /// The process issuing the wait.
        parent: DetPid,
        /// Child population selected by the syscall.
        spec: ChildWaitSpec,
    },

    /// Park until a backend reports that a logically exited child is physically waitable.
    WaitPhysicalChild(DetPid),

    /// A physical signal has been received by the thread, request to continue delivering it and
    /// invoking the signal handler as the next thing to run.
    InboundSignal(SigWrapper),

    /// A scheduler notification that one or more guest-generated signals are
    /// physically pending. An unmarked request wakes waitid polling; a request
    /// carrying `signal_interrupt_errno` wakes internal IO polling. Kept as one
    /// resource because scheduler requests currently admit one resource only.
    WaitidSignals(Vec<SigWrapper>),

    /// Relinquish the current scheduler turn without changing the thread's
    /// persistent priority.
    SchedYield,

    /// A guest thread checking in with the scheduler at a happens-before anchor
    /// point, carrying the thread's running syscall count. The scheduler
    /// consults the configured `HappensBeforeProgram`: it fires any anchors this
    /// checkpoint reaches, and parks the thread (removing it from the run queue)
    /// when the checkpoint is the AFTER endpoint of a Hard edge whose BEFORE
    /// endpoint has not yet fired. The contained value is the post-increment
    /// syscall count observed by the guest.
    HappensBeforeCheckpoint(u64),

    /// A happens-before checkpoint at a syscall that is the `nth` occurrence of
    /// one or more syscall-occurrence anchors on this thread (a named syscall,
    /// optionally on one file descriptor, counted by the guest per thread).
    /// Carries the post-increment syscall count, so count anchors at the same
    /// syscall are evaluated too, and the names of the anchors reached. The
    /// scheduler fires those that resolve to this thread.
    HappensBeforeSyscallCheckpoint {
        /// The post-increment syscall count observed by the guest.
        count: u64,
        /// The syscall-occurrence anchors this syscall is the `nth` occurrence
        /// of, in name order.
        anchors: Vec<String>,
    },

    /// A syscall entry that reached posthook happens-before anchors returned an
    /// internal restart code, so whether it completes is decided by the kernel
    /// after Hermit's checkpoint. The scheduler refuses the run
    /// (`HERMIT_HB_POSTHOOK_INTERRUPTED`) and fires nothing
    /// (<https://github.com/rrnewton/hermit/issues/3929>).
    HappensBeforePosthookInterrupted {
        /// The post-increment syscall count observed by the guest.
        count: u64,
        /// The posthook anchors the entry reached, in name order.
        anchors: Vec<String>,
        /// The restart code, by name.
        code: String,
    },

    /// A real `rt_sigsuspend` executing outside the runnable set while the kernel
    /// atomically installs its temporary signal mask. Unlike arbitrary external
    /// IO, this operation cannot complete without a signal.
    BlockingRtSigsuspend(ExternalOpId),

    /// A one-shot SIGALRM consumed while its single-threaded in-guest target
    /// was parked at a qualified emulated sleep. This authorizes only the
    /// original sleep's typed fatal response, not a generic physical signal.
    InGuestFatalAlarm,
}

impl ResourceID {
    /// Whether a granted request for this resource makes its thread's call a
    /// kernel-run blocking call: the call runs outside the schedule, in the
    /// kernel, where it may sleep for as long as the kernel decides, while
    /// the scheduler commits other threads' turns. The thread rejoins with a
    /// [`ResourceID::BlockedExternalContinue`] request (a failed vfork with
    /// [`ResourceID::VforkFailed`]), filed at a moment host timing chooses.
    /// So, in committed state, the call is running from the grant of this
    /// resource until the grant of that request.
    ///
    /// This is the published list of kernel-run blocking calls of the A5
    /// signal-delivery design (dev-hermit
    /// `ai_docs/2026-10-16-a5-signal-delivery-design.md`, 16.11). Step 3c.1
    /// refuses by name a caught or default-fatal signal that a committed send
    /// makes pending for a thread in one of them, because the in-guest
    /// runtime's mask keeps the signal pending where Linux would interrupt
    /// the call. The request names the call: its `fyi` is the syscall's name,
    /// or `clone_vfork`.
    ///
    /// That reason holds for a call that sleeps under the thread's own mask.
    /// Three forms instead hand the kernel the guest's temporary mask
    /// (`Resources::blocked_signal_mask`): `rt_sigsuspend` as
    /// `BlockingRtSigsuspend`, `rt_sigsuspend` with a signal already pending
    /// as `BlockingExternalIO`, and a masked `pselect6` with `nfds` above 64.
    /// The kernel installs that mask for the call, so a caught signal it
    /// unblocks interrupts the call and is delivered on the return into
    /// runtime code. That is the temporary-mask problem of 16.11 (step 3c.w),
    /// not a signal kept pending.
    ///
    /// A call that may block inside its own turn is not one. The scheduler
    /// commits no other turn until that thread files its next request, so no
    /// committed send and no expiry can make a signal pending for it
    /// meanwhile.
    ///
    /// Which calls file these requests is decided by their handlers, from
    /// Detcore's descriptor model and configuration. The list applies to a
    /// sequentialized `hermit run`, the configuration in which the in-guest
    /// backends run (record and replay run on ptrace). Without sequentialized
    /// threads, `resource_request` sends no request to the scheduler, so
    /// nothing is granted in the background and there is no committed state
    /// to key on. In a sequentialized `hermit run` they are:
    /// - `rt_sigsuspend`, always, except on a backend whose `rt_sigsuspend`
    ///   never sleeps (`rt_sigsuspend_never_sleeps`, KVM);
    /// - `vfork`, and `clone` or `clone3` with `CLONE_VFORK` (the in-guest
    ///   runtime refuses those two before they run);
    /// - `read` and `readv` of an inherited external input;
    /// - `read`, `recvfrom`, `recvmsg`, `recvmmsg`, `sendto`, `sendmsg`,
    ///   `sendmmsg`, `connect`, `accept` and `accept4` on a descriptor that is
    ///   blocking both logically and physically, or that Detcore cannot
    ///   classify (`execute_nonblockable_fd_syscall`). Detcore makes the
    ///   sockets, pipes and eventfds it creates physically nonblocking, and
    ///   its timerfds while time is virtual, so these are, for example,
    ///   inotify and signalfd descriptors and sockets Detcore did not create;
    /// - `select` and `pselect6` with `nfds` above 64 and a timeout that is
    ///   not zero (a zero timeout runs in the turn first);
    /// - `futex` under `--debug-futex-mode=external`. (A `restart_syscall`
    ///   never resumes such a wait: Detcore keeps a futex restart record only
    ///   in the precise and polling modes, which external mode returns
    ///   before.)
    ///
    /// The scheduler grants exactly these resources in its background arm
    /// (`Scheduler::block_for_one_resource_with`, which asserts it). The work-span
    /// report also counts the continuation (`BlockedExternalContinue`) as a
    /// wait outside the schedule, though the kernel call has returned by then.
    ///
    /// `write`, `writev` and `readv` on a physically blocking descriptor
    /// (for `readv`, one that is not an inherited input), `preadv2` and
    /// `pwritev2` at offset -1 on a stream, and a masked
    /// `epoll_pwait` or `epoll_pwait2` on a backend without
    /// `supports_blocked_wait_signal_interruption`, run in the turn instead.
    ///
    /// Exhaustive, so that a new variant has to be classified.
    pub(crate) fn is_kernel_run_blocking(&self) -> bool {
        match self {
            ResourceID::BlockingExternalIO(_)
            | ResourceID::BlockingVfork(_)
            | ResourceID::BlockingRtSigsuspend(_) => true,
            ResourceID::FileContents(_)
            | ResourceID::FileMetadata(_)
            | ResourceID::DirectoryContents(_)
            | ResourceID::MemAddrSpace(_)
            | ResourceID::Path(_)
            | ResourceID::PathsTransitive(_)
            | ResourceID::Device(_)
            | ResourceID::Exit { .. }
            | ResourceID::ParentContinue { .. }
            | ResourceID::SleepUntil(_)
            | ResourceID::InternalIOPolling
            | ResourceID::TraceReplay
            | ResourceID::FutexWait
            | ResourceID::VforkFailed(_)
            | ResourceID::BlockedExternalContinue(_)
            | ResourceID::PriorityChangePoint(..)
            | ResourceID::WaitChild { .. }
            | ResourceID::WaitPhysicalChild(_)
            | ResourceID::InboundSignal(_)
            | ResourceID::WaitidSignals(_)
            | ResourceID::SchedYield
            | ResourceID::HappensBeforeCheckpoint(_)
            | ResourceID::HappensBeforeSyscallCheckpoint { .. }
            | ResourceID::HappensBeforePosthookInterrupted { .. }
            | ResourceID::InGuestFatalAlarm => false,
        }
    }
}

/// Permission to a device, which behaves like a predefined "inode".
/// These correspond to special files under /dev
#[allow(clippy::enum_variant_names)]
#[derive(PartialEq, Debug, Eq, Clone, Serialize, Deserialize, Hash)]
pub enum Device {
    /// The Stdin, not just from the current process, but from the entire sandboxed job. This
    /// functions similar to a special, predefined inode.
    ContainerStdin,
    /// The Stdout, not just from the current process, but from the entire sandboxed job. This
    /// functions similar to a special, predefined inode.
    ContainerStdout,
    /// The Stderr, not just from the current process, but from the entire sandboxed job. This
    /// functions similar to a special, predefined inode.
    ContainerStderr,
}

// TODO:
// EntanglementEdges: connect together resources that are aliased or connected, including memory
// address spaces.
//

/// The map type of [`Resources::resources`]: a `HashMap` whose hasher has
/// fixed keys.
///
/// A `RandomState` map draws its keys from the host's random source the first
/// time a thread builds one. Where `getrandom` is unavailable, std falls back
/// to a `/dev/urandom` descriptor that it opens and keeps open for the life of
/// the process. Detcore builds these requests on the guest's syscall paths, so
/// in-guest that descriptor would land in the guest's descriptor table, and
/// only on some hosts. `DefaultHasher::new` has fixed zero keys, so building
/// this map draws no randomness and opens nothing. Detcore's other
/// `RandomState` maps are unchanged and can still open that descriptor.
///
/// The hash seed is always the same, so the iteration order depends only on
/// the binary, the map's contents (the `ResourceID` values, including any
/// host-derived value one carries) and its insertion and removal history. That
/// order is not sorted or canonical, and it is not promised across toolchains.
pub type ResourceMap = HashMap<ResourceID, Permission, BuildHasherDefault<DefaultHasher>>;

/// How a cross-task signal may end an `InternalIOPolling` wait, recorded on
/// the request apart from the Linux errno the call returns
/// (`Resources::signal_interrupt_errno`): the errno alone cannot say whether
/// the scheduler may wake the wait, because an `EINTR`-class call on a route
/// whose probes already observe deliverable signals must not also take the
/// scheduler's hint, while the same call on a Detcore-owned retry route that
/// cannot observe them needs it (dh-ng607m). Registration sites name the
/// contract for their exact operation and route; no other request carries one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum SignalWakeContract {
    /// The existing restartable contract: the scheduler wakes the poll and
    /// the call returns its restart errno (`ERESTARTSYS`), which the
    /// backend/kernel resolves at delivery under `SA_RESTART`.
    Restartable,
    /// An `EINTR`-class poll (`poll`, unmasked `ppoll`) on the Detcore-owned
    /// retry route: the scheduler wakes the poll with the signal identity,
    /// and the call's guarded return settlement (`woken_poll_errno`) decides
    /// `EINTR` versus rerun. Never registered for epoll or masked forms in
    /// the first slice; those keep their existing routes and refusals.
    Interruptible,
}

/// `Resources` is a request to lock zero or more resources so that the thread can perform an action.
///
/// There can only be one outstanding request at a time for a given TID.
#[derive(PartialEq, Eq, Clone, Serialize, Deserialize)]
pub struct Resources {
    /// The thread ID requesting the resources.
    pub tid: DetTid,
    /// The set of resources requested.
    pub resources: ResourceMap,
    /// If the guest thread is polling the resource, retrying until success, it should
    /// increment this field after each attempt, as a hint to the scheduler to deprioritize it.
    /// That is, requests with a nonzero value will be deprioritized. Zero values will be treated
    /// normally.
    pub poll_attempt: u32,
    /// A bit of metadata (just for debugging), about what the thread is trying to do with the
    /// resources.
    pub fyi: String,
    /// Errno returned when an established signal interruption happens before a
    /// syscall makes progress. Its presence also asks the caller to classify a
    /// signal wake after partial progress, when Linux returns the byte count
    /// instead. `None` does not make an `InternalIOPolling` request eligible
    /// for the scheduler's cross-task signal wakeup.
    #[serde(default)]
    pub(crate) signal_interrupt_errno: Option<i32>,
    /// Set by `tool_global::resource_request` when this request is made while
    /// the thread is handling a syscall whose cost is withheld because it
    /// belongs to a backend-runtime bootstrap window (see
    /// `ThreadState::charge_syscall_time`). The scheduler withholds the
    /// per-turn scheduler time of such a turn, unless it is an IO-polling
    /// retry, for the same reason the syscall cost is withheld: the turn
    /// exists only because the backend's runtime made the syscall, so charging
    /// it would make guest-visible virtual time depend on the backend. `false`
    /// for every request from a backend without such a runtime, and for
    /// requests that do not go through `resource_request`.
    #[serde(default)]
    pub(crate) backend_runtime_bootstrap: bool,
    /// The signal mask a thread sleeps under in the blocking call this request
    /// begins (`BlockingExternalIO`, `BlockingRtSigsuspend`), when the call
    /// installs its own: the mask argument of `rt_sigsuspend`, `ppoll` or
    /// `pselect6`, read in the thread's turn, without `SIGKILL` and `SIGSTOP`,
    /// which Linux never blocks. `None` for a call that sleeps under the
    /// thread's own mask; the scheduler then reads that mask when it commits
    /// the request, while the thread is still stopped at it. The scheduler
    /// records the mask either way, because once the thread runs the call its
    /// live mask is no longer ordered by the schedule, and a `SIGCHLD` target
    /// must be chosen from masks that are
    /// (<https://github.com/rrnewton/hermit/issues/3146>).
    #[serde(default)]
    pub(crate) blocked_signal_mask: Option<u64>,
    /// Set on a `BlockingExternalIO` request whose call installs a temporary
    /// signal mask that the thread's turn cannot vouch for: a record/replay
    /// pselect6 whose mask Hermit could not read through the kernel at entry,
    /// which keeps the guest's `{ sigmask, sigsetsize }` wrapper. A masked
    /// record/replay pselect6, ppoll or epoll_pwait that may wait sleeps under
    /// a private copy Hermit read at entry
    /// (<https://github.com/rrnewton/hermit/issues/4095>), and sets it too, so
    /// that recording and replay, which serves the call from the log without
    /// the kernel installing anything, schedule the call alike. The scheduler
    /// then records no sleeping mask for the thread
    /// (`BlockedPool::out_of_scheduler_masks` holds `None`), so it neither arms
    /// the thread for a committed signal nor chooses it as a `SIGCHLD` target,
    /// as for every call outside the schedule before the scheduler modelled
    /// signal targets (review of <https://github.com/rrnewton/hermit/pull/3989>).
    #[serde(default)]
    pub(crate) blocked_signal_mask_unknown: bool,
    /// Set on a `BlockingExternalIO` request whose call `hermit replay` serves
    /// from the recording. Such a call runs in the background as it did during
    /// recording, so the schedule matches the recording's, but it cannot
    /// block. The scheduler therefore commits no other turn until it has
    /// finished, and readmits such calls before any other background call, so
    /// that neither its effects nor when it rejoins depend on host timing.
    /// `false` outside replay.
    #[serde(default)]
    pub(crate) replay_served_from_log: bool,
    /// Set on a `BlockingExternalIO` request whose call reads a descriptor
    /// Detcore records as a signalfd (`read`, `readv`, `preadv2`): run outside
    /// the schedule, it can dequeue a pending signal of its own process at a
    /// host-timed moment (`signalfd_dequeue` reads the calling task's queues).
    /// The scheduler then does not arm another thread of that process for a
    /// shared-queue signal the signalfd may read
    /// (`Scheduler::another_call_may_take_waiting_signal`). Detcore's
    /// descriptor table follows close, dup and close-on-exec, so a closed
    /// signalfd sets nothing. `false` for every other request.
    #[serde(default)]
    pub(crate) reads_signalfd: bool,
    /// The descriptor a `BlockingExternalIO` request's `read`, `readv` or
    /// `preadv2` reads, whatever it is, or an `InternalIOPolling` pipe read's
    /// (`read`, `readv`), with the identity of the descriptor table it is in;
    /// `None` for every other request. A polled pipe read's names the read a
    /// reserved SIGALRM probe is bound to (`Scheduler::reserve_sigalrm_poll`,
    /// dh-ru056 slice 1); nothing else reads it on such a request. Under
    /// record and replay the scheduler asks the kernel, as it grants the
    /// request, whether that descriptor is a signalfd and which signals it
    /// reads, so that a signalfd Detcore's table does not record as one (one
    /// received over `SCM_RIGHTS`) counts too, and a descriptor changed by
    /// another thread's turn while this request waited is read as it is when
    /// the call runs (`Scheduler::background_kernel_signalfd_reads`).
    #[serde(default)]
    pub(crate) read_fd: Option<(detcore_model::fd::FilesId, i32)>,
    /// Set on a polling request whose attempts fail or succeed only through
    /// guest actions: a retry on a guest-held socketpair end, a pipe or FIFO
    /// classified as internal, or a FIFO open waiting for
    /// a guest peer. Such a poller cannot make progress on its own, which is
    /// what `Scheduler::nothing_else_can_run` asks
    /// (<https://github.com/rrnewton/hermit/issues/2203>). `false` for a poll
    /// whose outcome a host can change.
    #[serde(default)]
    pub(crate) polls_guest_state_only: bool,
    /// Set beside `polls_guest_state_only` on a retry of a named FIFO that
    /// joined internal polling (`DetFd::is_named_fifo`): a process outside
    /// the container may hold its other end, so its attempts can succeed
    /// without a guest action, and the poll never makes the run a deadlock
    /// (`Scheduler::only_idle_guest_pollers_remain`). `false` for every other
    /// request.
    #[serde(default)]
    pub(crate) polls_a_named_fifo: bool,
    /// Set with `polls_guest_state_only` when that rests on guest-held marks
    /// (`DetFd::is_guest_held`). Once a descriptor may have left the guest
    /// (`passes_descriptors_out`), the scheduler no longer counts such a poll
    /// as waiting on guest state only (`Scheduler::polls_only_guest_state`).
    /// Retry loops also capture the actual operands and open file identities
    /// and permanently clear this proof when a granted retry no longer names
    /// the same guest-held targets (`GuestHeldPollProof`).
    #[serde(default)]
    pub(crate) relies_on_guest_held_marks: bool,
    /// Set on a thread's first request after it may have passed descriptors
    /// over `SCM_RIGHTS` on a socket that is not guest-held: to a process
    /// outside Detcore's view, which could then make an object some guest
    /// holds ready (`ThreadState::passed_descriptors_out_unreported`).
    #[serde(default)]
    pub(crate) passes_descriptors_out: bool,
    /// Set by a blocking FIFO open waiting for a guest peer. When this polling
    /// turn commits and nothing else can run (`Scheduler::nothing_else_can_run`),
    /// the answer is `ResumeStatus::NothingElseCanRun`, and the open then waits
    /// in the kernel holding the turn, as without the poll.
    #[serde(default)]
    pub(crate) waits_until_nothing_else_can_run: bool,
    /// Set on a retry (`poll_attempt > 0`) whose previous attempt moved data
    /// (a partial pipe write), or blocked again but woke other requests (a
    /// waiting flock's retry, `Detcore::flock_wait_attempt`). Every other
    /// retry follows an attempt that would have blocked and changed nothing,
    /// which `Scheduler::nothing_else_can_run` needs to know: a guest-state
    /// poll grant is progress unless the thread's next request is a retry
    /// without this flag.
    #[serde(default)]
    pub(crate) previous_attempt_made_progress: bool,
    /// The `poll_attempt` a skipped retry had when the scheduler replaced it
    /// with a runnable copy whose `poll_attempt` is 0
    /// (`Scheduler::upgrade_polled_to_runnable`): the request is still that
    /// retry, for `Scheduler::nothing_else_can_run`.
    #[serde(default)]
    pub(crate) upgraded_from_attempt: u32,
    /// The pipe or FIFO this polling request waits on, and what it waits
    /// for, under `--pipe-wake-latency` (`crate::pipe_wake`): an action of
    /// another thread that can satisfy it hands this thread the turn. `None`
    /// for every other request, and always with the option unset. Boxed:
    /// inline, its 32 bytes in every request a handler future holds grew
    /// `handle_syscall_event`'s debug-build stack past the 2 MiB test thread
    /// that runs ptrace record through the library (`record_replay`'s
    /// `public_record_*` tests).
    #[serde(default)]
    pub(crate) polls_channel: Option<Box<(crate::pipe_wake::ChannelId, crate::pipe_wake::Wants)>>,
    /// The scheduler-facing mutable scheduling hint (not the syscall's
    /// timeout: `classify_no_descriptor_poll` reads that immutably at the
    /// dispatcher, and a timerfd republication may overwrite this hint
    /// without touching the classification).
    /// The absolute virtual deadline of the timed wait that a polling request
    /// (`poll_attempt > 0`) retries: `ppoll`, `poll`, `epoll_wait`,
    /// `epoll_pwait`, `rt_sigtimedwait`, `select`, `pselect6` or a polling
    /// `FUTEX_WAIT` with a timeout. Once committed virtual time passes it, the
    /// scheduler restores the backed-off poller's normal priority so its next
    /// retry can return the timeout
    /// (`Scheduler::step2b_restore_due_pollers`,
    /// <https://github.com/rrnewton/hermit/issues/3952>). `None` for every other
    /// request, and always under record/replay.
    #[serde(default)]
    pub(crate) poll_deadline: Option<LogicalTime>,
    /// The polling wait has a finite deadline its own retry loop enforces
    /// (`retry_nonblocking_syscall_helper`'s timeout), whether or not the
    /// scheduler may act on it through `poll_deadline` -- under
    /// record/replay that hint is suppressed, but the wait still ends on
    /// its own once virtual time reaches the deadline, one turn charge at
    /// a time. Such a poller can make progress by expiring, so it is
    /// never one no remaining thread can satisfy
    /// (`Scheduler::only_idle_guest_pollers_remain`).
    #[serde(default)]
    pub(crate) poll_expires: bool,
    /// Under `hermit record` with real time, and its replay: the host
    /// `CLOCK_MONOTONIC` deadline, in nanoseconds, of this request's timed
    /// wait, made from one recorded clock read taken when the wait was armed
    /// plus its duration. The scheduler files the wait on the host clock
    /// (`Scheduler::file_host_wait`), so it lasts its duration on the guest's
    /// clock, which under record is the host's. `None` for every other
    /// request, and always outside record/replay; `poll_deadline` stays on
    /// virtual time and is never mixed with it.
    #[serde(default)]
    pub(crate) host_deadline: Option<u64>,
    /// The action and guest mask read in this exact emulated sleep's own turn.
    /// Only its singleton SleepUntil request may use this snapshot.
    #[serde(default)]
    pub(crate) in_guest_sleep_sigalrm: Option<InGuestSleepSigalrm>,
    /// The filing thread's process and thread as the backend names them for
    /// `/proc` (`guest.pid()`, `guest.tid()`, as a futex wait's
    /// `FutexSignalWatch` records them), on a restartable internal IO poll
    /// (`retry_nonblocking_syscall_helper`, `execute_blocking_pipe_write`).
    /// The scheduler reads that thread's live signal state there to decide
    /// which pending signals end the poll
    /// (`Scheduler::restartable_internal_io_interrupting_signals`). `None`
    /// for every other request; a marked poll without it is not filtered.
    #[serde(default)]
    pub(crate) signal_state_task: Option<(i32, i32)>,
    /// Set on a restartable internal IO poll that decides for itself whether
    /// a `Signaled` wake interrupts it: a parked pipe `writev`
    /// (`pipe_writev_resources`) polls with every ordinary signal blocked and
    /// reads the target's disposition after the wake
    /// (`wait_signal_disposition`). The scheduler's drain therefore does not
    /// filter its signals by the thread's kernel state, whose mask it would
    /// read as all-blocked, dropping every signal
    /// (<https://github.com/rrnewton/hermit/issues/4187>).
    #[serde(default)]
    pub(crate) decides_signal_interruption_itself: bool,
    /// Set on an `InboundSignal` request whose signal stop came before the
    /// thread's next hand-off to the scheduler since its previous handler's
    /// delivery was granted (`ThreadState::delivered_since_request` and
    /// `ThreadState::note_scheduler_handoff`), in a timeslice that
    /// stop did not end, at most `MAX_SIGRETURN_CONTINUATIONS` times in a
    /// row: typically the delivery Linux makes on the return from that
    /// handler's `rt_sigreturn`, before any instruction of the interrupted
    /// code. Step 3 grants it before any other thread runs
    /// (`Scheduler::first_sigreturn_continuation`,
    /// <https://github.com/rrnewton/hermit/issues/4505>). Never set for
    /// `SIGCHLD`, whose delivery the host-async rules place.
    #[serde(default)]
    pub(crate) continues_sigreturn: bool,
    /// Set on a restartable internal IO poll on a pipe (`FdType::Pipe`:
    /// pipes, and FIFOs that joined internal polling) by its `read`, `readv`
    /// and scalar `write`: a `SIGCHLD` a guest sent the thread, which the
    /// schedule recorded in its private queue (`Scheduler::private_sigchld`),
    /// ends the call there as on Linux, where every other restartable call
    /// holds it until it returns (R2b-2 stage 3,
    /// <https://github.com/rrnewton/hermit/issues/4273>). `false` for every
    /// other request, a socket call and a parked pipe `writev` (which decides
    /// interruption itself) included.
    #[serde(default)]
    pub(crate) private_sigchld_decides: bool,
    /// Observation of the slice reset immediately preceding this original
    /// operation. Consumed once under the authenticated scheduler lock, before
    /// publication; it is never a ResourceID, permission or additional turn.
    #[serde(default)]
    pub(crate) slice_boundary: Option<Box<detcore_model::schedule::boundary::Boundary>>,
    /// The guest's signal mask as this request publishes it, under the
    /// in-guest delivery gate (`Config::in_guest_signal_delivery`; A5 step
    /// 3c.1b, design 18.16.1 section 6,
    /// <https://github.com/rrnewton/hermit/issues/4485>): the mask Linux's
    /// `blocked` holds for the thread while it is stopped at this request,
    /// where the kernel's `SigBlk` may be the in-guest runtime's own. For a
    /// call that sleeps under a temporary mask (`blocked_signal_mask`) it is
    /// that mask; otherwise it is the backend's record of the guest's mask
    /// (`Guest::resume_signal_mask`), with signal phase 1's virtual SIGALRM
    /// bit in a process that handles SIGALRM. Filled by
    /// `tool_global::publish_request_guest_mask` just before the request is
    /// sent, and recorded by the scheduler into `saved_guest_sigmasks`
    /// (`Scheduler::record_request_guest_mask`) as the request is filed, or,
    /// for a rejoin filed at a moment host timing chooses
    /// (`Resources::is_rejoin`), when the thread is readmitted
    /// (`Scheduler::keep_mask_for_continuation`).
    ///
    /// `None` with the gate off (every run today), on a request that does not
    /// pass through that function, when the backend keeps no guest mask apart
    /// (every backend before step 3c.1e), and when the call's temporary mask
    /// could not be read (`blocked_signal_mask_unknown`). Under the gate a
    /// `None` leaves the scheduler holding no published mask for the thread,
    /// so its readers take `SigBlk`. Appended last and
    /// `#[serde(default)]`, with no `skip_serializing_if`: `Resources`
    /// travels in bincode RPCs, which decode by position.
    #[serde(default)]
    pub(crate) guest_signal_mask: Option<u64>,
    /// Actual callback origin on the existing priority-change request. Appended
    /// without skip_serializing_if because Resources crosses positional RPCs.
    /// Box the rare payload so ordinary resource/RPC futures keep their size.
    /// Serde preserves the same positional and JSON payload bytes.
    #[serde(default)]
    pub(crate) callback_checkpoint: Option<Box<crate::preemptions::callback_history::Origin>>,
    /// The recorded priority-history row a priority-change request ends,
    /// under `Config::annotated_priority_replay`: the scheduler acknowledges
    /// that row, and its checkpoint if it has one, when it selects the
    /// request. `None` on every other request. Appended last, with no
    /// skip_serializing_if, for the same positional RPCs.
    #[serde(default)]
    pub(crate) priority_row: Option<u64>,
    /// Set on the request that ends a timeslice because the slice's time ran
    /// out: its logical target, its PMU maximum, or a replayed slice end
    /// (`Detcore::end_timeslice_with_checkpoint`). An explicit `sched_yield`
    /// ends a slice too but is a syscall the guest asked for, so it is not
    /// marked. Under `--cap-preemption-charge` the scheduler charges such a
    /// turn at most the virtual time its thread ran since its previous turn
    /// (`Scheduler::bump_global_time`). Appended last, like the fields above,
    /// because `Resources` crosses positional RPCs.
    #[serde(default)]
    pub(crate) slice_expired: bool,
    /// Set by `Detcore::sleep_request` on a relative sleep its caller asked to
    /// last no time (`nanosleep` or `clock_nanosleep` of zero, `usleep(0)`): a
    /// yield idiom whose deadline is the moment it was asked, not a wait for
    /// time to pass (`scheduler::ends_a_due_sleep`). `false` for every other
    /// request, including an absolute sleep whose deadline has already passed.
    /// `handle_external_poll` also builds such a request for a `poll` of no
    /// descriptors with a zero timeout, but it runs only without sequentialized
    /// threads or under `hermit record`/`hermit replay` (`handle_poll`), where
    /// no chaos hint applies. With sequentialized threads a zero-timeout `poll`
    /// takes `zero_timeout_poll_request` instead, which is not a `SleepUntil`
    /// and always counts toward a chaos slice.
    /// Appended last because `Resources` travels in bincode RPCs, which decode
    /// by position. `#[serde(default)]` does not let a payload without it
    /// decode: bincode does not default a missing trailing field. A runtime
    /// and a coordinator built on either side of this field refuse each other
    /// before any request is decoded because of the global RPC revision in
    /// the configuration fingerprint (revision 8 appended this field).
    #[serde(default)]
    pub(crate) zero_length_sleep: bool,
    /// The wake contract an `InternalIOPolling` registration names for its
    /// exact operation (`SignalWakeContract`), beside
    /// `signal_interrupt_errno`. `None` for every request that named none:
    /// such a poll is never woken by the scheduler's cross-task hint.
    /// Appended last because `Resources` travels in bincode RPCs, which
    /// decode by position; the global RPC revision in the configuration
    /// fingerprint names this layout.
    #[serde(default)]
    pub(crate) signal_wake_contract: Option<SignalWakeContract>,
    /// Set only by the dispatcher (never with
    /// `relies_on_guest_held_marks`) on a retry of a finite `poll` or
    /// unmasked `ppoll` whose normalized descriptor count is zero: Linux
    /// polls no descriptor, so no readiness can change between attempts
    /// and the wait can end only at its deadline or by signal
    /// interruption. The classification is owned by the retry dispatcher
    /// from the call's original timeout
    /// (`helpers::classify_no_descriptor_poll`); a later timerfd
    /// republication of `poll_deadline` neither creates nor revokes it.
    /// Appended last, like the fields above, because `Resources` travels
    /// in positional bincode RPCs; the global RPC revision bump that
    /// accompanies this field makes either side of it refuse the other.
    #[serde(default)]
    pub(crate) poll_has_no_descriptors: bool,
    /// A host-clock polling wait's identity for the scheduler, set beside
    /// `host_deadline` by socket, accept and sigtimedwait waits: step2b
    /// scans live requests for due ones (poller waits are never filed, so
    /// no unfiling exists to forget) and answers Expired with it logged.
    /// `None` for every other request. Appended last, with no
    /// skip_serializing_if, because `Resources` crosses positional RPCs
    /// (global RPC revision 66 appended this field).
    #[serde(default)]
    pub(crate) host_poll: Option<HostPollSpec>,
}

/// One polling wait's host-clock identity, carried on every attempt's
/// request under `hermit record` with real time (and its replay).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct HostPollSpec {
    /// The expiry-log kind: `socket`, `accept` or `sigtimedwait`.
    pub(crate) kind: crate::scheduler::expiry_log::ExpiryKind,
    /// The thread's count of host-clock polling waits when it started this
    /// one (`ThreadState::host_poll_seq`), bumped at its entry on both
    /// sides, so replay checks the same wait record ended.
    pub(crate) seq: u64,
    /// The wait's virtual deadline, the twin of `host_deadline`: virtual
    /// time advances to it when the wait expires.
    pub(crate) virtual_deadline: LogicalTime,
}

impl fmt::Debug for Resources {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut debug = f.debug_struct("Resources");
        debug
            .field("tid", &self.tid)
            .field("resources", &self.resources)
            .field("poll_attempt", &self.poll_attempt)
            .field("fyi", &self.fyi);
        if let Some(errno) = self.signal_interrupt_errno {
            debug.field("signal_interrupt_errno", &errno);
        }
        if let Some(contract) = self.signal_wake_contract {
            debug.field("signal_wake_contract", &contract);
        }
        if self.backend_runtime_bootstrap {
            debug.field("backend_runtime_bootstrap", &true);
        }
        if let Some(mask) = self.blocked_signal_mask {
            debug.field("blocked_signal_mask", &mask);
        }
        if self.blocked_signal_mask_unknown {
            debug.field("blocked_signal_mask_unknown", &true);
        }
        if self.replay_served_from_log {
            debug.field("replay_served_from_log", &true);
        }
        if self.polls_guest_state_only {
            debug.field("polls_guest_state_only", &true);
        }
        if self.poll_has_no_descriptors {
            debug.field("poll_has_no_descriptors", &true);
        }
        if self.polls_a_named_fifo {
            debug.field("polls_a_named_fifo", &true);
        }
        if self.relies_on_guest_held_marks {
            debug.field("relies_on_guest_held_marks", &true);
        }
        if self.passes_descriptors_out {
            debug.field("passes_descriptors_out", &true);
        }
        if self.waits_until_nothing_else_can_run {
            debug.field("waits_until_nothing_else_can_run", &true);
        }
        if self.zero_length_sleep {
            debug.field("zero_length_sleep", &true);
        }
        if self.previous_attempt_made_progress {
            debug.field("previous_attempt_made_progress", &true);
        }
        if self.upgraded_from_attempt != 0 {
            debug.field("upgraded_from_attempt", &self.upgraded_from_attempt);
        }
        if let Some(channel) = &self.polls_channel {
            debug.field("polls_channel", channel);
        }
        if let Some(deadline) = self.poll_deadline {
            debug.field("poll_deadline", &deadline);
        }
        if let Some(poll) = self.host_poll {
            debug.field("host_poll", &poll);
        }
        if let Some(snapshot) = self.in_guest_sleep_sigalrm {
            debug.field("in_guest_sleep_sigalrm", &snapshot);
        }
        if let Some(task) = self.signal_state_task {
            debug.field("signal_state_task", &task);
        }
        if self.decides_signal_interruption_itself {
            debug.field("decides_signal_interruption_itself", &true);
        }
        if self.continues_sigreturn {
            debug.field("continues_sigreturn", &true);
        }
        if self.private_sigchld_decides {
            debug.field("private_sigchld_decides", &true);
        }
        if let Some(boundary) = &self.slice_boundary {
            debug.field("slice_boundary", boundary);
        }
        if let Some(mask) = self.guest_signal_mask {
            debug.field("guest_signal_mask", &mask);
        }
        if self.slice_expired {
            debug.field("slice_expired", &true);
        }
        debug.finish()
    }
}

impl Resources {
    /// The runnable copy of a skipped retry that
    /// `Scheduler::upgrade_polled_to_runnable` puts in its place:
    /// `poll_attempt` 0, with the retry number kept in `upgraded_from_attempt`.
    pub(crate) fn upgraded_to_runnable(&self) -> Resources {
        assert!(
            self.slice_boundary.is_none(),
            "slice-boundary annotation must be consumed before poll upgrade"
        );
        let mut runnable = self.clone();
        runnable.upgraded_from_attempt = runnable.upgraded_from_attempt.max(runnable.poll_attempt);
        runnable.poll_attempt = 0;
        runnable
    }

    /// Allocate a new, empty Resources request.
    pub fn new(tid: DetTid) -> Resources {
        Resources {
            tid,
            resources: ResourceMap::default(),
            poll_attempt: 0,
            fyi: String::new(),
            signal_interrupt_errno: None,
            backend_runtime_bootstrap: false,
            blocked_signal_mask: None,
            blocked_signal_mask_unknown: false,
            replay_served_from_log: false,
            reads_signalfd: false,
            read_fd: None,
            polls_guest_state_only: false,
            polls_a_named_fifo: false,
            relies_on_guest_held_marks: false,
            passes_descriptors_out: false,
            waits_until_nothing_else_can_run: false,
            previous_attempt_made_progress: false,
            upgraded_from_attempt: 0,
            polls_channel: None,
            poll_deadline: None,
            poll_expires: false,
            host_deadline: None,
            in_guest_sleep_sigalrm: None,
            signal_state_task: None,
            decides_signal_interruption_itself: false,
            continues_sigreturn: false,
            private_sigchld_decides: false,
            slice_boundary: None,
            guest_signal_mask: None,
            callback_checkpoint: None,
            priority_row: None,
            slice_expired: false,
            zero_length_sleep: false,
            signal_wake_contract: None,
            poll_has_no_descriptors: false,
            host_poll: None,
        }
    }

    /// Similar to extend, but union all permissions within the intersection.
    /// Union can only be called on resources with matching `tid`.
    /// (NB: equivalent to Haskell `Data.Map.unionWith perm_union`)
    pub fn union(&mut self, other: &Resources) {
        assert_eq!(self.tid, other.tid);
        assert!(
            self.slice_boundary.is_none() && other.slice_boundary.is_none(),
            "slice-boundary protocol refuses merging an annotated operation"
        );
        // Union describes a combined operation, not the exact wait whose owner
        // captured the snapshot. Never promote either operand's authority.
        self.in_guest_sleep_sigalrm = None;
        for (id, perm2) in other.resources.iter() {
            match self.resources.entry(id.clone()) {
                Entry::Occupied(mut e) => {
                    let perm1 = e.get_mut();
                    *perm1 = perm1.union(perm2)
                }
                Entry::Vacant(e) => {
                    e.insert(perm2.clone());
                }
            }
        }
        match (self.signal_interrupt_errno, other.signal_interrupt_errno) {
            (None, interrupt) => self.signal_interrupt_errno = interrupt,
            (Some(left), Some(right)) => assert_eq!(left, right),
            (Some(_), None) => {}
        }
        match (self.signal_wake_contract, other.signal_wake_contract) {
            (None, contract) => self.signal_wake_contract = contract,
            (Some(left), Some(right)) => assert_eq!(left, right),
            (Some(_), None) => {}
        }
        self.backend_runtime_bootstrap |= other.backend_runtime_bootstrap;
        match (self.blocked_signal_mask, other.blocked_signal_mask) {
            (None, mask) => self.blocked_signal_mask = mask,
            (Some(left), Some(right)) => assert_eq!(left, right),
            (Some(_), None) => {}
        }
        self.blocked_signal_mask_unknown |= other.blocked_signal_mask_unknown;
        // Both parts are the same thread's, stopped at the same request.
        match (self.guest_signal_mask, other.guest_signal_mask) {
            (None, mask) => self.guest_signal_mask = mask,
            (Some(left), Some(right)) => assert_eq!(left, right),
            (Some(_), None) => {}
        }
        if self.signal_state_task.is_none() {
            self.signal_state_task = other.signal_state_task;
        }
        self.decides_signal_interruption_itself |= other.decides_signal_interruption_itself;
        // A combined operation is a continuation only if both parts are.
        self.continues_sigreturn &= other.continues_sigreturn;
        self.private_sigchld_decides |= other.private_sigchld_decides;
        self.replay_served_from_log |= other.replay_served_from_log;
        // Guest-only authority is conjunctive for a merged operation:
        // a side whose exact B0 triple (guest-only, no descriptors, no
        // guest-held marks) supplied its guest-only bit cannot lend that
        // authority to a merge the other side can satisfy only through a
        // descriptor wait. A non-B0 side's own guest-only basis stands.
        let self_b0 = self.polls_guest_state_only
            && self.poll_has_no_descriptors
            && !self.relies_on_guest_held_marks;
        let other_b0 = other.polls_guest_state_only
            && other.poll_has_no_descriptors
            && !other.relies_on_guest_held_marks;
        self.polls_guest_state_only = match (self_b0, other_b0) {
            (true, false) => other.polls_guest_state_only,
            (false, true) => self.polls_guest_state_only,
            _ => self.polls_guest_state_only || other.polls_guest_state_only,
        };
        self.polls_a_named_fifo |= other.polls_a_named_fifo;
        self.relies_on_guest_held_marks |= other.relies_on_guest_held_marks;
        self.passes_descriptors_out |= other.passes_descriptors_out;
        self.waits_until_nothing_else_can_run |= other.waits_until_nothing_else_can_run;
        // A combined operation is a zero-length sleep only if both parts are.
        self.zero_length_sleep &= other.zero_length_sleep;
        // A combined operation polls no descriptors only if both parts do.
        self.poll_has_no_descriptors &= other.poll_has_no_descriptors;
        if self.relies_on_guest_held_marks {
            self.poll_has_no_descriptors = false;
        }
        self.previous_attempt_made_progress |= other.previous_attempt_made_progress;
        self.upgraded_from_attempt = self.upgraded_from_attempt.max(other.upgraded_from_attempt);
        // A merged request waits for the earlier of two deadlines.
        self.poll_deadline = match (self.poll_deadline, other.poll_deadline) {
            (Some(left), Some(right)) => Some(left.min(right)),
            (left, right) => left.or(right),
        };
        // Either part expiring on its own is progress the merged wait can
        // still make, as for the deadline above.
        self.poll_expires |= other.poll_expires;
    }

    /// The deadline at which this request, still queued for a turn, would
    /// time out: a sleep's wake-up time or a backed-off poll's timeout.
    pub(crate) fn queued_deadline(&self) -> Option<LogicalTime> {
        let sleep = self.resources.keys().find_map(|resource| match resource {
            ResourceID::SleepUntil(deadline) if !deadline.is_indefinite() => Some(*deadline),
            _ => None,
        });
        match (sleep, self.poll_deadline) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// Whether this is the rejoin a thread files when its call outside the
    /// schedule returns (`ResourceID::BlockedExternalContinue`, or
    /// `ResourceID::VforkFailed` for a failed vfork): filed at a moment host
    /// timing chooses, and taken when the scheduler readmits the thread.
    pub(crate) fn is_rejoin(&self) -> bool {
        self.resources.keys().any(|resource| {
            matches!(
                resource,
                ResourceID::BlockedExternalContinue(_) | ResourceID::VforkFailed(_)
            )
        })
    }

    /// Return the owner snapshot only for an unmodified singleton sleep.
    pub(crate) fn in_guest_sigalrm_sleep(&self) -> Option<(InGuestSleepSigalrm, LogicalTime)> {
        if self.resources.len() != 1
            || self.poll_attempt != 0
            || self.signal_interrupt_errno.is_some()
            || self.signal_wake_contract.is_some()
            || self.blocked_signal_mask.is_some()
            || self.replay_served_from_log
            || self.backend_runtime_bootstrap
            || self.poll_deadline.is_some()
        {
            return None;
        }
        let (ResourceID::SleepUntil(deadline), Permission::W) = self.resources.iter().next()?
        else {
            return None;
        };
        if !(self.fyi == PAUSE_FYI && deadline.is_indefinite() || self.fyi == NANOSLEEP_FYI) {
            return None;
        }
        Some((self.in_guest_sleep_sigalrm?, *deadline))
    }

    pub fn set_signal_interrupt_errno(&mut self, errno: Errno) {
        self.signal_interrupt_errno = Some(errno.into_raw());
    }

    pub fn signal_interrupt_errno(&self) -> Option<i32> {
        self.signal_interrupt_errno
    }

    pub(crate) fn set_signal_wake_contract(&mut self, contract: SignalWakeContract) {
        self.signal_wake_contract = Some(contract);
    }

    pub(crate) fn signal_wake_contract(&self) -> Option<SignalWakeContract> {
        self.signal_wake_contract
    }

    /// Insert a new individual resource into a set of resources.
    /// Panics if that resource is already present.
    pub fn insert(&mut self, new: ResourceID, perm: Permission) {
        let old = self.resources.insert(new, perm);
        assert_eq!(old, None);
    }

    /// Add some metadata, typically a short tag, to the FYI.
    pub fn fyi(&mut self, s: &str) {
        if !self.fyi.is_empty() {
            self.fyi.push_str(", ");
        }
        self.fyi.push_str(s);
    }

    // Test if the request corresponds to an exit or exit_group.
    // If it does, return a synthetic copy of the syscall which would generate this resource request.
    pub fn as_exit_syscall(&self) -> Option<Syscall> {
        let exit = self.resources.keys().find_map(|resource| match resource {
            ResourceID::Exit { group, process, mm } => Some((*group, *process, *mm)),
            _ => None,
        });
        if exit.is_some() && self.resources.len() > 1 {
            panic!(
                "is_polling_turn: not expecting an InternalIOPolling mixed in with other resource requests: {:?}",
                self
            );
        }
        if exit.is_some_and(|(group, _, _)| group) {
            Some(Syscall::ExitGroup(Default::default())) // This status code is dummy.
        } else if exit.is_some() {
            Some(Syscall::Exit(Default::default())) // This status code is dummy.
        } else {
            None
        }
    }

    /// Return lifecycle identity when this is an exit request.
    pub fn exit_identity(&self) -> Option<(bool, DetPid, MmId)> {
        self.resources.keys().find_map(|resource| match resource {
            ResourceID::Exit { group, process, mm } => Some((*group, *process, *mm)),
            _ => None,
        })
    }
}

/// Is the resource to be used for writing, reading or both?
#[derive(PartialEq, Debug, Eq, Clone, Serialize, Deserialize, Hash)]
pub enum Permission {
    /// Read permission.
    R,
    /// Write permission.
    W,
    /// Read+Write permission.
    RW,
}

impl Permission {
    /// Take the union of requested permissions.
    pub fn union(&self, other: &Permission) -> Permission {
        use Permission::*;
        match (self, other) {
            (R, R) => R,
            (R, W) => RW,
            (W, R) => RW,
            (W, W) => W,
            (RW, _) => RW,
            (_, RW) => RW,
        }
    }
}

/// One value of every [`ResourceID`] variant, in declaration order, for
/// tests that must cover them all; `op` names the operation of the variants
/// that carry one.
#[cfg(test)]
pub(crate) fn one_resource_of_each_variant(op: ExternalOpId) -> Vec<ResourceID> {
    use crate::types::ChildWaitExitClass;
    use crate::types::ChildWaitSelector;
    let tid = op.tid;
    let pid = DetPid::from_raw(1);
    vec![
        ResourceID::FileContents(DetInode::mint(1)),
        ResourceID::FileMetadata(DetInode::mint(1)),
        ResourceID::DirectoryContents(DetInode::mint(1)),
        ResourceID::MemAddrSpace(pid),
        ResourceID::Path(PathBuf::from("/a")),
        ResourceID::PathsTransitive(PathBuf::from("/a")),
        ResourceID::Device(Device::ContainerStdin),
        ResourceID::Exit {
            group: true,
            process: pid,
            mm: MmId::initial(tid),
        },
        ResourceID::ParentContinue {
            parent: tid,
            child: DetTid::from_raw(tid.as_raw() + 1),
        },
        ResourceID::SleepUntil(LogicalTime::from_nanos(1)),
        ResourceID::InternalIOPolling,
        ResourceID::TraceReplay,
        ResourceID::FutexWait,
        ResourceID::BlockingExternalIO(op),
        ResourceID::BlockingVfork(op),
        ResourceID::VforkFailed(op),
        ResourceID::BlockedExternalContinue(op),
        ResourceID::PriorityChangePoint(1, LogicalTime::from_nanos(1), 1, Vec::new()),
        ResourceID::WaitChild {
            parent: pid,
            spec: ChildWaitSpec {
                selector: ChildWaitSelector::Any,
                owner: None,
                exit_class: ChildWaitExitClass::Sigchld,
            },
        },
        ResourceID::WaitPhysicalChild(pid),
        ResourceID::InboundSignal(SigWrapper(libc::SIGUSR1)),
        ResourceID::WaitidSignals(vec![SigWrapper(libc::SIGUSR1)]),
        ResourceID::SchedYield,
        ResourceID::HappensBeforeCheckpoint(1),
        ResourceID::HappensBeforeSyscallCheckpoint {
            count: 1,
            anchors: Vec::new(),
        },
        ResourceID::HappensBeforePosthookInterrupted {
            count: 1,
            anchors: Vec::new(),
            code: "ERESTARTSYS".to_owned(),
        },
        ResourceID::BlockingRtSigsuspend(op),
        ResourceID::InGuestFatalAlarm,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pins the exact type of the request map: a return to `RandomState`
    /// (`HashMap::new`) does not compile here.
    #[test]
    fn request_map_hasher_has_fixed_keys() {
        fn fixed_keys(_: &HashMap<ResourceID, Permission, BuildHasherDefault<DefaultHasher>>) {}
        let request = Resources::new(DetTid::from_raw(1));
        fixed_keys(&request.resources);
    }

    /// The classification the published list of kernel-run blocking calls
    /// (A5 design 16.11, `ResourceID::is_kernel_run_blocking`) is pinned to,
    /// written independently of it. Exhaustive, so that a new variant does
    /// not compile until this test classifies it too.
    fn pinned_kernel_run_blocking(resource: &ResourceID) -> bool {
        match resource {
            ResourceID::BlockingExternalIO(_)
            | ResourceID::BlockingVfork(_)
            | ResourceID::BlockingRtSigsuspend(_) => true,
            ResourceID::FileContents(_)
            | ResourceID::FileMetadata(_)
            | ResourceID::DirectoryContents(_)
            | ResourceID::MemAddrSpace(_)
            | ResourceID::Path(_)
            | ResourceID::PathsTransitive(_)
            | ResourceID::Device(_)
            | ResourceID::Exit { .. }
            | ResourceID::ParentContinue { .. }
            | ResourceID::SleepUntil(_)
            | ResourceID::InternalIOPolling
            | ResourceID::TraceReplay
            | ResourceID::FutexWait
            | ResourceID::VforkFailed(_)
            | ResourceID::BlockedExternalContinue(_)
            | ResourceID::PriorityChangePoint(..)
            | ResourceID::WaitChild { .. }
            | ResourceID::WaitPhysicalChild(_)
            | ResourceID::InboundSignal(_)
            | ResourceID::WaitidSignals(_)
            | ResourceID::SchedYield
            | ResourceID::HappensBeforeCheckpoint(_)
            | ResourceID::HappensBeforeSyscallCheckpoint { .. }
            | ResourceID::HappensBeforePosthookInterrupted { .. }
            | ResourceID::InGuestFatalAlarm => false,
        }
    }

    /// Each variant's position in declaration order. Exhaustive, so that a
    /// new variant needs an ordinal here; renumbering the variants after it
    /// then leaves a gap in `one_resource_of_each_variant` until that table
    /// gains the new variant. (A variant appended at the end and missing from
    /// the table is not caught: stable Rust cannot count variants.)
    fn variant_ordinal(resource: &ResourceID) -> usize {
        match resource {
            ResourceID::FileContents(_) => 0,
            ResourceID::FileMetadata(_) => 1,
            ResourceID::DirectoryContents(_) => 2,
            ResourceID::MemAddrSpace(_) => 3,
            ResourceID::Path(_) => 4,
            ResourceID::PathsTransitive(_) => 5,
            ResourceID::Device(_) => 6,
            ResourceID::Exit { .. } => 7,
            ResourceID::ParentContinue { .. } => 8,
            ResourceID::SleepUntil(_) => 9,
            ResourceID::InternalIOPolling => 10,
            ResourceID::TraceReplay => 11,
            ResourceID::FutexWait => 12,
            ResourceID::BlockingExternalIO(_) => 13,
            ResourceID::BlockingVfork(_) => 14,
            ResourceID::VforkFailed(_) => 15,
            ResourceID::BlockedExternalContinue(_) => 16,
            ResourceID::PriorityChangePoint(..) => 17,
            ResourceID::WaitChild { .. } => 18,
            ResourceID::WaitPhysicalChild(_) => 19,
            ResourceID::InboundSignal(_) => 20,
            ResourceID::WaitidSignals(_) => 21,
            ResourceID::SchedYield => 22,
            ResourceID::HappensBeforeCheckpoint(_) => 23,
            ResourceID::HappensBeforeSyscallCheckpoint { .. } => 24,
            ResourceID::HappensBeforePosthookInterrupted { .. } => 25,
            ResourceID::BlockingRtSigsuspend(_) => 26,
            ResourceID::InGuestFatalAlarm => 27,
        }
    }

    /// Pins the published list against one value of every variant, so that a
    /// change to the list changes `pinned_kernel_run_blocking`.
    #[test]
    fn the_kernel_run_blocking_calls_are_the_three_outside_the_schedule() {
        let op = ExternalOpId::new(DetTid::from_raw(1), 7);
        let every_variant = one_resource_of_each_variant(op);
        let ordinals: Vec<usize> = every_variant.iter().map(variant_ordinal).collect();
        assert_eq!(ordinals, (0..every_variant.len()).collect::<Vec<_>>());
        assert_eq!(every_variant.len(), 28);
        for resource in &every_variant {
            assert_eq!(
                resource.is_kernel_run_blocking(),
                pinned_kernel_run_blocking(resource),
                "{resource:?}"
            );
        }
        let kernel_run = every_variant
            .iter()
            .filter(|resource| resource.is_kernel_run_blocking())
            .count();
        assert_eq!(kernel_run, 3);
    }

    #[test]
    fn control_tokens_do_not_alias_unrelated_operations() {
        let tid1 = DetTid::from_raw(1);
        let tid2 = DetTid::from_raw(2);
        assert_ne!(
            ResourceID::BlockingExternalIO(ExternalOpId::new(tid1, 7)),
            ResourceID::BlockingExternalIO(ExternalOpId::new(tid2, 7))
        );
        assert_ne!(
            ResourceID::BlockingExternalIO(ExternalOpId::new(tid1, 7)),
            ResourceID::BlockingRtSigsuspend(ExternalOpId::new(tid1, 7))
        );
        assert_ne!(
            ResourceID::ParentContinue {
                parent: tid1,
                child: tid2,
            },
            ResourceID::ParentContinue {
                parent: tid2,
                child: tid1,
            }
        );
    }

    fn owner_sleep(deadline: LogicalTime, fyi: &str) -> Resources {
        let mut request = Resources::new(DetTid::from_raw(1));
        request.insert(ResourceID::SleepUntil(deadline), Permission::W);
        request.fyi(fyi);
        request.in_guest_sleep_sigalrm = Some(InGuestSleepSigalrm::from_actions(0, 0, 0));
        request
    }

    #[test]
    fn in_guest_sleep_snapshot_requires_exact_singleton_wait_shape() {
        let deadline = LogicalTime::from_nanos(10);
        for (deadline, fyi) in [
            (LogicalTime::INDEFINITE, PAUSE_FYI),
            (deadline, NANOSLEEP_FYI),
        ] {
            let request = owner_sleep(deadline, fyi);
            assert_eq!(
                request.in_guest_sigalrm_sleep(),
                Some((request.in_guest_sleep_sigalrm.unwrap(), deadline))
            );
        }
        for case in 0..11 {
            let mut request = owner_sleep(deadline, NANOSLEEP_FYI);
            match case {
                0 => request.in_guest_sleep_sigalrm = None,
                1 => request.fyi = PAUSE_FYI.to_owned(),
                2 => request.fyi("unrelated"),
                3 => request.insert(ResourceID::TraceReplay, Permission::W),
                4 => {
                    request
                        .resources
                        .insert(ResourceID::SleepUntil(deadline), Permission::R);
                }
                5 => request.poll_attempt = 1,
                6 => request.signal_interrupt_errno = Some(libc::EINTR),
                7 => request.blocked_signal_mask = Some(0),
                8 => request.backend_runtime_bootstrap = true,
                9 => request.poll_deadline = Some(deadline),
                10 => request.replay_served_from_log = true,
                _ => unreachable!(),
            }
            assert_eq!(request.in_guest_sigalrm_sleep(), None, "case {case}");
        }
    }

    #[test]
    fn merged_b0_authority_does_not_survive_a_descriptor_side() {
        fn b0(tid: DetTid) -> Resources {
            let mut r = Resources::new(tid);
            r.polls_guest_state_only = true;
            r.poll_has_no_descriptors = true;
            r
        }
        let tid = DetTid::from_raw(1);
        for b0_first in [false, true] {
            let mut left = if b0_first {
                b0(tid)
            } else {
                Resources::new(tid)
            };
            let right = if b0_first {
                Resources::new(tid)
            } else {
                b0(tid)
            };
            left.union(&right);
            assert!(!left.polls_guest_state_only, "b0_first={b0_first}");
            assert!(!left.poll_has_no_descriptors, "b0_first={b0_first}");
        }
        let mut both = b0(tid);
        both.union(&b0(tid));
        assert!(both.polls_guest_state_only && both.poll_has_no_descriptors);
        assert!(!both.relies_on_guest_held_marks);
        let mut marked = b0(tid);
        let mut other = Resources::new(tid);
        other.polls_guest_state_only = true;
        other.relies_on_guest_held_marks = true;
        marked.union(&other);
        assert!(marked.polls_guest_state_only);
        assert!(!marked.poll_has_no_descriptors);
        assert!(marked.relies_on_guest_held_marks);
    }

    #[test]
    fn merging_resources_cannot_spread_sleep_snapshot_authority() {
        let deadline = LogicalTime::from_nanos(10);
        for merge_sleep_first in [false, true] {
            let mut sleep = owner_sleep(deadline, NANOSLEEP_FYI);
            let mut unrelated = Resources::new(sleep.tid);
            unrelated.insert(ResourceID::TraceReplay, Permission::W);
            let merged = if merge_sleep_first {
                sleep.union(&unrelated);
                sleep
            } else {
                unrelated.union(&sleep);
                unrelated
            };
            assert_eq!(merged.in_guest_sleep_sigalrm, None);
            assert_eq!(merged.in_guest_sigalrm_sleep(), None);
        }
        let mut sleep = owner_sleep(deadline, NANOSLEEP_FYI);
        sleep.union(&sleep.clone());
        assert_eq!(
            sleep.in_guest_sleep_sigalrm, None,
            "even identical merged operations surrender their original wait identity"
        );
    }
}
