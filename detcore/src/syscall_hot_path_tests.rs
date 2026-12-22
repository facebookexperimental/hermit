/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! The per-syscall hot path: what a syscall's forwarding to the record or
//! replay tool does, and how large the futures it builds are.

use std::future::Future;
use std::sync::Mutex;

use reverie::Errno;
use reverie::Error;
use reverie::GlobalRPC;
use reverie::GlobalTool;
use reverie::Guest;
use reverie::Pid;
use reverie::Stack;
use reverie::Subscription;
use reverie::Tool;
use reverie::syscalls::Addr;
use reverie::syscalls::AddrMut;
use reverie::syscalls::LocalMemory;
use reverie::syscalls::Syscall;
use reverie::syscalls::SyscallArgs;
use reverie::syscalls::SyscallInfo;
use reverie::syscalls::Sysno;
use serde::Deserialize;
use serde::Serialize;

use crate::Config;
use crate::Detcore;
use crate::GlobalState;
use crate::ThreadState;
use crate::record_or_replay::NoopTool;
use crate::run_mode::RunMode;
use crate::tool_global::GlobalRequest;
use crate::tool_global::GlobalResponse;
use crate::types::DetPid;

const TID: i32 = 4242;

/// A thread that records every syscall injected through it and answers each
/// with `reply`, or with the reply a test gives that syscall
/// (`with_reply_to`). Nothing else it offers is expected to be used, but for
/// its registers where a test supplies them (`with_registers`), a backend's
/// typed refusal where a test supplies one (`with_refusal`), and the two
/// requests a read of a rendered procfs file sends where a test supplies the
/// process table's answer (`with_procfs_task_answer`).
pub(crate) struct InjectGuest<T: RunMode<RecordReplay: reverie::Tool<ThreadState = ()>>> {
    pub(crate) config: Config,
    thread: ThreadState<T>,
    reply: Result<i64, Errno>,
    replies_to: Vec<(Sysno, Result<i64, Errno>)>,
    registers: Option<libc::user_regs_struct>,
    refusal: Option<reverie::UnsupportedRefusal>,
    injected: Mutex<Vec<(Sysno, SyscallArgs)>>,
    memory_map: Option<reverie::MemoryMap>,
    memory_map_calls: std::sync::atomic::AtomicUsize,
    overlap_answer: Option<Result<bool, reverie::FactError>>,
    procfs_task: Option<crate::procfs::listing::ProcfsTaskAnswer>,
    rpcs: Mutex<Vec<GlobalRequest>>,
    runtime_fd: Option<i32>,
    _tool: std::marker::PhantomData<T>,
}

impl<T: RunMode<RecordReplay: reverie::Tool<ThreadState = ()>>> InjectGuest<T> {
    pub(crate) fn new(reply: Result<i64, Errno>) -> Self {
        let config = Config::default();
        let thread = ThreadState::<T>::new(DetPid::from_raw(TID), &config, ());
        Self {
            config,
            thread,
            reply,
            replies_to: Vec::new(),
            registers: None,
            refusal: None,
            injected: Mutex::new(Vec::new()),
            memory_map: None,
            memory_map_calls: std::sync::atomic::AtomicUsize::new(0),
            overlap_answer: None,
            procfs_task: None,
            rpcs: Mutex::new(Vec::new()),
            runtime_fd: None,
            _tool: std::marker::PhantomData,
        }
    }

    /// Answer every injection of `sysno` with `reply` rather than with the
    /// reply every other syscall gets.
    pub(crate) fn with_reply_to(mut self, sysno: Sysno, reply: Result<i64, Errno>) -> Self {
        self.replies_to.push((sysno, reply));
        self
    }

    /// Answer the `memory_map` fact with `map` rather than not providing it.
    pub(crate) fn with_memory_map(mut self, map: reverie::MemoryMap) -> Self {
        self.memory_map = Some(map);
        self
    }

    /// Answer `memory_map_overlaps` with `answer` whatever the range, as a
    /// backend that answers it from its own address space may where its
    /// whole memory map fails, rather than reading it from `memory_map`.
    pub(crate) fn with_overlap_answer(mut self, answer: Result<bool, reverie::FactError>) -> Self {
        self.overlap_answer = Some(answer);
        self
    }

