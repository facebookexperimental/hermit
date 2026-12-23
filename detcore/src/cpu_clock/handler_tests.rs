/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! The CPU clocks through the real syscall handlers, with a scripted global
//! scheduler: what `clock_gettime`, `clock_getres`, `clock_nanosleep` and
//! `timer_settime` answer for each kind of CPU clock id, and which requests
//! they make of the scheduler on the way. Also `waitid(P_PIDFD)` through a
//! pidfd the real `pidfd_open` handler opened, which asks the scheduler the
//! same question (`GlobalRequest::CpuClockProcess`) to tell whether the
//! pidfd's process is still the one it was opened on.

use std::sync::Mutex;

use reverie::Errno;
use reverie::Error;
use reverie::GlobalRPC;
use reverie::GlobalTool;
use reverie::Guest;
use reverie::Pid;
use reverie::Stack;
use reverie::Tid;
use reverie::Tool;
use reverie::syscalls::Addr;
use reverie::syscalls::AddrMut;
use reverie::syscalls::ClockGetres;
use reverie::syscalls::ClockGettime;
use reverie::syscalls::ClockId;
use reverie::syscalls::ClockNanosleep;
use reverie::syscalls::CloneFlags;
use reverie::syscalls::FromToRaw;
use reverie::syscalls::LocalMemory;
use reverie::syscalls::PidfdOpen;
use reverie::syscalls::Syscall;
use reverie::syscalls::SyscallInfo;
use reverie::syscalls::TimerCreate;
use reverie::syscalls::TimerSettime;
use reverie::syscalls::Timespec;
use reverie::syscalls::TimespecMutPtr;
use reverie::syscalls::Waitid;

use crate::Config;
use crate::Detcore;
use crate::GlobalState;
use crate::ThreadState;
use crate::scheduler::pid_namespaces::GuestPidAnswer;
use crate::tool_global::GlobalRequest;
use crate::tool_global::GlobalResponse;
use crate::tool_global::ResumeStatus;
use crate::types::ChildWaitSnapshot;
use crate::types::DetPid;
use crate::types::ExactChildWaitState;
use crate::types::LogicalTime;

/// The process, led by a thread the test never runs.
const PROCESS: i32 = 3;
/// The calling thread, which does not lead its process.
const CALLER: i32 = 7;
/// Another live thread of the process.
const SIBLING: i32 = 8;
/// Another live process.
const OTHER_PROCESS: i32 = 40;
/// An id that names no task.
const NOBODY: i32 = 99;
/// A process that has exited and been reaped: a signal still takes its
/// leader's id as naming it, a CPU clock not.
const REAPED: i32 = 41;
/// The caller's and the sibling's pids in a nested PID namespace, and one the
/// scheduler could not record.
const NESTED_CALLER: i32 = 2;
const NESTED_SIBLING: i32 = 3;
const UNTRANSLATABLE: i32 = 4;
/// What the global clock reads, in nanoseconds.
const GUEST_CLOCK_NANOS: u64 = 1_767_225_600_000_000_000;
/// The descriptor the scripted kernel's `pidfd_open` answers.
const PIDFD: i32 = 5;

fn process_clock(pid: i32, which: i32) -> i32 {
    (!pid << 3) | which
}

fn thread_clock(tid: i32, which: i32) -> i32 {
    (!tid << 3) | 4 | which
}

struct CpuClockGuest {
    config: Config,
    thread: ThreadState<crate::SeededMode>,
    requests: Mutex<Vec<&'static str>>,
    /// Whether the sibling has exited since the test began.
    sibling_exited: std::sync::atomic::AtomicBool,
    /// The incarnation of each task number, as the global state's inode
    /// pool counts births: a number absent here is on its first holder (1).
    /// A test inserts a higher count to model the kernel giving an exited
    /// task's number to a new task.
    incarnations: Mutex<std::collections::HashMap<i32, u32>>,
    /// Whether the other process has exited and been reaped since the test
    /// began: its number then names no process.
    other_process_reaped: std::sync::atomic::AtomicBool,
    /// The `(which, pid, options)` of each `waitid` that reached the scripted
    /// kernel, which finds no event for it.
    waitid_probes: Mutex<Vec<(i32, libc::pid_t, i32)>>,
    /// How many `waitid` probes the scripted kernel answers before it
    /// panics: a test that expects none, or a few, catches one too many.
    probe_limit: usize,
    /// The child event, `(si_code, si_status)` of the other process, that
    /// the scripted kernel's `waitid` reports; none reports no event.
    probe_reports: Option<(i32, i32)>,
    /// What the scheduler answers a wait that asks for a ready child, where
    /// a test scripts it; any other such question panics.
    ready_child: Option<ChildWaitSnapshot>,
    /// What the scheduler answers for the state of an exact child's exit,
    /// where a test scripts it.
    exit_state: Option<ExactChildWaitState>,
    /// The kernel reaps the other process and gives its number to a new one
    /// (incarnation 2) once this many more questions about that number have
    /// been answered (at least 1).
    reuse_after_questions: Mutex<Option<usize>>,
    /// Whether the test drives a waitid, whose probes reserve a scratch
    /// siginfo so a consuming wait takes effect before either guest output
    /// can fault. A clock call still panics on a scratch stack.
    waitid_scratch: bool,
    /// Whether the test drives a blocking wait, which may use a scratch
    /// stack, hand off (`RequestResources`) and set its private signal mask
    /// (`rt_sigprocmask`, `SetSavedGuestSigmask`); a clock call does none of
    /// these, and each panics unless this is set.
    blocking_wait: bool,
}

/// A scratch stack in this process's own memory (`LocalMemory`): each
/// allocation is a zeroed heap block of 8-byte words, live until the guard
/// its commit returns is dropped.
#[derive(Default)]
struct ScratchStack(Vec<Box<[u64]>>);

// `Stack::StackGuard` is bounded by `Drop`, which only an explicit impl
// satisfies; the blocks themselves are freed with the vector.
impl Drop for ScratchStack {
    fn drop(&mut self) {}
}

impl Stack for ScratchStack {
    type StackGuard = Self;

    fn size(&self) -> usize {
        self.0.iter().map(|block| block.len() * 8).sum()
    }

    fn capacity(&self) -> usize {
        64 * 1024
    }

    fn push<'stack, T>(&mut self, value: T) -> Addr<'stack, T> {
        let address = self.reserve::<T>();
        // SAFETY: the block holds `size_of::<T>()` bytes, aligned to 8,
        // which `reserve` checked is enough for `T`.
        unsafe { std::ptr::write(address.as_raw() as *mut T, value) };
        Addr::from_raw(address.as_raw()).unwrap()
    }

    fn reserve<'stack, T>(&mut self) -> AddrMut<'stack, T> {
        assert!(
            std::mem::align_of::<T>() <= 8,
            "an over-aligned guest value"
        );
        let words = std::mem::size_of::<T>().div_ceil(8).max(1);
        let mut block = vec![0_u64; words].into_boxed_slice();
        let address = block.as_mut_ptr() as usize;
        self.0.push(block);
        AddrMut::from_raw(address).unwrap()
    }

    fn commit(self) -> Result<Self::StackGuard, Errno> {
        Ok(self)
    }
}

