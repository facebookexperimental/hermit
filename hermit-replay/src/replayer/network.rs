/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

use reverie::Errno;
use reverie::Error;
use reverie::Guest;
use reverie::syscalls::Accept4;
use reverie::syscalls::AddrMut;
use reverie::syscalls::EpollPwait;
#[cfg(target_arch = "x86_64")]
use reverie::syscalls::EpollWait;
use reverie::syscalls::MemoryAccess;
#[cfg(target_arch = "x86_64")]
use reverie::syscalls::Poll;
use reverie::syscalls::PollFd;
use reverie::syscalls::Ppoll;
use reverie::syscalls::Pselect6;
use reverie::syscalls::Recvfrom;
use reverie::syscalls::Recvmsg;
#[cfg(target_arch = "x86_64")]
use reverie::syscalls::Select;
use reverie::syscalls::SockFlag;
use reverie::syscalls::Syscall;
use reverie::syscalls::Timespec;
use reverie::syscalls::family::SockOptFamily;

use super::ReplayerWithHost;
use super::diverged;
use super::recorded_result_diverged;
use crate::event::InterruptedPoll;
use crate::event::PollEvent;
use crate::event::PpollEvent;
use crate::event::SelectEvent;
use crate::event::fd_set_bytes;
use crate::host::RecordHost;

fn replay_pollfds<M: MemoryAccess>(
    memory: &mut M,
    fds_address: Option<AddrMut<'_, PollFd>>,
    nfds: usize,
    result: Result<i64, Errno>,
    fds_pointer_present: bool,
    fds: Option<Vec<PollFd>>,
) -> Result<(), Errno> {
    assert_eq!(
        fds_address.is_some(),
        fds_pointer_present,
        "recorded pollfd pointer shape diverged during replay"
    );

    if matches!(result, Ok(_) | Err(Errno::EINTR)) {
        assert_eq!(fds.is_some(), fds_pointer_present);
        if let Ok(updated) = result {
            assert!(updated >= 0);
            assert!((updated as usize) <= nfds);
        }
    } else if !matches!(result, Err(Errno::EFAULT)) {
        assert!(fds.is_none());
    }

    if let Some(fds) = fds {
        assert!(fds.len() <= nfds);
        if matches!(result, Ok(_) | Err(Errno::EINTR)) {
            assert_eq!(fds.len(), nfds);
        }
        let address = fds_address.expect("recorded pollfd output requires a pointer");
        // SAFETY: `PollFd` is `repr(C)` `c_int` + `c_short` + `c_short`
        // (`PollFlags` is bitflags over `c_short`): 8 bytes, asserted below,
        // with no padding, so every byte written is initialized.
        // TODO(zerocopy-mirror): derive a zerocopy mirror instead.
        const _: () = assert!(std::mem::size_of::<PollFd>() == 8);
        let write_result = unsafe { memory.write_values_unchecked(address, &fds) };
        if matches!(result, Err(Errno::EFAULT)) {
            // The same page boundary that made Linux return EFAULT can make
            // this replay write fault after restoring an earlier prefix. Keep
            // going so ppoll can also restore its captured timeout, then return
            // the recorded errno unchanged.
            if let Err(error) = write_result {
                tracing::trace!(?error, "partial pollfd replay write returned an error");
            }
        } else {
            write_result?;
        }
    }
    Ok(())
}

fn replay_poll_event<M: MemoryAccess>(
    memory: &mut M,
    fds_address: Option<AddrMut<'_, PollFd>>,
    nfds: usize,
    event: PollEvent,
) -> Result<i64, Errno> {
    let PollEvent {
        result,
        fds_pointer_present,
        fds,
    } = event;
    replay_pollfds(memory, fds_address, nfds, result, fds_pointer_present, fds)?;
    result
}

