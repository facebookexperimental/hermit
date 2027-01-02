/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::Path;
use std::path::PathBuf;

use detcore::BlockingMode;
use detcore_model::config::MountInfoRootRewrite;
use reverie::process::Command;
use serde::Deserialize;
use serde::Serialize;

use crate::consts::METADATA_NAME;
use crate::error::Context;
use crate::error::Error;

/// Hermit record version. Recorded as part of hermit-record, hermit-replay
/// will check this version and will fail if hermit-record version is newer.
#[derive(
    Debug,
    Clone,
    Copy,
    Eq,
    PartialEq,
    Ord,
    PartialOrd,
    Deserialize,
    Serialize
)]
#[repr(transparent)]
pub struct RecordVersion(u32);
impl RecordVersion {
    /// Check if the recorder/replayer version is compatible with a given
    /// recording (trace).
    pub fn compatible_with(&self, other: &RecordVersion) -> bool {
        // Exact. The one deliberate window, in which the 0x1a1
        // replayer accepted the last pre-psABI version so that its
        // recordings replayed on the legacy CPUID table, closed when
        // RECORD_VERSION moved to 0x1aa: a 0x1a0 recording, like a
        // 0x1a1 one, was made under the vfork child priority that
        // 0x1aa replaces, so it would replay with another schedule.
        // It was also made by a scheduler whose grants could arm a
        // call from a mask its turn could not read, which 0x1b0
        // replaces; the window stays closed.
        self == other
    }
}