#[reverie::tool]
impl GlobalRPC<GlobalState> for CpuClockGuest {
    async fn send_rpc(
        &self,
        message: <GlobalState as GlobalTool>::Request,
    ) -> <GlobalState as GlobalTool>::Response {
        let request = match crate::tool_global::without_cpu_publication(message.2) {
            GlobalRequest::WithForwardedCount(_, request) => *request,
            request => request,
        };
        // The blocking wait's bookkeeping of its private signal mask, which
        // the configuration decides whether to send; no test checks it.
        if self.blocking_wait && matches!(request, GlobalRequest::SetSavedGuestSigmask(_)) {
            return (None, GlobalResponse::SetSavedGuestSigmask(()));
        }
        let (name, response) = match request {
            GlobalRequest::GlobalTimeLowerBound => (
                "global-time",
                GlobalResponse::GlobalTimeLowerBound(LogicalTime::from_nanos(GUEST_CLOCK_NANOS)),
            ),
            GlobalRequest::GuestPid(caller, pid) => {
                assert_eq!(caller, DetPid::from_raw(CALLER));
                let answer = match pid {
                    NESTED_CALLER => GuestPidAnswer::Task {
                        task: DetPid::from_raw(CALLER),
                        own_init_caught: None,
                    },
                    NESTED_SIBLING => GuestPidAnswer::Task {
                        task: DetPid::from_raw(SIBLING),
                        own_init_caught: None,
                    },
                    UNTRANSLATABLE => GuestPidAnswer::Untranslatable("unrecorded".to_owned()),
                    _ => GuestPidAnswer::NoSuchPid,
                };
                ("guest-pid", GlobalResponse::GuestPid(answer))
            }
            GlobalRequest::CpuClockProcess(named) => {
                let sibling_exited = self
                    .sibling_exited
                    .load(std::sync::atomic::Ordering::SeqCst);
                let other_process_reaped = self
                    .other_process_reaped
                    .load(std::sync::atomic::Ordering::SeqCst);
                let incarnation = self
                    .incarnations
                    .lock()
                    .unwrap()
                    .get(&named.as_raw())
                    .copied()
                    .unwrap_or(1);
                let answer = match named.as_raw() {
                    SIBLING if sibling_exited => None,
                    OTHER_PROCESS if other_process_reaped => None,
                    PROCESS | CALLER | SIBLING => Some((DetPid::from_raw(PROCESS), incarnation)),
                    OTHER_PROCESS => Some((named, incarnation)),
                    _ => None,
                };
                if named.as_raw() == OTHER_PROCESS {
                    let mut left = self.reuse_after_questions.lock().unwrap();
                    match *left {
                        Some(1) => {
                            *left = None;
                            self.incarnations.lock().unwrap().insert(OTHER_PROCESS, 2);
                        }
                        Some(questions) => *left = Some(questions - 1),
                        None => {}
                    }
                }
                ("process-of", GlobalResponse::CpuClockProcess(answer))
            }
            // `pidfd_open` refuses a pid that names one of Hermit's own tasks.
            GlobalRequest::NamesHermitTask(_, Some(OTHER_PROCESS), OTHER_PROCESS) => {
                ("hermit-task", GlobalResponse::NamesHermitTask(false))
            }
            // A hand-off: in a run, other threads may run before the reply.
            GlobalRequest::RequestResources(..) if self.blocking_wait => (
                "resources",
                GlobalResponse::RequestResources(ResumeStatus::Normal),
            ),
            GlobalRequest::ExactChildWaitState(..) => (
                "exit-state",
                GlobalResponse::ExactChildWaitState(
                    self.exit_state.expect("the test scripted no exit state"),
                ),
            ),
            // Unscripted, a wait asks for a ready child only through a pidfd
            // whose process is gone, which it must not.
            GlobalRequest::ReadyChildWait(..) => match self.ready_child {
                Some(answer) => ("ready-child", GlobalResponse::ReadyChildWait(answer)),
                None => panic!(
                    "the wait asked the scheduler for a child by a number whose process the \
                     pidfd no longer names"
                ),
            },
            request => panic!("unexpected request: {request:?}"),
        };
        self.requests.lock().unwrap().push(name);
        (None, response)
    }

    fn config(&self) -> &Config {
        &self.config
    }
}

#[reverie::tool]
impl Guest<Detcore> for CpuClockGuest {
    type Memory = LocalMemory;
    type Stack = ScratchStack;
    fn pid(&self) -> Pid {
        Pid::from_raw(PROCESS)
    }
    fn tid(&self) -> Pid {
        Pid::from_raw(CALLER)
    }
    fn ppid(&self) -> Option<Pid> {
        None
    }
    fn memory(&self) -> LocalMemory {
        LocalMemory::new()
    }
    fn thread_state(&self) -> &ThreadState<crate::SeededMode> {
        &self.thread
    }
    fn thread_state_mut(&mut self) -> &mut ThreadState<crate::SeededMode> {
        &mut self.thread
    }
    async fn regs(&mut self) -> libc::user_regs_struct {
        panic!("CPU clocks need no registers")
    }
    async fn stack(&mut self) -> ScratchStack {
        assert!(
            self.blocking_wait || self.waitid_scratch,
            "CPU clocks need no scratch stack"
        );
        ScratchStack::default()
    }
    async fn daemonize(&mut self) {
        panic!("CPU clocks must not daemonize")
    }
    async fn inject<S: SyscallInfo>(&mut self, call: S) -> Result<i64, Errno> {
        let (number, args) = call.into_parts();
        match Syscall::from_raw(number, args) {
            Syscall::PidfdOpen(_) => Ok(PIDFD.into()),
            // A blocking wait's private signal mask, set and restored.
            Syscall::RtSigprocmask(_) if self.blocking_wait => Ok(0),
            Syscall::Waitid(call) => {
                let mut probes = self.waitid_probes.lock().unwrap();
                assert!(
                    probes.len() < self.probe_limit,
                    "the wait probed the kernel more often than the test expects: {probes:?}"
                );
                probes.push((call.which(), call.pid(), call.options()));
                if let (Some((code, status)), Some(info)) = (self.probe_reports, call.info()) {
                    report_child_event(info.as_raw(), code, status);
                }
                Ok(0)
            }
            _ => panic!("CPU clocks are not injected: {number:?}"),
        }
    }
    async fn tail_inject<S: SyscallInfo>(&mut self, _: S) -> reverie::Never {
        panic!("CPU clocks are not injected")
    }
    fn set_timer(&mut self, _: reverie::TimerSchedule) -> Result<(), Error> {
        panic!("no timer is configured")
    }
    fn set_timer_precise(&mut self, _: reverie::TimerSchedule) -> Result<(), Error> {
        panic!("no timer is configured")
    }
    fn read_clock(&mut self) -> Result<u64, Error> {
        panic!("no PMU clock is configured")
    }
}