fn replay_ppoll_event<M: MemoryAccess>(
    memory: &mut M,
    fds_address: Option<AddrMut<'_, libc::pollfd>>,
    timeout_address: Option<AddrMut<'_, Timespec>>,
    nfds: usize,
    event: PpollEvent,
) -> Result<i64, Errno> {
    let PpollEvent {
        result,
        fds_pointer_present,
        fds,
        timeout_pointer_present,
        timeout,
    } = event;

    replay_pollfds(
        memory,
        fds_address.map(|address| address.cast::<PollFd>()),
        nfds,
        result,
        fds_pointer_present,
        fds,
    )?;

    assert_eq!(
        timeout_address.is_some(),
        timeout_pointer_present,
        "recorded ppoll timeout pointer shape diverged during replay"
    );
    if !matches!(result, Err(Errno::EFAULT)) {
        assert_eq!(timeout.is_some(), timeout_pointer_present);
    }
    if let Some(timeout) = timeout {
        let address = timeout_address.expect("recorded ppoll timeout requires a pointer");
        // Linux preserves the ppoll result when remaining-time copyout faults.
        // Restore the exact captured value when possible, but never replace the
        // recorded result with a replay-only memory error.
        if let Err(error) = memory.write_value(address, &timeout) {
            tracing::trace!(?error, "ppoll timeout replay write returned an error");
        }
    }

    result
}

fn write_bytes<M: MemoryAccess>(
    memory: &mut M,
    pointer: *mut libc::c_void,
    bytes: &[u8],
) -> Result<(), Errno> {
    if bytes.is_empty() {
        return Ok(());
    }
    let address = AddrMut::<u8>::from_raw(pointer as usize).ok_or(Errno::EFAULT)?;
    memory.write_exact(address.cast(), bytes)
}

