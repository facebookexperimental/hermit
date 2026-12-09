/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Pseudo-terminal reads and writes that Detcore polls in turns
//! (`FdType::Tty`, 67041d08), made to follow the terminal line discipline
//! where a pipe's rule would not (`n_tty_read`, `n_tty_receive_buf_common`
//! and `n_tty_receive_char_special`, drivers/tty/n_tty.c at v7.1), or
//! refused by name where Linux's timing is the host's.
//!
//! **The flip buffer.** A write to one end of a pair does not reach the
//! other end's line discipline in the writer's call. `pty_write` puts the
//! bytes in the other end's flip buffer and queues its work
//! (`tty_insert_flip_string_and_push_buffer`, drivers/tty/pty.c and
//! tty_buffer.c), and a kernel worker processes them later, at a moment the
//! host decides (`flush_to_ldisc`). A read waits for that work only when it
//! finds no input at all (`tty_buffer_flush_work` in `n_tty_read` and
//! `n_tty_poll`). So:
//!
//! - **Reads.** A non-canonical read that finds some input copies only what
//!   the worker has already processed: two writes before one read give the
//!   read the bytes of one or of both, by host timing. A canonical read
//!   returns the first complete line, which no later byte changes, so it
//!   needs nothing more. After each non-canonical read attempt that returned
//!   bytes, Detcore makes further attempts in the same turn, without waiting,
//!   until one finds nothing even after the kernel waited for the worker (or
//!   the count is reached): the read then returns every byte written before
//!   its turn, up to its count, which is what Linux returns when the worker
//!   is quick ([`Detcore::read_pty_in_turns`]).
//! - **VMIN and VTIME.** A non-canonical read follows them, as `n_tty_read`
//!   does ([`ReadRule`]): it waits in turns for VMIN bytes, its VTIME timers
//!   run on virtual time, and every attempt is a nonblocking read into the
//!   rest of the guest's buffer, so the bytes land where Linux's read copies
//!   them.
//! - **Writes to a master.** Echo, signal characters and flow control
//!   characters in input the slave receives are acted on by the worker:
//!   it writes the echo into the master's input, sends the signal to the
//!   slave's foreground process group, or stops and starts the slave's
//!   output (`echo_char` and `commit_echoes`, `isig`, `stop_tty` and
//!   `start_tty`). None of these happens in a guest's turn, so Detcore
//!   refuses by name a write to a master whose bytes the slave's settings
//!   would act on so ([`input_refusal`]).
//!
//! A master's own settings are the driver's, raw with VMIN 1 and VTIME 0
//! (`ptm_driver->init_termios`, pty.c), and no ioctl changes them: every
//! termios ioctl on a master reaches its slave (`tty_pair_get_tty`,
//! tty_io.c, and `tty_mode_ioctl`, tty_ioctl.c). So `TCGETS` through either
//! end reads the slave's settings, and a master's reads take VMIN 1.
//!
//! Not modelled: how much a write to a master that fills the slave's flip
//! buffer (640 KiB in flight, `TTYB_DEFAULT_MEM_LIMIT` at v7.1) takes, which
//! depends on how far the worker has drained it; a `readv` of a terminal in
//! non-canonical mode, refused by name ([`Detcore::pty_readv_refusal`]); a
//! terminal's SIGIO (`O_ASYNC`), which the worker also sends.

use std::time::Duration;

use reverie::Errno;
use reverie::Error;
use reverie::Guest;
use reverie::syscalls;
use reverie::syscalls::AddrMut;
use reverie::syscalls::MemoryAccess;
use reverie::syscalls::Syscall;
use reverie::syscalls::SyscallArgs;
use reverie::syscalls::Sysno;

use crate::Detcore;
use crate::record_or_replay::RecordOrReplay;
use crate::syscalls::helpers::CallParts;
use crate::syscalls::helpers::IOAction;
use crate::types::LogicalTime;
use crate::types::RawFd;

/// Which end of a pseudo-terminal pair a descriptor is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PtyEnd {
    /// The multiplexer side, character device 5:2.
    Master,
    /// A `/dev/pts/N` side.
    Slave,
}