/// The calling thread with some work, a sibling it created with some work
/// of its own, accounted, and the tool.
fn setup() -> (Detcore, CpuClockGuest, (LogicalTime, LogicalTime)) {
    let config = Config {
        virtualize_time: true,
        sequentialize_threads: true,
        panic_on_unsupported_syscalls: false,
        ..Config::default()
    };
    let tool = <Detcore as Tool>::new(Pid::from_raw(PROCESS), &config);
    let mut caller = ThreadState::<crate::SeededMode>::new(DetPid::from_raw(CALLER), &config, ());
    caller.detpid = Some(DetPid::from_raw(PROCESS));
    caller.thread_logical_time.add_rcbs(1_000);
    caller.thread_logical_time.add_syscall_with_cost(30_000);
    caller.clone_flags = Some(CloneFlags::CLONE_THREAD);
    let mut sibling = <Detcore as Tool>::init_thread_state(
        &tool,
        Tid::from_raw(SIBLING),
        Some((Tid::from_raw(CALLER), &caller)),
    );
    caller.clone_flags = None;
    sibling.detpid = Some(DetPid::from_raw(PROCESS));
    sibling.thread_logical_time.add_rcbs(400);
    sibling.thread_logical_time.add_syscall_with_cost(5_000);
    sibling.account_process_cpu_time();
    let sibling_time = sibling.thread_cpu_time();
    // Work the sibling did after its last accounting, which no other thread
    // can see until it accounts again.
    sibling.thread_logical_time.add_rcbs(1_000_000);
    let guest = CpuClockGuest {
        config,
        thread: caller,
        requests: Mutex::new(Vec::new()),
        sibling_exited: std::sync::atomic::AtomicBool::new(false),
        incarnations: Mutex::new(std::collections::HashMap::new()),
        other_process_reaped: std::sync::atomic::AtomicBool::new(false),
        waitid_probes: Mutex::new(Vec::new()),
        probe_limit: usize::MAX,
        probe_reports: None,
        ready_child: None,
        exit_state: None,
        reuse_after_questions: Mutex::new(None),
        waitid_scratch: false,
        blocking_wait: false,
    };
    (tool, guest, sibling_time)
}

fn take_requests(guest: &CpuClockGuest) -> Vec<&'static str> {
    std::mem::take(&mut *guest.requests.lock().unwrap())
}

async fn gettime(tool: &Detcore, guest: &mut CpuClockGuest, id: i32) -> Result<LogicalTime, Error> {
    let mut out = Timespec {
        tv_sec: -1,
        tv_nsec: -1,
    };
    let call = ClockGettime::new()
        .with_clockid(ClockId::from_raw(id as _))
        .with_tp(Some(TimespecMutPtr(
            AddrMut::from_ptr(&mut out as *mut Timespec).unwrap(),
        )));
    tool.handle_clock_gettime(guest, call).await?;
    Ok(LogicalTime::from_secs(out.tv_sec as u64) + LogicalTime::from_nanos(out.tv_nsec as u64))
}

fn errno(result: Result<impl std::fmt::Debug, Error>) -> Errno {
    match result {
        Err(Error::Errno(errno)) => errno,
        other => panic!("expected an errno, got {other:?}"),
    }
}

#[tokio::test]
async fn cpu_clocks_read_the_logical_cpu_accounting() {
    let (tool, mut guest, (sibling_user, sibling_system)) = setup();
    let (caller_user, caller_system) = guest.thread.thread_cpu_time();
    assert!(caller_user > LogicalTime::ZERO && caller_system > LogicalTime::ZERO);
    let caller = caller_user + caller_system;
    let sibling = sibling_user + sibling_system;

    for (id, expected) in [
        (libc::CLOCK_THREAD_CPUTIME_ID, caller),
        (thread_clock(0, 2), caller),
        (thread_clock(CALLER, 2), caller),
        (thread_clock(CALLER, 0), caller),
        (thread_clock(CALLER, 1), caller_user),
        (libc::CLOCK_PROCESS_CPUTIME_ID, caller + sibling),
        (process_clock(0, 2), caller + sibling),
        (process_clock(PROCESS, 1), caller_user + sibling_user),
        // clock_gettime alone takes the caller's own thread id for its
        // process (kernel/time/posix-cpu-timers.c:88-89).
        (process_clock(CALLER, 2), caller + sibling),
        (
            libc::CLOCK_REALTIME,
            LogicalTime::from_nanos(GUEST_CLOCK_NANOS),
        ),
        (
            libc::CLOCK_MONOTONIC,
            LogicalTime::from_nanos(GUEST_CLOCK_NANOS),
        ),
    ] {
        assert_eq!(
            gettime(&tool, &mut guest, id).await.unwrap(),
            expected,
            "{id}"
        );
        // Every clock read keeps the one global request it always made.
        assert_eq!(take_requests(&guest), ["global-time"], "{id}");
    }

    // A sibling's clock reads its time as of its last accounting.
    for (id, expected) in [
        (thread_clock(SIBLING, 2), sibling),
        (thread_clock(SIBLING, 1), sibling_user),
    ] {
        assert_eq!(
            gettime(&tool, &mut guest, id).await.unwrap(),
            expected,
            "{id}"
        );
        assert_eq!(take_requests(&guest), ["global-time", "process-of"], "{id}");
    }
}

#[tokio::test]
async fn cpu_clock_ids_naming_no_task_answer_as_linux_does() {
    let (tool, mut guest, _) = setup();
    for id in [
        thread_clock(NOBODY, 2),
        // A thread of another process is not a thread of the caller's.
        thread_clock(OTHER_PROCESS, 2),
    ] {
        assert_eq!(
            errno(gettime(&tool, &mut guest, id).await),
            Errno::EINVAL,
            "{id}"
        );
        assert_eq!(take_requests(&guest), ["global-time", "process-of"]);
    }
    for id in [
        process_clock(NOBODY, 2),
        // A sibling thread's id is not a process id.
        process_clock(SIBLING, 2),
    ] {
        assert_eq!(
            errno(gettime(&tool, &mut guest, id).await),
            Errno::EINVAL,
            "{id}"
        );
        assert_eq!(take_requests(&guest), ["global-time", "process-of"]);
    }
    // Clock bits 3 with the per-thread bit set name no clock.
    assert_eq!(
        errno(gettime(&tool, &mut guest, thread_clock(0, 3)).await),
        Errno::EINVAL
    );
    // Another process's clock is unserviceable: ENOSYS where the run allows
    // unsupported operations.
    assert_eq!(
        errno(gettime(&tool, &mut guest, process_clock(OTHER_PROCESS, 2)).await),
        Errno::ENOSYS
    );
}

/// In a nested PID namespace a clock id carries a pid of that namespace,
/// which the scheduler translates before the id is checked.
#[tokio::test]
async fn a_nested_namespace_pid_is_translated_first() {
    let (tool, mut guest, (sibling_user, sibling_system)) = setup();
    guest.thread.nested_pid_namespace = true;
    let (caller_user, caller_system) = guest.thread.thread_cpu_time();
    assert_eq!(
        gettime(&tool, &mut guest, thread_clock(NESTED_SIBLING, 2))
            .await
            .unwrap(),
        sibling_user + sibling_system
    );
    assert_eq!(
        take_requests(&guest),
        ["global-time", "guest-pid", "process-of"]
    );
    // The caller's own nested pid is the caller: no membership question.
    assert_eq!(
        gettime(&tool, &mut guest, thread_clock(NESTED_CALLER, 1))
            .await
            .unwrap(),
        caller_user
    );
    assert_eq!(take_requests(&guest), ["global-time", "guest-pid"]);
    assert_eq!(
        errno(gettime(&tool, &mut guest, thread_clock(NOBODY, 2)).await),
        Errno::EINVAL
    );
    assert_eq!(take_requests(&guest), ["global-time", "guest-pid"]);
    assert_eq!(
        errno(gettime(&tool, &mut guest, process_clock(UNTRANSLATABLE, 2)).await),
        Errno::ENOSYS
    );
    take_requests(&guest);
    // Pid 0 is the caller in every namespace.
    assert_eq!(
        gettime(&tool, &mut guest, thread_clock(0, 2))
            .await
            .unwrap(),
        caller_user + caller_system
    );
    assert_eq!(take_requests(&guest), ["global-time"]);
}