/// hermit record/replay version.
// NB: Increase the version number when there are breaking changes, i.e.:
// when new syscalls or event schemas are added.
//
// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(#2373)
// 0x10b -> 0x10c: flock(2) stopped being a Detcore no-op and now reaches
// `record_or_replay`, so a post-fix run emits a `Return` event per flock call.
// Replay re-issues calls for materialized descriptors and fails closed when it
// cannot reproduce the lock side effect. A 0x10b recording contains NO flock
// event at all -- the old handler returned Ok(0) before ever reaching the
// recorder, even though flock was already classified Determinized -- so
// replaying one under this build would read the next thread event for every
// flock and desynchronize the stream. The version gate must refuse it.
//
// TODO-HUMAN-REVIEW(#2370)
// 0x10d -> 0x10e: record/replay now carries successful exec image/path state and
// an explicit ppoll timeout-pointer shape. Older readers cannot interpret those
// events without desynchronizing the stream, so the format advances once.
//
// TODO-HUMAN-REVIEW(#2272)
// 0x10c -> 0x10d: `Ppoll` becomes its OWN event rather than sharing `Poll`'s,
// because ppoll additionally copies out a timeout and must preserve it on
// EINTR and on a partial EFAULT copy-out; and `Poll` itself now records the
// partial `revents` copy-out an error return leaves behind. The recorded
// stream therefore carries a different event shape for both syscalls.
//
// ONE increment covers BOTH halves deliberately. This branch bumped twice --
// once per format change -- but a reader either understands the new stream or
// it does not, so what matters is that the version differs from every stream
// a different shape was written under. Landing two increments would imply a
// 0x10d recording exists that this build can read and it cannot: no build
// ever wrote one.
//
// ⚠️ THIS BUMP IS WHY THE REBASE COULD NOT SIMPLY TAKE EITHER SIDE. This
// change was authored against 0x10a and bumped to 0x10b; main has since gone
// to 0x10c for the unrelated flock work. Keeping the branch's 0x10b would
// move the version BACKWARDS and let a 0x10c flock recording be replayed by a
// build whose ppoll events have a different shape. Keeping main's 0x10c
// unchanged would be worse: the format would change with no bump at all, so a
// recording made here would claim 0x10c while containing a `Ppoll` event the
// 0x10c reader does not know -- exactly the desynchronization the paragraph
// above exists to prevent. The version must go FORWARD once more.
//
// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(#2407)
// 0x10e -> 0x10f: pidfd_getfd(2) is now explicitly subscribed and recorded.
// Earlier builds let the syscall bypass the recorder, so a successful call
// changed the guest descriptor table without a corresponding stream event.
// The replayer now consumes one exact pidfd_getfd event and reissues the
// syscall to reproduce the kernel side effect; accepting a 0x10e stream would
// therefore consume the next event at every pidfd_getfd call.
//
// 0x10f -> 0x110: metadata now carries the recording namespace's proven
// Hermit-owned mount IDs. Detcore applies that map after both the recorder's
// raw read and the replayer's ReadV2 copyout. An older recording has no map and
// would replay different guest-visible mountinfo bytes under this sanitizer,
// so accepting it would violate replay fidelity even though the event enum did
// not change.
//
// 0x110 -> 0x111: metadata now also carries the recording namespace's full
// raw mount-ID order. That makes fdinfo's mnt_id use the same canonical identity
// as mountinfo during replay instead of consulting the unrelated replay
// namespace or collapsing all descriptors to one mount.
// 0x111 -> 0x113: fdinfo mount identities are now keyed by each observed raw
// mount ID rather than broad descriptor classes. Metadata carries only the
// completed namespace's mountinfo row/parent order; pseudo-filesystem IDs that
// are absent from mountinfo are allocated afterward in deterministic guest
// observation order. Replay must rebuild that mapping from recording-time raw
// bytes, or pidfs/nsfs/anon_inodefs can be collapsed or rejected. The draft
// 0x112 format was never shipped.
//
// 0x113 -> 0x114: recordings persist the completed guest's mountinfo order and
// unlisted fdinfo mount-ID order, and event streams use stable recording-local
// thread IDs rather than host PID allocation. An older reader cannot rebuild
// either mapping reliably for a plain public record API recording.
//
// 0x114 -> 0x115: event stream filenames now encode deterministic process-tree
// pedigrees instead of process-local allocation order. Older readers look for
// integer filenames and cannot replay a recording containing child streams.
//
// 0x115 -> 0x116: event stream filenames are fixed-size SHA-256 names and each
// data/debug stream begins with its complete process-tree identity. Older
// readers cannot skip or validate these headers.
// 0x116 -> 0x119: nonpositioned random-device readv now uses Detcore's
// shared canonical cursor and no longer emits or consumes recorder ReadvV2
// events. Old event streams cannot be replayed under this routing.
// 0x117 and 0x118 identify incompatible retained RNG, clock, and network
// recordings from parallel development; do not reinterpret those identities.
// 0x119 -> 0x11a: random-device preadv/preadv2 now use Detcore's canonical
// generator, including the shared cursor for preadv2(-1). They no longer emit
// or consume ReadvV2 events; accepting an older recording would desynchronize
// the event stream and replace its recorded random bytes.
// Early rejection of invalid negative offsets also stops emitting ReadvV2
// error events for non-random descriptors.
// 0x11a -> 0x11b: sysinfo uptime rounds exact elapsed logical time up, removing
// dependence on the calendar epoch's fraction. Detcore recomputes sysinfo during
// recording/replay, even with virtualize_time=false; replaying an older stream
// under the new projection could change guest control flow and event consumption.
// Sysinfo remains determinized rather than gaining a recorded event.
// 0x11b -> 0x11c: /proc/uptime renders the floor of exact elapsed logical time
// instead of the difference of the separately truncated clock and epoch, so a
// fractional epoch no longer moves it (or /proc/stat's idle ticks derived from
// it) by one second. /proc/stat btime is now derived from the fixed boot
// instant rather than from the clock minus uptime. Detcore recomputes these
// fields over the recorded procfs bytes during recording and replay, so an older
// stream replayed under the new projection could show the guest different bytes.
// 0x11c -> 0x11d: with time not virtualized, which is always the case for
// record/replay, detcore passes clock reads to record/replay instead of refusing
// them. Streams now carry Timespec and Timeofday events for clock_gettime,
// gettimeofday and time, and clock_getres gains a recorder event (Timespec, or
// Return for a NULL `res`). An older reader would desynchronize on these events.
// 0x11d -> 0x11e: guest-semantic madvise advice, which detcore used to refuse
// with ENOSYS, now reaches the recorder and replayer and emits a Madvise event.
// 0x11e -> 0x11f: faccessat, faccessat2, chdir, getcwd and the legacy path
// mutations (rename, link, symlink, chmod, chown, lchown, mknod, rmdir) are
// recorded instead of running live. A successful chdir or fchdir carries a
// Bytes event naming the directory it entered. An older reader would
// desynchronize on these events.
// 0x11f -> 0x120: descriptor syncs and metadata changes (fsync, fdatasync,
// syncfs, fchmod, fchown, fsetxattr, fremovexattr) record a Return event, the
// xattr queries (getxattr, lgetxattr, fgetxattr and the listxattr family)
// record a Bytes event (Return for a zero-size query), and zero-count read and
// pread64 calls are recorded instead of running live. An older reader would
// desynchronize on these events.
// 0x120 -> 0x121: splice and tee refuse with EINVAL instead of ENOSYS; vmsplice
// keeps ENOSYS. Record and replay always fail closed, and Detcore computes this
// refusal itself rather than recording it, so replay recomputes the errno. The
// guest can branch on it: GNU grep falls back to read/write on EINVAL but
// reports a read error and exits 2 on ENOSYS. Replaying an older stream under
// the new errno could change guest control flow and event consumption, although
// no event shape changed.
// 0x121 -> 0x122: Detcore numbers raw mount IDs in the order the guest first
// observes them through mountinfo or fdinfo, instead of by row position in the
// run's starting mountinfo. Metadata carries that order as
// `mount_id_assignment_order`, replacing `fdinfo_unlisted_mount_ids`, and
// replay numbers every raw ID from it. An older recording's metadata cannot
// rebuild the mapping its guest saw, so replaying it could change the mount IDs
// the guest reads and its control flow.
// 0x122 -> 0x123: Detcore's inode pool starts at 9000 instead of 1 and every
// numbering request consumes a number, so the deterministic inode numbers
// differ (https://github.com/rrnewton/hermit/issues/2897). Even with
// virtualize_metadata off, as record/replay runs, the procfs sanitizer renders
// pool numbers into /proc/*/fdinfo `ino:` lines and /proc/*/maps and smaps
// inode columns over the recorded raw bytes, during recording and again during
// replay. An older recording replayed under the new numbering could show the
// guest different bytes, although no event shape changed.
// 0x123 -> 0x124: accept and accept4 record an `Accept` event, and bind, listen
// and shutdown record a `Return` event, instead of running live during replay
// (https://github.com/rrnewton/hermit/issues/3864). An older recording has no
// events for these calls, so this replayer would consume another call's event.
// 0x124 -> 0x125: a blocking accept on a listener the container created runs in
// the caller's turn (https://github.com/rrnewton/hermit/issues/3880). It
// records one `Accept` event per nonblocking attempt, where an older recording
// has a single `Accept` event for the backgrounded call. (Its timeout comes
// from Detcore's model of `setsockopt`, not from a recorded event.) Connections accepted under record
// are no longer made nonblocking. An older recording would hand this replayer
// the wrong number of events. A recording also carries a `rejoins` file, the
// turns at which backgrounded calls rejoined the run queue, which replay
// requires.
// 0x125 -> 0x126: in the precise futex mode a FUTEX_WAKE that wakes fewer
// waiters than are waiting takes the longest waiters first, as Linux does,
// instead of the most recent ones, and a FUTEX_WAKE_BITSET leaves the waiters
// it skips in arrival order (https://github.com/rrnewton/hermit/issues/3917).
// Futex waits and wakes are not recorded events; replay recomputes which thread
// each wake takes, so an older recording replayed under the new order could run
// a different schedule, although no event shape changed. Schedule and
// preemption files written by `--record-preemptions-to` carry no version and
// are likewise tied to the old order.
// 0x126 -> 0x127: a vfork barrier ends at the child's release edge (its exec
// or `Exit` grant) whether or not the parent's death has been seen. With a
// live parent, the scheduler then commits no turn until the parent's
// continuation is posted, where the child used to keep running alone for a
// host-timed number of turns (https://github.com/rrnewton/hermit/issues/3984).
// Turn selection is not recorded; replay recomputes it, so an older recording
// containing a vfork replayed under the new rule could run a different
// schedule, although no event shape changed.
// 0x127 -> 0x128: on ptrace, `prctl(PR_SET_CHILD_SUBREAPER)` and
// `PR_GET_CHILD_SUBREAPER` run live in record and replay alike instead of
// failing with ENOSYS, and the scheduler re-parents orphans to a child
// subreaper (https://github.com/rrnewton/hermit/issues/3997). An older
// recording saw ENOSYS for both calls; this replayer would run them and could
// take another branch and a different schedule, although no event shape
// changed.
// 0x128 -> 0x129: record and replay set
// `supports_blocked_wait_signal_interruption`, so the scheduler models
// signal targets as `hermit run` does on ptrace
// (https://github.com/rrnewton/hermit/issues/3963). A thread that a committed
// signal wakes out of a backgrounded call rejoins at the release barrier, a
// precise FUTEX_WAIT or an rt_sigtimedwait ends only for a signal that would end
// it on Linux, and an emulated pause or nanosleep ends for another thread's
// signal. (poll, epoll_wait, select and pselect6 are logged background calls
// here, which the kernel itself ends.) Replay recomputes all of these, so an
// older recording replayed here could run a different schedule, although no
// event shape changed.
// 0x129 -> 0x12a: a SIGCHLD the scheduler sends at a commit point (a child's
// child-exit timer, or a POSIX timer) ends a precise FUTEX_WAIT that catches
// it, as on Linux, where it was held until the call returned
// (https://github.com/rrnewton/hermit/issues/4005). Replay recomputes precise
// futex results, so an older recording replayed here could take the other
// branch, although no event shape changed (Codex review of
// https://github.com/rrnewton/hermit/pull/4039).
// 0x12a -> 0x12b: on ptrace, a clone without CLONE_THREAD and with a
// non-SIGCHLD exit signal is its own process to the Tool, with its own pid and
// its kernel parent (https://github.com/rrnewton/hermit/issues/4012). Detcore
// recomputes calls that name that process (getpid-based prlimit, its exit and
// its parent's notification) from it, so an older recording replayed here
// could take another branch, although no event shape changed.
// 0x12b -> 0x12c: a precise FUTEX_WAIT woken for a signal that is no longer
// pending for it re-reads its word and answers EAGAIN if the word changed
// (EFAULT if unreadable), where it answered 0 as a wakeup; Linux's woken waiter
// reaches the same EAGAIN through -ERESTARTSYS and the restarted wait. A signal
// still pending for it is answered before the word is compared
// (https://github.com/rrnewton/hermit/issues/4033). Replay recomputes
// precise futex results, so an older recording replayed here could see another
// result and take another branch, although no event shape changed.
// 0x12c -> 0x12d: a precise FUTEX_WAIT or FUTEX_WAIT_BITSET checks its timeout
// and bitset before the word, and reads the word with user-mode permissions, as
// Linux's `futex_wait_setup` does: EFAULT for an unmapped or PROT_NONE word,
// where the tracer's read gave EIO or compared a PROT_NONE word's value
// (https://github.com/rrnewton/hermit/issues/4030). Replay recomputes precise
// futex results, so an older recording replayed here could see another errno
// and take another branch, although no event shape changed (Codex review of
// https://github.com/rrnewton/hermit/pull/4061).
// 0x12d -> 0x12e: a pidfd_send_signal to a process with one live thread tells
// the scheduler the signal is pending for that thread, as kill does, so a
// receiver parked in a blocking call is woken to take it
// (https://github.com/rrnewton/hermit/issues/4099). Replay recomputes
// the schedule, so an older recording replayed here could be scheduled
// differently, although no event shape changed.
// 0x12e -> 0x12f: a kill to a zombie (exited, its parent can still wait for
// it) answers 0, as Linux's kill_pid_info does, where it answered ESRCH; a
// kill(pid, 0) to an exited process answers from the same model; and an
// rt_sigaction(SIGCHLD) tells the scheduler whether the process now reaps its
// children automatically (https://github.com/rrnewton/hermit/issues/4091).
// Replay recomputes these answers and the schedule, so an older recording
// replayed here could see another result and take another branch, although
// no event shape changed.
// 0x12f -> 0x130: `epoll_pwait` is recorded with the event `epoll_wait`
// records, and replay serves it from the recording. It used to run live in
// record and replay alike, so an older recording holds no event for it and this
// replayer would desynchronize at the first one.
// 0x130 -> 0x131: an rt_sigqueueinfo to a zombie is forwarded to the kernel,
// which checks the siginfo and then finds the zombie (0), where it answered
// ESRCH (https://github.com/rrnewton/hermit/issues/4091). Replay recomputes
// the answer, so an older recording replayed here could see another result
// and take another branch, although no event shape changed.
// 0x131 -> 0x132: a process-directed signal naming a live non-leader thread's
// id goes to that thread's process, as Linux's kill_pid_info does, where it
// answered ESRCH (https://github.com/rrnewton/hermit/issues/4094). Replay
// recomputes the answer, so an older recording replayed here could see another
// result and take another branch, although no event shape changed.
// 0x132 -> 0x133: record readmits a finished background call while the only
// runnable work queued is threads that yielded and pollers, where it used to
// wait for every yielder to stop (https://github.com/rrnewton/hermit/issues/4092).
// Replay follows the logged readmission turn only once its gate opens, and an
// older replayer's gate stays shut in that state, so it could not consume the
// readmission: it would refuse, or hang behind a yielder that never stops
// (Codex review of https://github.com/rrnewton/hermit/pull/4120).
// 0x133 -> 0x134:
// a masked or zero-timeout ppoll on a stack with no scratch below its red zone
// stages its private timeout and mask in the red zone, where it returned EFAULT
// and recorded nothing, and a masked record/replay pselect6 that replay could
// not deliver an interruption of is refused
// (https://github.com/rrnewton/hermit/issues/4113,
// https://github.com/rrnewton/hermit/issues/4112). An older recording of such a
// ppoll holds no event for the call, so this replayer would desynchronize at it
// (Claude review of https://github.com/rrnewton/hermit/pull/4127).
// 0x134 -> 0x135: an rt_sigqueueinfo to a gone process makes the kernel check
// its siginfo (EFAULT, E2BIG, EPERM) before answering ESRCH, where Detcore
// answered ESRCH first; an rt_sigqueueinfo existence check (signal 0) answers
// from the same exit model (https://github.com/rrnewton/hermit/issues/4124).
// Replay recomputes the answer, so an older recording replayed here could see
// another result and take another branch, although no event shape changed.
// 0x135 -> 0x136: on ptrace, a guest-sent SIGKILL retires its victims at the
// sending turn instead of at their host-timed deregistration
// (https://github.com/rrnewton/hermit/issues/3994). Turn and wait selection
// are not recorded; replay recomputes them, so an older recording replayed
// under the new rule could run a different schedule. The metadata also gains
// `replay_refused`, which an older replayer would not check.
// 0x136 -> 0x137: `epoll_pwait2` is recorded with the event `epoll_wait`
// records, and replay serves it from the recording; it ran live before
// (https://github.com/rrnewton/hermit/issues/4088).
// 0x137 -> 0x138: a guest send of a default-stop signal records SIGHUP and
// SIGCONT as host-timed for every process, which an orphaned process group
// can receive at an exit's physical moment
// (https://github.com/rrnewton/hermit/issues/4111), so no gated wait ends for
// them afterwards. Replay recomputes the schedule, so an older recording
// replayed here could see such a wait end, although no event shape changed.
// Record and replay refuse the newly admitted signal to the sender's own
// process (https://github.com/rrnewton/hermit/issues/4034), so that change
// alters no recording.
// 0x138 -> 0x139: pidfd_send_signal with a PIDFD_SIGNAL_THREAD or
// PIDFD_SIGNAL_THREAD_GROUP flag, or through a /proc/<pid> directory, is
// forwarded, where Detcore answered EINVAL or EBADF without an event
// (https://github.com/rrnewton/hermit/issues/4108). An older recording holds no
// event for such a call, so this replayer would desynchronize at it.
// 0x13b -> 0x13c: pidfd_send_signal through the PIDFD_SELF_THREAD or
// PIDFD_SELF_THREAD_GROUP sentinel is forwarded, where Detcore answered EBADF
// without an event (https://github.com/rrnewton/hermit/issues/4147). An older
// recording holds no event for such a call, so this replayer would
// desynchronize at it.
// 0x13c -> 0x13d: timer_create with SIGEV_THREAD_ID answers EINVAL for a
// thread outside the caller's process (and for an invalid notify value, where
// it answered ENOSYS), and the timer's expirations go to that thread alone,
// dropped once it has exited, where they went to the whole process
// (https://github.com/rrnewton/hermit/issues/4164). Replay recomputes both, so
// an older recording replayed here could see different answers and deliveries.
// 0x13d -> 0x13e: a vfork child that Detcore backgrounded, and that the vfork
// gate waits for while every queued thread is excluded, is readmitted as soon
// as its call finishes, without a rejoin entry: before it, no turn can commit
// (https://github.com/rrnewton/hermit/issues/4163). An older recorder spun
// forever in that state, and replay recomputes the schedule, so an older
// recording replayed here could see the readmission where its recorder did
// not.
// 0x13e -> 0x13f: a guest in a nested PID namespace has its pids translated
// (https://github.com/rrnewton/hermit/issues/4155,
// https://github.com/rrnewton/hermit/issues/4090): kill and its relatives
// deliver where they answered ESRCH, fork returns the nested pid, waits reap
// where they answered ECHILD, the init's own default signals are dropped, and
// orphans go to the nested init. Replay recomputes these, so an older
// recording of such a guest could diverge.
// 0x13f -> 0x140: a record/replay pselect6 that may wait reads its temporary
// mask at the call's entry, where Linux copies it, and recording waits on a
// private copy; replay read it after the grant
// (https://github.com/rrnewton/hermit/issues/4095). An older recording whose
// sibling rewrote the mask between the two can replay differently here.
// 0x140 -> 0x141: sched_getaffinity accepts any length that is a nonzero
// multiple of sizeof(long), as Linux does for one CPU, and copies and returns
// min(len, 16), where it answered EINVAL below 16 bytes
// (https://github.com/rrnewton/hermit/issues/4160). Replay answers the call
// itself, so an older recording that saw EINVAL would see success here.
// 0x141 -> 0x142: a signal that another task sends ends a restartable call
// that Detcore polls internally (a blocking pipe read or write, readv, recv,
// send, accept4, connect, and the legacy wait4 polling) when the kernel would
// deliver it, where the poll ignored it and retried
// (https://github.com/rrnewton/hermit/issues/4187). The recorder logs each
// polled EAGAIN but not the scheduler's signaled answer, so recordings made
// before and after this change do not replay on each other's replayer.
// 0x142 -> 0x143: epoll_ctl is recorded, and replay answers it from the
// recording (https://github.com/rrnewton/hermit/issues/31). An older recording
// has no event for it.
// 0x143 -> 0x144 (https://github.com/rrnewton/hermit/pull/4131):
// a child-exit SIGCHLD the scheduler sends ends an emulated pause or nanosleep
// only when the thread's mask leaves it unblocked and it is caught or
// default-fatal, and a still-queued sleep is woken for it
// (https://github.com/rrnewton/hermit/issues/4126). Replay recomputes such a
// sleep's result, so an older recording of a blocked or default SIGCHLD during
// a nanosleep holds the EINTR it used to return, and this replayer would answer
// 0: a successful replay with different output (Codex review of
// https://github.com/rrnewton/hermit/pull/4131).
// 0x144 -> 0x145: an fcntl that writes its result through its argument
// (F_GETOWN_EX, which glibc uses for F_GETOWN; F_GETLK, F_GETLK64,
// F_OFD_GETLK; the write-hint queries) records the bytes it wrote, and replay
// writes them back (https://github.com/rrnewton/hermit/issues/2289). An older
// recording has no such event.
// 0x145 -> 0x146: a successful exec takes back the POSIX timer signals
// Detcore sent that are still queued, as Linux discards them
// (flush_itimer_signals; https://github.com/rrnewton/hermit/issues/4184),
// where they survived the exec and reached the new image. Replay recomputes
// this, so an older recording replayed here could see a delivery its recorder
// saw and this replayer drops.
// 0x146 -> 0x147: while a vfork barrier stands, the scheduler selects other
// runnable threads when no barrier child is queued to run a turn and none is in
// the background (each is blocked on another thread or polling a call that is
// not ready) (https://github.com/rrnewton/hermit/issues/4194). A polling child
// used to run alone; replay recomputes the schedule, so an older recording of a
// vfork child that polled for a host event, with other threads runnable, could
// replay differently. A backgrounded child is still waited for, as before.
// 0x147 -> 0x148: get_mempolicy answers as a one-node Linux machine
// (https://github.com/rrnewton/hermit/issues/4214): MPOL_F_MEMS_ALLOWED fills
// the node mask with node 0 and the default policy's mask is written empty,
// where Detcore left the guest's buffer unwritten, and flag combinations Linux
// refuses are EINVAL, where Detcore answered 0. Replay answers the call
// itself, so an older recording of such a call would replay with different
// answers.
// 0x148 -> 0x149: when the guest's CPUID comes from Detcore's table,
// /proc/cpuinfo describes that virtual CPU, generated from the table, where it
// showed the host's model, flags and caches
// (https://github.com/rrnewton/hermit/issues/4161). Record virtualizes CPUID,
// and Detcore renders procfs over the recorded bytes during recording and
// again during replay, so an older recording would replay with different bytes.
// 0x149 -> 0x14a: the procfs files that describe the kernel and its fixed
// limits (/proc/version, /proc/cmdline and 12 kernel and vm sysctls)
// are procfs files whose contents Detcore fixes from its machine description
// (https://github.com/rrnewton/hermit/issues/4266), where they were ordinary
// files whose host bytes were recorded as read. Replay serves a classified
// procfs file itself, so an older recording of a read of one would replay
// with different events.
// 0x14a -> 0x14b: a guest's thread-directed SIGCHLD (tgkill, pthread_kill,
// pthread_sigqueue) that the sender's turn recorded ends a precise futex wait, before or after the wait
// parks, when the waiter's mask leaves it unblocked and it is caught
// (https://github.com/rrnewton/hermit/issues/4132). The same copy has ended an
// emulated pause or nanosleep since
// https://github.com/rrnewton/hermit/pull/4177, which changed those results
// with no bump of its own; this one covers both. Replay recomputes both
// results, so an older recording of such a send would replay with the wait or
// the sleep ended early: a successful replay with different output.
// 0x14b -> 0x14c: under record, a vfork child whose call runs in the
// background no longer stops every other thread; it is readmitted as soon as
// the call finishes and the turn is written to the rejoin log, which replay
// follows (https://github.com/rrnewton/hermit/issues/4211). An older recording
// has no rejoin entry for such a readmission, so this replay could not follow
// it.
// 0x14c -> 0x14d: the kernel's tables (/proc/interrupts, softirqs, zoneinfo,
// meminfo, modules and 16 others) are fixed files that Detcore renders from
// its machine description with no kernel read
// (https://github.com/rrnewton/hermit/issues/4266), where Detcore sanitized
// the host's file and kept its shape: its interrupt names, zones and one
// column per host CPU. And every open whose spelling Detcore does not
// classify (nearly every open outside /proc and /sys) now records a readlink
// of the descriptor, which replay answers, so both runs classify it alike. An
// older recording would replay with different bytes and events.
// 0x14d -> 0x14e: a child-exit SIGCHLD the scheduler sends a parked precise
// futex waiter is placed at that commit point, so the waiter's woken turn is
// granted ahead of a runnable sibling rather than deferred behind it, and the
// waiter, not the sibling, takes the signal and returns EINTR
// (https://github.com/rrnewton/hermit/issues/4304). Replay recomputes the
// schedule and futex results, so an older recording of such an exit would
// replay with the handler in another thread and a different futex result.
// 0x14e -> 0x14f: a timer's process-directed signal (alarm, an itimer, a
// POSIX timer) is sent to a thread that does not block it, not to the thread
// that armed it or the one chaos drew when that thread blocks it, and that
// thread is the one woken (https://github.com/rrnewton/hermit/issues/4320).
// Replay recomputes the send, so an older recording of a timer whose arming
// thread blocked its signal would replay with another thread woken. And a
// background rt_sigsuspend that the host reports as ERESTARTSYS returns
// ERESTARTNOHAND, the only result Linux's rt_sigsuspend has, so an older
// recording of one would replay with a different result and restart.
// 0x14f -> 0x150: a robust futex word that one exit's walk finds owned by its
// dying owner reads as marked FUTEX_OWNER_DIED for the rest of that exit, as
// Linux's own store makes it (https://github.com/rrnewton/hermit/issues/4238).
// A word reached twice, through an alias or an entry that is its own
// successor, was woken again, waking a second waiter Linux leaves to time out.
// Replay recomputes the wakes, so an older recording of such an exit would
// replay with one wake fewer: a successful replay with different output.
// 0x150 -> 0x151 (taken at land time, as the reservation file's land-time
// numbering rule gives a ready change HIGHEST_SHIPPED + 1): a pause or
// nanosleep that a child-exit SIGCHLD from the scheduler wakes is resumed
// first, as a woken futex waiter is, so the sleeper, not a running sibling,
// takes the signal and returns EINTR
// (https://github.com/rrnewton/hermit/issues/4333). Replay recomputes the
// schedule, so an older recording of such an exit would replay with the
// handler in another thread and the sleep still asleep.
// 0x151 -> 0x152 (taken at land time, as the reservation file's land-time
// numbering rule gives a ready change HIGHEST_SHIPPED + 1): a call that looks
// up a /proc name outside the --proc level (kallsyms, sysvipc,
// sys/kernel/core_pattern, ...) is issued with that name replaced by one
// procfs cannot hold, so its recorded answer is Linux's for a missing name
// (https://github.com/rrnewton/hermit/issues/4266). An older recording holds
// the kernel's answer for the name itself.
// 0x152 -> 0x153 (taken at land time, as the reservation file's land-time
// numbering rule gives a ready change HIGHEST_SHIPPED + 1): `minimal` is the
// default /proc level, and a recording stores its level (`record start
// --proc`), which its replay runs at
// (https://github.com/rrnewton/hermit/issues/4266). An older recording ran at
// `standard` without saying so, and would replay at `minimal`, where the
// standard level's names are missing.
// 0x153 -> 0x154 (taken at land time, as the reservation file's land-time
// numbering rule gives a ready change HIGHEST_SHIPPED + 1): a call outside the
// schedule that begins while a signal the scheduler sent, and every thread
// blocked, waits in the shared queue, and that the call's mask admits and the
// process catches, is armed for the release barrier at its grant and rejoins
// at a fixed point (https://github.com/rrnewton/hermit/issues/4234). Under
// record it was readmitted through the rejoin log instead, so an older
// recording would replay with that call rejoining at another turn.
// 0x154 -> 0x155 (taken at land time, as the reservation file's land-time
// numbering rule gives a ready change HIGHEST_SHIPPED + 1): a recording can carry the x86-64-v3 CPU profile and the
// host xstate facts its guest's CPUID leaf 0xD and XCOMP answers came from
// (https://github.com/rrnewton/hermit/issues/4243). An older replayer would
// ignore them and replay a v3 recording against the v2 table, so its guest
// would see a different CPU.
// 0x155 -> 0x156: a call that looks up a name in a process's or a thread's
// directory outside the --proc level (limits, wchan, mem, attr, ...) is
// issued with that name replaced by one procfs cannot hold, as for the
// system-wide names at 0x152 (https://github.com/rrnewton/hermit/issues/4266).
// An older recording holds the kernel's answer for the name itself.
// 0x156 -> 0x157 (taken at land time, as the reservation file's land-time
// numbering rule gives a ready change HIGHEST_SHIPPED + 1): a standard
// signal Linux discards when it is sent (ignored, default-ignored with no
// handler, or uncaught to a PID namespace's init) no longer ends a futex wait,
// a sleep, a waitid, or an rt_sigtimedwait or signalfd take once a handler is
// installed, though ptrace still queues its copy; the scheduler records each
// send's fate in its turn (https://github.com/rrnewton/hermit/issues/4293).
// Replay recomputes these results, so an older recording of such a send would
// replay with the wait ended early: a successful replay with different output.
// 0x157 -> 0x158 (taken at land time, as the reservation file's land-time
// numbering rule gives a ready change HIGHEST_SHIPPED + 1): Detcore answers
// readlink of the /proc links it knows the targets of (self, thread-self,
// mounts, net, the caller's namespace links) without a system call, and reads
// the caller's descriptor link spelled through its thread as
// /proc/thread-self/fd/N (https://github.com/rrnewton/hermit/issues/4266). An
// older recording holds a kernel readlink of the guest's own spelling for each
// of those.
// 0x158 -> 0x159 (taken at land time, as the reservation file's land-time
// numbering rule gives a ready change HIGHEST_SHIPPED + 1): /proc/<pid>/cgroup
// is a procfs file whose every hierarchy reads as for a process in the root
// cgroup (https://github.com/rrnewton/hermit/issues/4378), where it was an
// unclassified open that recorded a readlink of its descriptor and the host's
// bytes. Replay serves a classified procfs file itself, so an older recording
// of a read of one would replay with different events.
// 0x159 -> 0x15a (taken at land time, as the reservation file's land-time
// numbering rule gives a ready change HIGHEST_SHIPPED + 1; reserved as
// 0x15a): /proc/loadavg is a fixed procfs file, whose bytes come from
// Detcore's table with no kernel read, also under record/replay
// (https://github.com/rrnewton/hermit/issues/4213). An older recording holds
// the captured kernel read, which a new replay never takes, so it would go
// out of step.
// 0x15a -> 0x15b (taken at land time, as the reservation file's land-time
// numbering rule gives a ready change HIGHEST_SHIPPED + 1): a pause or
// nanosleep that a child-exit SIGCHLD wakes, in a process whose send window is
// unusable, claims the signal in record and replay as it does in a plain run,
// unless another thread outside the schedule could take it
// (https://github.com/rrnewton/hermit/issues/4343). An older recording of such
// an exit holds the sleep returning 0 or never waking, and would replay
// against a schedule in which it returns EINTR.
// 0x15b -> 0x15c (taken at land time, as the reservation file's land-time
// numbering rule gives a ready change HIGHEST_SHIPPED + 1): under record and
// replay a background read whose descriptor number a later close,
// close_range, dup2 or dup3 replaces before the read enters the kernel, or
// which was not open at its grant, keeps a woken sleep from claiming its
// SIGCHLD (https://github.com/rrnewton/hermit/issues/4410). An older
// recording of such a sleep holds the claim, which a new replay would not make.
// 0x15c -> 0x15d (taken at land time, as the reservation file's land-time
// numbering rule gives a ready change HIGHEST_SHIPPED + 1; reserved as
// 0x15d): /proc/uptime is a procfs file Detcore renders
// (https://github.com/rrnewton/hermit/issues/4213), and a /proc/uptime the
// kernel opened (under record and replay, after chroot) now takes Detcore's
// rendered-file path for readv, preadv, preadv2 and lseek. A vectored read of
// it records a capture where an older binary refused it with ENOSYS, so an
// older recording containing one would replay out of step.
// 0x15d -> 0x15e (taken at land time, as the reservation file's land-time
// numbering rule gives a ready change HIGHEST_SHIPPED + 1; reserved as
// 0x15e): clone3 with set_tid asking for an id a task of the run had, other
// than the pid of the caller's own zombie child, is refused
// (https://github.com/rrnewton/hermit/issues/4370). An older recording in
// which such a clone3 succeeded would replay to the refusal.
// 0x15e -> 0x15f (taken at land time; https://github.com/rrnewton/hermit/issues/4273,
// R2b-1): pipe read/write/writev woken by a kept signal decided in the sender's
// turn. REVERTED by 0x160.
// 0x15f -> 0x160 (taken at land time, HIGHEST_SHIPPED + 1): the 0x15f change is
// reverted, because its writev turn rule ended an atomic writev to a full pipe
// with a short count with no signal involved (writev_determinism's atomic
// full-pipe case: 4096 of 4096+ written, Linux blocks and completes it). Pipe
// calls woken by signals decide as they did at 0x15e; a 0x15f recording of
// such a wake would replay to another result, so the version moves forward.
// 0x160 -> 0x161 (taken at land time, HIGHEST_SHIPPED + 1; reserved as
// 0x160): a pidfd from clone(CLONE_PIDFD) or clone3's pidfd field is tracked
// as pidfd_open's is (https://github.com/rrnewton/hermit/issues/4430), so
// pidfd_send_signal through it is forwarded and recorded where Detcore
// answered EBADF without recording anything. An older recording holding such
// a send would replay out of step.
// 0x161 -> 0x162 (taken at land time, HIGHEST_SHIPPED + 1; reserved as
// 0x163): Detcore sends a parent-death signal (PR_SET_PDEATHSIG with a
// standard signal other than SIGKILL, SIGSTOP and SIGALRM) itself when the
// parent thread leaves, and arms the kernel with 0
// (https://github.com/rrnewton/hermit/issues/4440). An older recording of
// such a prctl or of the kernel's signal would replay out of step.
// 0x162 -> 0x163 (taken at land time, as the reservation file's land-time
// numbering rule gives a ready change HIGHEST_SHIPPED + 1; reserved as
// 0x15f): /proc/stat is a procfs file Detcore renders
// (https://github.com/rrnewton/hermit/issues/4213), and a /proc/stat the
// kernel opened (under record and replay, after chroot) now takes Detcore's
// rendered-file path for readv, preadv, preadv2 and lseek, as /proc/uptime
// did at 0x15d. A vectored read of it records a capture where an older binary
// refused it with ENOSYS, so an older recording containing one would replay
// out of step; and every read of it shows Detcore's layout, not the host's
// lines, so an older recording's guest saw other bytes.
// 0x163 -> 0x164 (taken at land time, HIGHEST_SHIPPED + 1): R2b-1 relanded
// (https://github.com/rrnewton/hermit/issues/4273): a pipe read, a pipe write
// or a pipe writev woken by a kept signal ends as Linux's does, and a pipe
// writev makes its first attempt in the slice of its own entry, so the kernel
// imports the iovec array the call began with. (The 0x15f writev requested a
// turn first and then read the array again, so another thread's rewrite in
// that turn changed the bytes an atomic writev to a full pipe wrote:
// writev_determinism's atomic full-pipe case.) Replay recomputes these
// results, so an older recording of such a wake would replay to another
// result.
// 0x164 -> 0x165 (taken at land time, as the reservation file's land-time
// numbering rule gives a ready change HIGHEST_SHIPPED + 1): sendfile records
// the bytes it copied and where its input stopped, and replay applies them
// instead of copying again (https://github.com/rrnewton/hermit/issues/4416).
// An older recording holds sendfile's count alone, which a new replay cannot
// read as its event.
// 0x165 -> 0x166 (taken at land time, HIGHEST_SHIPPED + 1): a joiner woken by
// a thread's CLONE_CHILD_CLEARTID is admitted at the next run-queue drain, in
// DetTid order with the other admissions, where it was pushed at once
// (https://github.com/rrnewton/hermit/issues/4362, part 2 step 0b). That moves
// it behind a lower-DetTid admission already pending, which turn selection,
// unrecorded, recomputes: an older recording could replay another order
// (Codex review of https://github.com/rrnewton/hermit/pull/4453, P2).
// 0x166 -> 0x167 (HIGHEST_SHIPPED + 1): a descriptor opened through one of
// the guest's own descriptor links (/proc/self/fd/N, /dev/fd/N and their
// thread and numeric spellings) records the path of descriptor N, not the
// link's spelling, so a name relative to it is looked up below that file as
// Linux looks it up (https://github.com/rrnewton/hermit/issues/4213,
// https://github.com/rrnewton/hermit/issues/4485). Under record and replay
// such a name is now classified, and checked against the --proc level, as
// the procfs file it is (a name outside the level is answered as absent
// before any open is recorded, where the alias spelling let the open reach
// the kernel), so an older recording with such an open would replay out of
// step.
// 0x167 -> 0x168 (taken at land time, HIGHEST_SHIPPED + 1): under record and
// replay, a POSIX timer's expiry is sent as an SI_TIMER record carrying the
// timer's id and si_value (rt_sigqueueinfo, rt_tgsigqueueinfo), not a bare
// kill or tgkill, so exec's own flush_itimer_signals removes it, and the
// scheduler no longer takes timer copies back at exec
// (https://github.com/rrnewton/hermit/issues/4262). An older recording's
// guest saw si_code 0 and no si_value for such a signal, and a replay would
// show it SI_TIMER.
// 0x168 -> 0x169 (reserved as 0x169): /proc/cpuinfo is a procfs file Detcore
// renders where it answers the guest's CPUID instruction from its own table
// (CPUID virtualized and intercepted;
// https://github.com/rrnewton/hermit/issues/4213), and there a /proc/cpuinfo
// the kernel opened (under record and replay, after chroot) takes Detcore's
// rendered-file path for readv, preadv, preadv2 and lseek, as /proc/stat did
// at 0x163. A vectored read of it records a capture where an older binary
// refused it with ENOSYS, so an older recording containing one would replay
// out of step.
// 0x169 -> 0x16a (reserved as 0x16a): a relative name below a directory
// descriptor Detcore has no record of (one received over SCM_RIGHTS on
// ptrace or KVM) is the kernel's lookup where Detcore answered EBADF before
// the recorder (https://github.com/rrnewton/hermit/issues/4213, K1-0), so an
// openat, stat, access or readlinkat through such a descriptor is now
// recorded, and an older recording containing one would replay out of step.
// 0x16a -> 0x16b was K3a (the recorded container mount table), shipped in
// f8a824cf and reverted in ec169b91. 0x16b -> 0x16c (no format change from
// 0x16a): this tree has no mount table, so it takes a new label rather than
// reusing 0x16b. A K3a recording is then refused by the exact-match gate
// instead of being replayed without its table, and the shipped 0x16b label is
// not moved backward.
// 0x16c -> 0x16d: K3a again (https://github.com/rrnewton/hermit/issues/4213):
// a recording carries its container's mount table, and Detcore serves
// /proc/<pid>/mountinfo and /proc/<pid>/mounts (and /proc/mounts) from it in
// place of the kernel's bytes. A mounts file is now a procfs file Detcore
// serves from a snapshot, where it was read through to the kernel, and
// neither file captures the kernel's bytes, so an older recording that reads
// one would replay out of step.
// 0x16d -> 0x16e (number to be set at land): a restartable call on an
// internal pipe or socket (read, readv, recv*, accept4, the scalar pipe
// write) blocks every blockable signal before its attempt when a signal is
// pending (R2b-2 stage 2, https://github.com/rrnewton/hermit/issues/4273), so
// a pending signal no longer stops the recorded attempt: the attempt's result
// is recorded where an older recording has the stopped attempt's ERESTARTSYS,
// and an older recording containing one would replay out of step.
// 0x16e -> 0x16f: Detcore keeps only the guest's own rows of /proc/locks,
// matching OFD and flock rows against the locks the guest's own open file
// descriptions hold, which their fdinfo names. After every successful
// F_OFD_SETLK or F_OFD_SETLKW, every flock call, and every successful
// pidfd_getfd, Detcore reads the descriptor's /proc/self/fdinfo through the
// recorder (an openat, its reads and a close), and replay matches the
// recorded /proc/locks rows against those recorded bytes. An older recording
// has no such events there and would replay out of step.
// 0x16f -> 0x170 was R2b-2 stage 3 (a recorded private SIGCHLD ends gated
// waits and pipe calls), shipped in 4381d927 and reverted in a6fb8ad0.
// 0x170 -> 0x171 (no format change from 0x16f): this tree does not end those
// calls on a recorded private SIGCHLD, so it takes a new label rather than
// reusing 0x170. A stage 3 recording is then refused by the exact-match gate
// instead of being replayed to other results, and the shipped 0x170 label is
// not moved backward.
// 0x171 -> 0x172: replay recomputes which /proc/locks rows are the guest's
// from the recorded raw rows and fdinfo reads, and that decision changed
// after 0x16f's format shipped: the descriptor-table ledger (d8117115) stops
// a description counting when no guest table references it and hides what it
// cannot follow, an fdinfo that cannot be opened or read no longer stops the
// run at the lock call but at the next /proc/locks read while that
// description is still referenced, and the fdinfo is read through
// /proc/thread-self. A 0x16f or 0x171 recording would replay different guest
// bytes, or refuse where it recorded a run that went on, so it is refused
// here instead.
// 0x172 -> 0x173 (R2b-2 stage 3 re-landed; 0x170's format under a new
// label): a `SIGCHLD` a guest sent a thread, which the schedule recorded in
// its private queue, ends that thread's gated wait (poll, ppoll, epoll_wait,
// epoll_pwait, rt_sigtimedwait) and its restartable pipe read, readv or
// scalar write, as on Linux, where it was held until the call returned
// (https://github.com/rrnewton/hermit/issues/4273). Such a turn also blocks
// signals in place before its timerfd publication. The recorded decisions
// change, so an older recording containing one would replay out of step.
// 0x173 -> 0x176 (reserved as 0x176; 0x174 and 0x175 are reserved by other
// lanes, and whichever lands later takes HIGHEST_SHIPPED + 1): Detcore reads
// a description's fdinfo after a lock call only through an anchor proved to
// be procfs. The recorded sequence is now an openat of the guest's /proc
// (O_PATH), its fstatfs and fstat, an openat2 of thread-self/fdinfo/<fd>
// beneath it (RESOLVE_BENEATH | RESOLVE_NO_XDEV), that entry's fstat, the
// reads and two closes, where an older recording holds one openat of
// /proc/thread-self/fdinfo/<fd>, so it would replay out of step.
// 0x176 -> 0x177 (reserved as 0x175; taken at land time as HIGHEST_SHIPPED + 1
// after 0x176 shipped first): record/replay retains ptrace's actual
// timer-delivery capability, so its stored Config and preemption.timer_enabled
// summary report the supported mechanism. The shared timer gate preserves
// capable ptrace arming and logical expiry, while timerless configurations no
// longer issue physical arms/rearms or manufacture skid state. This
// observable-behavior correction takes a new label even though the event
// layout is unchanged.
// 0x177 -> 0x178 (reserved as 0x178; 0x177 is the dbt lane's, landed as
// 9231425b): the procfs anchor's fix-forward also runs fstatfs on the opened
// fdinfo entry (it must be procfs too, so a sibling's dup2 over the anchor's
// descriptor number cannot pass) and closes the entry on every path, so the
// recorded sequence after each lock call is now the anchor's openat, fstatfs
// and fstat, the openat2, the entry's fstatfs and fstat, the reads and two
// closes. A 0x176 or 0x177 recording has no entry fstatfs and would replay
// out of step.
// 0x178 -> 0x179 (reserved as queue hint 0x17b in minibeads dh-gxmvo; takes
// HIGHEST_SHIPPED + 1 at land): a vfork parent resumes at its child's
// successful exec or exit, as Linux resumes it (`vfork(2)`), instead of once
// nothing else can run, and record logs that readmission in the rejoin log at
// step 2a. Every recording of a vfork now holds a different schedule, so an
// older one would replay out of step at its first vfork.
// 0x179 -> 0x17a (taken at land time as HIGHEST_SHIPPED + 1; reserved as
// 0x17a): fresh-image DBT Tool start and postexec now run before the first
// application instruction with its actual entry PC and live SP. Earlier images
// admitted those hooks at their first syscall, after guest instructions had
// executed. The lifecycle timing/context is observable even with an unchanged
// wire layout, so recordings require a new behavior version.
// 0x17a -> 0x17b: the vfork rejoin (0x179, 7ff8743b) is reverted, because it
// broke record/replay of make -jN (minibeads dh-ojrf): a vfork parent is again
// held until nothing else can run, and the rejoin log entries are gone. A
// recording made with the rejoin is refused by the exact-match gate.
// 0x17b -> 0x17c (takes HIGHEST_SHIPPED + 1 at land): a thread readmitted from
// a blocking pool whose call a signal ended keeps that call's temporary mask
// until its continuation turn (`continuation_masks`), instead of the kernel's
// SigBlk, which replay does not share with record (minibeads dh-ojrf). Replay
// now chooses the SIGCHLD taker, a timer signal's fate and a discard as record
// did, so an older recording could replay a different order there.
// 0x17c -> 0x17d (takes HIGHEST_SHIPPED + 1 at land): the vfork rejoin
// re-lands on the continuation-mask fix: a vfork parent again resumes at its
// child's successful exec or exit (`vfork(2)`), with the readmission logged at
// step 2a, so every recording of a vfork holds a different schedule.
// 0x17d -> 0x17e (taken at land time, HIGHEST_SHIPPED + 1): a signal that stops
// a call's first injection (its mask or action probe) before the probe runs now
// makes the call restart after delivery (-ERESTARTNOINTR), as if the signal came
// first (https://github.com/rrnewton/hermit/issues/4526), where the call failed
// with the probe's -ERESTARTSYS. A recording made before this holds that EINTR
// and would replay out of step.
// 0x17e -> 0x17f (taken at land time, HIGHEST_SHIPPED + 1): the remaining
// first-probe sites restart too (masked epoll_pwait2, zero-timeout masked ppoll,
// record/replay pselect6's entry read), and masked ppoll, epoll_pwait2 and
// rt_sigtimedwait read the virtual clock after their first probe instead of
// before it (https://github.com/rrnewton/hermit/issues/4526). A recording made
// before this can hold the not-run probe's EINTR at those entries.
// 0x17f -> 0x180 (HIGHEST_SHIPPED + 1 when it lands): a signal delivery that
// continues the thread's previous handler (no resumption by the scheduler in
// between) runs before the other threads under record and replay too
// (https://github.com/rrnewton/hermit/issues/4505). A recording whose guest
// is signaled again before a handler returns now has a different schedule,
// and an older recording would replay out of step.
// 0x180 -> 0x181 (reserved in minibeads dh-gxmvo as 0x17e; 0x17e, 0x17f and
// 0x180 were taken at land by c4de94bb, 4de8f523 and 1e5ebe34, so this takes
// HIGHEST_SHIPPED + 1): after the read whose length shows it reached the end
// of the kernel's lock list, the /proc/locks capture drops only the records
// whose granted lock is one already captured (the rows the kernel prints
// again, renumbered, when the host adds a lock between two reads, whatever
// their waiters) and keeps every other record; main 50727c68 dropped all the
// bytes after that read, at 0x17d. The recorded calls and their layout are
// unchanged, but replay recomputes the guest's bytes from the recorded
// reads, as for the /proc/locks filter at 0x171 -> 0x172 above: a 0x17d,
// 0x17e, 0x17f or 0x180 recording (0x17d from before or after 50727c68)
// whose capture caught the race would replay different guest bytes, so it
// is refused here.
// 0x181 -> 0x182 (coordinator-assigned HIGHEST_SHIPPED + 1): private DBT
// client/runtime images now stay inside DynamoRIO's reserved arena instead
// of consuming application address space. Guest mappings can therefore use
// different addresses from an older runtime even though the record schema
// is unchanged; refuse old recordings rather than replay different values.
// 0x182 -> 0x183 (provisional dh-eowbq reservation in dh-gxmvo; coordinator
// rederives HIGHEST_SHIPPED + 1 at landing): authenticated DynamoRIO bootstrap
// PT_LOAD pages are runtime-private in the guest's maps view. The ownership
// snapshot/task-state layout grows, which can also shift later mappings.
// Replaying older recordings could produce different bytes or addresses.
// 0x183 -> 0x184 (provisional dh-ldymk reservation in dh-gxmvo; coordinator
// rederives at landing): project existing runtime-private ownership from whole
// smaps sections and refuse unsupported mixed-VMA accounting.
// 0x184 -> 0x185 (provisional: 0x185 is HIGHEST_SHIPPED + 1 at this base; the
// lander re-checks HIGHEST_SHIPPED + 1 at land): Detcore classifies a random
// device by its device number, character 1:8 or 1:9, whatever spelling reached
// it, and under record and replay takes that number from an `fstat` recorded
// after every open that is not O_PATH. An older recording read an alternate
// spelling (/dev//urandom, a symbolic link, /proc/self/fd/N) as recorded kernel
// reads and has no such `fstat`, while this replayer answers those reads from
// the seeded stream and expects the `fstat`; replaying it would print other
// bytes and fall out of step, so it is refused here
// (https://github.com/rrnewton/hermit/issues/4544).
// 0x185 -> 0x186 (reserved dh-8abwk / dh-gxmvo-c4f85c08835; coordinator
// confirms landing order): coherent runtime-private NUMA projection changes
// guest procfs bytes and refuses unsupported observation domains. ABI15 and
// private capture storage can also shift runtime layout. Older recordings must
// not replay with different values.
// 0x186 -> 0x187: a recording stores the schedule it ran under (`record start
// --chaos --seed=N`), and replay follows it. An older reader would replay a
// chaos recording under the default schedule and fall out of step, so it is
// refused here.
// 0x187 -> 0x188 (allocated at land time as HIGHEST_SHIPPED + 1, from the
// branch's provisional 0x18b): a send or receive with MSG_DONTWAIT on a socketpair end the guest
// left blocking runs once, as on Linux, where Detcore polled it until it
// stopped failing with EAGAIN. A recording of such a call that polled until
// another thread wrote holds those retries and the data, while this build
// returns the first EAGAIN to the guest and falls out of step. One that
// succeeded at once also took a polling turn that this build no longer
// takes, so its schedule differs. Both are refused here.
// 0x188 -> 0x189 (renumbered at land time from the branch's 0x18e, the next
// HIGHEST_SHIPPED + 1 in this train): the recorder stores a
// poll's raw ERESTARTSYS, and this change maps a recorded ERESTARTSYS
// to ERESTARTNOHAND instead of rerunning the poll, so an old recording
// can replay a different result.
// 0x189 -> 0x18a (ledger-assigned for this change): each open file description
// of a random device reads a stream of its own, named by its opener and its
// table's count of random-device opens, where every one read the run seed's
// single stream from its start. An older recording's guest read the old
// bytes, while this replayer serves the new ones and falls out of step, so it
// is refused here.
// 0x18a -> 0x18b (ledger-assigned for this change): an epoll_wait, or an
// epoll_pwait or epoll_pwait2 without a mask, that Detcore runs in the kernel
// now waits with the signals the guest ignores blocked, in record and in replay
// (`IgnoredSignalShield`), so such a signal no longer ends it with EINTR. The
// scheduler reads that mask when it commits the wait, so an older recording,
// made under the guest's own mask, could choose another SIGCHLD taker or
// readmission point in replay; it is refused here.
// 0x18b -> 0x18c (0x18c reserved for the 4681 change by coord3): a `poll`,
// `select`, or `ppoll` or `pselect6` naming no mask, that Detcore runs in
// the kernel, now waits with the signals the guest ignores blocked, in
// record and in replay, so such a signal no longer ends it with a restart
// code. An older recording holds the restarts and was made under the
// guest's own mask; it is refused here.
// 0x18c -> 0x18f (ledger-assigned for this change; 0x18d is 4676's and 0x18e
// is reassigned by the ledger): a descriptor received over SCM_RIGHTS joins
// the open file its send modeled, named without asking the kernel, instead of
// getting a description of its own. An older recording's table holds other
// descriptions for those descriptors, so it is refused here.
// 0x18f -> 0x190 (ledger-assigned for this change in landing order; its
// reserved 0x18d could not be taken after 0x18f shipped): at a fatal
// signal's delivery Detcore now retires the process's other threads in that
// turn, where it left them to the host. An older recording's schedule has
// those threads running on, so it is refused here.
// 0x191 -> 0x193 (ledger-assigned 0x193 for this change; 0x192 is reserved
// for PMU-H): every /proc status file Detcore renders now shows TracerPid 0,
// by any path to the task, where it showed 1 on a task's own paths
// (/proc/self, /proc/thread-self). Detcore renders the status file over the
// recorded procfs bytes during recording and replay, so an older stream
// replayed under the new rendering would show the guest 0 where it read 1,
// and a guest that branches on the value, as a death test that looks for a
// debugger does, would diverge. It is refused here.
// 0x193 -> 0x195 (ledger-assigned 0x195 for this change; 0x194 is reserved
// for PMU-H): the kernel's restart of a poll a signal ended in the kernel is
// the guest's own restart_syscall, run in place and recorded with the poll's
// outputs, where it was a poll Detcore injected in its stead. A recording
// holds restart_syscall at that point instead of poll, so an older replayer
// would refuse it as a desync, and this one would refuse an older recording
// the same way; the exact-match gate names the cause instead.
// 0x195 -> 0x196 (ledger-assigned 0x196 for this change): a run without a
// PID namespace of its own (--no-namespace) can number its guest's process
// and thread IDs from a chosen base, and the preemption record carries that
// numbering so a replay under another one is refused. A recording made
// before the numbering existed names no guest IDs, so an older replayer
// would key its threads differently and diverge; it is refused here.
// 0x196 -> 0x197 (coordinator-assigned for the combined guest-poll change):
// Unix connections completed outside their turn, or normalized from EISCONN,
// no longer establish a trustworthy pairing from the address read afterward.
// Losing those pairings also changes binary record/replay: sends through a
// known peer record fstat probes for carried SCM_RIGHTS descriptors, while an
// unpaired send does not, and received aliases can follow different routing.
// An older stream can therefore contain a different probe/turn sequence even
// though the new idle-poller time jumps are excluded from binary record/replay.
// Refuse that stream before starting the guest rather than desynchronizing it.
// https://github.com/rrnewton/hermit/pull/4864
// 0x197 -> 0x198 (HIGHEST_SHIPPED+1 at the change's rebase onto main
// fd59b85c, under land-time numbering; reserved in dev-hermit
// ai_docs/hermit-record-version-reservations.md and minibeads dh-gxmvo):
// Detcore renders a task's statm, io and
// arch_status, and /proc/diskstats, with no kernel file (the kvm lane's slice
// N3). Six changes reach recordings:
// - every spelling of a thread's io (/proc/thread-self/io,
//   /proc/<pid>/task/<tid>/io, a name relative to a task directory) is now
//   classified, so Detcore takes a capture read of the kernel's file where
//   the guest's own read went to the kernel before; an older recording has
//   no such read, and its replay desyncs;
// - a kernel-opened arch_status under record and replay now reads the
//   virtual CPU's bytes (empty for Hermit's CPU profiles) where it read the
//   recorded kernel line, so the guest's read returns a different count;
// - a kernel-opened /proc/diskstats now takes Detcore's rendered-file path
//   for readv, preadv, preadv2 and lseek, where readv and preadv were
//   ENOSYS and lseek was injected;
// - every per-process seq file the kernel opened takes a new capture read
//   at each read or seek that runs show, where later reads were served from
//   the first read's snapshot;
// - a seek of such a file through a descriptor that cannot read goes to the
//   kernel's file as an absolute seek to Detcore's position, recorded;
// - a received empty regular file with a link has its descriptor's link
//   read, recorded, to tell whether it is such a file.
// An older recording that reads any of these is refused here instead of
// failing mid-replay.
// 0x198 -> 0x199 (reserved for the kvm lane's slice SP2): Detcore
// decides flock(2) in its lock ledger. A flock is no longer one recorded probe:
// the recording holds a recorded fstat and fstatfs at a description's first
// flock and the mirrors of the model's decisions (LOCK_NB after a grant,
// LOCK_UN after a release), a contended blocking flock waits instead of being
// refused, and a malformed operation is answered without a kernel call. An
// older recording replayed with this binary desyncs at its first flock.
// 0x199 -> 0x19a (drain of PR 4885; 0x199 was taken by SP2 above, so this
// change takes HIGHEST_SHIPPED+1 at its rebase onto main 77be1fd0): CPU clocks
// answer as Linux does, and replay recomputes every one of these answers:
// clock_getres of a CPU clock gives the kernel's per-kind resolution instead
// of a flat value; timer_create and timer_settime on a CPU clock of no live
// task fail with Linux's errno; an absolute CPU-clock timer whose expiry has
// passed fires at once; and a CPU-clock sleep that would have to wait is
// refused by the unsupported-operation policy instead of completing. A
// recording made before, with any of these calls, would replay with other
// values, or a refusal where it recorded a completion, and another schedule.
// It is refused here.
// https://github.com/rrnewton/hermit/pull/4885
// 0x19a -> 0x19c (reserved for this change in minibeads dh-gxmvo;
// this change keeps 0x19c at its rebase onto main f76f9b8c, after
// 0x19a shipped above; 0x19b stays reserved for the replayed-MAP_SHARED
// fix-forward, and land-time numbering still applies): a parent's
// SIGCHLD that the scheduler defers until no other ordinary work is
// runnable is re-admitted earlier where the kernel's copy was raised at
// a point the schedule fixes (a child killed by SIGKILL, or one whose
// SIGCHLD Linux discards, on a backend that reports child-exit
// publication): once every thread that was runnable work at the
// deferral has had a turn. Record and replay both run that rule and
// replay recomputes it rather than reading it from the stream, so a
// recording made before it, in which such a delivery waited for
// quiescence beside busy threads, would replay with an earlier
// re-admission and fall out of step. It is refused here.
// https://github.com/rrnewton/hermit/pull/4627
// 0x19c -> 0x19d (HIGHEST_SHIPPED+1 at the rebase onto main 0220dd85,
// after PR 4627 took 0x19c): an Mmap event of a MAP_SHARED file mapping
// names the mapped file
// (device, inode, offset; for /dev/zero, the new shmem object the mapping
// made) and the mapped descriptor's access mode. Replay
// maps every shared mapping of one file as a view of one backing, opened
// with that access mode, instead of making separate anonymous copies. An
// older reader cannot decode the new field, and an older recording has no
// identity with which to restore sharing, so it is refused here.
// 0x19d -> 0x19e (HIGHEST_SHIPPED+1 at this change's rebase onto main
// shipping 0x19d; provisionally 0x19b at its earlier rebase onto main
// shipping 0x19a, since spent on the replayed-MAP_SHARED fix-forward): on
// seven Intel models (Ice Lake 0x6A, 0x6C, 0x7D and 0x7E, Tiger Lake 0x8D,
// Sapphire Rapids 0x8F and Emerald Rapids 0xCF) the retired-conditional-
// branch counter changes from umask 0x01, which counts only taken
// conditional branches there, to umask 0x11, every conditional branch, the
// metric every other profile counts. Every RCB coordinate a recording made
// on those hosts stores (preemption points, branch counts, timer targets)
// counted the other quantity. A history now states its RCB coordinate
// identity in the `rcb_history` envelope; replay requires the recording
// backend and a qualified RCB metric, and a history with no recorded
// identity is refused before the guest starts. An older recording would
// place its events elsewhere; it is refused here.
// https://github.com/rrnewton/hermit/pull/4668
// 0x19e -> 0x19f (HIGHEST_SHIPPED+1 at this change's rebase onto main
// shipping 0x19e; reserved in minibeads dh-gxmvo, renumbered from its
// provisional 0x19e when that number landed first): Detcore presents a
// kernel built without NUMA
// (https://github.com/rrnewton/hermit/issues/5269). The six
// memory-policy syscalls answer ENOSYS where they answered as a one-node
// machine, /proc/<pid>/numa_maps does not exist at any --proc level
// where the standard level listed it, and /sys/devices/system/node and
// /sys/bus/node do not exist in run mode where their files read as one
// node's. Replay answers each of these itself, so an older recording of
// any of them would replay with different answers; it is refused here.
// 0x19f -> 0x1a0 (HIGHEST_SHIPPED+1 on main aba0bda2, which ships 0x19f;
// reserved in minibeads dh-gxmvo; land-time numbering applies): Detcore
// delivers nothing for a signal copy Linux discarded at send, which the
// kernel still queues for a traced guest (item 2 of
// https://github.com/rrnewton/hermit/issues/3995), and it chooses the
// thread that takes a kernel-sent signal by the mask that thread has in
// force: the temporary mask of a ppoll, pselect6 or sigsuspend, or the
// guest's own mask while Hermit blocks the call. Record and replay both
// run these rules, and replay recomputes them, so a recording made
// before, in which a later handler ran for such a copy or another thread
// took such a signal, would replay with different output. It is refused
// here.
// https://github.com/rrnewton/hermit/pull/5259
// 0x1a0 -> 0x1a1: `x86-64-v2` changed meaning to the psABI table
// (facebookexperimental/hermit#124). The event stream is unchanged;
// the bump is the era marker metadata load migrates on: a recording
// at 0x1a0 naming (or omitting) x86-64-v2 replayed on the legacy
// Broadwell table it recorded with, and recordings at 0x1a1 bind
// their CPUID table digest. It is also why an older replayer
// refuses a new recording by name instead of replaying it against
// the wrong CPU. This was the one deliberate exception to exact
// version equality: the 0x1a1 RECORD_VERSION accepted 0x1a0 beside
// itself, until 0x1aa closed the window.
// 0x1a1 -> 0x1aa (main ea20f167f05f ships 0x1a1; 0x1aa is reserved in
// the shared version reservation list, where 0x1a2 through 0x1a9 are
// held by other open changes; land-time numbering applies): outside
// chaos and replay, Detcore
// gives a vfork child the default priority, as it gives an ordinary
// clone child, instead of a permanent priority ahead of every other
// thread. The vfork barrier still runs a queued child first while its
// parent waits; after the child's exec, the new program takes turns
// with the rest of the run instead of starving it by spinning (the
// Debian hey build hang). Record and replay both compute this
// priority, so a recording made before, in which a vfork, a
// posix_spawn or a clone with CLONE_VFORK was followed by an exec,
// would replay with another schedule. It is refused here, and so is
// a 0x1a0 recording: the pre-psABI window closes.
// 0x1aa -> 0x1ab (reserved for this change in the shared version
// reservation list, the next free value above 0x1aa; land-time
// numbering applies): Detcore renders /proc/uptime to the
// centisecond (it printed whole seconds and `.00`), and a stat the kernel
// opened under record and replay shows its task's start time in field 22
// (it showed 0).
// Detcore recomputes both over the recorded procfs bytes during
// recording and replay, so an older recording replayed under the new
// rendering would show the guest different bytes: `120.cc` where it
// recorded `120.00`, a start time above 0 where it recorded 0, and a
// guest that branched on them would desynchronize. It is refused here.
// 0x1ab -> 0x1af (0x1ac through 0x1ae are reserved for other open
// changes in the shared version reservation list; land-time
// re-derivation still governs): Detcore decides the PR_CAPBSET_READ
// and PR_CAP_AMBIENT argument-validation cases (EINVAL) itself
// instead of reaching `record_or_replay`, and the companion gate
// change returns EPERM for a gate-refused namespace clone or chroot
// from Detcore before `record_or_replay`. Both change the event stream
// a recording carries, so a recording made before this version would
// desync on replay and is refused here. The injected capget and
// probes the gate performs go through `guest.inject`, which bypasses
// `T::handle_syscall_event`; they are not themselves recorded. The
// guest's advertised capability sets are unchanged: no capability is
// withheld in any profile this change defines.
// 0x1af -> 0x1b0 (0x1ab on its own base, a placeholder there;
// renumbered to 0x1b0 at integration, below the reserved 0x1ba): a
// background call whose sleeping
// mask its turn could not read (a masked pselect6, ppoll or
// epoll_pwait under record and replay) is no longer armed for a
// scheduler signal from the thread's own mask at its grant; it
// rejoins through step 2c, which record mode logs and replay
// follows. This is defensive: no guest path was found among the
// writers of the scheduler's shared-queue record that reaches the
// old arm, but a recording made where it did would replay with a
// different rejoin. It is refused here.
// 0x1b0 -> 0x1b1 (0x1ab on its own base; renumbered at integration,
// leaving 0x1b2 through 0x1b9 for the memory and IO chains below
// the reserved 0x1ba):
// under record with real time, Detcore's timed waits (sleeps, timed futex
// waits, and socket and accept timeouts) run on the host clock, and a
// recording gains an `expiries` file that says where each ended, which
// replay obeys instead of virtual time. A recording made before has no
// such log, and replay would end its timed waits elsewhere, so it is
// refused here.
// 0x1b1 -> 0x1b2 (0x1ab in the IO chain, renumbered at integration
// into the 0x1b2 to 0x1b9 range left below the reserved 0x1ba):
// Reverie's ioctl decoder answers every typed request, where it panicked
// on 46 of them (https://github.com/facebookexperimental/hermit/issues/546).
// A recording can now hold successful events of those requests, as
// `Return` or as a fixed-size `Ioctl(Other)` output, and replay serves
// them; a replayer of 0x1aa accepted such a recording and then panicked
// in the decoder. The bump makes every older replayer refuse it by name.
// AUTONOMOUS-BOT-IMPLEMENTED
// TODO-HUMAN-REVIEW(6805)
// 0x1b2 -> 0x1b3 (0x1ac in the IO chain; written as 0x1a1 -> 0x1a2): record/replay now subscribes to the
// Detcore passthrough filesystem effects fallocate, truncate,
// fchmodat2, readahead, sync_file_range and chroot, so a recording
// carries an event for each where an older recording has none (the
// call ran natively in both modes); and OpenEvent carries the
// recorded regular file's identity, which virtual-open coherence
// binds placeholders by. Either change alone desynchronizes a
// cross-version stream. The pre-psABI window already closed at
// 0x1aa, so this version accepts only itself, as every one since.
// 0x1b3 -> 0x1b4 (0x1ab in the memory chain, renumbered at
// integration; 0x1b5 through 0x1b9 stay unused below 0x1ba): on
// the read-only /proc fallback, Detcore serves a guest's write-open of
// its own /proc/<pid>/mem, which the kernel refuses with EROFS there, and
// the writes through it, where the host forces such a write
// (proc_mem.force_override is 'always', recorded as the metadata's
// proc_mem_force). A recording that served one holds the open re-made
// read-only and the descriptor-position seeks of each served write,
// events an older replayer, which leaves the open refused, would
// desynchronize at. An older recording replays here unchanged (it served
// none, and its replay serves none), but the exact-match gate refuses it.
// 0x1b4 -> 0x1ba (a main that ships 0x1aa; 0x1ba is the number reserved
// for this change in the shared version reservation list; land-time
// numbering applies): when a pass over /proc/locks took more than one
// read, Detcore reads the file again from offset 0, until two
// passes show the guest the same rows of its own with no row twice, and
// refuses the read by name after eight passes without that. The kernel
// prints the file a page per read and restarts its walk of the lock
// list at every read, so a lock the host took or released between two
// reads showed a row twice or hid one. Every read of every pass, and
// every seek back to offset 0 between passes, goes through the
// recorder, so a capture of several reads now records the reads of two
// or more passes and one seek before each later pass where it recorded
// the reads of one, and replay takes the same passes, and the same
// answer to each seek (a refusal to seek ends the capture where the
// recording ended it), from them. A recording made before, in which a
// guest read a /proc/locks that took several reads, holds neither a
// second pass nor the seeks that precede it, and would desynchronize.
// It is refused here, and so is every other 0x1aa recording.
// 0x1ba -> 0x1bb (the combined dependency chain; 0x1bb was unused):
// the genuine 0x1ba recording was made without the IO and memory
// chains, whose allocations above (0x1b2 to 0x1b4) never shipped in
// its bytes. OpenEvent now carries the recorded regular file's
// identity by bincode position, passthrough effects and typed ioctls
// record events 0x1ba has none of, and a served /proc mem write
// records its re-made open and seeks. Accepting the real 0x1ba
// stream at a reused version would meet bytes this replayer cannot
// decode in step, so the exact-match gate refuses it by name before
// any guest runs, and the current fixture is recorded again at
// 0x1bb rather than relabeled.
// 0x1bb -> 0x1bc (0x1bc was unused; 0x1b5 through 0x1b9 stay unused
// below it, and this change takes the next value above the shipped
// one rather than filling a hole): the passthrough variants were
// inserted among the existing ones, and bincode numbers variants by
// position, so every later event moved. A stream written before them
// carries Exec as tag 23, which the inserted enum reads as Fallocate,
// and its opens lack the file identity a later field then consumes
// from the next event's bytes. The first 29 tags and the old Open
// layout are back exactly as they were, with Truncate, Fallocate and
// OpenV2 appended after Sendfile, so older streams decode as a
// format again. That repair is itself a different stream shape from
// 0x1bb, whose genuine recording really holds the inserted numbering
// and the widened open, so the version can't stay: reusing 0x1bb
// would meet those bytes instead of naming them, and the exact-match
// gate now refuses the genuine 0x1bb recording by its version.
// 0x1bc -> 0x1bd: a host-clock sleep a signal reached is completed by
// the host clock alone, where the virtual comparison used to run first
// and return 0 whenever a computing sibling had carried virtual time
// past the sleep's twin. A fixed recording of that case gains the
// recorded `clock_gettime` the old code never reached, at the point
// where a relative sleep reads its requested remainder, so a 0x1bc
// stream replayed here would consume the next thread event for that
// read and desynchronize. A null `rem` and an absolute sleep take no
// read, but replay recomputes EINTR where the recording's schedule was
// built on 0, and a signal pending before a host sleep parked now
// takes the recorded read that tells a past deadline from a signal
// that beat it. The exact-match gate refuses the older recording by
// its version instead.
// 0x1bd -> 0x1be: an open that confirms a fdinfo table, or a task a
// `self` or `thread-self` selector named, against the descriptor's
// recorded link now also reads `/proc/thread-self` through the
// recording, so the expectation can be put in the recording's numbers
// (`Detcore::recorded_caller`). Ptrace does not virtualize pids, and a
// library recording's replay draws another pid from the caller's
// namespace than the recording did, so comparing the recorded link
// against this run's binding unbound in replay what recording served.
// A 0x1bd stream holds no such read, and this replayer would consume
// the next thread event for it and desynchronize. The exact-match gate
// refuses the older recording by its version instead.
// 0x1be -> 0x1bf (HIGHEST_SHIPPED + 1 on master e18e73d8dd61,
// which ships 0x1be; this change lands first, so it takes the next
// free value and later changes renumber above it): a host-clock
// expiry wakes its thread at the back of its priority band, behind work that queued first,
// where it used to jump to the head. Step2b files every queued
// host-clock sleep before it reads the clock, so a sleep shorter than
// the overhead since its syscall expired in the filing pass and then
// ran ahead of a sibling that had queued before it, for as long as it
// kept sleeping. Record and replay both order the queue this way, so
// an older recording's expiry points, which name the turns its
// expiries popped at, don't line up under the new order wherever a
// host wait expired beside queued work. The exact-match gate refuses
// the older recording by its version instead.
pub(crate) const RECORD_VERSION: RecordVersion = RecordVersion(0x1bf);