    /// Answer `regs` with `registers` rather than refusing to.
    pub(crate) fn with_registers(mut self, registers: libc::user_regs_struct) -> Self {
        self.registers = Some(registers);
        self
    }

    /// Report `refusal` as the backend's record of the last injection, once.
    pub(crate) fn with_refusal(mut self, refusal: reverie::UnsupportedRefusal) -> Self {
        self.refusal = Some(refusal);
        self
    }

    /// Report `fd` as the backend runtime's own descriptor
    /// (`Guest::is_runtime_owned_fd`), as a shared-table backend would.
    pub(crate) fn with_runtime_fd(mut self, fd: i32) -> Self {
        self.runtime_fd = Some(fd);
        self
    }

    /// Answer the global tool's two requests a read of a rendered procfs file
    /// sends, rather than panicking at them: the process table's question
    /// about the task the file names (`tool_global::procfs_task`) with
    /// `answer`, and the report of an unsupported operation
    /// (`tool_global::report_unsupported_syscall`) with its acknowledgement.
    /// Every other request still panics.
    pub(crate) fn with_procfs_task_answer(
        mut self,
        answer: crate::procfs::listing::ProcfsTaskAnswer,
    ) -> Self {
        self.procfs_task = Some(answer);
        self
    }

    pub(crate) fn injected(&self) -> Vec<(Sysno, SyscallArgs)> {
        self.injected.lock().unwrap().clone()
    }

    /// The global requests answered (`with_procfs_task_answer`), in order.
    pub(crate) fn rpcs(&self) -> Vec<GlobalRequest> {
        self.rpcs.lock().unwrap().clone()
    }

    /// How many times the whole memory map was asked for, by anyone: the
    /// cost `Guest::memory_map_overlaps` exists to avoid.
    pub(crate) fn memory_map_calls(&self) -> usize {
        self.memory_map_calls
            .load(std::sync::atomic::Ordering::SeqCst)
    }
}

pub(crate) struct UnusedStack;
pub(crate) struct UnusedStackGuard;
impl Drop for UnusedStackGuard {
    fn drop(&mut self) {}
}
impl Stack for UnusedStack {
    type StackGuard = UnusedStackGuard;
    fn size(&self) -> usize {
        panic!("the hot path needs no scratch stack")
    }
    fn capacity(&self) -> usize {
        panic!("the hot path needs no scratch stack")
    }
    fn push<'a, V>(&mut self, _: V) -> Addr<'a, V> {
        panic!("the hot path needs no scratch stack")
    }
    fn reserve<'a, V>(&mut self) -> AddrMut<'a, V> {
        panic!("the hot path needs no scratch stack")
    }
    fn commit(self) -> Result<Self::StackGuard, Errno> {
        panic!("the hot path needs no scratch stack")
    }
}

#[reverie::tool]
impl<T: RunMode<RecordReplay: reverie::Tool<ThreadState = ()>>> GlobalRPC<GlobalState>
    for InjectGuest<T>
{
    async fn send_rpc(
        &self,
        message: <GlobalState as GlobalTool>::Request,
    ) -> <GlobalState as GlobalTool>::Response {
        let request = match message.2 {
            GlobalRequest::WithForwardedCount(_, request) => *request,
            request => request,
        };
        let response = match (&request, &self.procfs_task) {
            (GlobalRequest::ProcfsTask(..), Some(answer)) => {
                GlobalResponse::ProcfsTask(answer.clone())
            }
            (GlobalRequest::ReportUnsupportedSyscall(_), Some(_)) => {
                GlobalResponse::ReportUnsupportedSyscall(())
            }
            _ => panic!("forwarding a syscall sent an RPC: {request:?}"),
        };
        self.rpcs.lock().unwrap().push(request);
        (None, response)
    }
    fn config(&self) -> &Config {
        &self.config
    }
}