/// `clock_getres` on a CPU clock checks the task it names and reports the
/// clock kind's resolution: 1 ns for SCHED, one tick of a 250 Hz kernel for
/// PROF and VIRT (`posix_cpu_clock_getres`). Every other clock keeps 10 us.
#[tokio::test]
async fn clock_getres_validates_the_task_a_cpu_clock_names() {
    let (tool, mut guest, _) = setup();
    let getres = |id: i32, res: Option<&mut Timespec>| {
        ClockGetres::new()
            .with_clockid(ClockId::from_raw(id as _))
            .with_res(res.map(|res| AddrMut::from_ptr(res as *mut Timespec).unwrap()))
    };
    for (id, nanos) in [
        (libc::CLOCK_THREAD_CPUTIME_ID, 1),
        (libc::CLOCK_PROCESS_CPUTIME_ID, 1),
        (thread_clock(CALLER, 2), 1),
        (thread_clock(SIBLING, 0), 4_000_000),
        (thread_clock(0, 1), 4_000_000),
        (process_clock(PROCESS, 2), 1),
        (process_clock(0, 0), 4_000_000),
        // A clock of another process is valid; only reading it is refused.
        (process_clock(OTHER_PROCESS, 1), 4_000_000),
        (libc::CLOCK_MONOTONIC, 10_000),
    ] {
        assert_eq!(
            tool.handle_clock_getres(&mut guest, getres(id, None))
                .await
                .unwrap(),
            0,
            "{id}"
        );
        let mut res = Timespec {
            tv_sec: -1,
            tv_nsec: -1,
        };
        assert_eq!(
            tool.handle_clock_getres(&mut guest, getres(id, Some(&mut res)))
                .await
                .unwrap(),
            0,
            "{id}"
        );
        assert_eq!((res.tv_sec, res.tv_nsec), (0, nanos), "{id}");
    }
    for id in [
        thread_clock(NOBODY, 2),
        process_clock(NOBODY, 2),
        // A reaped process names no clock, though a signal still names it.
        process_clock(REAPED, 2),
        // Only clock_gettime takes the caller's thread id for its process.
        process_clock(CALLER, 2),
        thread_clock(0, 3),
    ] {
        assert_eq!(
            errno(tool.handle_clock_getres(&mut guest, getres(id, None)).await),
            Errno::EINVAL,
            "{id}"
        );
    }
}

#[tokio::test]
async fn clock_nanosleep_refuses_the_callers_own_thread_clock() {
    let (tool, mut guest, _) = setup();
    let request = Timespec {
        tv_sec: 0,
        tv_nsec: 1_000,
    };
    let sleep = |id: i32, req: Option<&Timespec>| {
        ClockNanosleep::new()
            .with_clockid(ClockId::from_raw(id as _))
            .with_flags(0)
            .with_req(req.map(|req| Addr::from_ptr(req as *const Timespec).unwrap()))
            .with_rem(None)
    };
    // `clock_thread` has no sleep: EOPNOTSUPP before the request is read.
    assert_eq!(
        errno(
            tool.handle_nanosleep_family(
                &mut guest,
                sleep(libc::CLOCK_THREAD_CPUTIME_ID, None).into()
            )
            .await
        ),
        Errno::EOPNOTSUPP
    );
    for id in [
        thread_clock(0, 2),
        thread_clock(CALLER, 2),
        thread_clock(NOBODY, 2),
        thread_clock(0, 3),
    ] {
        assert_eq!(
            errno(
                tool.handle_nanosleep_family(&mut guest, sleep(id, Some(&request)).into())
                    .await
            ),
            Errno::EINVAL,
            "{id}"
        );
    }
    assert!(
        take_requests(&guest)
            .iter()
            .all(|name| *name != "global-time")
    );
}

fn cpu_sleep(id: i32, flags: i32, req: &Timespec) -> ClockNanosleep {
    ClockNanosleep::new()
        .with_clockid(ClockId::from_raw(id as _))
        .with_flags(flags)
        .with_req(Some(Addr::from_ptr(req as *const Timespec).unwrap()))
        .with_rem(None)
}

/// A CPU-clock sleep returns at once where its deadline has been reached and
/// is refused where it would have to wait: Linux ends it only when the
/// clock's task has used the CPU time, and Detcore's sleeps count down on the
/// virtual clock, which any process advances, so an unrelated process
/// burning CPU would end it. None of these calls waits on the virtual clock
/// (no sleep request reaches the scheduler).
#[tokio::test]
async fn a_cpu_clock_sleep_that_would_wait_is_refused() {
    let (tool, mut guest, (sibling_user, sibling_system)) = setup();
    let (caller_user, caller_system) = guest.thread.thread_cpu_time();
    let process = caller_user + caller_system + sibling_user + sibling_system;
    let at = |time: LogicalTime| Timespec {
        tv_sec: (time.as_nanos() / 1_000_000_000) as i64,
        tv_nsec: (time.as_nanos() % 1_000_000_000) as i64,
    };
    let zero = Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    let micro = Timespec {
        tv_sec: 0,
        tv_nsec: 1_000,
    };
    let passed = at(process);
    let future = at(process + LogicalTime::from_nanos(1_000));
    for (id, flags, req) in [
        (libc::CLOCK_PROCESS_CPUTIME_ID, 0, &zero),
        (libc::CLOCK_PROCESS_CPUTIME_ID, libc::TIMER_ABSTIME, &passed),
        (process_clock(PROCESS, 2), libc::TIMER_ABSTIME, &zero),
        (thread_clock(SIBLING, 2), 0, &zero),
        // A zero request arms nothing, so it returns at once even on a clock
        // Detcore cannot read.
        (process_clock(OTHER_PROCESS, 2), libc::TIMER_ABSTIME, &zero),
        (process_clock(OTHER_PROCESS, 2), 0, &zero),
    ] {
        assert_eq!(
            tool.handle_nanosleep_family(&mut guest, cpu_sleep(id, flags, req).into())
                .await
                .unwrap(),
            0,
            "{id} {flags}"
        );
    }
    for (id, flags, req) in [
        (libc::CLOCK_PROCESS_CPUTIME_ID, 0, &micro),
        (libc::CLOCK_PROCESS_CPUTIME_ID, libc::TIMER_ABSTIME, &future),
        (process_clock(0, 0), 0, &micro),
        (thread_clock(SIBLING, 2), 0, &micro),
        (
            thread_clock(SIBLING, 2),
            libc::TIMER_ABSTIME,
            &at(sibling_user + sibling_system + LogicalTime::from_nanos(1)),
        ),
        (process_clock(OTHER_PROCESS, 2), 0, &micro),
        (process_clock(OTHER_PROCESS, 2), libc::TIMER_ABSTIME, &micro),
    ] {
        assert_eq!(
            errno(
                tool.handle_nanosleep_family(&mut guest, cpu_sleep(id, flags, req).into())
                    .await
            ),
            Errno::ENOSYS,
            "{id} {flags}"
        );
    }
    // A reaped process names no clock.
    assert_eq!(
        errno(
            tool.handle_nanosleep_family(
                &mut guest,
                cpu_sleep(process_clock(REAPED, 2), 0, &micro).into()
            )
            .await
        ),
        Errno::EINVAL
    );
    assert!(
        take_requests(&guest)
            .iter()
            .all(|name| *name == "process-of"),
        "only membership questions, never a sleep"
    );
}