/// The last recording version whose `x86-64-v2` (named or absent)
/// means the pre-psABI legacy table.
pub(crate) const LAST_PRE_PSABI_RECORD_VERSION: RecordVersion = RecordVersion(0x1a0);

/// The highest RECORD_VERSION this project has ever shipped.
///
/// RECORD_VERSION must never move BACKWARD onto it. This is a COMPILE-TIME
/// assertion rather than a test on purpose: it is decidable from two constants,
/// so it should break the build rather than a test run, and it cannot be
/// skipped, filtered or left unrun.
///
/// WHY IT EXISTS AT ALL. The rejection set in `record_version_requires_an_exact_match`
/// used to be a list of specific versions, and `!compatible_with(0x10a)` was
/// catching a backward move BY ACCIDENT. Replacing that list with a window derived
/// from RECORD_VERSION fixes its silent narrowing but cannot catch a regression,
/// because a derived window re-derives from whatever the constant currently says.
/// Dropping the list without this floor would have traded a stale check for a
/// weaker one.
///
/// The failure it guards is near, not hypothetical: a long-stale branch that bumped
/// 0x109 -> 0x10a while main advanced to 0x10e regresses the constant the moment its
/// conflict is resolved by taking the branch side. The build would then stamp the
/// current schema with a label an older reader already claims, and the exact-match
/// gate would accept a stream whose shape it does not know -- the desynchronization
/// the version exists to prevent.
///
/// RAISE THIS IN THE SAME COMMIT THAT RAISES RECORD_VERSION.
const HIGHEST_SHIPPED_RECORD_VERSION: u32 = 0x1bf;