fn replay_select_event<M: MemoryAccess>(
    memory: &mut M,
    nfds: i32,
    fd_set_addresses: [Option<AddrMut<'_, libc::fd_set>>; 3],
    timeout_address: Option<AddrMut<'_, u8>>,
    event: SelectEvent,
) -> Result<i64, Errno> {
    let SelectEvent {
        result,
        fd_sets,
        timeout,
    } = event;
    let length = fd_set_bytes(nfds);
    for (address, bytes) in fd_set_addresses.into_iter().zip(fd_sets) {
        let Some(bytes) = bytes else {
            assert!(
                address.is_none() || result.is_err(),
                "recorded select omitted a set the kernel copied out"
            );
            continue;
        };
        assert!(bytes.len() <= length);
        let address = address.expect("recorded select set output requires a pointer");
        let write_result = write_bytes(memory, address.as_raw() as *mut libc::c_void, &bytes);
        if matches!(result, Err(Errno::EFAULT)) {
            // As for ppoll: the fault that ended the recorded copy-out may end
            // this one too. The recorded errno is still the result.
            if let Err(error) = write_result {
                tracing::trace!(?error, "partial select set replay write returned an error");
            }
        } else {
            write_result?;
        }
    }
    if let Some(timeout) = timeout {
        let address = timeout_address.expect("recorded select timeout requires a pointer");
        // Linux keeps the select result when the remaining-time write faults.
        if let Err(error) = write_bytes(memory, address.as_raw() as *mut libc::c_void, &timeout) {
            tracing::trace!(?error, "select timeout replay write returned an error");
        }
    }
    result
}

fn cmsg_align(length: usize) -> Option<usize> {
    let alignment = std::mem::size_of::<usize>();
    length
        .checked_add(alignment - 1)
        .map(|value| value & !(alignment - 1))
}

fn scm_rights_fds(control: &[u8]) -> Vec<i32> {
    let header_size = std::mem::size_of::<libc::cmsghdr>();
    let data_offset = cmsg_align(header_size).unwrap();
    let mut offset: usize = 0;
    let mut fds = Vec::new();

    while offset
        .checked_add(header_size)
        .is_some_and(|end| end <= control.len())
    {
        // The recorded control buffer has native cmsghdr layout but may not be
        // aligned as a Vec<u8>, so read the header without assuming alignment.
        let header = unsafe {
            std::ptr::read_unaligned(control.as_ptr().add(offset).cast::<libc::cmsghdr>())
        };
        let length = header.cmsg_len;
        let Some(end) = offset.checked_add(length) else {
            break;
        };
        if length < data_offset || end > control.len() {
            break;
        }

        if header.cmsg_level == libc::SOL_SOCKET && header.cmsg_type == libc::SCM_RIGHTS {
            let (fd_bytes, _) =
                control[offset + data_offset..end].as_chunks::<{ std::mem::size_of::<i32>() }>();
            for bytes in fd_bytes {
                let fd = i32::from_ne_bytes(*bytes);
                if fd >= 0 {
                    fds.push(fd);
                }
            }
        }

        let Some(aligned_length) = cmsg_align(length) else {
            break;
        };
        let Some(next) = offset.checked_add(aligned_length) else {
            break;
        };
        if next <= offset {
            break;
        }
        offset = next;
    }
    fds
}

impl<H: RecordHost> ReplayerWithHost<H> {
    #[cfg(target_arch = "x86_64")]
    pub(super) async fn handle_epoll_wait<G: Guest<Self>>(
        &self,
        guest: &mut G,
        syscall: EpollWait,
    ) -> Result<i64, Error> {
        self.replay_epoll_wait(
            guest,
            Syscall::EpollWait(syscall),
            syscall.events().map(|events| events.as_raw()),
            syscall.maxevents(),
        )
        .await
    }

    /// `epoll_pwait` replays the event `epoll_wait` records
    /// (`Recorder::handle_epoll_pwait`).
    pub(super) async fn handle_epoll_pwait<G: Guest<Self>>(
        &self,
        guest: &mut G,
        syscall: EpollPwait,
    ) -> Result<i64, Error> {
        self.replay_epoll_wait(
            guest,
            Syscall::EpollPwait(syscall),
            syscall.events().map(|events| events.as_raw()),
            syscall.maxevents(),
        )
        .await
    }

    /// `epoll_pwait2` replays the event `epoll_wait` records
    /// (`Recorder::handle_epoll_pwait2`).
    pub(super) async fn handle_epoll_pwait2<G: Guest<Self>>(
        &self,
        guest: &mut G,
        syscall: Syscall,
    ) -> Result<i64, Error> {
        let Syscall::Other(_, args) = syscall else {
            unreachable!("handle_epoll_pwait2 called for {syscall:?}");
        };
        let events = (args.arg1 != 0).then_some(args.arg1);
        self.replay_epoll_wait(guest, syscall, events, args.arg2 as libc::c_int)
            .await
    }

    /// Serves an `epoll_wait`-family `syscall` from the recording, writing the
    /// recorded events to `events`.
    async fn replay_epoll_wait<G: Guest<Self>>(
        &self,
        guest: &mut G,
        syscall: Syscall,
        events: Option<usize>,
        maxevents: libc::c_int,
    ) -> Result<i64, Error> {
        let event = next_event!(guest, EpollWait)?;
        // Kernel epoll state is advanced exactly when the recording
        // says the wait ran in the kernel, under both output
        // policies: it is kernel-object state, not an output file.
        if event.replay_kernel_side_effect {
            let actual = guest.inject(syscall).await;
            let recorded = Ok(event.updated as i64);
            if actual != recorded {
                return Err(recorded_result_diverged(
                    guest,
                    "epoll_wait",
                    syscall,
                    recorded,
                    actual,
                ));
            }
        }
        assert_eq!(
            event.events.len(),
            event.updated * std::mem::size_of::<libc::epoll_event>()
        );
        assert!(event.updated <= maxevents as usize);

        if !event.events.is_empty() {
            let address = events
                .and_then(AddrMut::<u8>::from_raw)
                .ok_or(Errno::EFAULT)?;
            guest.memory().write_exact(address, &event.events)?;
        }
        Ok(event.updated as i64)
    }

    #[cfg(target_arch = "x86_64")]
    pub(super) async fn handle_poll<G: Guest<Self>>(
        &self,
        guest: &mut G,
        syscall: Poll,
    ) -> Result<i64, Errno> {
        let event = next_event!(guest, Poll)?;
        let result = replay_poll_event(
            &mut guest.memory(),
            syscall.fds(),
            syscall.nfds() as usize,
            event,
        );
        guest.thread_state_mut().interrupted_poll =
            InterruptedPoll::after(syscall.fds(), syscall.nfds(), &result);
        result
    }

    /// The kernel's restart of `poll` (`InterruptedPoll`), served from the
    /// outputs the recorder recorded for it.
    pub(super) async fn handle_restarted_poll<G: Guest<Self>>(
        &self,
        guest: &mut G,
        poll: InterruptedPoll,
    ) -> Result<i64, Errno> {
        let event = next_event!(guest, Poll)?;
        let result = replay_poll_event(
            &mut guest.memory(),
            poll.fds_address(),
            poll.nfds as usize,
            event,
        );
        guest.thread_state_mut().interrupted_poll =
            InterruptedPoll::after(poll.fds_address(), poll.nfds, &result);
        result
    }

    pub(super) async fn handle_ppoll<G: Guest<Self>>(
        &self,
        guest: &mut G,
        syscall: Ppoll,
    ) -> Result<i64, Errno> {
        let event = next_event!(guest, Ppoll)?;
        replay_ppoll_event(
            &mut guest.memory(),
            syscall.fds(),
            syscall.timeout(),
            syscall.nfds() as usize,
            event,
        )
    }

    #[cfg(target_arch = "x86_64")]
    pub(super) async fn handle_select<G: Guest<Self>>(
        &self,
        guest: &mut G,
        syscall: Select,
    ) -> Result<i64, Errno> {
        let event = next_event!(guest, Select)?;
        replay_select_event(
            &mut guest.memory(),
            syscall.nfds(),
            [syscall.readfds(), syscall.writefds(), syscall.exceptfds()],
            syscall.timeout().map(AddrMut::cast),
            event,
        )
    }

    pub(super) async fn handle_pselect6<G: Guest<Self>>(
        &self,
        guest: &mut G,
        syscall: Pselect6,
    ) -> Result<i64, Errno> {
        let event = next_event!(guest, Select)?;
        replay_select_event(
            &mut guest.memory(),
            syscall.nfds(),
            [syscall.readfds(), syscall.writefds(), syscall.exceptfds()],
            syscall.timeout().map(AddrMut::cast),
            event,
        )
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(PR-3871): Replay accepted connections from the log.
    pub(super) async fn handle_accept4<G: Guest<Self>>(
        &self,
        guest: &mut G,
        syscall: Accept4,
    ) -> Result<i64, Error> {
        let event = next_event!(guest, Accept)?;

        // Reproduce the recorded copy-out before any descriptor exists, in
        // the order record used (Linux 7.1's): the length first, then the
        // address prefix. These writes succeeded during recording into the
        // same address space, so a failure here means replay has diverged.
        if let Some(addr_len) = event.addr_len {
            let Some(len_address) = syscall.addrlen() else {
                return Err(diverged(
                    "replay diverged: recorded accept4 wrote addrlen, replay passed none",
                ));
            };
            if let Err(error) = guest
                .memory()
                .write_value(len_address.cast::<libc::socklen_t>(), &addr_len)
            {
                return Err(diverged(&format!(
                    "replay diverged: cannot write the recorded accept4 addrlen: {error}"
                )));
            }
        }
        if !event.addr.is_empty() {
            let Some(sockaddr) = syscall.sockaddr() else {
                return Err(diverged(
                    "replay diverged: recorded accept4 wrote a peer address, replay passed none",
                ));
            };
            if let Err(error) = guest
                .memory()
                .write_exact(sockaddr.cast::<u8>(), &event.addr)
            {
                return Err(diverged(&format!(
                    "replay diverged: cannot write the recorded accept4 peer address: {error}"
                )));
            }
        }

        // A copy-out that failed during recording released the connection
        // without installing a descriptor.
        let fd = event.result?;

        // Replay does not recreate the connection's peer, so a placeholder
        // holds the recorded descriptor number and every recorded operation on
        // it is served from the log, as for descriptors received over
        // `SCM_RIGHTS`.
        let cloexec = syscall.flags().contains(SockFlag::SOCK_CLOEXEC);
        self.reserve_accept_stand_in(guest, fd, cloexec).await?;

        Ok(i64::from(fd))
    }

    pub(super) async fn handle_sockopt_family<G: Guest<Self>>(
        &self,
        guest: &mut G,
        syscall: SockOptFamily,
    ) -> Result<i64, Errno> {
        let event = next_event!(guest, SockOpt)?;

        // A NULL value buffer is valid when the recorded value is empty.
        if let Some(address) = syscall.value() {
            guest
                .memory()
                .write_exact(address.cast::<u8>(), &event.value)?;
        } else if !event.value.is_empty() {
            return Err(Errno::EFAULT);
        }

        // Write out the length parameter.
        guest
            .memory()
            .write_value(syscall.value_len().ok_or(Errno::EFAULT)?, &event.length)?;

        Ok(0)
    }

    pub(super) async fn handle_recvmsg<G: Guest<Self>>(
        &self,
        guest: &mut G,
        syscall: Recvmsg,
    ) -> Result<i64, Error> {
        let event = next_event!(guest, Recvmsg)?;
        let cloexec = syscall.flags() & libc::MSG_CMSG_CLOEXEC != 0;
        for fd in scm_rights_fds(&event.control) {
            self.reserve_received_stand_in(guest, fd, cloexec).await?;
        }

        let message_address = syscall.msg().ok_or(Errno::EFAULT)?;
        // SAFETY: `msghdr` holds only raw pointers and integers, so every bit pattern is a valid
        // value. TODO(zerocopy-mirror): use a derived zerocopy mirror instead.
        let message: libc::msghdr =
            unsafe { guest.memory().read_value_unchecked(message_address) }?;
        let iovecs = crate::read_iovecs(&guest.memory(), &message)?;
        assert_eq!(iovecs.len(), event.iovs.len());

        for (iovec, bytes) in iovecs.into_iter().zip(&event.iovs) {
            assert!(bytes.len() <= iovec.iov_len);
            write_bytes(&mut guest.memory(), iovec.iov_base, bytes)?;
        }

        assert!(event.name.len() <= message.msg_namelen as usize);
        assert!(event.control.len() <= message.msg_controllen);
        write_bytes(&mut guest.memory(), message.msg_name, &event.name)?;
        write_bytes(&mut guest.memory(), message.msg_control, &event.control)?;

        // Linux's recvmsg stores only these three fields (`__put_user` in
        // net/socket.c), so every other byte of the guest's header, padding
        // included, keeps the value the guest left there.
        let header_address = message_address.cast::<detcore::guest_abi::GuestMsghdr>();
        let mut header: detcore::guest_abi::GuestMsghdr =
            guest.memory().read_value(header_address)?;
        header.msg_namelen = event.name_len;
        header.msg_controllen = event.control_len;
        header.msg_flags = event.flags;
        guest.memory().write_value(header_address, &header)?;

        Ok(event.result)
    }

    pub(super) async fn handle_recvfrom<G: Guest<Self>>(
        &self,
        guest: &mut G,
        syscall: Recvfrom,
    ) -> Result<i64, Errno> {
        let buf = next_event!(guest, Bytes)?;

        assert!(buf.len() <= syscall.len());

        // Write out the buffer.
        guest
            .memory()
            .write_exact(syscall.buf().unwrap(), &buf)
            .unwrap();
        Ok(buf.len() as i64)
    }
}

#[cfg(test)]
mod tests {
    use reverie::syscalls::LocalMemory;
    use reverie::syscalls::PollFlags;

    use super::*;

    // `poll` and its event exist only on x86_64.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn replay_poll_restores_outputs_before_returning_efault() {
        let mut output = libc::pollfd {
            fd: 3,
            events: libc::POLLIN,
            revents: 0x1234,
        };
        let event = PollEvent {
            result: Err(Errno::EFAULT),
            fds_pointer_present: true,
            fds: Some(vec![PollFd {
                fd: 3,
                events: PollFlags::POLLIN,
                revents: PollFlags::POLLIN,
            }]),
        };
        let result = replay_poll_event(
            &mut LocalMemory::new(),
            AddrMut::<libc::pollfd>::from_raw((&mut output as *mut libc::pollfd) as usize)
                .map(|address| address.cast::<PollFd>()),
            1,
            event,
        );

        assert_eq!(result, Err(Errno::EFAULT));
        assert_eq!(output.revents, libc::POLLIN);
    }

    #[test]
    fn replay_ppoll_restores_outputs_and_exact_timeout_before_efault() {
        let mut output = libc::pollfd {
            fd: 5,
            events: libc::POLLIN,
            revents: 0x1234,
        };
        let mut timeout = Timespec {
            tv_sec: 3,
            tv_nsec: 456_789_123,
        };
        let recorded_timeout = Timespec {
            tv_sec: 3,
            tv_nsec: 456_780_001,
        };
        let event = PpollEvent {
            result: Err(Errno::EFAULT),
            fds_pointer_present: true,
            fds: Some(vec![PollFd {
                fd: 5,
                events: PollFlags::POLLIN,
                revents: PollFlags::POLLIN,
            }]),
            timeout_pointer_present: true,
            timeout: Some(recorded_timeout),
        };
        let result = replay_ppoll_event(
            &mut LocalMemory::new(),
            AddrMut::from_raw((&mut output as *mut libc::pollfd) as usize),
            AddrMut::from_raw((&mut timeout as *mut Timespec) as usize),
            1,
            event,
        );

        assert_eq!(result, Err(Errno::EFAULT));
        assert_eq!(output.revents, libc::POLLIN);
        assert_eq!(timeout, recorded_timeout);
    }

    // `poll` and its event exist only on x86_64.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn replay_poll_restores_outputs_before_returning_eintr() {
        let mut output = libc::pollfd {
            fd: 11,
            events: libc::POLLIN,
            revents: 0x1234,
        };
        let event = PollEvent {
            result: Err(Errno::EINTR),
            fds_pointer_present: true,
            fds: Some(vec![PollFd {
                fd: 11,
                events: PollFlags::POLLIN,
                revents: PollFlags::empty(),
            }]),
        };
        let result = replay_poll_event(
            &mut LocalMemory::new(),
            AddrMut::<libc::pollfd>::from_raw((&mut output as *mut libc::pollfd) as usize)
                .map(|address| address.cast::<PollFd>()),
            1,
            event,
        );

        assert_eq!(result, Err(Errno::EINTR));
        assert_eq!(output.revents, 0);
    }

    // `poll` and its event exist only on x86_64.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn replay_einval_performs_no_pollfd_write() {
        let event = PollEvent {
            result: Err(Errno::EINVAL),
            fds_pointer_present: true,
            fds: None,
        };
        let result = replay_poll_event(
            &mut LocalMemory::new(),
            AddrMut::from_raw(1),
            usize::MAX,
            event,
        );

        assert_eq!(result, Err(Errno::EINVAL));
    }
}