async fn try_create_timer(
    tool: &Detcore,
    guest: &mut CpuClockGuest,
    clock: i32,
) -> Result<i32, Error> {
    // SAFETY: `sigevent` is plain data, valid when zeroed.
    let mut event: libc::sigevent = unsafe { std::mem::zeroed() };
    event.sigev_notify = libc::SIGEV_NONE;
    let mut id: libc::c_int = -1;
    let call = TimerCreate::new()
        .with_clockid(ClockId::from_raw(clock as _))
        .with_sevp(Some(
            AddrMut::from_ptr(&mut event as *mut libc::sigevent).unwrap(),
        ))
        .with_timerid(Some(
            AddrMut::from_ptr(&mut id as *mut libc::c_int).unwrap(),
        ));
    tool.handle_timer_create(guest, call).await?;
    Ok(id)
}

/// `timer_create` on a CPU clock checks the task the clock names, as
/// `posix_cpu_timer_create` does: EINVAL for no such task, a reaped process,
/// a thread of another process, or clock bits 3, and no timer is made.
#[tokio::test]
async fn timer_create_checks_the_task_a_cpu_clock_names() {
    let (tool, mut guest, _) = setup();
    for clock in [
        thread_clock(NOBODY, 2),
        process_clock(NOBODY, 2),
        process_clock(REAPED, 0),
        thread_clock(OTHER_PROCESS, 2),
        process_clock(SIBLING, 2),
    ] {
        assert_eq!(
            errno(try_create_timer(&tool, &mut guest, clock).await),
            Errno::EINVAL,
            "{clock}"
        );
    }
    assert!(!guest.thread.posix_timers.lock().unwrap().contains(0));
    // The caller's own thread clock is a valid timer clock, unlike a sleep's.
    assert_eq!(
        try_create_timer(&tool, &mut guest, thread_clock(CALLER, 2))
            .await
            .unwrap(),
        0
    );
}

async fn create_timer(tool: &Detcore, guest: &mut CpuClockGuest, clock: i32) -> i32 {
    // SAFETY: `sigevent` is plain data, valid when zeroed.
    let mut event: libc::sigevent = unsafe { std::mem::zeroed() };
    event.sigev_notify = libc::SIGEV_NONE;
    let mut id: libc::c_int = -1;
    let call = TimerCreate::new()
        .with_clockid(ClockId::from_raw(clock as _))
        .with_sevp(Some(
            AddrMut::from_ptr(&mut event as *mut libc::sigevent).unwrap(),
        ))
        .with_timerid(Some(
            AddrMut::from_ptr(&mut id as *mut libc::c_int).unwrap(),
        ));
    assert_eq!(tool.handle_timer_create(guest, call).await.unwrap(), 0);
    id
}

/// An absolute expiration on a CPU-clock timer is a CPU time of the task the
/// timer was created for. One that clock has already passed, with no reload,
/// fires at once, as `posix_cpu_timer_set` fires it. One that would wait for
/// CPU time still to come, or reload for more, is refused and arms nothing:
/// Detcore's timers count down on the virtual clock, which an unrelated
/// process would advance. The reading of another process's clock is refused
/// too.
#[tokio::test]
async fn an_absolute_cpu_timer_expiration_is_served_only_once_passed() {
    let (tool, mut guest, (sibling_user, sibling_system)) = setup();
    let (caller_user, caller_system) = guest.thread.thread_cpu_time();
    let sibling = sibling_user + sibling_system;
    let mut timers = Vec::new();
    for (clock, reading) in [
        (
            libc::CLOCK_PROCESS_CPUTIME_ID,
            caller_user + caller_system + sibling,
        ),
        (libc::CLOCK_THREAD_CPUTIME_ID, caller_user + caller_system),
        (thread_clock(SIBLING, 2), sibling),
        (process_clock(PROCESS, 1), caller_user + sibling_user),
    ] {
        timers.push((create_timer(&tool, &mut guest, clock).await, reading));
    }
    let wall_timer = create_timer(&tool, &mut guest, libc::CLOCK_MONOTONIC).await;
    let other = create_timer(&tool, &mut guest, process_clock(OTHER_PROCESS, 2)).await;
    {
        let posix = guest.thread.posix_timers.lock().unwrap();
        assert!(timers.iter().all(|(id, _)| posix.cpu_clock(*id).is_some()));
        assert!(posix.cpu_clock(wall_timer).is_none());
    }
    take_requests(&guest);
    let now = LogicalTime::from_nanos(GUEST_CLOCK_NANOS);
    let spec = |nanos: u64| libc::timespec {
        tv_sec: (nanos / 1_000_000_000) as i64,
        tv_nsec: (nanos % 1_000_000_000) as i64,
    };
    let arm = |id: i32, value: &libc::itimerspec| {
        TimerSettime::new()
            .with_timerid(id)
            .with_flags(libc::TIMER_ABSTIME)
            .with_new_value(Some(
                Addr::from_ptr(value as *const libc::itimerspec).unwrap(),
            ))
            .with_old_value(None)
    };
    for (id, reading) in timers {
        // Passed, or reached exactly, with no reload: fires at once.
        for expiration in [reading, LogicalTime::from_nanos(1)] {
            let value = libc::itimerspec {
                it_interval: spec(0),
                it_value: spec(expiration.as_nanos()),
            };
            assert_eq!(
                tool.handle_timer_settime(&mut guest, arm(id, &value))
                    .await
                    .unwrap(),
                0,
                "{id} {expiration:?}"
            );
            assert_eq!(
                guest.thread.posix_timers.lock().unwrap().gettime(id, now),
                Some((0, 0)),
                "{id} {expiration:?}"
            );
        }
        // Disarm, then try what would need CPU time still to come: nothing
        // is armed.
        let disarm = libc::itimerspec {
            it_interval: spec(0),
            it_value: spec(0),
        };
        tool.handle_timer_settime(&mut guest, arm(id, &disarm))
            .await
            .unwrap();
        for (value, interval) in [
            ((reading + LogicalTime::from_nanos(5_000_000)).as_nanos(), 0),
            (reading.as_nanos(), 1_000_000),
        ] {
            let value = libc::itimerspec {
                it_interval: spec(interval),
                it_value: spec(value),
            };
            assert_eq!(
                errno(tool.handle_timer_settime(&mut guest, arm(id, &value)).await),
                Errno::ENOSYS,
                "{id}"
            );
            assert_eq!(
                guest.thread.posix_timers.lock().unwrap().gettime(id, now),
                Some((0, 0)),
                "{id}: a refused arming arms nothing"
            );
        }
    }
    let value = libc::itimerspec {
        it_interval: spec(0),
        it_value: spec(5_000_000),
    };
    assert_eq!(
        errno(
            tool.handle_timer_settime(&mut guest, arm(other, &value))
                .await
        ),
        Errno::ENOSYS
    );
    // The clock reads the armings make, and, for a timer on another task's
    // clock, whether that task is still there; never a timer registration.
    assert!(
        take_requests(&guest)
            .iter()
            .all(|name| *name == "global-time" || *name == "process-of")
    );
}