const _: () = assert!(
    RECORD_VERSION.0 >= HIGHEST_SHIPPED_RECORD_VERSION,
    "RECORD_VERSION is BELOW HIGHEST_SHIPPED_RECORD_VERSION. A recording made by this \
     build would carry a label an older reader already claims. If this fired during a \
     rebase, the version constant was resolved BACKWARD -- merge it forward."
);

/// How a recording schedules guest threads. Replay schedules them the same
/// way, so a schedule-dependent failure that one chaos seed provokes replays.
///
/// The event stream alone does not carry the schedule: it holds each
/// thread's syscalls, and replay re-runs Detcore's scheduler to interleave
/// them. That scheduler is a function of this schedule and the recorded
/// syscall results, which is why the seed lives here, and why a choice tape
/// works the same way: Detcore answers choice points in run order, each
/// request is a function of the answers before it and the guest's inputs,
/// and replay serves those inputs from the recording, so the same tape
/// meets the same requests. A tape is therefore a variant of its own rather
/// than a field beside `Chaos`: a reader that does not know the variant
/// refuses the metadata when it parses it, where it would ignore a field
/// it does not know and replay the recording seeded. No version bump is
/// needed for that, and a recording without a tape keeps its exact shape.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum RecordedSchedule {
    /// Detcore's default scheduler.
    #[default]
    Default,
    /// Chaos scheduling, as `hermit run --chaos` does, driven by `seed`.
    Chaos {
        /// Seed of the scheduler's random number generator.
        seed: u64,
    },
    /// Chaos scheduling driven by `seed`, with the choice points answered
    /// from the tape the recording holds in its `choice-tape` file
    /// (`record start --chaos --choice-tape`). The seed still matters: it
    /// draws every default, and byte 0 or an exhausted tape takes one.
    ChaosChoiceTape {
        /// Seed of the scheduler's random number generator.
        seed: u64,
        /// SHA-256 of the tape's bytes. A tape is arbitrary bytes with no
        /// structure replay could check, unlike the expiry log's turns and
        /// sequences or a content-addressed exec image, so this is what
        /// binds the file to the recording: a tape a partial copy emptied
        /// would otherwise replay seeded in silence.
        tape: detcore::Digest,
    },
}

impl RecordedSchedule {
    /// Whether this schedule answers choices from the recording's tape.
    pub fn has_choice_tape(self) -> bool {
        matches!(self, Self::ChaosChoiceTape { .. })
    }

    /// Makes a record/replay configuration schedule threads this way, with
    /// `dir` the recording directory the tape, if any, lives in. Only the
    /// scheduler is seeded: the guest's own randomness is recorded, not
    /// seeded. A schedule that states a tape the directory does not hold, or
    /// holds different bytes for, is refused by name before any guest starts,
    /// never replayed seeded.
    pub(crate) fn apply(self, config: &mut detcore::Config, dir: &Path) -> Result<(), Error> {
        let (Self::Chaos { seed } | Self::ChaosChoiceTape { seed, .. }) = self else {
            return Ok(());
        };
        config.chaos = true;
        config.sched_seed = Some(seed);
        let Self::ChaosChoiceTape { tape: digest, .. } = self else {
            return Ok(());
        };
        let tape = dir.join(crate::consts::CHOICE_TAPE_NAME);
        // A regular file, read whole: a directory would open and fail later
        // with Detcore's generic tape error, and a FIFO would block here.
        let bytes = fs::metadata(&tape)
            .ok()
            .filter(|metadata| metadata.is_file())
            .and_then(|_| fs::read(&tape).ok());
        let Some(bytes) = bytes else {
            return Err(record_format_refusal(format!(
                "HERMIT_CHOICE_TAPE_MISSING: this recording was scheduled by a choice \
                 tape, but {} is not a readable file. Keep the recording directory \
                 intact, or record it again; replaying it seeded would run another \
                 schedule.",
                tape.display()
            )));
        };
        if detcore::Digest::new(&bytes) != digest {
            return Err(record_format_refusal(format!(
                "HERMIT_CHOICE_TAPE_ALTERED: {} holds {} bytes whose SHA-256 is not the \
                 {digest} this recording states, so it isn't the tape that made this \
                 schedule. Restore the recording directory, or record it again; \
                 replaying these bytes would run another schedule and call it the \
                 recording's.",
                tape.display(),
                bytes.len()
            )));
        }
        config.choice_tape = Some(tape);
        Ok(())
    }
}