/// The fields of a terminal's settings that decide how its input is read
/// and processed, from the kernel's `struct termios` (36 bytes on x86-64:
/// four flag words, the line discipline's number, 19 control characters).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Termios {
    pub(crate) iflag: u32,
    pub(crate) lflag: u32,
    pub(crate) cc: [u8; 19],
}

/// The kernel's `struct termios` on x86-64.
const KERNEL_TERMIOS_SIZE: usize = 36;

impl Termios {
    /// The settings in the first [`KERNEL_TERMIOS_SIZE`] bytes of `bytes`,
    /// as `TCGETS` writes them.
    pub(crate) fn from_kernel(bytes: &[u8]) -> Option<Self> {
        let bytes = bytes.get(..KERNEL_TERMIOS_SIZE)?;
        let word = |at: usize| u32::from_ne_bytes(bytes[at..at + 4].try_into().unwrap());
        let mut cc = [0_u8; 19];
        cc.copy_from_slice(&bytes[17..36]);
        Some(Self {
            iflag: word(0),
            lflag: word(12),
            cc,
        })
    }

    /// A master's own settings (`ptm_driver->init_termios`, pty.c): no input
    /// or local flags, VMIN 1 and VTIME 0 (`INIT_C_CC`).
    pub(crate) fn master() -> Self {
        let mut cc = [0_u8; 19];
        cc[libc::VMIN] = 1;
        Self {
            iflag: 0,
            lflag: 0,
            cc,
        }
    }

    fn input(&self, flag: libc::tcflag_t) -> bool {
        self.iflag & flag != 0
    }

    fn local(&self, flag: libc::tcflag_t) -> bool {
        self.lflag & flag != 0
    }

    /// Control character `index`, or `None` where it is disabled
    /// (`__DISABLED_CHAR`, 0, which `n_tty_set_termios` never makes special).
    fn control(&self, index: usize) -> Option<u8> {
        self.cc.get(index).copied().filter(|c| *c != 0)
    }

    /// Whether a read takes a line at a time: `ICANON` without `EXTPROC`
    /// (`n_tty_read` copies with `canon_copy_from_read_buf` only then).
    fn reads_lines(&self) -> bool {
        self.local(libc::ICANON) && !self.local(libc::EXTPROC)
    }
}

/// How a blocking read of a terminal ends, from its settings when it begins
/// (`n_tty_read` reads `MIN_CHAR` and `TIME_CHAR` once, at its start).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReadRule {
    /// Canonical mode: the first complete line, up to the count, waiting for
    /// it as long as it takes, as a pipe read waits for bytes.
    Line,
    /// Non-canonical mode.
    Raw {
        /// The read returns once it has this many bytes (`minimum`, never
        /// more than [`Self::Raw::cap`]).
        minimum: usize,
        /// How many bytes it may take in all: the count, or, where VMIN
        /// exceeds the 64 bytes `iterate_tty_read` asks the line discipline
        /// for at a time, at most 64, as the first such request returns
        /// once it is full (tty_io.c).
        cap: usize,
        /// A timer from the read's start that ends it with what it has
        /// (VMIN 0, VTIME above 0: `timeout`).
        first: Option<Duration>,
        /// A timer restarted after each part that ends the read with what it
        /// has (VMIN and VTIME above 0: `time`).
        inter_byte: Option<Duration>,
    },
}

/// The bytes `iterate_tty_read` asks the line discipline for at a time
/// (`kernel_buf`, drivers/tty/tty_io.c).
const LINE_DISCIPLINE_CHUNK: usize = 64;