/// `timer_settime` on a CPU-clock timer whose task is gone answers ESRCH,
/// arming or disarming nothing, as `posix_cpu_timer_set` does once the task
/// has been reaped: here a sibling thread that has exited since the timer was
/// made, for an absolute, a relative and a disarming value alike.
#[tokio::test]
async fn timer_settime_on_a_timer_whose_thread_exited_is_esrch() {
    let (tool, mut guest, _) = setup();
    let id = create_timer(&tool, &mut guest, thread_clock(SIBLING, 2)).await;
    guest
        .sibling_exited
        .store(true, std::sync::atomic::Ordering::SeqCst);
    for (flags, nanos) in [(libc::TIMER_ABSTIME, 5_000_000), (0, 5_000_000), (0, 0)] {
        let value = libc::itimerspec {
            it_interval: libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            },
            it_value: libc::timespec {
                tv_sec: 0,
                tv_nsec: nanos,
            },
        };
        let call = TimerSettime::new()
            .with_timerid(id)
            .with_flags(flags)
            .with_new_value(Some(
                Addr::from_ptr(&value as *const libc::itimerspec).unwrap(),
            ))
            .with_old_value(None);
        assert_eq!(
            errno(tool.handle_timer_settime(&mut guest, call).await),
            Errno::ESRCH,
            "{flags} {nanos}"
        );
    }
    let now = LogicalTime::from_nanos(GUEST_CLOCK_NANOS);
    assert_eq!(
        guest.thread.posix_timers.lock().unwrap().gettime(id, now),
        Some((0, 0)),
        "nothing was armed"
    );
}

/// A timer binds to the task it was created for, not to its number: once
/// that task has exited and the kernel has given its number to a new task,
/// arming or disarming the old timer is ESRCH, however much CPU time the
/// new task has — Linux retains the `struct pid` object, not the number
/// (`get_pid`, kernel/time/posix-cpu-timers.c:411; ESRCH at :634). A timer
/// created after the reuse binds to the new task. The caller's own thread
/// number is no fast path around the check: the caller may itself be the
/// new task holding a reused number.
#[tokio::test]
async fn timer_settime_after_the_timers_thread_number_is_reused_is_esrch() {
    let (tool, mut guest, _) = setup();
    let sibling_timer = create_timer(&tool, &mut guest, thread_clock(SIBLING, 2)).await;
    let own_timer = create_timer(&tool, &mut guest, thread_clock(CALLER, 2)).await;
    let arm = |id: i32, nanos: i64| {
        let value = libc::itimerspec {
            it_interval: libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            },
            it_value: libc::timespec {
                tv_sec: 0,
                tv_nsec: nanos,
            },
        };
        TimerSettime::new()
            .with_timerid(id)
            .with_flags(libc::TIMER_ABSTIME)
            .with_new_value(Some(
                Addr::from_ptr(&value as *const libc::itimerspec).unwrap(),
            ))
            .with_old_value(None)
    };
    // Both timers arm against their original tasks (a passed absolute
    // expiration fires at once), then disarm.
    for id in [sibling_timer, own_timer] {
        assert_eq!(
            tool.handle_timer_settime(&mut guest, arm(id, 1))
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            tool.handle_timer_settime(&mut guest, arm(id, 0))
                .await
                .unwrap(),
            0
        );
    }
    // The sibling exits and a new task takes its number; the caller is
    // replaced by a new task with the caller's number.
    guest.incarnations.lock().unwrap().insert(SIBLING, 2);
    guest.incarnations.lock().unwrap().insert(CALLER, 2);
    for id in [sibling_timer, own_timer] {
        assert_eq!(
            errno(tool.handle_timer_settime(&mut guest, arm(id, 1)).await),
            Errno::ESRCH,
            "{id}: the old timer must not bind to the new task"
        );
        assert_eq!(
            errno(tool.handle_timer_settime(&mut guest, arm(id, 0)).await),
            Errno::ESRCH,
            "{id}: disarming the old timer is ESRCH too"
        );
    }
    // Timers created now bind to the new tasks and arm.
    for clock in [thread_clock(SIBLING, 2), thread_clock(CALLER, 2)] {
        let id = create_timer(&tool, &mut guest, clock).await;
        assert_eq!(
            tool.handle_timer_settime(&mut guest, arm(id, 1))
                .await
                .unwrap(),
            0,
            "{clock}"
        );
    }
}

/// A pidfd on the other process, opened with `flags` through the real
/// `pidfd_open` handler, in a run that keeps no virtual file metadata (so
/// the handler injects no `fstat`) and sequentializes threads or not. What
/// `pidfd_open` asks the scheduler is not checked here.
async fn open_pidfd(sequentialize_threads: bool, flags: u32) -> (Detcore, CpuClockGuest) {
    let (tool, mut guest, _) = setup();
    guest.config.virtualize_metadata = false;
    guest.config.sequentialize_threads = sequentialize_threads;
    guest.waitid_scratch = true;
    let call = PidfdOpen::new()
        .with_pid(OTHER_PROCESS as u32)
        .with_flags(flags);
    assert_eq!(
        tool.handle_pidfd_open(&mut guest, call).await.unwrap(),
        i64::from(PIDFD)
    );
    take_requests(&guest);
    (tool, guest)
}

/// `waitid(P_PIDFD, PIDFD, info, options, NULL)` through the real handler.
async fn waitid_into(
    tool: &Detcore,
    guest: &mut CpuClockGuest,
    options: i32,
    info: &mut libc::siginfo_t,
) -> Result<i64, Error> {
    let call = Waitid::new()
        .with_which(libc::P_PIDFD as i32)
        .with_pid(PIDFD)
        .with_info(Some(
            AddrMut::from_ptr(info as *mut libc::siginfo_t).unwrap(),
        ))
        .with_options(options)
        .with_rusage(None);
    tool.handle_waitid(guest, call).await
}

/// [`waitid_into`] a zeroed `info`, and the `si_pid` the wait left in it.
async fn wait_on_pidfd(
    tool: &Detcore,
    guest: &mut CpuClockGuest,
    options: i32,
) -> (Result<i64, Error>, libc::pid_t) {
    // SAFETY: `siginfo_t` is plain data, valid when zeroed.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let result = waitid_into(tool, guest, options, &mut info).await;
    // SAFETY: waitid leaves zeroed output or writes the SIGCHLD variant.
    (result, unsafe { info.si_pid() })
}

fn take_waitid_probes(guest: &CpuClockGuest) -> Vec<(i32, libc::pid_t, i32)> {
    std::mem::take(&mut *guest.waitid_probes.lock().unwrap())
}

/// Write at `info` the record the kernel's waitid writes for an event of
/// the other process: `si_signo`, `si_errno`, `si_code`, then, after the
/// union's alignment, `si_pid`, `si_uid` and `si_status`, as every 64-bit
/// Linux `siginfo_t` lays them out. libc gives no way to build one.
fn report_child_event(info: usize, code: i32, status: i32) {
    let words: [i32; 7] = [libc::SIGCHLD, 0, code, 0, OTHER_PROCESS, 0, status];
    // SAFETY: `info` is the test's own `siginfo_t`, 128 bytes aligned to 8,
    // so its first seven 32-bit words are in bounds.
    unsafe { std::ptr::copy_nonoverlapping(words.as_ptr(), info as *mut i32, words.len()) };
}