/// Choices `hermit record start` makes that the recording stores in its
/// `metadata.json` and that its replays honor.
#[derive(Debug, Clone, Default)]
pub struct RecordOptions {
    /// Run the guest with an isolated loopback interface instead of the host
    /// network (`record start --network local`).
    pub local_networking: bool,
    /// How much of `/proc` the guest sees.
    pub proc_level: detcore_model::config::ProcLevel,
    /// The CPU the guest sees.
    pub cpu_profile: detcore_model::cpu_profile::CpuProfile,
    /// How the guest's threads are scheduled.
    pub schedule: RecordedSchedule,
    /// The choice tape's bytes, where `schedule` is
    /// [`RecordedSchedule::ChaosChoiceTape`]: the recorder writes them into
    /// the recording before the guest starts and answers the recording's
    /// choices from that copy, so the file the caller named cannot change
    /// under either phase. The recorder refuses a tape schedule without
    /// bytes, and bytes without one.
    pub choice_tape: Option<Vec<u8>>,
}

/// Metadata associated with the recording. This is serialized as a JSON file.
#[derive(Debug, Serialize, Deserialize)]
pub struct Metadata {
    /// The real path to the program.
    pub exe: PathBuf,
    /// The name of the program.
    pub program: String,
    /// The first argument passed to the program.
    pub arg0: String,
    /// Program arguments (not including arg0).
    pub args: Vec<String>,
    /// The working directory of the program.
    pub current_dir: PathBuf,
    /// The hostname in the UTS namespace used by the program.
    pub hostname: Option<String>,
    /// The domainname in the UTS namespace used by the program.
    pub domainname: Option<String>,
    /// The environment variables used by the program.
    pub envs: BTreeMap<String, String>,
    /// Hermit record/replay version.
    pub version: RecordVersion,
    /// The RCB coordinate identity the recording's event stream counts, in
    /// the `rcb_history` envelope's JSON form. A replay admits it only
    /// under the same identity and refuses pre-guest otherwise. Absent in
    /// a recording made before identities were recorded, whose replay is
    /// refused for stating none.
    #[serde(default)]
    pub rcb_identity: Option<serde_json::Value>,
    /// Why this recording cannot be replayed faithfully, when the recording
    /// run said so (`detcore::detlog::replay_refusal`): replay refuses before
    /// starting the guest (<https://github.com/rrnewton/hermit/issues/3994>).
    #[serde(default)]
    pub replay_refused: Option<String>,
    /// Actual guest proc mount mode after setup. Missing in older recordings or
    /// when the guest's proc mount could not be inspected; diagnostic only.
    #[serde(default)]
    pub proc_readonly: Option<bool>,
    /// Recording-namespace mount roots proven to be Hermit-owned.
    ///
    /// Replay consumes the recorder's raw syscall buffers, so it must apply the
    /// recording-time raw mount IDs rather than IDs from the fresh replay
    /// namespace.  Older recordings default to no private-root rewrites.
    #[serde(default)]
    pub mountinfo_root_rewrites: Vec<MountInfoRootRewrite>,
    /// Recording-namespace raw mount IDs in canonical row order.
    #[serde(default)]
    pub mountinfo_mount_ids: Vec<u64>,
    /// Whether `mountinfo_mount_ids` is a producer-owned snapshot, including a
    /// valid empty snapshot.
    #[serde(default)]
    pub mountinfo_mount_ids_captured: bool,
    /// Recording-time raw mount IDs in the order Detcore numbered them, which
    /// is the order the guest first observed them through mountinfo or fdinfo.
    /// Replay numbers each raw ID by its position in this list.
    #[serde(default)]
    pub mount_id_assignment_order: Vec<u64>,
    /// The recording container's mount table, which Detcore renders as the
    /// guest's `/proc/<pid>/mountinfo` and `/proc/<pid>/mounts` in place of the
    /// kernel's bytes, at recording and again at replay
    /// (<https://github.com/rrnewton/hermit/issues/4213>). `None` in a
    /// recording made before 0x16d, whose replay keeps the kernel's bytes.
    #[serde(default)]
    pub container_mount_table: Option<detcore_model::container_mounts::ContainerMountTable>,
    /// Whether the recording ran in an isolated network namespace with only
    /// loopback (`record start --network local`). `None` means the recorder
    /// did not say, which is every recording made before this field existed;
    /// those recordings ran on the host network. A replay, served to gdb or
    /// not, uses the same network, so syscalls the replayer re-executes see the
    /// same interfaces and ports they were recorded against.
    #[serde(default)]
    pub local_networking: Option<bool>,
    /// The `/proc` level the recording ran at (`record start --proc`, or the
    /// default where the caller names none). Record and replay both run at
    /// it, so a replay sees the names its recording saw. Every recorder
    /// writes it; `None` is only a hand-written metadata.json, which takes
    /// the default.
    #[serde(default)]
    pub proc_level: Option<detcore_model::config::ProcLevel>,
    /// The CPU the guest saw (<https://github.com/rrnewton/hermit/issues/4243>).
    /// What `x86-64-v2` (named or absent) means depends on
    /// `version`: at or before [`LAST_PRE_PSABI_RECORD_VERSION`] it
    /// is the legacy Broadwell table, migrated at load; after it, it
    /// is the psABI table.
    #[serde(default)]
    pub cpu_profile: detcore_model::cpu_profile::CpuProfile,
    /// Under x86-64-v3, the host facts the guest's leaf 0xD and XCOMP answers
    /// came from. Replay refuses a host where any of them differs.
    #[serde(default)]
    pub cpu_profile_host: Option<detcore_model::cpu_profile::HostXstate>,
    /// The hex SHA-256 of the full CPUID table (and, under x86-64-v3,
    /// the bound host facts; `detcore::virtual_cpuid_digest`). Replay
    /// recomputes it where present. Absent on recordings of the
    /// legacy v2 table, which predate the binding.
    #[serde(default)]
    pub cpu_table_digest: Option<String>,
    /// Under x86-64-v3, what the host qualification leaves uncovered
    /// (`detcore_model::cpu_profile::V3_RESIDUAL`), so that a reader of the
    /// recording sees it.
    #[serde(default)]
    pub cpu_profile_residual: Option<String>,
    /// How the recording scheduled guest threads (`record start --chaos`,
    /// with `--choice-tape` where the recording holds a `choice-tape` file).
    /// Absent means the default scheduler.
    #[serde(default)]
    pub schedule: RecordedSchedule,
    /// What the recorder's probe found of the host's `/proc/<pid>/mem`
    /// forced-write policy (`detcore::Config::proc_mem_force`), which decided
    /// whether the recording served a guest's write to its own memory on a
    /// read-only `/proc`. A replay takes this decision, never its own host's,
    /// and names a host that would decide otherwise in a warning. Absent in
    /// a recording made before the probe existed, which served none: its
    /// replay serves none either.
    #[serde(default)]
    pub proc_mem_force: detcore_model::proc_mem::ProcMemForce,
}

impl Metadata {
    /// Creates a new metadata object, populating it with information about a
    /// command.
    pub fn new(command: &Command) -> Result<Self, Error> {
        let exe = command.find_program()?;

        let program = command.get_program().to_string_lossy().into_owned();
        let arg0 = command.get_arg0().to_string_lossy().into_owned();

        let args = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();

        let envs = command
            .get_captured_envs()
            .into_iter()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.to_string_lossy().into_owned(),
                )
            })
            .collect();

        let current_dir = command
            .get_current_dir()
            .map_or_else(|| env::current_dir().unwrap(), ToOwned::to_owned);

        let hostname = command
            .get_hostname()
            .map(|s| s.to_string_lossy().into_owned());
        let domainname = command
            .get_domainname()
            .map(|s| s.to_string_lossy().into_owned());

        Ok(Self {
            exe,
            program,
            arg0,
            args,
            current_dir,
            hostname,
            domainname,
            envs,
            replay_refused: None,
            version: RECORD_VERSION,
            // Stamped by the recorder from its validated clock claim
            // before the metadata is written.
            rcb_identity: None,
            proc_readonly: None,
            mountinfo_root_rewrites: Vec::new(),
            mountinfo_mount_ids: Vec::new(),
            mountinfo_mount_ids_captured: false,
            mount_id_assignment_order: Vec::new(),
            container_mount_table: None,
            local_networking: None,
            proc_level: None,
            cpu_profile: Default::default(),
            cpu_profile_host: None,
            cpu_table_digest: None,
            cpu_profile_residual: None,
            schedule: RecordedSchedule::Default,
            proc_mem_force: Default::default(),
        })
    }

    /// Reads the metadata of the recording stored in `dir`.
    pub fn load(dir: &Path) -> Result<Self, Error> {
        let metadata_path = dir.join(METADATA_NAME);
        // Buffered: serde_json reads an unbuffered file one byte per read(2).
        let mut metadata: Self = serde_json::from_reader(std::io::BufReader::new(
            fs::File::open(&metadata_path)
                .with_context(|| format!("Failed to open {:?}", metadata_path))?,
        ))
        .with_context(|| format!("Failed to parse {:?}", metadata_path))?;
        // Era migration for the psABI split: a recording at or
        // before the last pre-psABI version that says (or omits)
        // x86-64-v2 saw the legacy table, whatever serde made of
        // the name today. No recorder of that era wrote a table
        // digest for v2, so one present here means the metadata was
        // edited down from a psABI-era recording to skip its
        // digest check: refuse it rather than migrating it.
        if metadata.version <= LAST_PRE_PSABI_RECORD_VERSION
            && metadata.cpu_profile == detcore_model::cpu_profile::CpuProfile::X86_64V2
            && metadata.cpu_table_digest.is_some()
        {
            anyhow::bail!(
                "this recording names x86-64-v2 at a pre-psABI recording version but \
                 carries a CPUID table digest no recorder of that era wrote; refusing \
                 it rather than replaying it on the legacy table"
            );
        }
        if metadata.version <= LAST_PRE_PSABI_RECORD_VERSION
            && metadata.cpu_profile == detcore_model::cpu_profile::CpuProfile::X86_64V2
        {
            metadata.cpu_profile = detcore_model::cpu_profile::CpuProfile::X86_64V2LegacyBroadwell;
        }
        Ok(metadata)
    }

    /// Constructs a command from the metadata.
    pub fn command(&self) -> Command {
        // NOTE: We bypass the normal $PATH search here by passing in the
        // absolute path to the program directly.
        let mut command = Command::new(&self.exe);
        command.arg0(&self.arg0);
        command.args(&self.args);
        command.env_clear();
        command.envs(&self.envs);
        command.current_dir(&self.current_dir);

        if let Some(hostname) = &self.hostname {
            command.hostname(hostname);
        }

        if let Some(domainname) = &self.domainname {
            command.domainname(domainname);
        }

        command
    }
}

/// The decision a replay takes on serving a guest's write to its own memory on
/// a read-only `/proc` (`detcore::Config::proc_mem_force`): its recording's,
/// never re-made on the replaying host. A recording without one, made before
/// the probe existed, served none, so its replay serves none, whatever this
/// host's policy.
pub(crate) fn replay_proc_mem_force(metadata: &Metadata) -> detcore_model::proc_mem::ProcMemForce {
    metadata.proc_mem_force.clone()
}

pub fn record_or_replay_config(data: &Path) -> detcore::Config {
    record_or_replay_config_with_timer_support(data, record_timer_support())
}

fn record_or_replay_config_with_timer_support(
    data: &Path,
    timer_support: Result<(), String>,
) -> detcore::Config {
    // NOTE: Record and replay should use the exact same Detcore configuration.
    // Callers add the completed producer namespace's mountinfo order and
    // mount-ID assignment order after this common base is built, so replay
    // uses recording-time raw IDs rather than IDs from its fresh container.
    //
    // WHY THIS IS NOT `hermit run --strict`, WRITTEN HERE ON PURPOSE.
    //
    // `virtualize_time: false` below is DELIBERATE, and the rationale used to live only
    // in the separate dev-hermit workspace -- not in this repository, beside the code it
    // governs. The cost of that was measured: three agents in one night read this line,
    // searched this repo's source, git log, docs/ and issues, found nothing, and could
    // not tell a design decision from a determinism bug; two coordinators then spent
    // hours treating it as a candidate defect. A decision recorded in a different
    // repository from the code it governs is, in practice, undocumented. Hence this
    // comment. See rrnewton/hermit#2295.
    //
    // WHAT RECORD/REPLAY ACTUALLY GUARANTEES. Replay re-executes a recording against the
    // recorded syscall data, so what must be reproducible is THIS recording's replay --
    // not agreement between two independent recordings. Time is therefore left real: the
    // recording captures what the guest actually observed, and replay returns those
    // recorded values. `hermit record start --verify` records once, replays that
    // recording, and compares the two; its success message says exactly that ("replay
    // matched recording") and does not claim more.
    //
    // WHAT IT DOES NOT GUARANTEE, which is the part that misleads readers. Because time
    // is not virtualized, two INDEPENDENT recordings of the same program observe
    // different clock values. Demonstrated: `hermit run -- date` twice returns the
    // identical virtual epoch, while `hermit record start -- date` twice returns real
    // wall-clock times seconds apart. Replay fidelity says nothing about that, and
    // the focused `independent_mountinfo_recordings_are_canonical` test compares
    // two independent mountinfo recordings after replacing exactly field 3, the
    // major:minor device column. With `virtualize_metadata: false`, Linux may
    // legitimately allocate a different anonymous-block-device minor for the
    // private procfs mount in each container. That test still compares mount ID,
    // parent ID, root, mountpoint, options, optional fields, separator,
    // filesystem type, source, and superblock options byte-for-byte. It does not
    // establish general cross-recording determinism, and a green `--verify`
    // remains only a replay-fidelity result.
    //
    // This configuration differs from `hermit run --strict` on four of the five
    // properties that define it (see run.rs: only `sequentialize_threads` matches).
    // Any claim that recording is "strict" in that sense is wrong; the `--strict` flag
    // on `hermit record` is accepted for command-line compatibility, and its only effect
    // is to refuse a host whose retired-branch counter is inexact
    // (https://github.com/rrnewton/hermit/issues/3810).
    let default_config: detcore::Config = Default::default();
    let mut config = detcore::Config {
        // Record and replay are determinism claims, so an unsupported syscall
        // must invalidate the operation instead of being recorded from or
        // replayed against the live host.
        panic_on_unsupported_syscalls: true,
        // Return a typed error through Reverie rather than unwinding across the
        // backend callback. The tracer owns process-tree cleanup on that error.
        exit_on_unsupported_syscall: true,
        shutdown_on_unsupported_syscall: false,
        // A restart code the backend cannot hand to the kernel is refused, as
        // an unsupported syscall is.
        allow_unresolved_restart_codes: false,
        unsupported_syscall_report_fd: None,
        access_trace_fd: None,
        record_preemptions_fd: None,
        panic_on_rcb_overshoot: false,
        sequentialize_threads: true,
        runs_post_fork: default_config.runs_post_fork,
        // Record/replay keeps a partial Detcore subscription. Complete coverage
        // of the Determinized classification begins in v0x10a; madvise policy
        // semantics begin in v0x102.
        passthru_opt: true,
        untrap_passthrough_syscalls: false,
        deterministic_io: false,
        virtualize_time: crate::RECORD_REPLAY_VIRTUALIZES_TIME,
        virtualize_metadata: false,
        // rr-like by default; `hermit replay --write-output-files`
        // opts back into re-applying writes (Replay::spawn overwrites).
        replay_write_output_files: false,
        mountinfo_root_rewrites: Vec::new(),
        mountinfo_device_rewrites: Vec::new(),
        mountinfo_mount_ids: Vec::new(),
        mountinfo_mount_ids_captured: false,
        mountinfo_mount_namespace: None,
        mount_id_assignment_order: Vec::new(),
        // The recorder and the replayer set the table from the recording.
        container_mount_table: None,
        // Record/replay containers get their autofs roots with the table,
        // from the recording; the notice is a `hermit run` diagnostic.
        autofs_roots: Vec::new(),
        notice_autofs_eloop: false,
        // Detcore serves no placeholder directory under record and replay,
        // whose containers mount none, and serves no `/proc` directory there.
        directory_placeholder: None,
        container_procfs: false,
        // The recorder sets what its probe found and records it; the
        // replayer sets what the recording recorded. See
        // `record_or_replay_config`'s callers.
        proc_mem_force: Default::default(),
        virtualize_cpuid: true,
        // The recorder and the replayer set the profile from the command line
        // and the recording; see `record_or_replay_config`'s callers.
        cpu_profile: default_config.cpu_profile,
        cpu_profile_host: None,
        // `hermit record` keeps the files it replays; nothing is rewritten.
        rewrite_exclusives_in_memory: false,
        count_store_exclusives: false,
        rewrite_exclusives_overlay: Vec::new(),
        rewrite_exclusives_overlay_requested: false,
        cpu_profile_source: None,
        // Record and replay run under the ptrace backend.
        backend: <reverie_ptrace::PtraceBackend as reverie::Backend>::capabilities(),
        // A recording replays no standalone history (`replay_schedule_from`
        // and `replay_preemptions_from` stay unset below) and writes none,
        // but its event stream still counts RCB coordinates: prepare the
        // ptrace clock claim as `hermit run` does, so the recorder can
        // state the identity in its metadata and the replayer admits only
        // the same identity.
        rcb_clock_claim: crate::prepare_backend_config(
            detcore::Config::default(),
            crate::Backend::Ptrace,
        )
        .rcb_clock_claim,
        // As `hermit run` sets it for ptrace (`prepare_backend_config` in
        // lib.rs). With it off, the scheduler did not model signal targets, so
        // a thread asleep in a backgrounded rt_sigsuspend that a child-exit
        // SIGCHLD woke was not held at the release barrier: the scheduler could
        // pop the next timer, or report a terminal deadlock, before the thread's
        // continuation posted (https://github.com/rrnewton/hermit/issues/3963).
        // A constant, unlike `hermit run`: replay rebuilds this configuration
        // and must decide which signals end a wait exactly as the recording did,
        // whatever terminal replay itself runs under. `false` keeps Linux's rule
        // for the terminal signals a guest sends itself, so a caught SIGINT
        // still ends a FUTEX_WAIT or rt_sigtimedwait in every recording; a
        // terminal's own signal during an interactive recording comes from
        // outside the container, and replay cannot reproduce where it lands.
        guest_may_inherit_a_terminal: false,
        in_guest_detlog_forward_policy: None,
        in_guest_site_patching_off: false,
        in_guest_reserved_signals: 0,
        in_guest_refuses_host_timed_producers: false,
        // Record/replay runs only on ptrace: startup is monitored.
        startup_unmonitored: Some(false),
        in_guest_signal_delivery: false,
        // Record and replay never replay a priority history.
        annotated_priority_replay: false,
        // The first image's link stays the kernel's in record and replay.
        launch_image: None,
        // Record and replay assign from the host's ephemeral range.
        ephemeral_port_range_override: None,
        // `hermit record` has no `--rewrite-exclusives`.
        rewrite_exclusives_unmarked: Vec::new(),
        // Not measured for record and replay.
        inherited_seccomp: detcore::InheritedSeccomp::Unknown,
        has_uts_namespace: true,
        // Record and replay print no notice for an abstract AF_UNIX bind,
        // `hermit record start --network=host` included; only `hermit run`
        // sets it.
        notice_host_network_abstract_binds: false,
        // A recording runs in a PID namespace of its own.
        guest_ids: detcore::GuestIds::Namespace,
        standard_stream_aliases: None,
        ordinary_standard_streams: None,
        // The path to the directory where syscalls will be recorded.
        replay_data: Some(data.to_path_buf()),
        // The replay launcher mints this run's account at spawn.
        replay_exit_accounting: None,
        clock_multiplier: None,
        epoch: default_config.epoch,
        gdbserver: false,
        gdbserver_port: default_config.gdbserver_port,
        kill_daemons: default_config.kill_daemons,
        max_timeslice: default_config.max_timeslice,
        target_timeslice: default_config.target_timeslice,
        target_timeslice_syscalls_only: default_config.target_timeslice_syscalls_only,
        futex_wake_yields: default_config.futex_wake_yields,
        // Never in record mode, whatever the default: recordings made before
        // the option existed, and record mode's own scheduling, have no
        // hand-off (https://github.com/rrnewton/hermit/issues/4380).
        pipe_wake_latency: None,
        // Record and replay charge every expired timed wait, whatever the value.
        expired_wait_charge: None,
        // Record and replay register queued sleeps when chosen, whatever the value.
        sleep_registration: None,
        // A `hermit run` option; record and replay do not gather it.
        work_span_report: None,
        scheduler_turn_cost: default_config.scheduler_turn_cost,
        // A `hermit run` option, like `pipe_wake_latency`: record mode's own
        // scheduling, and recordings made before the option existed, charge
        // every turn in full.
        cap_preemption_charge: false,
        // A `hermit run` option; record and replay take none.
        virtual_timeout: None,
        // `hermit run` options too: record and replay keep the release
        // barrier's default limits.
        release_barrier_sleep_limit: detcore_model::config::DEFAULT_RELEASE_BARRIER_SLEEP_LIMIT,
        release_barrier_backstop: detcore_model::config::DEFAULT_RELEASE_BARRIER_BACKSTOP,
        // A chaos option of `hermit run`, like `pipe_wake_latency`: record
        // mode's own scheduling, and recordings made before the option
        // existed, wake every timed wait at its deadline.
        chaos_timed_wait_spread: None,
        seed: default_config.seed,
        rng_seed: default_config.rng_seed,
        imprecise_timers: false,
        // Record and replay make the same timeslice decisions either way: a
        // lone thread's skipped stops are processed at the same branch counts.
        eager_lone_preemptions: false,
        // Off in record and replay, a constant like the rest: replay rebuilds
        // this configuration and must decide every signal question as the
        // recording did, and recordings made before the copy was on by
        // default (A5 step 2d) read the kernel's `/proc` view throughout.
        signal_state_copy: false,
        // The copy is off, so no delivery is checked.
        signal_delivery_check_fatal: false,
        strict_binder: false,
        // A recording answers an unknown number with ENOSYS and records
        // that, so a replay decides it the same way; strict refusal is a
        // `hermit run --strict` policy, not a recording's.
        strict_unknown_syscalls: false,
        chaos: false,
        // `hermit record` draws no chaos slices.
        chaos_timeslice_range: None,
        chaos_timeslice_draw: Default::default(),
        chaos_timeslice: None,
        sigint_instakill: false,
        warn_non_zero_binds: false,
        sched_heuristic: Default::default(),
        sched_seed: default_config.sched_seed,
        network_trace: Default::default(),
        recordreplay_modes: true,
        replaying: false,
        strict_schedule_boundaries: false,
        record_preemptions: false,
        record_preemptions_to: None,
        choice_tape: None,
        choice_controller: None,
        choice_record: None,
        replay_preemptions_from: None,
        replay_schedule_from: None,
        replay_exhausted_panic: false,
        replay_continue_fairly: false,
        lenient_replay: false,
        die_on_desync: false,
        replay_edited_preemptions: false,
        stacktrace_event: Vec::new(),
        stacktrace_at_schedule_positions: false,
        stacktrace_signal: None,
        access_trace: None,
        access_trace_from: 0,
        access_trace_max_records: None,
        access_trace_max_bytes: None,
        watch: Vec::new(),
        watch_from: 0,
        preemption_stacktrace: false,
        preemption_stacktrace_log_file: None,
        stop_after_turn: None,
        stop_after_iter: None,
        signal_at: None,
        post_crash_timeslice: None,
        debug_externalize_sockets: false,
        debug_futex_mode: BlockingMode::Precise,
        sched_sticky_random_param: 0.0,
        no_rcb_time: false,
        detlog_heap: false,
        detlog_stack: false,
        detlog_anon: None,
        detlog_regs: false,
        detlog_io_buffers: crate::RECORD_REPLAY_HASHES_IO_BUFFERS,
        detlog_regs_cadence: 1,
        sysinfo_uptime_offset: 120,
        memory: default_config.memory,
        virtual_cpus: default_config.virtual_cpus,
        // `hermit record` has no `--kernel-release`, so a recording and
        // its replays present the fixed release.
        kernel_release: default_config.kernel_release,
        proc_level: default_config.proc_level,
        interrupt_at: vec![],
        happens_before: None,
        launch_namespace_mounts: Default::default(),
        binder_host_view: None,
        record_host_inputs: false,
        host_input_log: None,
        host_input_snapshots: Vec::new(),
        property_snapshot: None,
        untraced_code_range: None,
        fatal_core_capture: None,
        fuzz_futexes: false,
        chaos_target_races: false,
        chaos_per_thread_slowdown: false,
        chaos_slowdown_max_factor: 10.0,
        chaos_epoch_length_ns: 0,
        chaos_instruction_offset: 0,
        // The historical bound: every recording this rebuilds a configuration
        // for was scheduled under it (`hermit record` takes no bound, and a
        // preemption record stores the priorities the bound produced). This
        // is the pre-option constant, not the current shipped default, so a
        // later default change cannot silently reschedule recordings.
        chaos_passover_bound: detcore_model::config::PRE_OPTION_CHAOS_PASSOVER_BOUND,
        fuzz_seed: None,
    }
    .with_backend(|backend| {
        backend.supports_blocked_wait_signal_interruption = true;
        backend.runs_guest_code_between_injections = false;
    });
    if let Err(reason) = timer_support {
        disable_timeslice_without_a_timer(&mut config, &reason);
    }
    config
}

