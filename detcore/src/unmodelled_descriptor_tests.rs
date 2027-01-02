/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Whole calls that name a descriptor the guest holds open and Detcore keeps
//! no model of (`FileMetadata::present_unmodelled`), such as an eventfd
//! received over `SCM_RIGHTS` where the sender's table cannot be seen: none
//! of them may answer `EBADF` from Detcore's own table
//! (`Detcore::refuse_unmodelled_descriptor`).

use reverie::Errno;
use reverie::Error;
use reverie::Guest;
use reverie::Pid;
use reverie::Tool;
use reverie::syscalls::Syscall;
use reverie::syscalls::SyscallArgs;
use reverie::syscalls::SyscallInfo;
use reverie::syscalls::Sysno;

use crate::Config;
use crate::Detcore;
use crate::SeededMode;
use crate::UnsupportedSyscallError;
use crate::syscall_hot_path_tests::InjectGuest;

/// Open, and only listed.
const UNMODELLED: usize = 5;
/// Not open.
const CLOSED: usize = 6;
/// What the mock kernel answers.
const REPLY: i64 = 9;

/// A run that ends at an unsupported operation unless `adjust` says
/// otherwise, in a process that received `UNMODELLED`. The refusal comes
/// back as an error here, as it does under record; `hermit run` shuts the
/// container down instead.
fn setup(adjust: impl FnOnce(&mut Config)) -> (Detcore, InjectGuest<SeededMode>) {
    let mut config = Config {
        sequentialize_threads: false,
        max_timeslice: None,
        panic_on_unsupported_syscalls: true,
        exit_on_unsupported_syscall: true,
        shutdown_on_unsupported_syscall: false,
        ..Config::default()
    };
    adjust(&mut config);
    let tool = <Detcore as Tool>::new(Pid::from_raw(4242), &config);
    let mut guest = InjectGuest::<SeededMode>::new(Ok(REPLY));
    guest.config = config;
    let thread = guest.thread_state();
    thread.note_unmodelled_descriptor(UNMODELLED as i32, false);
    // Detcore renders no procfs file for this guest. Otherwise a placeholder
    // another test made in this process (`placeholders_exist`) has each call
    // on an unknown descriptor ask the kernel for its identity first.
    thread
        .changed_root
        .store(true, std::sync::atomic::Ordering::SeqCst);
    (tool, guest)
}

/// The calls whose handlers need the descriptor's model, on `fd`.
fn calls_needing_a_model(fd: usize) -> Vec<Syscall> {
    let buffer = Box::leak(Box::new([0u64; 2])).as_mut_ptr() as usize;
    let on = Box::leak(Box::new(1i32)) as *mut i32 as usize;
    let iovec = Box::leak(Box::new([buffer, 8])).as_ptr() as usize;
    [
        (Sysno::read, [fd, buffer, 8]),
        (Sysno::readv, [fd, iovec, 1]),
        (Sysno::write, [fd, buffer, 8]),
        (Sysno::lseek, [fd, 0, libc::SEEK_CUR as usize]),
        (Sysno::fcntl, [fd, libc::F_GETFL as usize, 0]),
        (
            Sysno::fcntl,
            [fd, libc::F_SETFL as usize, libc::O_NONBLOCK as usize],
        ),
        (Sysno::ioctl, [fd, libc::FIONBIO as usize, on]),
    ]
    .map(|(sysno, [a, b, c])| Syscall::from_raw(sysno, SyscallArgs::new(a, b, c, 0, 0, 0)))
    .to_vec()
}

fn errno_of(result: &Result<i64, Error>) -> Option<Errno> {
    match result {
        Err(Error::Errno(errno)) => Some(*errno),
        _ => None,
    }
}