#[reverie::tool]
impl<T: RunMode<RecordReplay: reverie::Tool<ThreadState = ()>>> Guest<Detcore<T>>
    for InjectGuest<T>
{
    type Memory = LocalMemory;
    type Stack = UnusedStack;
    fn pid(&self) -> Pid {
        Pid::from_raw(TID)
    }
    fn tid(&self) -> Pid {
        Pid::from_raw(TID)
    }
    fn ppid(&self) -> Option<Pid> {
        None
    }
    fn memory(&self) -> LocalMemory {
        LocalMemory::new()
    }
    fn is_runtime_owned_fd(&self, fd: i32) -> bool {
        self.runtime_fd == Some(fd)
    }
    fn thread_state(&self) -> &ThreadState<T> {
        &self.thread
    }
    fn thread_state_mut(&mut self) -> &mut ThreadState<T> {
        &mut self.thread
    }
    async fn regs(&mut self) -> libc::user_regs_struct {
        self.registers
            .expect("forwarding a syscall needs no registers")
    }
    async fn stack(&mut self) -> UnusedStack {
        panic!("forwarding a syscall needs no scratch stack")
    }
    async fn daemonize(&mut self) {
        panic!("forwarding a syscall must not daemonize")
    }
    async fn inject<S: SyscallInfo>(&mut self, call: S) -> Result<i64, Errno> {
        let (number, args) = call.into_parts();
        self.injected.lock().unwrap().push((number, args));
        self.replies_to
            .iter()
            .find(|(sysno, _)| *sysno == number)
            .map_or(self.reply, |(_, reply)| *reply)
    }
    async fn tail_inject<S: SyscallInfo>(&mut self, _: S) -> reverie::Never {
        panic!("forwarding a syscall must not tail-inject")
    }
    fn set_timer(&mut self, _: reverie::TimerSchedule) -> Result<(), reverie::Error> {
        panic!("forwarding a syscall arms no timer")
    }
    fn set_timer_precise(&mut self, _: reverie::TimerSchedule) -> Result<(), reverie::Error> {
        panic!("forwarding a syscall arms no timer")
    }
    fn read_clock(&mut self) -> Result<u64, reverie::Error> {
        panic!("forwarding a syscall reads no clock")
    }
    fn take_unsupported_refusal(&mut self) -> Option<reverie::UnsupportedRefusal> {
        self.refusal.take()
    }
    fn memory_map(&self, _tid: Pid) -> Result<reverie::MemoryMap, reverie::FactError> {
        self.memory_map_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.memory_map
            .clone()
            .ok_or(reverie::FactError::NotProvided)
    }
    fn memory_map_overlaps(
        &self,
        tid: Pid,
        start: u64,
        end: u64,
    ) -> Result<bool, reverie::FactError> {
        match self.overlap_answer {
            Some(answer) => answer,
            // The trait's default, from `memory_map`, restated: an override
            // cannot call the default it replaces. It must stay the same as
            // `reverie::Guest::memory_map_overlaps`'s default.
            None if end <= start => Ok(false),
            None => Ok(self.memory_map(tid)?.overlaps(start, end)),
        }
    }
}

pub(crate) fn detcore<T: RunMode<RecordReplay: reverie::Tool<ThreadState = ()>>>() -> Detcore<T> {
    <Detcore<T> as Tool>::new(Pid::from_raw(TID), &Config::default())
}

fn calls() -> Vec<Syscall> {
    vec![
        Syscall::from_raw(Sysno::getppid, SyscallArgs::new(0, 0, 0, 0, 0, 0)),
        Syscall::from_raw(Sysno::getpid, SyscallArgs::new(0, 0, 0, 0, 0, 0)),
        // A call with arguments, none of them a path: the arguments must
        // reach the injection unchanged.
        Syscall::from_raw(Sysno::lseek, SyscallArgs::new(3, 17, 1, 0, 0, 0)),
    ]
}

/// Detcore's forwarding of a syscall with no recorder or replayer gives the
/// same result, and injects exactly the same calls, as `NoopTool`'s own
/// `handle_syscall_event` reached through `into_guest`, the route it took
/// before forwarding injected directly. Both a success and an errno.
#[test]
fn forwarding_without_a_record_tool_matches_noop_tool() {
    futures::executor::block_on(async {
        for reply in [Ok(42), Ok(0), Err(Errno::EBADF), Err(Errno::EINTR)] {
            for call in calls() {
                let tool = detcore::<crate::SeededMode<NoopTool>>();
                let mut direct = InjectGuest::<crate::SeededMode>::new(reply);
                let forwarded = tool
                    .record_or_replay_preserving_tool_errors(&mut direct, call)
                    .await;

                let mut through_tool = InjectGuest::<crate::SeededMode>::new(reply);
                let expected = NoopTool
                    .handle_syscall_event(&mut through_tool.into_guest(), call)
                    .await;

                assert_eq!(
                    forwarded.map_err(|error| error.into_errno().unwrap()),
                    expected.map_err(|error| error.into_errno().unwrap()),
                    "{call:?} answered {reply:?}"
                );
                assert_eq!(direct.injected(), through_tool.injected(), "{call:?}");
                assert_eq!(direct.injected().len(), 1, "{call:?}");
            }
        }
    })
}