/// A full recording in a format this build cannot execute, typed so the
/// CLI classifies it as the policy refusal (exit 122), not an internal
/// failure.
pub(crate) fn record_format_refusal(message: String) -> Error {
    anyhow::Error::new(detcore::preemptions::RecordFormatRefusal(message))
}

/// The RCB coordinate identity a recording made under `config` counts,
/// validated (not pinned) against this host. A contradicted prepared
/// claim is the named refusal, as at a run's preparation.
pub(crate) fn record_rcb_identity(
    config: &detcore::Config,
) -> Result<detcore::preemptions::HistoryIdentity, Error> {
    let validated = detcore::clock_identity::validate_run_clock(
        config,
        &detcore::clock_identity::ClockSources::process(),
    )
    .map_err(record_format_refusal)?;
    Ok(validated.producer().history_identity())
}

/// Admit `metadata`'s stated RCB identity under the replay configuration
/// `config`, before any guest starts: no stated identity, an identity
/// this build does not know, and any other identity than this run's own
/// are each the named policy refusal.
pub(crate) fn admit_recorded_rcb_identity(
    config: &detcore::Config,
    metadata: &Metadata,
    source: &str,
) -> Result<(), Error> {
    let Some(raw) = &metadata.rcb_identity else {
        return Err(record_format_refusal(format!(
            "hermit refused to replay {source}: it states no RCB coordinate identity, so \
             the unit of its recorded coordinates is unknown (it was written before \
             identities were recorded, or by hand). Record it again with this build, or \
             replay it with the build that made it."
        )));
    };
    let recorded = detcore::preemptions::boundary_recording::history_identity_from_json(raw)
        .map_err(|error| {
            record_format_refusal(format!("hermit refused to replay {source}: {error}"))
        })?;
    let validated = detcore::clock_identity::validate_run_clock(
        config,
        &detcore::clock_identity::ClockSources::process(),
    )
    .map_err(record_format_refusal)?;
    detcore::clock_identity::admit_identity(source, Some(&recorded), validated.producer())
        .map_err(record_format_refusal)
}

/// Whether this host can arm Reverie's ptrace timer for a record or replay:
/// working perf counters AND a PMU profile for its CPU. Without a profile,
/// Reverie gives no task a timer, so a timeslice would be configured and never
/// delivered.
fn record_timer_support() -> Result<(), String> {
    timer_support_from(
        reverie_ptrace::is_perf_supported(),
        reverie_ptrace::host_pmu_profile(),
    )
}

/// [`record_timer_support`] from what the host answered: whether perf works,
/// and whether Reverie has a PMU profile for its CPU.
fn timer_support_from(
    perf_supported: bool,
    profile: Result<(), reverie_ptrace::PmuValidationError>,
) -> Result<(), String> {
    if !perf_supported {
        return Err("hardware perf counters are not supported on this machine".to_owned());
    }
    profile.map_err(|error| error.to_string())
}

/// Turn off `config`'s timeslice, which this host cannot deliver (`reason`).
fn disable_timeslice_without_a_timer(config: &mut detcore::Config, reason: &str) {
    if config.max_timeslice.is_some() {
        tracing::warn!("{reason}; Records/Replays run without a timeslice and may randomly fail!");
        config.max_timeslice = None;
    }
}

#[cfg(test)]
mod tests {
    use reverie::Tool;
    use reverie::syscalls::Sysno;

    use super::*;

    // A host whose counters work but whose CPU has no PMU profile (Reverie's
    // UnsupportedCpu) records without a timeslice, as a host without counters
    // does, rather than keeping one no task can be given.
    #[test]
    fn a_record_without_a_timer_has_no_timeslice() {
        let unknown = || reverie_ptrace::PmuValidationError::UnsupportedCpu {
            family: 0x06,
            model: 0x01,
        };
        assert_eq!(timer_support_from(true, Ok(())), Ok(()));
        let no_profile = timer_support_from(true, Err(unknown())).unwrap_err();
        assert!(no_profile.contains("model 0x1"), "{no_profile}");
        let no_perf = timer_support_from(false, Err(unknown())).unwrap_err();
        assert!(
            no_perf.contains("perf counters are not supported"),
            "{no_perf}"
        );
        let supported = record_or_replay_config_with_timer_support(
            Path::new("replay-data"),
            timer_support_from(true, Ok(())),
        );
        assert_eq!(
            supported.backend.delivers_preemption_timer_events,
            <reverie_ptrace::PtraceBackend as reverie::Backend>::capabilities()
                .delivers_preemption_timer_events,
            "record and replay use ptrace's timer mechanism"
        );
        assert_eq!(
            supported.max_timeslice,
            detcore::Config::default().max_timeslice
        );
        assert!(supported.use_preemption_timer());
        assert!(!supported.chaos);
        for reason in [no_perf, no_profile] {
            let unavailable =
                record_or_replay_config_with_timer_support(Path::new("replay-data"), Err(reason));
            assert_eq!(unavailable.max_timeslice, None);
            assert!(!unavailable.use_preemption_timer());
            assert_eq!(unavailable.backend, supported.backend);
        }
        let mut config = detcore::Config::default();
        assert!(config.max_timeslice.is_some());
        disable_timeslice_without_a_timer(
            &mut config,
            "Unsupported CPU family 0x6, model 0x1: Reverie has no performance-counter profile for it",
        );
        assert_eq!(config.max_timeslice, None);
        // Already off: stays off.
        disable_timeslice_without_a_timer(&mut config, "again");
        assert_eq!(config.max_timeslice, None);
    }

    #[test]
    fn record_or_replay_never_records_host_inputs() {
        // Pins the record-path argument for the untraced-code binding:
        // Detcore reads untraced_code_range only while recording host
        // inputs, so record/replay needs no adapter declaration guard.
        // If record mode ever starts recording host inputs, this fails
        // and that argument must be revisited.
        let config = record_or_replay_config(Path::new("replay-data"));
        assert!(!config.record_host_inputs);
        assert_eq!(config.untraced_code_range, None);
    }