/// A pidfd holds its process, not the process's number. Once that process
/// has been reaped, whether or not the kernel has since given its number to
/// a new task, a `waitid(P_PIDFD)` through the pidfd answers ECHILD at once:
/// `WNOHANG` or blocking, terminal or not, and on an `O_NONBLOCK` pidfd too
/// (`__do_wait`, kernel/exit.c: a `struct pid` with no task left is
/// `notask`, and `kernel_waitid` turns only a zero answer into EAGAIN). The
/// wait asks the scheduler one thing, before anything that could yield:
/// whether the pidfd's process is still the one it was opened on. It looks
/// for no child by the number and reaches no kernel wait.
#[tokio::test]
async fn waitid_through_a_pidfd_whose_process_is_gone_is_echild() {
    for flags in [0, libc::O_NONBLOCK as u32] {
        for reused in [true, false] {
            let (tool, mut guest) = open_pidfd(true, flags).await;
            if reused {
                // The kernel gave the reaped process's number to a new one.
                guest.incarnations.lock().unwrap().insert(OTHER_PROCESS, 2);
            } else {
                guest
                    .other_process_reaped
                    .store(true, std::sync::atomic::Ordering::SeqCst);
            }
            for options in [
                libc::WEXITED | libc::WNOHANG,
                libc::WEXITED,
                libc::WEXITED | libc::WSTOPPED | libc::WNOHANG,
                libc::WSTOPPED | libc::WCONTINUED,
            ] {
                let (result, _) = wait_on_pidfd(&tool, &mut guest, options).await;
                assert_eq!(
                    errno(result),
                    Errno::ECHILD,
                    "flags {flags:#x}, reused {reused}, options {options:#x}"
                );
                assert_eq!(
                    take_requests(&guest),
                    ["process-of"],
                    "flags {flags:#x}, reused {reused}, options {options:#x}"
                );
            }
            assert!(
                take_waitid_probes(&guest).is_empty(),
                "no wait reached the kernel"
            );
        }
    }
}

/// A wait through a pidfd for a state the scheduler does not model (stopped
/// or continued, here) probes the kernel once: for the pidfd's process, by
/// its pid as `P_PID`, never by the guest's descriptor number, which another
/// thread may close and reuse while the probe's resource request lets it
/// run. Linux resolves the descriptor once, at entry (`pidfd_get_pid` from
/// `kernel_waitid_prepare`, kernel/exit.c). The probe is always `WNOHANG`:
/// for an `O_NONBLOCK` pidfd, whose wait did not ask for it, the kernel
/// would otherwise block in the probe, so its no-event answer becomes
/// EAGAIN, as `kernel_waitid` answers through the descriptor. The wait
/// checks that the pidfd's process is still the one it was opened on at
/// entry and again after each hand-off before the probe: one for a
/// `WNOHANG` wait, two for the `O_NONBLOCK` pidfd's. Threads are not
/// sequentialized here, so the resource requests are no scheduler requests.
#[tokio::test]
async fn waitid_through_a_pidfd_probes_its_process_never_its_number() {
    let events = libc::WSTOPPED | libc::WCONTINUED;
    for (flags, options, expected, checks) in [
        (0, events | libc::WNOHANG, Ok(0), 2),
        (libc::O_NONBLOCK as u32, events, Err(Errno::EAGAIN), 3),
    ] {
        let (tool, mut guest) = open_pidfd(false, flags).await;
        let (result, si_pid) = wait_on_pidfd(&tool, &mut guest, options).await;
        assert_eq!(
            take_waitid_probes(&guest),
            [(libc::P_PID as i32, OTHER_PROCESS, events | libc::WNOHANG)],
            "flags {flags:#x}: the probe must name the pidfd's process, not descriptor \
             {PIDFD}, and must not block"
        );
        assert_eq!(
            result.map_err(|error| error.into_errno().unwrap()),
            expected,
            "flags {flags:#x}"
        );
        assert_eq!(si_pid, 0, "flags {flags:#x}: there is no event to report");
        assert_eq!(
            take_requests(&guest),
            vec!["process-of"; checks],
            "flags {flags:#x}: the identity checks at entry and after each hand-off"
        );
    }
}

/// One wait through a blocking pidfd on the other process, in a run that
/// sequentializes threads, during which the kernel reaps that process and
/// gives its number to a new one once `checks` identity checks have passed.
/// `ready_child` and `exit_state` script the scheduler. The wait must answer
/// ECHILD with every field `sys_waitid` writes on an error zeroed (each
/// starts as a sentinel), inject exactly the `probes`, and make exactly the
/// `requests` of the scheduler, the last of which is the check that failed.
async fn wait_across_a_reuse_is_echild(
    options: i32,
    ready_child: Option<ChildWaitSnapshot>,
    exit_state: Option<ExactChildWaitState>,
    checks: usize,
    probes: &[(i32, libc::pid_t, i32)],
    requests: &[&str],
) {
    let (tool, mut guest) = open_pidfd(true, 0).await;
    guest.blocking_wait = true;
    guest.ready_child = ready_child;
    guest.exit_state = exit_state;
    guest.probe_limit = probes.len();
    *guest.reuse_after_questions.lock().unwrap() = Some(checks);
    // SAFETY: `siginfo_t` is plain data, valid for any bytes.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    // SAFETY: as above; one `siginfo_t` is written.
    unsafe { std::ptr::write_bytes(&mut info as *mut libc::siginfo_t, 0xa5, 1) };
    let result = waitid_into(&tool, &mut guest, options, &mut info).await;
    assert_eq!(
        take_waitid_probes(&guest),
        probes,
        "a probe named the reused number"
    );
    assert_eq!(errno(result), Errno::ECHILD);
    assert_eq!(take_requests(&guest), requests);
    // SAFETY: plain data; the union is read as its SIGCHLD variant.
    let written = unsafe {
        (
            info.si_signo,
            info.si_errno,
            info.si_code,
            info.si_pid(),
            info.si_uid(),
            info.si_status(),
        )
    };
    assert_eq!(
        written,
        (0, 0, 0, 0, 0, 0),
        "the error left the sentinel in siginfo"
    );
}

/// (i) The one-shot path's resource request is a hand-off. The check at the
/// top of its child selection, right after it, answers ECHILD before the
/// scheduler is asked for a ready child by number: without it, "no event
/// yet" for the new process would be answered as 0.
#[tokio::test]
async fn waitid_through_a_pidfd_rechecks_after_the_one_shot_hand_off() {
    wait_across_a_reuse_is_echild(
        libc::WEXITED | libc::WNOHANG,
        Some(ChildWaitSnapshot {
            ready: None,
            has_child: true,
            has_live_child: true,
        }),
        None,
        1,
        &[],
        &["process-of", "ready-child", "resources", "process-of"],
    )
    .await;
}

/// A wait without `WNOHANG` hands off first, to snapshot its pidfd's
/// flags. The check after that hand-off answers ECHILD before the scheduler
/// is asked whether the number is the caller's child.
#[tokio::test]
async fn waitid_through_a_pidfd_rechecks_after_its_first_hand_off() {
    wait_across_a_reuse_is_echild(
        libc::WEXITED,
        Some(ChildWaitSnapshot {
            ready: None,
            has_child: true,
            has_live_child: true,
        }),
        None,
        1,
        &[],
        &["process-of", "resources", "process-of"],
    )
    .await;
}

/// (iv) The blocking path checks before it parks on the number, so it never
/// waits for a new process's exit.
#[tokio::test]
async fn waitid_through_a_pidfd_rechecks_before_parking() {
    wait_across_a_reuse_is_echild(
        libc::WEXITED,
        Some(ChildWaitSnapshot {
            ready: None,
            has_child: true,
            has_live_child: true,
        }),
        None,
        2,
        &[],
        &[
            "process-of",
            "resources",
            "process-of",
            "ready-child",
            "process-of",
        ],
    )
    .await;
}

/// The park is a hand-off: the check on waking answers ECHILD before the
/// scheduler is asked for a ready child by number.
#[tokio::test]
async fn waitid_through_a_pidfd_rechecks_on_waking() {
    wait_across_a_reuse_is_echild(
        libc::WEXITED,
        Some(ChildWaitSnapshot {
            ready: None,
            has_child: true,
            has_live_child: true,
        }),
        None,
        3,
        &[],
        &[
            "process-of",
            "resources",
            "process-of",
            "ready-child",
            "process-of",
            "resources",
            "process-of",
        ],
    )
    .await;
}

