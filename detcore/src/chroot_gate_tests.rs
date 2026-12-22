/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Handler-probe tests for the chroot gate's earlier-error resolution
//! (`Detcore::chroot_earlier_error`): the errors Linux reports before
//! CAP_SYS_CHROOT (fs/open.c:604-614 at v6.17) must keep precedence
//! over the gate's EPERM, with the caller's own credentials.

use reverie::Errno;
use reverie::Error;
use reverie::GlobalRPC;
use reverie::GlobalTool;
use reverie::Guest;
use reverie::Pid;
use reverie::Stack;
use reverie::Tool;
use reverie::syscalls::Addr;
use reverie::syscalls::AddrMut;
use reverie::syscalls::LocalMemory;
use reverie::syscalls::MemoryAccess;
use reverie::syscalls::Syscall;
use reverie::syscalls::SyscallInfo;
use reverie::syscalls::Sysno;
use serde::Deserialize;
use serde::Serialize;

use crate::Config;
use crate::Detcore;
use crate::GlobalState;
use crate::ThreadState;
use crate::types::DetPid;

#[derive(Debug, Default, Serialize, Deserialize)]
struct InnerState;

#[derive(Debug, Default, Serialize, Deserialize)]
struct InnerTool;

#[reverie::tool]
impl Tool for InnerTool {
    type GlobalState = GlobalState;
    type ThreadState = InnerState;

    async fn handle_syscall_event<G: Guest<Self>>(
        &self,
        _guest: &mut G,
        _call: Syscall,
    ) -> Result<i64, Error> {
        panic!("the chroot probe must not reach the inner tool")
    }
}

#[derive(Default)]
struct Scratch(Vec<Box<[u8]>>);

impl Drop for Scratch {
    fn drop(&mut self) {}
}

impl Stack for Scratch {
    type StackGuard = Self;

    fn size(&self) -> usize {
        self.0.iter().map(|bytes| bytes.len()).sum()
    }

    fn capacity(&self) -> usize {
        8192
    }

    fn push<'a, T>(&mut self, value: T) -> Addr<'a, T> {
        let bytes =
            unsafe { std::slice::from_raw_parts(&value as *const T as *const u8, size_of::<T>()) };
        let storage = bytes.to_vec().into_boxed_slice();
        let address = Addr::from_raw(storage.as_ptr() as usize).expect("non-null scratch");
        self.0.push(storage);
        address
    }

    fn reserve<'a, T>(&mut self) -> AddrMut<'a, T> {
        let storage = vec![0u8; size_of::<T>()].into_boxed_slice();
        let address = AddrMut::from_raw(storage.as_ptr() as usize).expect("non-null scratch");
        self.0.push(storage);
        address
    }

    fn commit(self) -> Result<Self::StackGuard, Errno> {
        Ok(self)
    }
}

struct ProbeGuest {
    config: Config,
    thread: ThreadState<crate::SeededMode<InnerTool>>,
    open_result: Result<i64, Errno>,
    access_result: Result<i64, Errno>,
    stat_result: Result<libc::mode_t, Errno>,
    seen: Vec<(Sysno, [usize; 6])>,
}

#[reverie::tool]
impl GlobalRPC<GlobalState> for ProbeGuest {
    async fn send_rpc(
        &self,
        message: <GlobalState as GlobalTool>::Request,
    ) -> <GlobalState as GlobalTool>::Response {
        panic!("the chroot probe must not send an RPC: {:?}", message.2)
    }

    fn config(&self) -> &Config {
        &self.config
    }
}

#[reverie::tool]
impl Guest<Detcore<crate::SeededMode<InnerTool>>> for ProbeGuest {
    type Memory = LocalMemory;
    type Stack = Scratch;

    fn pid(&self) -> Pid {
        Pid::from_raw(501)
    }

    fn tid(&self) -> Pid {
        Pid::from_raw(509)
    }

    fn ppid(&self) -> Option<Pid> {
        None
    }

    fn memory(&self) -> LocalMemory {
        LocalMemory::new()
    }

    fn thread_state(&self) -> &ThreadState<crate::SeededMode<InnerTool>> {
        &self.thread
    }

    fn thread_state_mut(&mut self) -> &mut ThreadState<crate::SeededMode<InnerTool>> {
        &mut self.thread
    }

    async fn regs(&mut self) -> libc::user_regs_struct {
        let mut regs: libc::user_regs_struct = unsafe { std::mem::zeroed() };
        regs.rsp = 0x7fff_0000_0000;
        regs
    }

    async fn stack(&mut self) -> Scratch {
        Scratch::default()
    }

    async fn daemonize(&mut self) {
        panic!("the chroot probe must not daemonize")
    }