#[cfg(test)]
mod current_main_tests {
    use std::io;

    use reverie::syscalls::LocalMemory;
    use reverie::syscalls::MemoryAccess;
    use reverie::syscalls::PollFlags;
    use reverie::syscalls::RemoteIoVec;

    use super::*;

    struct FailSecondWrite {
        memory: LocalMemory,
        writes: usize,
    }

    impl MemoryAccess for FailSecondWrite {
        const NUMERIC_VECTORED: bool = true;

        fn read_vectored(
            &self,
            read_from: &[io::IoSlice],
            write_to: &mut [io::IoSliceMut],
        ) -> Result<usize, Errno> {
            reverie::syscalls::read_vectored_by_number(self, read_from, write_to)
        }

        fn write_vectored(
            &mut self,
            read_from: &[io::IoSlice],
            write_to: &mut [io::IoSliceMut],
        ) -> Result<usize, Errno> {
            reverie::syscalls::write_vectored_by_number(self, read_from, write_to)
        }

        fn read_remote_vectored(
            &self,
            read_from: &[RemoteIoVec],
            write_to: &mut [io::IoSliceMut],
        ) -> Result<usize, Errno> {
            self.memory.read_remote_vectored(read_from, write_to)
        }

        fn write_remote_vectored(
            &mut self,
            _read_from: &[io::IoSlice],
            _write_to: &[RemoteIoVec],
        ) -> Result<usize, Errno> {
            unreachable!("write_exact dispatches through the overridden write method")
        }