/// [`ReadRule`] for a read of `count` bytes under `termios`.
pub(crate) fn read_rule(termios: &Termios, count: usize) -> ReadRule {
    if termios.reads_lines() {
        return ReadRule::Line;
    }
    let vmin = usize::from(termios.cc[libc::VMIN]);
    let vtime = Duration::from_millis(100 * u64::from(termios.cc[libc::VTIME]));
    let tenths = termios.cc[libc::VTIME] > 0;
    if termios.local(libc::ICANON) {
        // ICANON with EXTPROC: no minimum and no timer, so the read returns
        // what its first copy finds, after waiting for any (`minimum = time
        // = 0`, `timeout = MAX_SCHEDULE_TIMEOUT`).
        return ReadRule::Raw {
            minimum: 1,
            cap: count,
            first: None,
            inter_byte: None,
        };
    }
    let cap = if vmin > LINE_DISCIPLINE_CHUNK {
        count.min(LINE_DISCIPLINE_CHUNK)
    } else {
        count
    };
    if vmin > 0 {
        ReadRule::Raw {
            minimum: vmin.min(cap),
            cap,
            first: None,
            inter_byte: tenths.then_some(vtime),
        }
    } else {
        // VMIN 0: one byte ends it, and VTIME bounds the wait from the start.
        // With VTIME 0 the kernel's own attempt returns 0 at once when it
        // finds nothing (`n_tty_wait_for_input`: `!*timeout` before the
        // O_NONBLOCK check), so no timer is needed.
        ReadRule::Raw {
            minimum: 1.min(cap),
            cap,
            first: tenths.then_some(vtime),
            inter_byte: None,
        }
    }
}

/// Why the slave's line discipline would act on `bytes`, written to its
/// master, through its worker rather than in the writer's call, under the
/// slave's `termios`; `None` where it only queues them (`__receive_buf` and
/// `n_tty_receive_buf_standard`, n_tty.c).
pub(crate) fn input_refusal(
    termios: &Termios,
    bytes: impl IntoIterator<Item = u8>,
) -> Option<&'static str> {
    let ixon = termios.input(libc::IXON);
    let (start, stop) = (termios.control(libc::VSTART), termios.control(libc::VSTOP));
    let flow = |c: u8| ixon && (Some(c) == start || Some(c) == stop);
    if termios.local(libc::EXTPROC) {
        // Every byte is queued as it is (`n_tty_receive_buf_raw`), but flow
        // control characters still act when the line discipline is full
        // (`n_tty_lookahead_flow_ctrl`).
        return bytes
            .into_iter()
            .any(flow)
            .then_some("the slave has IXON, and the bytes hold its START or STOP character");
    }
    let mut bytes = bytes.into_iter().peekable();
    // No bytes, nothing to act on.
    bytes.peek()?;
    if termios.local(libc::ECHO) {
        return Some("the slave has ECHO, so its line discipline's worker echoes the bytes");
    }
    let isig = termios.local(libc::ISIG);
    let signals = [libc::VINTR, libc::VQUIT, libc::VSUSP].map(|index| termios.control(index));
    let echonl = termios.local(libc::ECHONL) && termios.local(libc::ICANON);
    for raw in bytes {
        if flow(raw) {
            // The lookahead compares the byte before ISTRIP.
            return Some("the slave has IXON, and the bytes hold its START or STOP character");
        }
        let mut c = raw;
        if termios.input(libc::ISTRIP) {
            c &= 0x7f;
        }
        if termios.input(libc::IUCLC) && termios.local(libc::IEXTEN) {
            c = c.to_ascii_lowercase();
        }
        if flow(c) {
            return Some("the slave has IXON, and the bytes hold its START or STOP character");
        }
        if isig && signals.contains(&Some(c)) {
            return Some(
                "the slave has ISIG, and the bytes hold its INTR, QUIT or SUSP character, whose \
                 signal its line discipline's worker sends",
            );
        }
        let newline = match c {
            b'\r' if termios.input(libc::IGNCR) => false,
            b'\r' => termios.input(libc::ICRNL),
            b'\n' => !termios.input(libc::INLCR),
            _ => false,
        };
        if echonl && newline {
            return Some(
                "the slave has ECHONL in canonical mode, so its line discipline's worker echoes \
                 the newline",
            );
        }
    }
    None
}

impl<T: RecordOrReplay> Detcore<T> {
    /// Which end of a pseudo-terminal pair `fd` is, from its device number:
    /// the master is character device 5:2 (`crate::fd::is_pty`). The number
    /// comes from the descriptor's recorded metadata where Detcore keeps it,
    /// and from an `fstat` otherwise.
    pub(crate) async fn pty_end<G: Guest<Self>>(
        &self,
        guest: &mut G,
        fd: RawFd,
    ) -> Result<PtyEnd, Errno> {
        let recorded = guest
            .thread_state()
            .with_detfd(fd, |detfd| detfd.stat().map(|stat| stat.rdev))?;
        let rdev = match recorded {
            Some(rdev) => rdev,
            None => self.inject_fstat(guest, fd).await?.st_rdev,
        };
        let (major, minor) = (libc::major(rdev), libc::minor(rdev));
        Ok(if (major, minor) == (5, 2) {
            PtyEnd::Master
        } else {
            PtyEnd::Slave
        })
    }