/// A custom record or replay tool that answers every call itself, as a
/// replayer does, without injecting it. It has no `RecordOrReplay` impl of
/// its own: the blanket impl makes every qualifying Tool one, as before.
#[derive(Debug, Default, Serialize, Deserialize)]
struct AnsweringTool;

#[reverie::tool]
impl Tool for AnsweringTool {
    type GlobalState = GlobalState;
    type ThreadState = ();

    fn subscriptions(_cfg: &Config) -> Subscription {
        Subscription::none()
    }

    async fn handle_syscall_event<G: Guest<Self>>(
        &self,
        _guest: &mut G,
        call: Syscall,
    ) -> Result<i64, Error> {
        Ok(1000 + call.number() as i64)
    }
}

/// A custom tool needs no explicit `RecordOrReplay` impl to sit under
/// Detcore (this compiles only through the blanket impl), and only
/// `NoopTool` is bypassed: any other record or replay tool, zero-sized like
/// `NoopTool` or not, still answers every forwarded call itself.
#[test]
fn a_custom_record_tool_without_an_impl_still_answers_forwarded_calls() {
    assert!(crate::record_or_replay::injects_only::<NoopTool>());
    assert!(!crate::record_or_replay::injects_only::<AnsweringTool>());
    assert!(!crate::record_or_replay::injects_only::<u64>());
    futures::executor::block_on(async {
        for call in calls() {
            let tool = detcore::<crate::SeededMode<AnsweringTool>>();
            let mut guest = InjectGuest::<crate::SeededMode<AnsweringTool>>::new(Ok(7));
            let result = tool
                .record_or_replay_preserving_tool_errors(&mut guest, call)
                .await
                .unwrap();
            assert_eq!(result, 1000 + call.number() as i64, "{call:?}");
            assert!(guest.injected().is_empty(), "{call:?}");
        }
    })
}

fn future_size<F: Future>(_: &F) -> usize {
    std::mem::size_of::<F>()
}

/// The size in bytes of the futures one forwarded syscall builds. Every one
/// is moved at least once (into its box, or into its parent's state), so a
/// smaller future is a shorter copy on every syscall.
fn hot_path_future_sizes() -> Vec<(&'static str, usize)> {
    let tool = detcore::<crate::SeededMode<NoopTool>>();
    let mut guest = InjectGuest::<crate::SeededMode>::new(Ok(0));
    let call = calls()[0];
    let handler = <Detcore as Tool>::handle_syscall_event(&tool, &mut guest, call);
    let handler_size = std::mem::size_of_val(&*handler);
    drop(handler);
    let forward = tool.record_or_replay_preserving_tool_errors(&mut guest, call);
    let forward_size = future_size(&forward);
    drop(forward);
    let passthrough = tool.passthrough(&mut guest, call);
    let passthrough_size = future_size(&passthrough);
    drop(passthrough);
    vec![
        ("Detcore::handle_syscall_event", handler_size),
        (
            "Detcore::record_or_replay_preserving_tool_errors",
            forward_size,
        ),
        ("Detcore::passthrough", passthrough_size),
    ]
}

/// Prints the sizes (run with `--nocapture`) and bounds them, so that a
/// change that grows the per-syscall futures back is noticed.
#[test]
fn hot_path_futures_stay_small() {
    // Measured with the pinned toolchain: 7072, 344 and 424 bytes. Before
    // the open family was boxed and the `/proc` translation was gated, the
    // same three were 8384, 1768 and 1848.
    let bounds = [7424, 512, 512];
    let sizes = hot_path_future_sizes();
    for ((name, size), bound) in sizes.iter().zip(bounds) {
        eprintln!("future size: {name} = {size} bytes (bound {bound})");
        assert!(
            *size <= bound,
            "{name} grew to {size} bytes: box the arm or call that made it larger"
        );
    }
}