        fn write(&mut self, address: AddrMut<u8>, bytes: &[u8]) -> Result<usize, Errno> {
            self.writes += 1;
            if self.writes == 2 {
                Err(Errno::EFAULT)
            } else {
                self.memory.write(address, bytes)
            }
        }
    }

    #[test]
    fn replay_ppoll_restores_exact_timeout_and_successful_pollfds() {
        let mut output_fd = libc::pollfd {
            fd: 7,
            events: libc::POLLIN,
            revents: 0,
        };
        let mut output_timeout = Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        let recorded_timeout = Timespec {
            tv_sec: 3,
            tv_nsec: 456_789_123,
        };
        let event = PpollEvent {
            result: Ok(1),
            fds_pointer_present: true,
            fds: Some(vec![PollFd {
                fd: 7,
                events: PollFlags::POLLIN,
                revents: PollFlags::POLLIN,
            }]),
            timeout_pointer_present: true,
            timeout: Some(recorded_timeout),
        };

        let result = replay_ppoll_event(
            &mut LocalMemory::new(),
            AddrMut::from_raw((&mut output_fd as *mut libc::pollfd) as usize),
            AddrMut::from_raw((&mut output_timeout as *mut Timespec) as usize),
            1,
            event,
        );

        assert_eq!(result, Ok(1));
        assert_eq!(output_fd.revents, libc::POLLIN);
        assert_eq!(output_timeout, recorded_timeout);
    }