    /// The slave's settings of `fd`'s pair, which `TCGETS` reads through
    /// either end.
    pub(crate) async fn pty_termios<G: Guest<Self>>(
        &self,
        guest: &mut G,
        fd: RawFd,
    ) -> Result<Termios, Errno> {
        let (_, bytes) =
            crate::syscalls::scratch::inject_with_scratch(guest, [0_u8; 64], |buffer| {
                Syscall::from_raw(
                    Sysno::ioctl,
                    SyscallArgs::new(fd as usize, libc::TCGETS as usize, buffer.as_raw(), 0, 0, 0),
                )
            })
            .await?;
        Termios::from_kernel(&bytes).ok_or(Errno::EINVAL)
    }

    /// The settings a read of `fd`, one end of a pair, follows: a master's
    /// own, or the slave's.
    async fn pty_read_settings<G: Guest<Self>>(
        &self,
        guest: &mut G,
        fd: RawFd,
    ) -> Result<Termios, Errno> {
        match self.pty_end(guest, fd).await? {
            PtyEnd::Master => Ok(Termios::master()),
            PtyEnd::Slave => self.pty_termios(guest, fd).await,
        }
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(nested-containers-pty-vmin): a terminal read in parts,
    // each a nonblocking attempt in the caller's turn, waiting in turns
    // between them, with VTIME on virtual time (a scheduling change).
    /// A `read` of `call.fd()`, a pseudo-terminal end Detcore polls in turns
    /// (`FdType::Tty`), as the line discipline reads it (this module's
    /// documentation). A read the guest made nonblocking, and a canonical
    /// read, are one attempt (and, non-canonical, the attempts that follow
    /// it in its turn); a blocking non-canonical read is made in parts
    /// ([`Self::read_pty_in_turns`]). Every other read takes the pipe path.
    pub(crate) async fn execute_tty_read<G: Guest<Self>>(
        &self,
        guest: &mut G,
        call: syscalls::Read,
    ) -> Result<i64, Error> {
        let action = crate::syscalls::helpers::ioaction_based_on_fd_status(guest, call);
        let polled = matches!(&action, Ok(IOAction::NonblockizeRetry | IOAction::PassThru))
            && self.cfg.sequentialize_threads
            && !self.cfg.recordreplay_modes;
        let Some(buf) = call.buf().filter(|_| polled && call.len() > 0) else {
            return self.execute_nonblockable_fd_syscall(guest, call).await;
        };
        let settings = match self.pty_read_settings(guest, call.fd()).await {
            Ok(settings) => settings,
            Err(errno) => {
                // Not a terminal after all, or no longer open: the kernel's
                // own answer, by the pipe path.
                tracing::warn!(
                    "[detcore] fd {}: the terminal's settings could not be read ({errno}); \
                     reading it as a pipe",
                    call.fd()
                );
                return self.execute_nonblockable_fd_syscall(guest, call).await;
            }
        };
        match read_rule(&settings, call.len()) {
            ReadRule::Line => self.execute_nonblockable_fd_syscall(guest, call).await,
            ReadRule::Raw { cap, .. } if action == Ok(IOAction::PassThru) => {
                // The guest's own O_NONBLOCK: one attempt, as the kernel
                // makes it, then the ones that collect what the worker had
                // not yet processed.
                let first = self.record_or_replay(guest, call).await?;
                let total = usize::try_from(first).unwrap_or(0);
                if total == 0 {
                    return Ok(first);
                }
                Ok(self.drain_pty(guest, call.fd(), buf, total, cap).await as i64)
            }
            rule => {
                let start = crate::tool_global::thread_observe_time(guest).await;
                guest.thread_state_mut().call_parts = Some(CallParts::default());
                let result = self
                    .read_pty_in_turns(guest, call.fd(), buf, rule, start)
                    .await;
                guest.thread_state_mut().call_parts = None;
                result
            }
        }
    }

    /// After a part of a terminal read left it with `total` bytes, the
    /// attempts that collect, in the same turn and without waiting, what
    /// was written before the turn and not yet processed by the worker,
    /// until one finds nothing (the kernel waited for the worker first) or
    /// `cap` is reached. The read's new total.
    async fn drain_pty<G: Guest<Self>>(
        &self,
        guest: &mut G,
        fd: RawFd,
        buf: AddrMut<'_, u8>,
        mut total: usize,
        cap: usize,
    ) -> usize {
        while total < cap {
            let part = syscalls::Read::new()
                .with_fd(fd)
                .with_buf(AddrMut::from_raw(buf.as_raw() + total))
                .with_len(cap - total);
            match self.record_or_replay(guest, part).await {
                Ok(n) if n > 0 => total += n as usize,
                _ => break,
            }
        }
        total
    }

    /// A blocking non-canonical read of terminal `fd` into `buf`, by
    /// `rule`, begun at virtual time `start`, made as `n_tty_read` makes it:
    /// a part waits in turns for input (until a VTIME timer, if one runs),
    /// copies what it finds into the rest of the buffer, and the read
    /// returns once it has `minimum` bytes, when a timer ends a wait, at a
    /// hang-up, or when an error or a signal ends a wait (with the bytes it
    /// has, if any, as `n_tty_read` returns `kb - kbuf` over an error).
    async fn read_pty_in_turns<G: Guest<Self>>(
        &self,
        guest: &mut G,
        fd: RawFd,
        buf: AddrMut<'_, u8>,
        rule: ReadRule,
        start: LogicalTime,
    ) -> Result<i64, Error> {
        let ReadRule::Raw {
            minimum,
            cap,
            first,
            inter_byte,
        } = rule
        else {
            unreachable!("a line read is one attempt");
        };
        let mut total = 0_usize;
        let mut deadline = first.map(|timer| start + timer);
        loop {
            let part = syscalls::Read::new()
                .with_fd(fd)
                .with_buf(AddrMut::from_raw(buf.as_raw() + total))
                .with_len(cap - total);
            // A timer's expiry ends the wait as the kernel's does: the part
            // returns nothing (`n_tty_wait_for_input` returns 0).
            let result = self
                .execute_nonblockable_fd_syscall_until(guest, part, deadline.map(|at| (at, Ok(0))))
                .await;
            match result {
                // A timer, a hang-up, or VMIN 0 and VTIME 0 with nothing.
                Ok(0) => return Ok(total as i64),
                Ok(n) => total += n as usize,
                Err(Error::Errno(_)) if total > 0 => return Ok(total as i64),
                Err(error) => return Err(error),
            }
            if let Some(parts) = guest.thread_state_mut().call_parts.as_mut() {
                parts.progress = true;
            }
            total = self.drain_pty(guest, fd, buf, total, cap).await;
            if total >= minimum {
                return Ok(total as i64);
            }
            if let Some(timer) = inter_byte {
                deadline = Some(crate::tool_global::thread_observe_time(guest).await + timer);
            }
        }
    }

    /// A `readv` (or `preadv2`) of `fd`, a pseudo-terminal end Detcore polls
    /// in turns, that only a read in parts could serve faithfully: a
    /// non-canonical read. Refused by name, with ENOSYS where unsupported
    /// operations are allowed; `None` where the call takes the pipe path.
    pub(crate) async fn pty_readv_refusal<G: Guest<Self>>(
        &self,
        guest: &mut G,
        sysno: Sysno,
        fd: RawFd,
    ) -> Option<Result<i64, Error>> {
        if !self.cfg.sequentialize_threads || self.cfg.recordreplay_modes {
            return None;
        }
        let settings = self.pty_read_settings(guest, fd).await.ok()?;
        if read_rule(&settings, usize::MAX) == ReadRule::Line {
            return None;
        }
        let reason = "a vectored read of a pseudo-terminal in non-canonical mode: Detcore reads \
                      one in parts (VMIN, VTIME and the input the worker has not processed) for \
                      read alone";
        Some(self.refuse_pty(guest, sysno, reason).await)
    }

    // AUTONOMOUS-BOT-IMPLEMENTED
    // TODO-HUMAN-REVIEW(nested-containers-pty-input): writes to a master whose
    // bytes the slave's worker would echo, turn into a signal or act on as flow
    // control are refused by name (a new determinization boundary).
    /// A write of the bytes at `segments` (address and length each) to `fd`,
    /// refused by name where `fd` is a pseudo-terminal master Detcore polls
    /// in turns and the slave's settings would act on the bytes through its
    /// worker ([`input_refusal`]); `None` where the write goes ahead.
    pub(crate) async fn pty_input_refusal<G: Guest<Self>>(
        &self,
        guest: &mut G,
        sysno: Sysno,
        fd: RawFd,
        segments: &[(usize, usize)],
    ) -> Option<Result<i64, Error>> {
        if !self.cfg.sequentialize_threads
            || self.cfg.recordreplay_modes
            || segments.iter().all(|(_, length)| *length == 0)
        {
            return None;
        }
        // A descriptor that is no terminal end after all leaves the write to
        // the kernel, which answers it.
        if self.pty_end(guest, fd).await != Ok(PtyEnd::Master) {
            return None;
        }
        let settings = self.pty_termios(guest, fd).await.ok()?;
        let mut bytes = Vec::new();
        for (address, length) in segments {
            let Some(address) = AddrMut::<u8>::from_raw(*address) else {
                continue;
            };
            let mut chunk = vec![0_u8; *length];
            // An unreadable buffer is the kernel's EFAULT, which the write
            // itself returns.
            if guest.memory().read_exact(address, &mut chunk).is_err() {
                return None;
            }
            bytes.extend_from_slice(&chunk);
        }
        let reason = input_refusal(&settings, bytes)?;
        let reason = format!(
            "a write to a pseudo-terminal master: {reason}, at a moment the host decides, not in \
             the writer's turn"
        );
        Some(self.refuse_pty(guest, sysno, &reason).await)
    }

    async fn refuse_pty<G: Guest<Self>>(
        &self,
        guest: &mut G,
        sysno: Sysno,
        reason: &str,
    ) -> Result<i64, Error> {
        let dettid = guest.thread_state().dettid;
        // On stderr where the run ends (`--log=off` does not hide it), and in
        // the log where it goes on with ENOSYS.
        crate::syscalls::helpers::report_refusal_reason(
            self.cfg.panic_on_unsupported_syscalls,
            &format!("[dtid {dettid}] {sysno}: {reason}"),
        );
        self.refuse_unserviceable_operation_because(guest, sysno, Errno::ENOSYS, reason)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(vmin: u8, vtime: u8) -> Termios {
        let mut cc = [0_u8; 19];
        cc[libc::VMIN] = vmin;
        cc[libc::VTIME] = vtime;
        Termios {
            iflag: 0,
            lflag: 0,
            cc,
        }
    }

    /// The default settings of a new slave (`tty_std_termios`): ICRNL and
    /// IXON, ISIG, ICANON, ECHO and IEXTEN, ^C ^\ ^Z ^Q ^S.
    fn cooked() -> Termios {
        let mut cc = [0_u8; 19];
        cc[libc::VINTR] = 3;
        cc[libc::VQUIT] = 0x1c;
        cc[libc::VSUSP] = 0x1a;
        cc[libc::VSTART] = 0x11;
        cc[libc::VSTOP] = 0x13;
        cc[libc::VMIN] = 1;
        Termios {
            iflag: libc::ICRNL | libc::IXON,
            lflag: libc::ISIG | libc::ICANON | libc::ECHO | libc::IEXTEN,
            cc,
        }
    }

    #[test]
    fn a_read_ends_as_n_tty_read_ends_it() {
        assert_eq!(read_rule(&cooked(), 100), ReadRule::Line);
        let second = Duration::from_millis(100);
        assert_eq!(
            read_rule(&raw(4, 0), 16),
            ReadRule::Raw {
                minimum: 4,
                cap: 16,
                first: None,
                inter_byte: None,
            }
        );
        assert_eq!(
            read_rule(&raw(0, 2), 16),
            ReadRule::Raw {
                minimum: 1,
                cap: 16,
                first: Some(2 * second),
                inter_byte: None,
            }
        );
        assert_eq!(
            read_rule(&raw(4, 10), 16),
            ReadRule::Raw {
                minimum: 4,
                cap: 16,
                first: None,
                inter_byte: Some(10 * second),
            }
        );
        assert_eq!(
            read_rule(&raw(0, 0), 16),
            ReadRule::Raw {
                minimum: 1,
                cap: 16,
                first: None,
                inter_byte: None,
            }
        );
        // A count below VMIN ends the read at the count.
        assert_eq!(
            read_rule(&raw(10, 0), 4),
            ReadRule::Raw {
                minimum: 4,
                cap: 4,
                first: None,
                inter_byte: None,
            }
        );
        // VMIN above 64: the first 64-byte request ends the read.
        assert_eq!(
            read_rule(&raw(100, 0), 200),
            ReadRule::Raw {
                minimum: 64,
                cap: 64,
                first: None,
                inter_byte: None,
            }
        );
        // A master reads with VMIN 1, VTIME 0.
        assert_eq!(
            read_rule(&Termios::master(), 50),
            ReadRule::Raw {
                minimum: 1,
                cap: 50,
                first: None,
                inter_byte: None,
            }
        );
    }

    #[test]
    fn termios_reads_the_kernels_layout() {
        let mut bytes = [0_u8; 36];
        bytes[0..4].copy_from_slice(&(libc::IXON | libc::ICRNL).to_ne_bytes());
        bytes[12..16].copy_from_slice(&(libc::ICANON | libc::ECHO).to_ne_bytes());
        bytes[17 + libc::VMIN] = 1;
        bytes[17 + libc::VINTR] = 3;
        let termios = Termios::from_kernel(&bytes).unwrap();
        assert_eq!(termios.iflag, libc::IXON | libc::ICRNL);
        assert_eq!(termios.lflag, libc::ICANON | libc::ECHO);
        assert_eq!(termios.cc[libc::VMIN], 1);
        assert_eq!(termios.control(libc::VINTR), Some(3));
        assert_eq!(termios.control(libc::VQUIT), None);
        assert!(Termios::from_kernel(&bytes[..35]).is_none());
    }

    #[test]
    fn input_the_worker_would_act_on_is_named() {
        let mut quiet = cooked();
        quiet.lflag &= !libc::ECHO;
        // ECHO: any byte.
        assert!(input_refusal(&cooked(), *b"ls").is_some());
        assert_eq!(input_refusal(&cooked(), []), None);
        // No echo: plain bytes queue.
        assert_eq!(input_refusal(&quiet, *b"ls\n"), None);
        assert!(input_refusal(&quiet, [3]).unwrap().contains("ISIG"));
        assert!(input_refusal(&quiet, [0x1a]).unwrap().contains("ISIG"));
        assert!(input_refusal(&quiet, [0x13]).unwrap().contains("IXON"));
        assert!(input_refusal(&quiet, [0x11]).unwrap().contains("IXON"));
        // ISTRIP folds a high byte onto ^C.
        let mut strip = quiet;
        strip.iflag |= libc::ISTRIP;
        assert_eq!(input_refusal(&quiet, [0x83]), None);
        assert!(input_refusal(&strip, [0x83]).is_some());
        // Without ISIG or IXON those bytes queue.
        let mut plain = quiet;
        plain.lflag &= !libc::ISIG;
        plain.iflag &= !libc::IXON;
        assert_eq!(input_refusal(&plain, [3, 0x13, 0x11]), None);
        // ECHONL echoes a newline in canonical mode, '\r' too through ICRNL.
        let mut echonl = plain;
        echonl.lflag |= libc::ECHONL;
        assert!(input_refusal(&echonl, *b"a\n").is_some());
        assert!(input_refusal(&echonl, *b"a\r").is_some());
        assert_eq!(input_refusal(&echonl, *b"ab"), None);
        echonl.lflag &= !libc::ICANON;
        assert_eq!(input_refusal(&echonl, *b"a\n"), None);
        // EXTPROC queues everything but still acts on flow control.
        let mut extproc = cooked();
        extproc.lflag |= libc::EXTPROC;
        assert_eq!(input_refusal(&extproc, [3, b'a']), None);
        assert!(input_refusal(&extproc, [0x13]).is_some());
        // A disabled character (0) is never special.
        let mut disabled = quiet;
        disabled.cc[libc::VINTR] = 0;
        assert_eq!(input_refusal(&disabled, [0, b'a']), None);
    }
}