    async fn inject<S: SyscallInfo>(&mut self, call: S) -> Result<i64, Errno> {
        let (sysno, args) = call.into_parts();
        let values = [
            args.arg0, args.arg1, args.arg2, args.arg3, args.arg4, args.arg5,
        ];
        self.seen.push((sysno, values));
        match sysno {
            Sysno::openat => self.open_result,
            Sysno::faccessat2 => self.access_result,
            // Legacy faccessat would succeed for a real-UID-0 caller
            // whose permitted set keeps the DAC capabilities: that is
            // the F1 failure this test pins against.
            Sysno::faccessat => Ok(0),
            Sysno::close => Ok(0),
            Sysno::newfstatat => match self.stat_result {
                Ok(mode) => {
                    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
                    stat.st_mode = mode;
                    let bytes = unsafe {
                        std::slice::from_raw_parts(
                            &stat as *const libc::stat as *const u8,
                            size_of::<libc::stat>(),
                        )
                    };
                    let target = AddrMut::<u8>::from_raw(args.arg2).expect("stat buffer");
                    self.memory()
                        .write_exact(target, bytes)
                        .map_err(|_| Errno::EFAULT)?;
                    Ok(0)
                }
                Err(errno) => Err(errno),
            },
            other => panic!("unexpected injected syscall in chroot probe: {other:?}"),
        }
    }

    async fn tail_inject<S: SyscallInfo>(&mut self, _: S) -> reverie::Never {
        panic!("the chroot probe must return through the handler")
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

fn guest(
    open_result: Result<i64, Errno>,
    access_result: Result<i64, Errno>,
    stat_result: Result<libc::mode_t, Errno>,
) -> (Detcore<crate::SeededMode<InnerTool>>, ProbeGuest) {
    let config = Config::default();
    let thread = ThreadState::new(DetPid::from_raw(509), &config, InnerState);
    let tool = Detcore::<crate::SeededMode<InnerTool>>::new(Pid::from_raw(501), &config);
    (
        tool,
        ProbeGuest {
            config,
            thread,
            open_result,
            access_result,
            stat_result,
            seen: Vec::new(),
        },
    )
}

async fn earlier_error(
    open_result: Result<i64, Errno>,
    access_result: Result<i64, Errno>,
    stat_result: Result<libc::mode_t, Errno>,
) -> (Option<Errno>, Vec<(Sysno, [usize; 6])>) {
    let (tool, mut guest) = guest(open_result, access_result, stat_result);
    let path = std::ffi::CString::new("/probe-target").expect("path");
    let path_ptr = reverie::syscalls::PathPtr::from_ptr(path.as_ptr()).expect("non-null path");
    let _ = &tool;
    let result =
        Detcore::<crate::SeededMode<InnerTool>>::chroot_earlier_error(&mut guest, path_ptr)
            .await
            .expect("probe must not fail the tool");
    (result, guest.seen)
}

/// A mode-000 directory whose effective DAC capabilities are dropped
/// (permitted retained) is EACCES before EPERM: the search check must
/// be faccessat2 with AT_EACCESS (the caller's own credentials), not
/// legacy faccessat (real IDs + permitted set for real UID 0).
#[tokio::test]
async fn chroot_mode000_effective_dropped_is_eacces_before_eperm() {
    let (result, seen) = earlier_error(Ok(7), Err(Errno::EACCES), Ok(libc::S_IFDIR)).await;
    assert_eq!(result, Some(Errno::EACCES));
    let access = seen
        .iter()
        .find(|(sysno, _)| *sysno == Sysno::faccessat2)
        .expect("the search check must inject faccessat2");
    assert_eq!(access.1[2], libc::X_OK as usize);
    assert_eq!(access.1[3], libc::AT_EACCESS as usize);
    assert!(
        !seen.iter().any(|(sysno, _)| *sysno == Sysno::faccessat),
        "legacy faccessat must not be used: {seen:?}"
    );
}

/// With the descriptor table full, a missing path is still ENOENT
/// (descriptor-less stat resolution), not the probe's EMFILE and not
/// a fabricated EPERM.
#[tokio::test]
async fn chroot_emfile_missing_path_is_enoent() {
    let (result, _) = earlier_error(Err(Errno::EMFILE), Ok(0), Err(Errno::ENOENT)).await;
    assert_eq!(result, Some(Errno::ENOENT));
}

/// With the descriptor table full, a regular-file target is ENOTDIR.
#[tokio::test]
async fn chroot_emfile_regular_file_is_enotdir() {
    let (result, _) = earlier_error(Err(Errno::ENFILE), Ok(0), Ok(libc::S_IFREG | 0o644)).await;
    assert_eq!(result, Some(Errno::ENOTDIR));
}

/// A searchable directory under descriptor exhaustion yields no
/// earlier error: only the capability EPERM remains.
#[tokio::test]
async fn chroot_emfile_searchable_directory_has_no_earlier_error() {
    let (result, _) = earlier_error(Err(Errno::EMFILE), Ok(0), Ok(libc::S_IFDIR | 0o755)).await;
    assert_eq!(result, None);
}

/// A searchable directory through the ordinary probe likewise yields
/// no earlier error.
#[tokio::test]
async fn chroot_searchable_directory_has_no_earlier_error() {
    let (result, _) = earlier_error(Ok(7), Ok(0), Ok(libc::S_IFDIR)).await;
    assert_eq!(result, None);
}