    #[test]
    fn replay_ppoll_restores_exact_timeout_before_recorded_error() {
        let mut output_timeout = Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        let recorded_timeout = Timespec {
            tv_sec: 2,
            tv_nsec: 345_678_901,
        };
        let event = PpollEvent {
            result: Err(Errno::EINTR),
            fds_pointer_present: false,
            fds: None,
            timeout_pointer_present: true,
            timeout: Some(recorded_timeout),
        };

        let result = replay_ppoll_event(
            &mut LocalMemory::new(),
            None,
            AddrMut::from_raw((&mut output_timeout as *mut Timespec) as usize),
            0,
            event,
        );

        assert_eq!(result, Err(Errno::EINTR));
        assert_eq!(output_timeout, recorded_timeout);
    }

    #[test]
    fn replay_ppoll_writes_ready_fds_and_preserves_result_on_timeout_copyout_error() {
        let mut output_fd = libc::pollfd {
            fd: 7,
            events: libc::POLLIN,
            revents: 0,
        };
        let mut output_timeout = Timespec {
            tv_sec: 9,
            tv_nsec: 876_543_210,
        };
        let original_timeout = output_timeout;
        let event = PpollEvent {
            result: Ok(1),
            fds_pointer_present: true,
            fds: Some(vec![PollFd {
                fd: 7,
                events: PollFlags::POLLIN,
                revents: PollFlags::POLLIN,
            }]),
            timeout_pointer_present: true,
            timeout: Some(Timespec {
                tv_sec: 3,
                tv_nsec: 456_789_123,
            }),
        };
        let mut memory = FailSecondWrite {
            memory: LocalMemory::new(),
            writes: 0,
        };

        let result = replay_ppoll_event(
            &mut memory,
            AddrMut::from_raw((&mut output_fd as *mut libc::pollfd) as usize),
            AddrMut::from_raw((&mut output_timeout as *mut Timespec) as usize),
            1,
            event,
        );

        assert_eq!(result, Ok(1));
        assert_eq!(memory.writes, 2);
        assert_eq!(output_fd.revents, libc::POLLIN);
        assert_eq!(output_timeout, original_timeout);
    }