/// (ii) The blocking path's ready child is the pidfd's process readied by
/// number, after a wait for its physical exit that can hand off: the check
/// there answers ECHILD before the child's pid lookup and its wait.
#[tokio::test]
async fn waitid_through_a_pidfd_rechecks_before_binding_its_ready_child() {
    wait_across_a_reuse_is_echild(
        libc::WEXITED,
        Some(ChildWaitSnapshot {
            ready: Some(DetPid::from_raw(OTHER_PROCESS)),
            has_child: true,
            has_live_child: false,
        }),
        Some(ExactChildWaitState::LogicallyExited),
        4,
        &[],
        &[
            "process-of",
            "resources",
            "process-of",
            "ready-child",
            "process-of",
            "resources",
            "process-of",
            "ready-child",
            "exit-state",
            "process-of",
        ],
    )
    .await;
}

/// (iii) A blocking wait for a stop or continue polls the kernel by the
/// number: the check before each poll answers ECHILD before the pid lookup
/// and the probe.
#[tokio::test]
async fn waitid_through_a_pidfd_rechecks_before_each_poll() {
    wait_across_a_reuse_is_echild(
        libc::WSTOPPED | libc::WCONTINUED,
        None,
        None,
        4,
        &[],
        &[
            "process-of",
            "resources",
            "process-of",
            "process-of",
            "resources",
            "process-of",
            "process-of",
        ],
    )
    .await;
}

/// The one-shot path's wait for its ready child's physical exit is a
/// hand-off: the check after it answers ECHILD before the child's pid
/// lookup and its wait.
#[tokio::test]
async fn waitid_through_a_pidfd_rechecks_after_waiting_for_a_physical_exit() {
    wait_across_a_reuse_is_echild(
        libc::WEXITED | libc::WNOHANG,
        Some(ChildWaitSnapshot {
            ready: Some(DetPid::from_raw(OTHER_PROCESS)),
            has_child: true,
            has_live_child: false,
        }),
        Some(ExactChildWaitState::PhysicalExitPending),
        2,
        &[],
        &[
            "process-of",
            "ready-child",
            "resources",
            "process-of",
            "ready-child",
            "exit-state",
            "resources",
            "exit-state",
            "process-of",
        ],
    )
    .await;
}

/// The one-shot path yields while its ready child is not yet waitable in
/// the kernel, then waits for it again: the check after the yield answers
/// ECHILD before that second wait.
#[tokio::test]
async fn waitid_through_a_pidfd_rechecks_after_yielding_for_its_ready_child() {
    wait_across_a_reuse_is_echild(
        libc::WEXITED | libc::WNOHANG,
        Some(ChildWaitSnapshot {
            ready: Some(DetPid::from_raw(OTHER_PROCESS)),
            has_child: true,
            has_live_child: false,
        }),
        Some(ExactChildWaitState::LogicallyExited),
        3,
        &[(
            libc::P_PID as i32,
            OTHER_PROCESS,
            libc::WEXITED | libc::WNOHANG,
        )],
        &[
            "process-of",
            "ready-child",
            "resources",
            "process-of",
            "ready-child",
            "exit-state",
            "process-of",
            "process-of",
        ],
    )
    .await;
}

/// An `O_NONBLOCK` pidfd's wait without `WNOHANG` takes the one-shot path.
/// For a ready child it injects `waitid(P_PID)` on the child's pid, which no
/// longer names the descriptor, so the kernel would not take the pidfd's
/// `O_NONBLOCK`: the injection must carry `WNOHANG` itself, as the probe of
/// a pidfd's process does. This test observes one thing, deterministically:
/// whether the injected waitid in that arm lacks WNOHANG for an O_NONBLOCK
/// pidfd, asserted on the recorded injection options in the scripted
/// harness. "Blocks for host time" is not itself observable in the test.
/// The scheduler reports the child ready and logically exited, and the
/// scripted kernel finds no event, so the wait yields; the kernel gives the
/// number to a new process after the fourth identity check, so the check
/// after the yield answers ECHILD instead of a second injection. Without
/// `WNOHANG` there, the recorded options are `WEXITED` alone and the first
/// assertion fails.
#[tokio::test]
async fn waitid_through_a_nonblocking_pidfd_injects_wnohang_for_its_ready_child() {
    let (tool, mut guest) = open_pidfd(true, libc::O_NONBLOCK as u32).await;
    // The wait hands off (`RequestResources`) once, to snapshot its pidfd's
    // flags.
    guest.blocking_wait = true;
    guest.ready_child = Some(ChildWaitSnapshot {
        ready: Some(DetPid::from_raw(OTHER_PROCESS)),
        has_child: true,
        has_live_child: false,
    });
    guest.exit_state = Some(ExactChildWaitState::LogicallyExited);
    guest.probe_limit = 1;
    *guest.reuse_after_questions.lock().unwrap() = Some(4);
    let (result, _) = wait_on_pidfd(&tool, &mut guest, libc::WEXITED).await;
    assert_eq!(
        take_waitid_probes(&guest),
        [(
            libc::P_PID as i32,
            OTHER_PROCESS,
            libc::WEXITED | libc::WNOHANG,
        )],
        "the injected waitid for an O_NONBLOCK pidfd's ready child lacks WNOHANG"
    );
    assert_eq!(errno(result), Errno::ECHILD);
    assert_eq!(
        take_requests(&guest),
        [
            "process-of",
            "resources",
            "process-of",
            "ready-child",
            "process-of",
            "ready-child",
            "exit-state",
            "process-of",
            "process-of",
        ]
    );
}

/// A stop or continue of the pidfd's process, reported by the rewritten
/// one-shot probe (`P_PID` with `WNOHANG`), reaches the guest as the kernel
/// wrote it, through `task_of_guest_pid` and `finish_waitid_result`:
/// `si_pid` names the process, and `si_code` and `si_status` the event. An
/// `O_NONBLOCK` pidfd's wait reports an event too; only no event is EAGAIN.
#[tokio::test]
async fn waitid_through_a_pidfd_reports_a_stop_or_continue_from_its_probe() {
    let stopped = (libc::CLD_STOPPED, libc::SIGSTOP);
    let continued = (libc::CLD_CONTINUED, libc::SIGCONT);
    for (flags, options, (code, status)) in [
        (0, libc::WSTOPPED | libc::WNOHANG, stopped),
        (0, libc::WCONTINUED | libc::WNOHANG, continued),
        (libc::O_NONBLOCK as u32, libc::WSTOPPED, stopped),
    ] {
        let (tool, mut guest) = open_pidfd(false, flags).await;
        guest.probe_reports = Some((code, status));
        // SAFETY: `siginfo_t` is plain data, valid when zeroed.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let result = waitid_into(&tool, &mut guest, options, &mut info).await;
        assert_eq!(
            take_waitid_probes(&guest),
            [(libc::P_PID as i32, OTHER_PROCESS, options | libc::WNOHANG)],
            "{code}: the probe names the pidfd's process"
        );
        assert_eq!(
            result.map_err(|error| error.into_errno().unwrap()),
            Ok(0),
            "{code}"
        );
        assert_eq!(info.si_signo, libc::SIGCHLD, "{code}");
        assert_eq!(info.si_code, code);
        // SAFETY: the wait wrote the SIGCHLD variant.
        assert_eq!(
            unsafe { (info.si_pid(), info.si_status()) },
            (OTHER_PROCESS, status)
        );
    }
}