    #[test]
    fn pre_yield_readmission_recordings_are_refused_by_the_version_gate() {
        // A 0x132 recording never readmitted a background call while a
        // yielder was queued, and its replayer cannot follow one that did.
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x132)));
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x131)));
    }

    #[test]
    fn pre_held_sleep_signal_recordings_are_refused_by_the_version_gate() {
        // A recording from before this epoch of a blocked or default SIGCHLD
        // during a nanosleep holds the EINTR the call used to return, where
        // this replayer recomputes 0: 0x143 (the previous epoch), 0x142,
        // 0x13e, 0x13d, 0x13c, 0x139, 0x138 and 0x135.
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x143)));
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x142)));
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x13e)));
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x13d)));
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x13c)));
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x139)));
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x138)));
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x135)));
    }

    #[test]
    fn pre_host_clock_sleep_completion_recordings_are_refused_by_the_version_gate() {
        // A 0x1bc recording of a host-clock sleep whose computing sibling
        // carried virtual time past its twin holds no clock read for the
        // requested remainder, because the virtual comparison returned 0
        // before reaching it: this replayer would consume the next thread
        // event for that read. The gate refuses it by its version, as the
        // held-sleep-signal epoch above does.
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x1bc)));
        assert!(RECORD_VERSION.compatible_with(&RECORD_VERSION));
    }

    #[test]
    fn pre_recorded_caller_recordings_are_refused_by_the_version_gate() {
        // A 0x1bd recording whose guest opened its own fdinfo, or a file
        // its `self` selector named, holds no read of `/proc/thread-self`
        // beside the descriptor link that open confirmed against: this
        // replayer would consume the next thread event for that read.
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x1bd)));
        assert!(RECORD_VERSION.compatible_with(&RECORD_VERSION));
    }

    #[test]
    fn pre_tight_stack_ppoll_recordings_are_refused_by_the_version_gate() {
        // A recording from before this epoch of a ppoll on a nearly full stack
        // holds its EFAULT and no event, which this replayer does not
        // reproduce: 0x133 (the previous epoch) and 0x132.
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x133)));
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x132)));
    }

    #[test]
    fn pre_epoll_pwait2_recordings_are_refused_by_the_version_gate() {
        // A recording from before this epoch ran epoll_pwait2 live and holds
        // no event for it: 0x136 (the previous epoch), 0x135 and 0x134.
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x136)));
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x135)));
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x134)));
    }

    #[test]
    fn pre_epoll_pwait_recordings_are_refused_by_the_version_gate() {
        // A recording from before this epoch ran epoll_pwait live and holds
        // no event for it, so this replayer would desynchronize at the first
        // one: 0x12f (the previous epoch), 0x12e, 0x12d, 0x12c and 0x12b.
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x12f)));
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x12e)));
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x12d)));
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x12c)));
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x12b)));
    }

    #[test]
    fn record_version_requires_an_exact_match() {
        assert!(RECORD_VERSION.compatible_with(&RECORD_VERSION));
        // The pre-psABI window was open only at 0x1a1: a replayer
        // after it refuses the last pre-psABI version like any other.
        assert!(
            !RECORD_VERSION.compatible_with(&LAST_PRE_PSABI_RECORD_VERSION),
            "the 0x1a0 window closed when RECORD_VERSION moved past 0x1a1"
        );

        // DERIVED FROM THE COMPATIBILITY RULE, NOT ENUMERATED.
        //
        // This assertion used to be a list of specific versions -- 0x10a, 0x10c,
        // 0x105, 0x110. A list SILENTLY NARROWS every time RECORD_VERSION
        // advances: the named values drift away from the boundary that matters,
        // and the test keeps passing while checking less and less. It cannot
        // fail for the reason its name gives once the value has moved past the
        // range someone happened to write down.
        //
        // `compatible_with` is exact equality, so the property to assert is
        // "every OTHER version is refused". Re-deriving the cases from
        // RECORD_VERSION itself means the range travels with the constant and
        // cannot go stale.
        let current = RECORD_VERSION.0;
        for delta in 1..=16u32 {
            let older = RecordVersion(current - delta);
            assert!(
                !RECORD_VERSION.compatible_with(&older),
                "recorder at {current:#x} must refuse a recording made at {:#x}",
                older.0
            );
            let newer = RecordVersion(current + delta);
            assert!(
                !RECORD_VERSION.compatible_with(&newer),
                "recorder at {current:#x} must refuse a recording made at {:#x}",
                newer.0
            );
        }
    }

    #[test]
    fn record_and_replay_preserve_partial_subscriptions_and_fail_closed() {
        let config = record_or_replay_config(Path::new("replay-data"));
        assert!(config.passthru_opt);
        assert!(config.panic_on_unsupported_syscalls);
        assert!(config.exit_on_unsupported_syscall);
        assert!(!config.shutdown_on_unsupported_syscall);
    }

    /// A recording, its autopilot replay and its gdb-served replay take the
    /// same signal continuations only if none of them reads the backend's
    /// `rt_sigreturn` reports, which a gdbserver turns off
    /// (https://github.com/rrnewton/hermit/pull/4510).
    #[test]
    fn record_and_replay_never_read_sigreturn_reports() {
        let record = record_or_replay_config(Path::new("replay-data"));
        let mut replay = record.clone();
        replay.replaying = true;
        let mut gdb_replay = replay.clone();
        gdb_replay.gdbserver = true;
        for (name, config) in [("record", record), ("replay", replay), ("gdb", gdb_replay)] {
            assert!(!detcore::observes_sigreturns(&config), "{name}");
        }
    }

    /// Record and replay register a queued sleep only when its thread is
    /// chosen, as before `--sleep-registration`, whatever its value, so a
    /// recording's turn selection is the one its version promises.
    #[test]
    fn record_and_replay_register_sleeps_when_chosen() {
        let mut config = record_or_replay_config(Path::new("replay-data"));
        assert!(!config.queued_sleeps_registered_at_first_pass());
        config.sleep_registration = Some(detcore_model::config::SleepRegistration::FirstPass);
        assert!(!config.queued_sleeps_registered_at_first_pass());
    }

    /// Record mode never hands the turn to a readied pipe poller, whatever
    /// the default (https://github.com/rrnewton/hermit/issues/4380).
    #[test]
    fn record_and_replay_never_apply_the_pipe_wake_latency() {
        assert_eq!(
            record_or_replay_config(Path::new("replay-data")).pipe_wake_latency,
            None
        );
    }

    #[test]
    fn record_and_replay_use_run_default_memory() {
        let run_default = detcore::Config::default();
        assert_eq!(run_default.memory, 1_000_000_000);
        assert_eq!(
            record_or_replay_config(Path::new("replay-data")).memory,
            run_default.memory
        );
    }

    /// RECORDING DOES NOT VIRTUALIZE TIME, AND THE VERDICT NOW SAYS SO.
    ///
    /// `virtualize_time: false` here is deliberate (see the rationale block on
    /// `record_or_replay_config`), and it is what makes a green
    /// `record start --verify` mean something weaker than a green
    /// `run --verify`: the replay reproduced *that recording*, not that the guest
    /// is deterministic across invocations. Ported from the residual of
    /// hermit#2269.
    ///
    /// Pinned against the shared constant rather than a literal, because the
    /// value is now read in two places — the config the run uses, and the
    /// `ComparisonOptions` that discloses it in the report. If those drifted, the
    /// report would describe a time policy the run did not use, which is the very
    /// defect the disclosure exists to close.
    #[test]
    fn recording_does_not_virtualize_time_as_documented() {
        let config = record_or_replay_config(Path::new("replay-data"));
        assert!(
            !config.virtualize_time,
            "record/replay must not virtualize time; a green replay verdict would \
             otherwise be mistaken for a determinism result"
        );
        assert_eq!(
            config.virtualize_time,
            crate::RECORD_REPLAY_VIRTUALIZES_TIME,
            "the config the run uses and the constant the report discloses must be \
             the same decision, not two that happen to agree"
        );
    }

    #[test]
    fn record_and_replay_subscribe_every_determinized_syscall() {
        let config = record_or_replay_config(Path::new("replay-data"));
        let record =
            <detcore::Detcore<detcore::SeededMode<hermit_record::Recorder>> as Tool>::subscriptions(
                &config,
            );
        let replay =
            <detcore::Detcore<detcore::SeededMode<hermit_replay::Replayer>> as Tool>::subscriptions(
                &config,
            );

        for (phase, subscriptions) in [("record", record), ("replay", replay)] {
            let delivered = subscriptions.iter_syscalls().collect::<Vec<_>>();
            let missing = detcore::all_pinned_syscalls()
                .filter(|sysno| detcore::is_determinized_syscall(*sysno))
                .filter(|sysno| !delivered.contains(sysno))
                .collect::<Vec<_>>();
            assert!(
                missing.is_empty(),
                "{phase} lets Determinized syscalls bypass Detcore: {}",
                missing
                    .iter()
                    .map(|sysno| sysno.to_string())
                    .collect::<Vec<_>>()
                    .join(" ")
            );
            assert!(
                delivered.contains(&Sysno::syslog),
                "{phase} must deliver syslog to its deterministic Detcore handler"
            );
            // chdir is PassThrough for Detcore but its result depends on the
            // replay chroot, so record/replay subscribes it (hermit#3598);
            // umask, from the same PassThrough group, stays the sentinel that
            // record/replay does not subscribe everything.
            assert!(
                delivered.contains(&Sysno::chdir) && delivered.contains(&Sysno::getcwd),
                "{phase} must deliver chdir and getcwd so replay uses recorded results"
            );
            // A replayed descriptor may be a placeholder, so these must
            // return recorded results rather than run
            // (https://github.com/rrnewton/hermit/issues/3591).
            for sysno in [
                Sysno::fsync,
                Sysno::fdatasync,
                Sysno::syncfs,
                Sysno::fchmod,
                Sysno::fchown,
                Sysno::fsetxattr,
                Sysno::fremovexattr,
                Sysno::setxattr,
                Sysno::lsetxattr,
                Sysno::removexattr,
                Sysno::lremovexattr,
                Sysno::getxattr,
                Sysno::lgetxattr,
                Sysno::fgetxattr,
                Sysno::listxattr,
                Sysno::llistxattr,
                Sysno::flistxattr,
            ] {
                assert!(
                    delivered.contains(&sysno),
                    "{phase} must deliver {sysno} so replay uses its recorded result"
                );
            }
            assert!(
                !delivered.contains(&Sysno::umask),
                "{phase} must leave unlisted PassThrough umask unsubscribed"
            );
        }
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(#2373)
    /// A 0x10b recording predates flock forwarding, so it carries no flock event
    /// while this replayer expects one per call. Replaying it would consume some
    /// other event and desynchronize; the version gate must refuse it instead.
    #[test]
    fn record_version_rejects_pre_flock_streams() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x10b)));
    }

    /// A 0x122 recording's procfs inode numbers came from the old pool, which
    /// started at 1 and counted only new host inodes. Replay re-renders them
    /// from the recorded raw bytes with the current pool, so the version gate
    /// must refuse the recording rather than show its guest other numbers.
    #[test]
    fn record_version_rejects_pre_request_ordinal_inode_streams() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x122)));
    }

    /// A 0x123 recording has no events for accept, accept4, bind, listen or
    /// shutdown, which this replayer serves from the log, so replaying it would
    /// consume other calls' events; the version gate must refuse it.
    #[test]
    fn record_version_rejects_pre_accept_streams() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x123)));
    }

    /// A 0x124 recording ran a blocking accept in the background, with one
    /// `Accept` event, while this replayer serves one event per in-turn
    /// attempt; the version gate must refuse it.
    #[test]
    fn record_version_rejects_backgrounded_accept_streams() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x124)));
    }

    /// A 0x125 recording was made while a futex wake took the most recent
    /// waiters; replay recomputes every wake, so under the oldest-first order
    /// it could run another schedule. The version gate must refuse it.
    #[test]
    fn record_version_rejects_newest_first_futex_wake_streams() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x125)));
    }

    /// A 0x126 recording was made while a vfork child kept running alone
    /// after its exec until the scheduler happened to see its live parent's
    /// continuation; replay recomputes turn selection, so under the release
    /// edge it could run another schedule. The version gate must refuse it.
    #[test]
    fn record_version_rejects_pre_vfork_release_edge_streams() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x126)));
    }

    /// A 0x127 recording saw ENOSYS for the subreaper prctls, which this
    /// replayer runs live; replaying it could take another branch. The
    /// version gate must refuse it.
    #[test]
    fn record_version_rejects_pre_child_subreaper_streams() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x127)));
    }

    /// A 0x128 recording was made by a scheduler that did not model signal
    /// targets in record and replay; replay recomputes where a signalled background thread rejoins
    /// and which signals end a wait, so it could run another schedule. The
    /// version gate must refuse it.
    #[test]
    fn record_version_rejects_streams_without_signal_target_modelling() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x128)));
    }

    /// A 0x129 recording held a committed SIGCHLD in a precise FUTEX_WAIT
    /// until the call returned; replay recomputes that wait and now ends it
    /// with EINTR, so it would take the other branch with no desync. The
    /// version gate must refuse it (Codex review of
    /// https://github.com/rrnewton/hermit/pull/4039).
    #[test]
    fn record_version_rejects_streams_that_held_a_committed_sigchld_in_a_futex_wait() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x129)));
    }

    /// A 0x12a recording gave a raw clone child with a non-SIGCHLD exit
    /// signal its creator's process identity; replay recomputes calls that
    /// name the process, so it could take another branch. The version gate
    /// must refuse it.
    #[test]
    fn record_version_rejects_streams_from_before_raw_clone_processes() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x12a)));
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x129)));
    }

    #[test]
    fn record_version_rejects_streams_that_answered_a_futex_rewait_as_woken() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x12b)));
    }

    #[test]
    fn record_version_rejects_streams_that_read_a_futex_wait_word_through_the_tracer() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x12c)));
    }

    #[test]
    fn record_version_rejects_streams_whose_pidfd_signals_woke_no_receiver() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x12d)));
    }

    #[test]
    fn record_version_rejects_streams_that_answered_a_zombie_kill_with_esrch() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x12e)));
    }

    #[test]
    fn record_version_rejects_streams_that_answered_a_zombie_sigqueueinfo_with_esrch() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x130)));
    }

    #[test]
    fn record_version_rejects_streams_that_answered_a_thread_id_kill_with_esrch() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x131)));
    }

    #[test]
    fn record_version_rejects_streams_that_answered_a_gone_sigqueueinfo_before_its_siginfo() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x134)));
    }

    #[test]
    fn record_version_rejects_streams_whose_stop_signals_armed_no_orphaned_group_record() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x137)));
    }

    /// Record and replay run under ptrace with serialized threads, so their
    /// scheduler models signal targets (`models_signal_targets` in
    /// detcore/src/scheduler.rs), as `hermit run` does on ptrace. Without it,
    /// a child-exit SIGCHLD that wakes a thread asleep in a backgrounded
    /// rt_sigsuspend does not hold the next pass at the release barrier, and
    /// recording `timeout 1 true` reported a false deadlock in 5 to 7 of 12
    /// concurrent runs (https://github.com/rrnewton/hermit/issues/3963).
    #[test]
    fn record_and_replay_model_signal_targets_as_ptrace_run_does() {
        let data = tempfile::tempdir().unwrap();
        let record = record_or_replay_config(data.path());
        let run =
            crate::prepare_backend_config(crate::DetConfig::default(), crate::Backend::Ptrace);
        assert!(record.sequentialize_threads);
        assert!(record.models_signal_targets());
        // `run` is a default configuration, whose threads are not serialized
        // until the command line asks; its backend facts are ptrace's.
        let facts = |config: &crate::DetConfig| {
            let backend = &config.backend;
            [
                (
                    "supports_blocked_wait_signal_interruption",
                    backend.supports_blocked_wait_signal_interruption,
                ),
                (
                    "kernel_signal_state_is_guests",
                    backend.kernel_signal_state_is_guests,
                ),
                (
                    "kernel_signal_targets_are_predictable",
                    backend.kernel_signal_targets_are_predictable,
                ),
                (
                    "host_task_reads_reach_guest_threads",
                    backend.host_task_reads_reach_guest_threads,
                ),
                (
                    "host_timed_signals_are_physical",
                    backend.host_timed_signals_are_physical,
                ),
            ]
        };
        for ((name, recorded), (_, ran)) in facts(&record).into_iter().zip(facts(&run)) {
            assert!(recorded, "{name}");
            assert_eq!(recorded, ran, "{name}");
        }
        assert!(!record.guest_may_inherit_a_terminal);
    }

    /// A 0x135 recording retired a SIGKILLed victim at its host-timed
    /// deregistration; replay recomputes turn selection, so under retirement
    /// at the kill turn it could run another schedule. The version gate must
    /// refuse it.
    #[test]
    fn record_version_rejects_pre_sigkill_retirement_streams() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x135)));
    }

    /// A 0x138 recording holds no event for a pidfd_send_signal with a scope
    /// flag or a /proc/<pid> descriptor, which this replayer forwards
    /// (https://github.com/rrnewton/hermit/issues/4108).
    #[test]
    fn record_version_rejects_streams_that_answered_pidfd_scope_flags_without_an_event() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x138)));
    }

    /// A 0x13b recording holds no event for a pidfd_send_signal through a
    /// PIDFD_SELF sentinel, which this replayer forwards
    /// (https://github.com/rrnewton/hermit/issues/4147).
    #[test]
    fn record_version_rejects_streams_that_answered_pidfd_self_sentinels_without_an_event() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x13b)));
    }

    /// A 0x13c recording was made when a SIGEV_THREAD_ID timer notified its
    /// whole process, which this replayer no longer does
    /// (https://github.com/rrnewton/hermit/issues/4164).
    #[test]
    fn record_version_rejects_streams_whose_sigev_thread_id_timers_notified_the_process() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x13c)));
    }

    /// A recording older than 0x13e was made by a recorder that never
    /// readmitted a vfork-gated backgrounded child
    /// (https://github.com/rrnewton/hermit/issues/4163).
    #[test]
    fn record_version_rejects_streams_from_before_the_vfork_gate_readmission() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x13d)));
    }

    /// A 0x13e recording was made when Detcore used a nested PID namespace's
    /// pids as container pids, which this replayer translates
    /// (https://github.com/rrnewton/hermit/issues/4155).
    #[test]
    fn record_version_rejects_streams_made_before_nested_pid_translation() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x13e)));
    }

    /// A 0x13f or older recording read a waiting pselect6's temporary mask
    /// after the scheduler's grant, where this replayer reads it at the call's
    /// entry (https://github.com/rrnewton/hermit/issues/4095).
    #[test]
    fn record_version_rejects_streams_that_read_the_pselect6_mask_after_the_grant() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x13f)));
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x13e)));
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x13d)));
    }

    /// A recording older than 0x141 was made when sched_getaffinity refused a
    /// set shorter than 16 bytes, which this replayer accepts
    /// (https://github.com/rrnewton/hermit/issues/4160).
    #[test]
    fn record_version_rejects_streams_whose_short_affinity_sets_were_refused() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x13f)));
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x140)));
    }

    /// A recording older than 0x142 was made by a recorder whose internally
    /// polled restartable calls ignored a cross-task signal
    /// (https://github.com/rrnewton/hermit/issues/4187).
    #[test]
    fn record_version_rejects_streams_from_before_signals_ended_polled_calls() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x141)));
    }

    /// A recording older than 0x145 has no bytes for an fcntl that writes its
    /// result through its argument, which this replayer writes back
    /// (https://github.com/rrnewton/hermit/issues/2289).
    #[test]
    fn record_version_rejects_streams_without_fcntl_output_events() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x144)));
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x143)));
    }

    /// A recording older than 0x143 has no event for epoll_ctl, which this
    /// replayer reads from the recording
    /// (https://github.com/rrnewton/hermit/issues/31).
    #[test]
    fn record_version_rejects_streams_without_epoll_ctl_events() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x142)));
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x141)));
    }

    /// A 0x145 or older recording was made when a POSIX timer's queued signal
    /// survived exec, which this replayer takes back
    /// (https://github.com/rrnewton/hermit/issues/4184).
    #[test]
    fn record_version_rejects_streams_whose_timer_signals_survived_exec() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x145)));
    }

    /// A recording older than 0x147 was made by a scheduler that ran a polling
    /// vfork child alone while other threads were runnable
    /// (https://github.com/rrnewton/hermit/issues/4194).
    #[test]
    fn record_version_rejects_streams_from_before_the_vfork_gate_fallback() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x13f)));
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x146)));
    }

    /// A recording older than 0x148 was made when get_mempolicy left the node
    /// mask unwritten and answered 0 to flags Linux refuses
    /// (https://github.com/rrnewton/hermit/issues/4214).
    #[test]
    fn record_version_rejects_streams_from_before_one_node_get_mempolicy() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x147)));
    }

    /// A recording older than 0x19f was made when the memory-policy
    /// syscalls answered as a one-node machine, the standard /proc level
    /// listed numa_maps, and the sysfs node files read as one node's;
    /// Detcore now presents a kernel without NUMA
    /// (https://github.com/rrnewton/hermit/issues/5269).
    #[test]
    fn record_version_rejects_streams_from_before_the_no_numa_platform() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x19e)));
        assert!(RECORD_VERSION.compatible_with(&RECORD_VERSION));
    }

    /// A recording older than 0x1a0 was made when a later handler still ran
    /// for a signal copy Linux discarded at send, and when the thread that
    /// took a kernel-sent signal was chosen without the mask in force
    /// (https://github.com/rrnewton/hermit/pull/5259).
    #[test]
    fn record_version_rejects_streams_from_before_discarded_copies_stay_undelivered() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x19f)));
        assert!(RECORD_VERSION.compatible_with(&RECORD_VERSION));
    }

    /// A recording older than 0x149 was made when /proc/cpuinfo showed the
    /// host's CPU while CPUID showed the virtual one
    /// (https://github.com/rrnewton/hermit/issues/4161).
    #[test]
    fn record_version_rejects_streams_from_before_virtual_cpuinfo() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x148)));
    }

    /// A recording older than 0x14a recorded the host's bytes for the procfs
    /// files Detcore now fixes from its machine description
    /// (https://github.com/rrnewton/hermit/issues/4266).
    #[test]
    fn record_version_rejects_streams_from_before_fixed_kernel_procfs_files() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x148)));
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x149)));
    }

    /// A recording older than 0x14b was made when a guest's recorded
    /// thread-directed SIGCHLD did not end a precise futex wait, or, before
    /// https://github.com/rrnewton/hermit/pull/4177 (at 0x148), an emulated
    /// pause or nanosleep (https://github.com/rrnewton/hermit/issues/4132).
    /// A recording older than 0x151 was made when a `pause` or `nanosleep` a
    /// child-exit `SIGCHLD` from the scheduler woke could follow a running
    /// sibling, which then took the signal
    /// (https://github.com/rrnewton/hermit/issues/4333).
    #[test]
    fn record_version_rejects_streams_from_before_a_woken_sleep_takes_its_sigchld() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x150)));
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x14f)));
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x14e)));
    }

    /// A recording older than 0x14e was made when a child-exit `SIGCHLD` the
    /// scheduler sent a parked futex waiter could be deferred behind a
    /// runnable sibling, which then took it
    /// (https://github.com/rrnewton/hermit/issues/4304).
    /// A recording older than 0x150 was made when one exit's robust-list walk
    /// could wake a word it reached twice
    /// (https://github.com/rrnewton/hermit/issues/4238).
    #[test]
    fn record_version_rejects_streams_from_before_one_exit_marks_a_robust_word_once() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x14f)));
    }

    #[test]
    fn record_version_rejects_streams_from_before_a_woken_futex_waiter_takes_its_sigchld() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x14d)));
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x14b)));
    }

    /// A recording older than 0x157 was made when a copy Linux discarded at
    /// its send ended a wait once a handler was installed
    /// (https://github.com/rrnewton/hermit/issues/4293).
    #[test]
    fn record_version_rejects_streams_from_before_discarded_sends_are_recorded() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x154)));
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x155)));
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x156)));
        assert!(RECORD_VERSION.compatible_with(&RECORD_VERSION));
    }

    /// A recording older than 0x15a holds the sanitized kernel read of
    /// /proc/loadavg, which Detcore now renders as a fixed file
    /// (https://github.com/rrnewton/hermit/issues/4213).
    #[test]
    fn record_version_rejects_streams_from_before_loadavg_is_rendered() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x159)));
        assert!(RECORD_VERSION.compatible_with(&RECORD_VERSION));
    }

    /// A recording older than 0x15b was made when a sleep a child-exit SIGCHLD
    /// woke under record did not claim the signal, so it returned 0 or slept on
    /// (https://github.com/rrnewton/hermit/issues/4343).
    #[test]
    fn record_version_rejects_streams_from_before_a_recorded_sleep_claims_its_sigchld() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x15a)));
        assert!(RECORD_VERSION.compatible_with(&RECORD_VERSION));
    }

    /// A recording older than 0x15c may hold a claim of a woken sleep's
    /// SIGCHLD made while a background read's descriptor had been replaced
    /// before the read entered the kernel
    /// (https://github.com/rrnewton/hermit/issues/4410).
    #[test]
    fn record_version_rejects_streams_from_before_replaced_read_descriptors_block_the_claim() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x15b)));
        assert!(RECORD_VERSION.compatible_with(&RECORD_VERSION));
    }

    /// A recording older than 0x16e has a restartable call's attempt stopped by
    /// a pending signal (ERESTARTSYS) where the call now blocks signals first
    /// and records the attempt's result (R2b-2 stage 2,
    /// https://github.com/rrnewton/hermit/issues/4273).
    #[test]
    fn record_version_rejects_streams_from_before_restartable_calls_block_first() {
        for older in 0x163..=0x16d {
            assert!(
                !RECORD_VERSION.compatible_with(&RecordVersion(older)),
                "{older:#x}"
            );
        }
        assert!(RECORD_VERSION.compatible_with(&RECORD_VERSION));
    }

    /// A recording older than 0x170 held a `SIGCHLD` a guest sent a thread,
    /// recorded in its private queue, until the thread's gated wait or
    /// restartable pipe call returned, where it now ends the call (R2b-2
    /// stage 3, https://github.com/rrnewton/hermit/issues/4273). 0x171 and
    /// 0x172 held it too, and 0x170, stage 3's first label, is refused as well.
    #[test]
    fn record_version_rejects_streams_from_before_a_private_sigchld_ends_a_wait() {
        for older in 0x163..=0x172 {
            assert!(
                !RECORD_VERSION.compatible_with(&RecordVersion(older)),
                "{older:#x}"
            );
        }
        assert!(RECORD_VERSION.compatible_with(&RECORD_VERSION));
    }

    /// A recording older than 0x16a answered EBADF, unrecorded, for a relative
    /// name below a directory descriptor received over SCM_RIGHTS, where the
    /// kernel's lookup is now recorded (K1-0 of
    /// https://github.com/rrnewton/hermit/issues/4213).
    #[test]
    fn record_version_rejects_streams_from_before_received_directory_lookups() {
        for older in 0x163..=0x169 {
            assert!(
                !RECORD_VERSION.compatible_with(&RecordVersion(older)),
                "{older:#x}"
            );
        }
        assert!(RECORD_VERSION.compatible_with(&RECORD_VERSION));
    }

    /// A recording older than 0x16d read the kernel's /proc/<pid>/mountinfo
    /// and /proc/<pid>/mounts where Detcore now serves the recording
    /// container's mount table (K3a of
    /// https://github.com/rrnewton/hermit/issues/4213).
    #[test]
    fn record_version_rejects_streams_from_before_the_container_mount_table() {
        // 0x16b is the first K3a's label (shipped, reverted), 0x16c the
        // revert's: both are refused by the exact-match gate as well.
        for older in 0x163..=0x16c {
            assert!(
                !RECORD_VERSION.compatible_with(&RecordVersion(older)),
                "{older:#x}"
            );
        }
        assert!(RECORD_VERSION.compatible_with(&RECORD_VERSION));
    }

    /// A recording older than 0x169 refused a vectored read of a /proc/cpuinfo
    /// the kernel opened (ENOSYS) where Detcore now captures it, as it renders
    /// /proc/cpuinfo where CPUID is virtualized and intercepted
    /// (https://github.com/rrnewton/hermit/issues/4213).
    #[test]
    fn record_version_rejects_streams_from_before_cpuinfo_is_rendered() {
        for older in 0x163..=0x168 {
            assert!(
                !RECORD_VERSION.compatible_with(&RecordVersion(older)),
                "{older:#x}"
            );
        }
        assert!(RECORD_VERSION.compatible_with(&RECORD_VERSION));
    }

    /// A recording older than 0x168 sent a POSIX timer's expiry as a bare
    /// kill or tgkill; it is now an SI_TIMER record with the timer's id and
    /// si_value (https://github.com/rrnewton/hermit/issues/4262).
    #[test]
    fn record_version_rejects_streams_from_before_posix_timer_records_carry_si_timer() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x167)));
        assert!(RECORD_VERSION.compatible_with(&RECORD_VERSION));
    }

    /// A recording older than 0x167 looked a name relative to a descriptor
    /// opened through a descriptor link up below the link's spelling, which
    /// names no procfs file, where Detcore now looks it up below the file the
    /// link reaches (https://github.com/rrnewton/hermit/issues/4213).
    #[test]
    fn record_version_rejects_streams_from_before_descriptor_links_record_their_target() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x160)));
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x161)));
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x162)));
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x163)));
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x164)));
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x165)));
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x166)));
        assert!(RECORD_VERSION.compatible_with(&RECORD_VERSION));
    }

    /// A recording older than 0x163 refused a vectored read of a /proc/stat
    /// the kernel opened (ENOSYS) where Detcore now captures it, and showed
    /// the guest the host's lines, as Detcore now renders /proc/stat
    /// (https://github.com/rrnewton/hermit/issues/4213).
    #[test]
    fn record_version_rejects_streams_from_before_stat_is_rendered() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x15d)));
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x15e)));
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x15f)));
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x160)));
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x161)));
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x162)));
        assert!(RECORD_VERSION.compatible_with(&RECORD_VERSION));
    }

    /// A recording older than 0x15d refused a vectored read of a /proc/uptime
    /// the kernel opened (ENOSYS) where Detcore now captures it, as it
    /// renders /proc/uptime (https://github.com/rrnewton/hermit/issues/4213).
    #[test]
    fn record_version_rejects_streams_from_before_uptime_is_rendered() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x15c)));
        assert!(RECORD_VERSION.compatible_with(&RECORD_VERSION));
    }

    /// A recording older than 0x161 may hold a pidfd_send_signal through a
    /// clone pidfd that Detcore answered EBADF unrecorded; it is now forwarded
    /// and recorded (https://github.com/rrnewton/hermit/issues/4430).
    #[test]
    fn record_version_rejects_streams_from_before_clone_pidfds_are_known() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x160)));
        assert!(RECORD_VERSION.compatible_with(&RECORD_VERSION));
    }

    /// A recording older than 0x15e may hold a clone3 that reused, through
    /// set_tid, an id an earlier task had; that call is now refused
    /// (https://github.com/rrnewton/hermit/issues/4370).
    #[test]
    fn record_version_rejects_streams_from_before_reused_set_tid_is_refused() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x15d)));
        assert!(RECORD_VERSION.compatible_with(&RECORD_VERSION));
    }

    /// A recording older than 0x164 was made when a pipe call woken by a kept
    /// signal could miss the wake or end on a copy Linux discarded (0x15e and
    /// 0x160 to 0x163), or when a pipe writev could write an iovec array
    /// another thread rewrote after the call began (0x15f)
    /// (https://github.com/rrnewton/hermit/issues/4273).
    #[test]
    fn record_version_rejects_streams_from_before_kept_wakes_stand() {
        for older in 0x15e..=0x163 {
            assert!(
                !RECORD_VERSION.compatible_with(&RecordVersion(older)),
                "{older:#x}"
            );
        }
        assert!(RECORD_VERSION.compatible_with(&RECORD_VERSION));
    }

    /// A recording older than 0x162 may hold a PR_SET_PDEATHSIG the kernel
    /// armed and a parent-death signal it sent; Detcore now sends it
    /// (https://github.com/rrnewton/hermit/issues/4440).
    #[test]
    fn record_version_rejects_streams_from_before_parent_death_signals_are_sent_by_detcore() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x161)));
        assert!(RECORD_VERSION.compatible_with(&RECORD_VERSION));
    }

    /// A recording older than 0x166 was made while a clear-TID joiner was
    /// pushed onto the run queue at once, ahead of pending admissions; it is
    /// now admitted in DetTid order with them
    /// (https://github.com/rrnewton/hermit/issues/4362, part 2 step 0b).
    #[test]
    fn record_version_rejects_streams_from_before_cleartid_wakes_are_admitted() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x165)));
        assert!(RECORD_VERSION.compatible_with(&RECORD_VERSION));
    }

    #[test]
    fn record_version_rejects_streams_from_before_private_sigchld_ends_a_wait() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x14a)));
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x149)));
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x148)));
    }

    /// A recording older than 0x14c stopped every thread while a vfork child's
    /// call ran in the background and logged no rejoin for its readmission
    /// (https://github.com/rrnewton/hermit/issues/4211).
    #[test]
    fn record_version_rejects_streams_from_before_logged_vfork_rejoins() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x14b)));
    }

    /// A recording older than 0x14d recorded the kernel's tables in the
    /// host's shape, where Detcore now renders fixed ones
    /// (https://github.com/rrnewton/hermit/issues/4266).
    #[test]
    fn record_version_rejects_streams_from_before_fixed_kernel_tables() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x14c)));
    }

    /// A recording older than 0x14f sent a timer's signal to its arming or
    /// drawn thread even when that thread blocked it
    /// (https://github.com/rrnewton/hermit/issues/4320).
    #[test]
    fn record_version_rejects_streams_from_before_mask_aware_timer_targets() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x14e)));
    }

    /// A recording older than 0x152 holds the kernel's answers for /proc
    /// names that Detcore now has the kernel answer as missing
    /// (https://github.com/rrnewton/hermit/issues/4266).
    #[test]
    fn record_version_rejects_streams_from_before_procfs_levels() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x151)));
    }

    /// A recording older than 0x153 ran at the `standard` /proc level without
    /// storing it, and would replay at the new default, `minimal`
    /// (https://github.com/rrnewton/hermit/issues/4266).
    #[test]
    fn record_version_rejects_streams_from_before_the_minimal_default() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x152)));
    }

    /// A recording older than 0x154 readmitted a call that began with a
    /// scheduler signal waiting in the shared queue through the rejoin log
    /// (https://github.com/rrnewton/hermit/issues/4234).
    #[test]
    fn record_version_rejects_streams_from_before_armed_waiting_signal_calls() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x153)));
    }

    /// A recording older than 0x165 holds sendfile's count without its copy,
    /// which a new replay needs (https://github.com/rrnewton/hermit/issues/4416).
    #[test]
    fn record_version_rejects_streams_from_before_sendfile_records_its_copy() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x164)));
        assert!(RECORD_VERSION.compatible_with(&RECORD_VERSION));
    }

    /// A replayer older than 0x155 ignores a recording's CPU profile and would
    /// replay an x86-64-v3 guest against the v2 table
    /// (<https://github.com/rrnewton/hermit/issues/4243>).
    #[test]
    fn record_version_rejects_streams_from_before_cpu_profiles() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x154)));
    }

    /// A recording older than 0x156 holds the kernel's answers for the names
    /// in a process's directory that Detcore now has the kernel answer as
    /// missing (https://github.com/rrnewton/hermit/issues/4266).
    #[test]
    fn record_version_rejects_streams_from_before_per_process_levels() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x155)));
    }

    /// A recording older than 0x158 holds a kernel readlink for each /proc
    /// link whose target Detcore now decides itself
    /// (https://github.com/rrnewton/hermit/issues/4266).
    #[test]
    fn record_version_rejects_streams_from_before_decided_procfs_links() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x157)));
    }

    /// A recording older than 0x159 read /proc/<pid>/cgroup as an unclassified
    /// file, recording a readlink of its descriptor and the host's bytes
    /// (https://github.com/rrnewton/hermit/issues/4378).
    #[test]
    fn record_version_rejects_streams_from_before_the_process_cgroup_root() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x158)));
    }

    #[test]
    fn record_version_rejects_previous_memory_configuration() {
        // Metadata does not persist the memory configuration, so a recording made with the
        // previous hardcoded value cannot be replayed compatibly with the corrected default.
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x10a)));
    }

    /// A 0x184 recording read a random device reached through an alternate
    /// spelling as recorded kernel reads and recorded no classification
    /// `fstat`; this replayer serves those reads from the seeded stream and
    /// expects the `fstat`, so the version gate must refuse it.
    #[test]
    fn record_version_rejects_path_classified_random_device_streams() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x184)));
    }

    /// A 0x187 recording polled a MSG_DONTWAIT send or receive on a
    /// socketpair end until it stopped failing with EAGAIN; this replayer runs
    /// it once, so the version gate must refuse it.
    #[test]
    fn record_version_rejects_polled_dontwait_socketpair_recordings() {
        // The version current before this change, on the main this branch
        // was rebased onto, not only the version before the original bump.
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x187)));
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x186)));
    }

    /// A recording from before the corrected RCB event (0x19a and earlier)
    /// made on one of the seven corrected Intel models counted only taken
    /// conditional branches, so every RCB coordinate it stores names another
    /// point in the guest; the version gate must refuse it on every host, as
    /// a full recording does not state which counter it used. A recording of
    /// this version is accepted.
    #[test]
    fn record_version_rejects_streams_from_before_the_corrected_rcb_event() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x19a)));
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x186)));
        assert!(RECORD_VERSION.compatible_with(&RECORD_VERSION));
        // The pre-psABI window that accepted 0x1a0 closed at 0x1aa.
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x1a0)));
    }

    /// A recording older than 0x1ab was made when /proc/uptime showed
    /// whole seconds and `.00`, and a stat the kernel opened under record
    /// and replay showed a start time of 0; Detcore recomputes both over the
    /// recorded procfs bytes, so replaying it now would show the guest
    /// different bytes. The version gate refuses it, and the 0x1a0 stream
    /// the 0x1a1 replayer accepted too.
    #[test]
    fn record_version_rejects_streams_from_before_start_times_and_uptime_centiseconds() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x1aa)));
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x1a1)));
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x1a0)));
        assert!(RECORD_VERSION.compatible_with(&RECORD_VERSION));
    }

    /// A recording older than 0x1b0 was made by a scheduler whose grant of a
    /// call with an unreadable sleeping mask could arm it from the thread's
    /// own mask, so replaying it now could rejoin the call elsewhere. The
    /// version gate refuses it (the parent's 0x1aa, and 0x1a1 and the 0x1a0
    /// stream the 0x1a1 replayer accepted), and the parent's version refuses
    /// a current recording the same way.
    #[test]
    fn record_version_rejects_streams_from_before_flagged_grants_record_no_mask() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x1aa)));
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x1a1)));
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x1a0)));
        assert!(!RecordVersion(0x1aa).compatible_with(&RECORD_VERSION));
        assert!(!RecordVersion(0x1a1).compatible_with(&RECORD_VERSION));
        assert!(RECORD_VERSION.compatible_with(&RECORD_VERSION));
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x1af)));
    }

    /// A recording made before Reverie's ioctl decoder answered every typed
    /// request (0x1aa and earlier) holds no successful event of the 46 newly
    /// decoded requests, but its replayer would panic on one; the exact gate
    /// refuses such a recording, and this build's recordings, which can hold
    /// those events, carry a version no older replayer accepts.
    #[test]
    fn record_version_rejects_streams_from_before_typed_ioctl_arms() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x1aa)));
        assert!(!RECORD_VERSION.compatible_with(&LAST_PRE_PSABI_RECORD_VERSION));
        // The gate of the 0x1aa replayer, the last to ship before this
        // change: exact. It refuses this build's recordings by name
        // ("Version mismatch") instead of replaying them into a decoder
        // panic.
        let replayer_0x1aa_accepts = |recording: RecordVersion| recording == RecordVersion(0x1aa);
        assert!(!replayer_0x1aa_accepts(RECORD_VERSION));
    }

    #[test]
    fn record_version_rejects_pre_complete_determinized_subscription_streams() {
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x109)));
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x104)));
        assert!(!RECORD_VERSION.compatible_with(&RecordVersion(0x102)));
    }

    /// A recording made before the network choice was stored ran on the host
    /// network, and must still load, reporting no choice.
    #[test]
    fn metadata_without_a_network_choice_loads_as_unknown() {
        let metadata: Metadata = serde_json::from_value(serde_json::json!({
            "exe": "/bin/true",
            "program": "true",
            "arg0": "true",
            "args": [],
            "current_dir": "/",
            "hostname": null,
            "domainname": null,
            "envs": {},
            "version": RECORD_VERSION,
        }))
        .unwrap();
        assert_eq!(metadata.local_networking, None);
        assert_eq!(metadata.schedule, RecordedSchedule::Default);
    }

    /// A recording made before the `/proc/<pid>/mem` probe existed served no
    /// guest write to its own memory on a read-only `/proc`, so its replay
    /// serves none, even on a host whose policy is `always`; a recording that
    /// states its decision replays with that decision.
    #[test]
    fn a_recording_without_the_proc_mem_decision_replays_serving_no_mem_write() {
        use detcore_model::proc_mem::ProcMemForce;
        let document = serde_json::json!({
            "exe": "/bin/true",
            "program": "true",
            "arg0": "true",
            "args": [],
            "current_dir": "/",
            "hostname": null,
            "domainname": null,
            "envs": {},
            "version": RECORD_VERSION,
        });
        let older: Metadata = serde_json::from_value(document.clone()).unwrap();
        assert_eq!(replay_proc_mem_force(&older), ProcMemForce::NotProbed);
        assert!(!replay_proc_mem_force(&older).serves());

        let mut stated = document;
        stated["proc_mem_force"] = serde_json::to_value(ProcMemForce::Always).unwrap();
        let stated: Metadata = serde_json::from_value(stated).unwrap();
        assert_eq!(replay_proc_mem_force(&stated), ProcMemForce::Always);
        assert!(replay_proc_mem_force(&stated).serves());

        // What a recorder writes reads back unchanged.
        let mut written = Metadata::new(&Command::new("/bin/true")).unwrap();
        written.proc_mem_force = ProcMemForce::ProbeFailed("the open failed".to_owned());
        let read: Metadata =
            serde_json::from_value(serde_json::to_value(&written).unwrap()).unwrap();
        assert_eq!(read.proc_mem_force, written.proc_mem_force);
    }

    /// The psABI split is version-keyed at load: named and absent
    /// x86-64-v2 at the pre-split version become the legacy table,
    /// at the current version they stay psABI, a pre-split v3 names
    /// itself, and a pre-split document carrying a table digest no
    /// recorder of its era wrote is refused.
    #[test]
    fn metadata_load_migrates_pre_psabi_v2_to_the_legacy_table() {
        use detcore_model::cpu_profile::CpuProfile;
        let load_with = |version: u32, profile: Option<&str>, digest: Option<&str>| {
            let dir = tempfile::tempdir().unwrap();
            let mut document = serde_json::json!({
                "exe": "/bin/true",
                "program": "true",
                "arg0": "true",
                "args": [],
                "current_dir": "/",
                "hostname": null,
                "domainname": null,
                "envs": {},
                "version": version,
            });
            if let Some(profile) = profile {
                document["cpu_profile"] = profile.into();
            }
            if let Some(digest) = digest {
                document["cpu_table_digest"] = digest.into();
            }
            std::fs::write(
                dir.path().join(METADATA_NAME),
                serde_json::to_string(&document).unwrap(),
            )
            .unwrap();
            Metadata::load(dir.path())
        };
        let old = LAST_PRE_PSABI_RECORD_VERSION.0;
        let new = RECORD_VERSION.0;
        assert_eq!(
            load_with(old, Some("x86-64-v2"), None).unwrap().cpu_profile,
            CpuProfile::X86_64V2LegacyBroadwell
        );
        assert_eq!(
            load_with(old, None, None).unwrap().cpu_profile,
            CpuProfile::X86_64V2LegacyBroadwell
        );
        assert_eq!(
            load_with(new, Some("x86-64-v2"), None).unwrap().cpu_profile,
            CpuProfile::X86_64V2
        );
        assert_eq!(
            load_with(new, None, None).unwrap().cpu_profile,
            CpuProfile::X86_64V2
        );
        assert_eq!(
            load_with(old, Some("x86-64-v3"), None).unwrap().cpu_profile,
            CpuProfile::X86_64V3
        );
        let renamed = load_with(old, Some("x86-64-v2"), Some("00")).unwrap_err();
        assert!(
            format!("{renamed:#}").contains("no recorder of that era wrote"),
            "{renamed:#}"
        );
    }

    /// A chaos schedule sets chaos mode and seeds only the scheduler: the
    /// guest's random numbers are recorded, not seeded.
    #[test]
    fn a_chaos_schedule_reaches_the_record_replay_configuration() {
        let mut config = record_or_replay_config(Path::new("replay-data"));
        RecordedSchedule::Default
            .apply(&mut config, Path::new("replay-data"))
            .unwrap();
        assert!(!config.chaos);
        assert_eq!(config.sched_seed, None);

        let seed = config.seed;
        RecordedSchedule::Chaos { seed: 16 }
            .apply(&mut config, Path::new("replay-data"))
            .unwrap();
        assert!(config.chaos);
        assert_eq!(config.sched_seed(), 16);
        assert_eq!(config.seed, seed, "only the scheduler is seeded");
    }

    #[test]
    fn a_recorded_schedule_round_trips_through_metadata_json() {
        let mut metadata = Metadata::new(&Command::new("/bin/true")).unwrap();
        for schedule in [
            RecordedSchedule::Chaos { seed: 7 },
            RecordedSchedule::ChaosChoiceTape {
                seed: 7,
                tape: detcore::Digest::new(&[1, 0, 255]),
            },
        ] {
            metadata.schedule = schedule;
            let loaded: Metadata =
                serde_json::from_str(&serde_json::to_string(&metadata).unwrap()).unwrap();
            assert_eq!(loaded.schedule, schedule);
        }
        // The tape is a variant, not a field a reader could ignore: metadata
        // naming a schedule this build does not know does not parse at all,
        // which is what makes an older reader refuse a tape recording rather
        // than replay it seeded.
        let text = serde_json::to_string(&metadata).unwrap();
        assert!(text.contains("ChaosChoiceTape"), "{text}");
        assert!(
            serde_json::from_str::<Metadata>(&text.replace("ChaosChoiceTape", "ChaosLater"))
                .is_err()
        );
    }

    /// A tape schedule points Detcore at the recording's own tape and seeds
    /// the scheduler beside it, since the seed draws every default. A
    /// directory without the tape is refused by name, never applied seeded.
    #[test]
    fn a_choice_tape_schedule_needs_the_recordings_tape() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = record_or_replay_config(dir.path());
        let schedule = RecordedSchedule::ChaosChoiceTape {
            seed: 5,
            tape: detcore::Digest::new(&[1, 0, 255]),
        };
        let refusal = schedule.apply(&mut config, dir.path()).unwrap_err();
        assert!(
            format!("{refusal:#}").contains("HERMIT_CHOICE_TAPE_MISSING"),
            "{refusal:#}"
        );

        fs::write(
            dir.path().join(crate::consts::CHOICE_TAPE_NAME),
            [1, 0, 255],
        )
        .unwrap();
        let mut config = record_or_replay_config(dir.path());
        schedule.apply(&mut config, dir.path()).unwrap();
        assert!(config.chaos);
        assert_eq!(config.sched_seed(), 5);
        assert_eq!(
            config.choice_tape,
            Some(dir.path().join(crate::consts::CHOICE_TAPE_NAME))
        );

        // An emptied tape is the case that matters: seeded in silence is
        // exactly what it would replay. A directory in its place is missing,
        // not a later generic failure.
        fs::write(dir.path().join(crate::consts::CHOICE_TAPE_NAME), []).unwrap();
        let refusal = schedule
            .apply(&mut record_or_replay_config(dir.path()), dir.path())
            .unwrap_err();
        assert!(
            format!("{refusal:#}").contains("HERMIT_CHOICE_TAPE_ALTERED"),
            "{refusal:#}"
        );
        fs::remove_file(dir.path().join(crate::consts::CHOICE_TAPE_NAME)).unwrap();
        fs::create_dir(dir.path().join(crate::consts::CHOICE_TAPE_NAME)).unwrap();
        let refusal = schedule
            .apply(&mut record_or_replay_config(dir.path()), dir.path())
            .unwrap_err();
        assert!(
            format!("{refusal:#}").contains("HERMIT_CHOICE_TAPE_MISSING"),
            "{refusal:#}"
        );
    }
}