    // `poll` and its event exist only on x86_64.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn replay_poll_restores_fds_before_returning_a_recorded_error() {
        // THE ORDERING IS THE FIX. The old replayer returned the recorded error
        // before writing anything, so a guest that recorded a partial `revents`
        // copy-out saw its own pre-syscall sentinels instead.
        let mut observed = [PollFd {
            fd: 7,
            events: PollFlags::POLLIN,
            revents: PollFlags::empty(),
        }];
        let event = PollEvent {
            result: Err(Errno::EFAULT),
            fds_pointer_present: true,
            fds: Some(vec![PollFd {
                fd: 7,
                events: PollFlags::POLLIN,
                revents: PollFlags::POLLIN,
            }]),
        };

        let result = replay_poll_event(
            &mut LocalMemory::new(),
            AddrMut::from_raw(observed.as_mut_ptr() as usize),
            observed.len(),
            event,
        );

        assert_eq!(result, Err(Errno::EFAULT));
        assert_eq!(
            observed[0].revents,
            PollFlags::POLLIN,
            "the recorded partial copy-out must be restored even though the call errored"
        );
    }

    // `poll` and its event exist only on x86_64.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn replay_poll_early_error_with_pollfd_pointer_performs_no_fd_write() {
        let event = PollEvent {
            result: Err(Errno::EINVAL),
            fds_pointer_present: true,
            fds: None,
        };
        let mut memory = FailSecondWrite {
            memory: LocalMemory::new(),
            writes: 0,
        };

        let result = replay_poll_event(&mut memory, AddrMut::from_raw(1), usize::MAX, event);

        assert_eq!(result, Err(Errno::EINVAL));
        assert_eq!(memory.writes, 0);
    }

    #[test]
    fn replay_ppoll_early_error_with_pollfd_pointer_performs_no_fd_write() {
        let event = PpollEvent {
            result: Err(Errno::EINVAL),
            fds_pointer_present: true,
            fds: None,
            timeout_pointer_present: false,
            timeout: None,
        };
        let mut memory = FailSecondWrite {
            memory: LocalMemory::new(),
            writes: 0,
        };

        let result = replay_ppoll_event(&mut memory, AddrMut::from_raw(1), None, usize::MAX, event);

        assert_eq!(result, Err(Errno::EINVAL));
        assert_eq!(memory.writes, 0);
    }

    #[test]
    fn replay_select_restores_sets_and_exact_timeout() {
        let mut readfds: libc::fd_set = unsafe { std::mem::zeroed() };
        unsafe { libc::FD_SET(3, &mut readfds) };
        let mut timeout = libc::timeval {
            tv_sec: 2,
            tv_usec: 0,
        };
        let recorded_timeout = libc::timeval {
            tv_sec: 1,
            tv_usec: 999_873,
        };
        let recorded_timeout_bytes = unsafe {
            std::slice::from_raw_parts(
                (&recorded_timeout as *const libc::timeval).cast::<u8>(),
                std::mem::size_of::<libc::timeval>(),
            )
        }
        .to_vec();
        let event = SelectEvent {
            result: Ok(0),
            fd_sets: [Some(vec![0; 8]), None, None],
            timeout: Some(recorded_timeout_bytes),
        };
        let result = replay_select_event(
            &mut LocalMemory::new(),
            4,
            [
                AddrMut::from_raw((&mut readfds as *mut libc::fd_set) as usize),
                None,
                None,
            ],
            AddrMut::from_raw((&mut timeout as *mut libc::timeval) as usize),
            event,
        );

        assert_eq!(result, Ok(0));
        assert!(!unsafe { libc::FD_ISSET(3, &readfds) });
        assert_eq!(timeout.tv_sec, recorded_timeout.tv_sec);
        assert_eq!(timeout.tv_usec, recorded_timeout.tv_usec);
    }

    #[test]
    fn replay_select_restores_only_the_recorded_prefix_before_efault() {
        // Recorded: the read set was partly copied out (its first long), then
        // the kernel faulted before reaching the write set.
        let mut readfds: libc::fd_set = unsafe { std::mem::zeroed() };
        let mut writefds: libc::fd_set = unsafe { std::mem::zeroed() };
        unsafe {
            libc::FD_SET(3, &mut readfds);
            libc::FD_SET(100, &mut readfds);
            libc::FD_SET(5, &mut writefds);
        }
        let event = SelectEvent {
            result: Err(Errno::EFAULT),
            fd_sets: [Some(vec![0b0100_0000, 0, 0, 0, 0, 0, 0, 0]), None, None],
            timeout: None,
        };
        let result = replay_select_event(
            &mut LocalMemory::new(),
            128,
            [
                AddrMut::from_raw((&mut readfds as *mut libc::fd_set) as usize),
                AddrMut::from_raw((&mut writefds as *mut libc::fd_set) as usize),
                None,
            ],
            None,
            event,
        );

        assert_eq!(result, Err(Errno::EFAULT));
        assert!(!unsafe { libc::FD_ISSET(3, &readfds) });
        assert!(unsafe { libc::FD_ISSET(6, &readfds) });
        // Past the recorded prefix, and the set the kernel never reached,
        // keep the guest's own bytes.
        assert!(unsafe { libc::FD_ISSET(100, &readfds) });
        assert!(unsafe { libc::FD_ISSET(5, &writefds) });
    }
}