/// Linux serves these calls, so the run ends by name rather than going on
/// with an `EBADF` the guest would believe.
#[tokio::test(flavor = "current_thread")]
async fn a_call_that_needs_the_missing_model_ends_the_run_by_name() {
    for call in calls_needing_a_model(UNMODELLED) {
        let (tool, mut guest) = setup(|_| {});
        let result = tool.handle_syscall_event(&mut guest, call).await;
        let Err(Error::Tool(error)) = result else {
            panic!("{call:?} on an open descriptor without a model: {result:?}");
        };
        assert_eq!(
            error
                .downcast_ref::<UnsupportedSyscallError>()
                .map(|refused| refused.0),
            Some(call.number()),
            "{call:?}: {error:?}"
        );
        assert!(
            error
                .to_string()
                .starts_with("descriptor 5 is open, but Hermit has no model of it"),
            "{call:?}: {error}"
        );
    }
}

/// `EBADF` stays the answer for a number nothing is open at, also right after
/// a refused call and once the received descriptor is closed.
#[tokio::test(flavor = "current_thread")]
async fn a_closed_number_still_answers_ebadf() {
    for call in calls_needing_a_model(CLOSED) {
        let (tool, mut guest) = setup(|_| {});
        let refused = calls_needing_a_model(UNMODELLED)[0];
        assert!(
            tool.handle_syscall_event(&mut guest, refused)
                .await
                .is_err()
        );
        let result = tool.handle_syscall_event(&mut guest, call).await;
        assert_eq!(errno_of(&result), Some(Errno::EBADF), "{call:?}");
    }
    let (tool, mut guest) = setup(|_| {});
    let close = Syscall::from_raw(Sysno::close, SyscallArgs::new(UNMODELLED, 0, 0, 0, 0, 0));
    assert_eq!(
        tool.handle_syscall_event(&mut guest, close).await.unwrap(),
        REPLY
    );
    for call in calls_needing_a_model(UNMODELLED) {
        let result = tool.handle_syscall_event(&mut guest, call).await;
        assert_eq!(
            errno_of(&result),
            Some(Errno::EBADF),
            "{call:?} after close"
        );
    }
}

/// What the kernel serves without the model goes on working: a copy, which is
/// another such descriptor, the close-on-exec flag, and a close.
#[tokio::test(flavor = "current_thread")]
async fn a_call_that_needs_no_model_still_works() {
    for (sysno, args) in [
        (Sysno::dup, [UNMODELLED, 0, 0]),
        (Sysno::dup3, [UNMODELLED, REPLY as usize, 0]),
        (Sysno::fcntl, [UNMODELLED, libc::F_DUPFD as usize, 0]),
        (Sysno::fcntl, [UNMODELLED, libc::F_GETFD as usize, 0]),
        (
            Sysno::fcntl,
            [
                UNMODELLED,
                libc::F_SETFD as usize,
                libc::FD_CLOEXEC as usize,
            ],
        ),
        (Sysno::close, [UNMODELLED, 0, 0]),
    ] {
        let (tool, mut guest) = setup(|_| {});
        let [a, b, c] = args;
        let call = Syscall::from_raw(sysno, SyscallArgs::new(a, b, c, 0, 0, 0));
        let result = tool.handle_syscall_event(&mut guest, call).await;
        assert!(
            matches!(result, Ok(REPLY)),
            "{call:?} no longer works: {result:?}"
        );
    }
}

/// A run that allows unsupported operations gives the guest `EBADF`, counted
/// as Detcore's refusal. So does a recording, whose replay gives the same.
#[tokio::test(flavor = "current_thread")]
async fn a_permissive_run_and_a_recording_keep_the_errno() {
    for (label, adjust) in [
        (
            "permissive",
            (|config| config.panic_on_unsupported_syscalls = false) as fn(&mut Config),
        ),
        ("record", |config| config.recordreplay_modes = true),
    ] {
        for call in calls_needing_a_model(UNMODELLED) {
            let (tool, mut guest) = setup(adjust);
            let result = tool.handle_syscall_event(&mut guest, call).await;
            assert_eq!(errno_of(&result), Some(Errno::EBADF), "{label}: {call:?}");
        }
    }
}
