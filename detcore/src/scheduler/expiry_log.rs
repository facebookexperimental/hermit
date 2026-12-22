/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! The expiry log: the scheduler point at which each timed wait that runs on
//! the host clock ended during `hermit record`, so that `hermit replay` ends
//! it at the same point without reading any clock.
//!
//! Under record, time is real (`RECORD_REPLAY_VIRTUALIZES_TIME` is false), so
//! a sleep, a timed futex wait or a socket timeout must last its duration on
//! the guest's clock, which is the host's. Each such wait carries a host
//! `CLOCK_MONOTONIC` deadline beside its virtual one, and the scheduler ends
//! it at the first pass that finds the host clock past that deadline. Which
//! pass that is depends on host timing, so record logs it, and replay obeys
//! the log instead of a clock.
//!
//! A point is `(Scheduler::turn, Scheduler::empty_queue_wakes)`, as in the
//! rejoin log (`rejoin_log`). Neither part moves while the scheduler waits for
//! a host deadline, so several expiries can share one point; their lines then
//! keep the order record made them in, and replay applies them in that order,
//! each in the pass record logged it at (`pass` below), every line of a pass
//! in that one pass, as record popped them. A readmission from the rejoin log
//! can share the point too, in either order with an expiry, and the order
//! decides which thread the run queue holds first. So each line also carries
//! how many readmissions record had logged before it, and replay applies an
//! expiry only once it has replayed exactly that many: the expiry step
//! (`step2b_process_timed`) comes before the readmission step
//! (`step2c_process_io_blockers`) in every pass, so the two logs interleave
//! as they did in record.
//!
//! The file, `expiries` in the recording directory, is text: a header line,
//! then one line per pop, in order:
//!
//! ```text
//! hermit-expiries 1
//! <turn> <wakes> <rejoins> <pass> expiry-pass
//! <turn> <wakes> <rejoins> <pass> <kind> <dettid>:<sequence>
//! <turn> <wakes> <rejoins> <pass> sigchld <detpid>
//! ```
//!
//! The kind names the wait (`sleep`, `futex`, `pilock`, `sigtimedwait`, `accept`,
//! `socket`) or the firing timer (`timer`), and the sequence is the
//! thread's count of host-deadline waits and timer armings
//! (`Scheduler::host_wait_sequence`), so replay can check that the parked
//! wait, or the armed timer, is the one record ended. `pass` is the record
//! pass's ordinal within its (turn, wakes) point, counted from that point's
//! start: one point can span several passes when step3 selects nothing.
//! Every expiry pass (one with a host expiry due at its host-time read,
//! whether or not it pops) writes an `expiry-pass` line before its pops,
//! even when no expiry line follows, so replay reads expiry passes from
//! those lines. Each line is written with one `write` as it happens, and
//! a final line without its newline means the recording was cut short;
//! replay refuses such a log. Record writes each pop once, so replay also
//! refuses, by the line, a log that repeats an expiry line exactly.

use std::collections::HashSet;
use std::collections::VecDeque;
use std::fs::File;
use std::io;
use std::io::Write;
use std::path::Path;

use serde::Deserialize;
use serde::Serialize;

use crate::types::DetPid;
use crate::types::DetTid;

/// Name of the expiry log within the recording directory.
pub(crate) const EXPIRY_LOG_NAME: &str = "expiries";

const HEADER: &str = "hermit-expiries 1";

/// The kind of wait an expiry ended. Order breaks canonical-order ties
/// across kinds, so it is part of the pop order: sleeps, futexes,
/// sigtimedwaits, accepts, sockets, then timers.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    PartialOrd,
    Ord,
    Serialize,
    Deserialize
)]
pub(crate) enum ExpiryKind {
    /// `nanosleep` or `clock_nanosleep`.
    Sleep,
    /// A `FUTEX_WAIT` or `FUTEX_WAIT_BITSET` with a timeout.
    Futex,
    /// A `FUTEX_LOCK_PI` or `FUTEX_LOCK_PI2` with a timeout.
    Pilock,
    /// `rt_sigtimedwait` with a timeout.
    Sigtimedwait,
    /// `accept` or `accept4` on a socket with `SO_RCVTIMEO`.
    Accept,
    /// A blocking call on an internal socket with `SO_RCVTIMEO` or
    /// `SO_SNDTIMEO`.
    Socket,
    /// An `alarm`/`setitimer` or POSIX timer firing on the host clock.
    Timer,
}

impl ExpiryKind {
    fn word(self) -> &'static str {
        match self {
            ExpiryKind::Sleep => "sleep",
            ExpiryKind::Futex => "futex",
            ExpiryKind::Pilock => "pilock",
            ExpiryKind::Sigtimedwait => "sigtimedwait",
            ExpiryKind::Accept => "accept",
            ExpiryKind::Socket => "socket",
            ExpiryKind::Timer => "timer",
        }
    }

    fn from_word(word: &str) -> Option<Self> {
        Some(match word {
            "sleep" => ExpiryKind::Sleep,
            "futex" => ExpiryKind::Futex,
            "pilock" => ExpiryKind::Pilock,
            "sigtimedwait" => ExpiryKind::Sigtimedwait,
            "accept" => ExpiryKind::Accept,
            "socket" => ExpiryKind::Socket,
            "timer" => ExpiryKind::Timer,
            _ => return None,
        })
    }
}

/// One expiry: the wait that ended, and the point and pass at which it did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct Expiry {
    pub(crate) turn: u64,
    /// `Scheduler::empty_queue_wakes` at the expiry.
    pub(crate) wakes: u64,
    /// How many readmissions the rejoin log held when record made this
    /// expiry.
    pub(crate) rejoins: u64,
    /// The record pass's ordinal within its point, counted from its start.
    pub(crate) pass: u64,
    pub(crate) kind: ExpiryKind,
    /// The thread whose wait ended, or a firing timer's key thread.
    pub(crate) thread: DetTid,
    /// The thread's count of host-deadline waits and timer armings when it
    /// filed this one.
    pub(crate) sequence: u64,
    /// For a timer firing, how many intervals record forwarded the timer
    /// past its host read (0 for a one-shot), which replay forwards by; 0
    /// for every other kind. Written only on a `timer` line, as a third
    /// word.
    pub(crate) steps: u64,
}

impl Expiry {
    /// Where the expiry happened, with its pass: ordered, this is the
    /// order record popped in.
    pub(crate) fn full_point(&self) -> (u64, u64, u64) {
        (self.turn, self.wakes, self.pass)
    }

    fn to_line(self) -> String {
        let steps = if self.kind == ExpiryKind::Timer {
            format!(" {}", self.steps)
        } else {
            String::new()
        };
        format!(
            "{} {} {} {} {} {}:{}{}\n",
            self.turn,
            self.wakes,
            self.rejoins,
            self.pass,
            self.kind.word(),
            self.thread.as_raw(),
            self.sequence,
            steps
        )
    }

    fn parse(line: &str, turn: u64, wakes: u64, rejoins: u64, pass: u64) -> Result<Self, String> {
        let words: Vec<&str> = line.split(' ').collect();
        // A timer firing carries its step count as a third word; no other
        // kind has one.
        let (kind, wait, steps) = match words.as_slice() {
            [kind, wait] if *kind != "timer" => (*kind, *wait, None),
            ["timer", wait, steps] => ("timer", *wait, Some(*steps)),
            _ => return Err(format!("not a kind and a wait in {line:?}")),
        };
        let kind = ExpiryKind::from_word(kind).ok_or_else(|| format!("bad kind in {line:?}"))?;
        let steps = match steps {
            Some(steps) => steps
                .parse::<u64>()
                .map_err(|_| format!("bad step count {steps:?} in {line:?}"))?,
            None => 0,
        };
        let (thread, sequence) = wait
            .split_once(':')
            .and_then(|(dtid, sequence)| {
                Some((
                    DetTid::from_raw(dtid.parse::<i32>().ok()?),
                    sequence.parse::<u64>().ok()?,
                ))
            })
            .ok_or_else(|| format!("bad wait {wait:?} in {line:?}"))?;
        Ok(Expiry {
            turn,
            wakes,
            rejoins,
            pass,
            kind,
            thread,
            sequence,
            steps,
        })
    }
}

/// One line of the log: an expiry pop, the mark of an expiry pass, or a
/// child-exit SIGCHLD popped in an expiry pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LogLine {
    /// A wait that ended or a timer that fired.
    Expiry(Expiry),
    /// An expiry pass: a pass with a host expiry due at its host-time
    /// read, whether or not it pops. Written before its pops, even when
    /// none follows, so replay reads expiry passes from these lines.
    ExpiryPass {
        /// The pass's point.
        turn: u64,
        /// `Scheduler::empty_queue_wakes` at the pass.
        wakes: u64,
        /// How many readmissions the rejoin log held at the pass.
        rejoins: u64,
        /// The pass's ordinal within its point.
        pass: u64,
    },
    /// A child-exit SIGCHLD popped in an expiry pass, at its merged place
    /// among that pass's expiry lines. The child is the exiting child's
    /// thread-group leader; the parent that receives it follows from it.
    /// Outside expiry passes SIGCHLD pops are unlogged, decided by the
    /// one-pop rule and the pass numbers.
    Sigchld {
        /// The pass's point.
        turn: u64,
        /// `Scheduler::empty_queue_wakes` at the pass.
        wakes: u64,
        /// How many readmissions the rejoin log held at the pass.
        rejoins: u64,
        /// The pass's ordinal within its point.
        pass: u64,
        /// The exiting child.
        child: DetPid,
    },
}

impl LogLine {
    /// Where the line happened, with its pass.
    pub(crate) fn full_point(&self) -> (u64, u64, u64) {
        match *self {
            LogLine::Expiry(expiry) => expiry.full_point(),
            LogLine::ExpiryPass {
                turn,
                wakes,
                rejoins: _,
                pass,
            } => (turn, wakes, pass),
            LogLine::Sigchld {
                turn,
                wakes,
                rejoins: _,
                pass,
                child: _,
            } => (turn, wakes, pass),
        }
    }

    pub(crate) fn rejoins(&self) -> u64 {
        match *self {
            LogLine::Expiry(expiry) => expiry.rejoins,
            LogLine::ExpiryPass { rejoins, .. } => rejoins,
            LogLine::Sigchld { rejoins, .. } => rejoins,
        }
    }

    fn to_line(self) -> String {
        match self {
            LogLine::Expiry(expiry) => expiry.to_line(),
            LogLine::ExpiryPass {
                turn,
                wakes,
                rejoins,
                pass,
            } => format!("{turn} {wakes} {rejoins} {pass} expiry-pass\n"),
            LogLine::Sigchld {
                turn,
                wakes,
                rejoins,
                pass,
                child,
            } => format!(
                "{turn} {wakes} {rejoins} {pass} sigchld {}\n",
                child.as_raw()
            ),
        }
    }

    fn parse(line: &str) -> Result<Self, String> {
        let words: Vec<&str> = line.split(' ').collect();
        let [turn, wakes, rejoins, pass, rest @ ..] = words.as_slice() else {
            return Err(format!("not five fields in {line:?}"));
        };
        let turn = turn
            .parse::<u64>()
            .map_err(|_| format!("bad turn in {line:?}"))?;
        let wakes = wakes
            .parse::<u64>()
            .map_err(|_| format!("bad wake count in {line:?}"))?;
        let rejoins = rejoins
            .parse::<u64>()
            .map_err(|_| format!("bad readmission count in {line:?}"))?;
        let pass = pass
            .parse::<u64>()
            .map_err(|_| format!("bad pass number in {line:?}"))?;
        if matches!(rest, ["expiry-pass"]) {
            return Ok(LogLine::ExpiryPass {
                turn,
                wakes,
                rejoins,
                pass,
            });
        }
        if let ["sigchld", child] = rest {
            let child = child
                .parse::<i32>()
                .map_err(|_| format!("bad child in {line:?}"))?;
            return Ok(LogLine::Sigchld {
                turn,
                wakes,
                rejoins,
                pass,
                child: DetPid::from_raw(child),
            });
        }
        Ok(LogLine::Expiry(Expiry::parse(
            &rest.join(" "),
            turn,
            wakes,
            rejoins,
            pass,
        )?))
    }
}

/// Record side: appends each expiry to the log as it happens.
#[derive(Debug)]
pub(crate) struct ExpiryWriter {
    file: File,
}

impl ExpiryWriter {
    /// Create the log in `dir`, header included, so that a recording with no
    /// expiries still has one, and replay can tell it from a recording made
    /// before the log existed.
    pub(crate) fn create(dir: &Path) -> io::Result<Self> {
        let mut file = File::create(dir.join(EXPIRY_LOG_NAME))?;
        file.write_all(format!("{HEADER}\n").as_bytes())?;
        Ok(ExpiryWriter { file })
    }

    /// Append one expiry with a single write.
    pub(crate) fn append(&mut self, expiry: &Expiry) -> io::Result<()> {
        self.file.write_all(expiry.to_line().as_bytes())
    }

    /// Mark one expiry pass with a single write, before its pops.
    pub(crate) fn append_expiry_pass(
        &mut self,
        turn: u64,
        wakes: u64,
        rejoins: u64,
        pass: u64,
    ) -> io::Result<()> {
        self.file.write_all(
            LogLine::ExpiryPass {
                turn,
                wakes,
                rejoins,
                pass,
            }
            .to_line()
            .as_bytes(),
        )
    }

    /// Append one child-exit SIGCHLD pop with a single write, at its merged
    /// place among its pass's expiry lines.
    pub(crate) fn append_sigchld(
        &mut self,
        turn: u64,
        wakes: u64,
        rejoins: u64,
        pass: u64,
        child: DetPid,
    ) -> io::Result<()> {
        self.file.write_all(
            LogLine::Sigchld {
                turn,
                wakes,
                rejoins,
                pass,
                child,
            }
            .to_line()
            .as_bytes(),
        )
    }
}

/// Replay side: read the log the recording in `dir` wrote.
pub(crate) fn read(dir: &Path) -> Result<ParsedExpiries, String> {
    let path = dir.join(EXPIRY_LOG_NAME);
    let text =
        std::fs::read_to_string(&path).map_err(|err| format!("{}: {err}", path.display()))?;
    parse(&text)
}

/// A parsed log: its lines, each with a point, in file order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedExpiries {
    /// Every line with a point, in file order.
    pub(crate) lines: VecDeque<LogLine>,
}

fn parse(text: &str) -> Result<ParsedExpiries, String> {
    let mut lines = text.split_inclusive('\n');
    if lines.next() != Some(&format!("{HEADER}\n")) {
        return Err(format!("the log does not start with {HEADER:?}"));
    }
    let mut parsed: VecDeque<LogLine> = VecDeque::new();
    // (point, pass) pairs an `expiry-pass` line has marked, in order: every
    // expiry pop belongs to one.
    let mut marked: Vec<(u64, u64, u64)> = Vec::new();
    // Every expiry line read so far. Record writes each pop once, so a
    // second line equal to an earlier one in every field (the same wait
    // ending twice at the same point, pass and readmission count) means a
    // damaged log, which replay must not follow as two pops.
    let mut expiries: HashSet<Expiry> = HashSet::new();
    for line in lines {
        let line = line
            .strip_suffix('\n')
            .ok_or_else(|| format!("the last line, {line:?}, is incomplete"))?;
        let parsed_line = LogLine::parse(line)?;
        if parsed
            .back()
            .is_some_and(|last| last.full_point() > parsed_line.full_point())
            || parsed
                .back()
                .is_some_and(|last| last.rejoins() > parsed_line.rejoins())
        {
            return Err(format!("expiries out of order at {line:?}"));
        }
        match parsed_line {
            LogLine::ExpiryPass { .. } => marked.push(parsed_line.full_point()),
            LogLine::Expiry(_) if !marked.contains(&parsed_line.full_point()) => {
                return Err(format!(
                    "an expiry without its pass's expiry-pass mark at {line:?}"
                ));
            }
            LogLine::Sigchld { .. } if !marked.contains(&parsed_line.full_point()) => {
                return Err(format!(
                    "a sigchld without its pass's expiry-pass mark at {line:?}"
                ));
            }
            LogLine::Expiry(expiry) if !expiries.insert(expiry) => {
                return Err(format!(
                    "an exact duplicate of an earlier expiry line at {line:?}"
                ));
            }
            LogLine::Expiry(_) | LogLine::Sigchld { .. } => {}
        }
        parsed.push_back(parsed_line);
    }
    Ok(ParsedExpiries { lines: parsed })
}

/// Replay could not follow the expiry log, so a timed wait would end at a
/// point the recording did not; the scheduler loop ends the run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExpiryRefusal {
    pub(crate) reason: String,
}

impl std::fmt::Display for ExpiryRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "hermit replay refused to continue: {}, so a timed wait would end at a \
             different point than in the recording",
            self.reason
        )
    }
}

impl std::error::Error for ExpiryRefusal {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::DetPid;
    use crate::types::DetTid;

    fn expiry(
        turn: u64,
        wakes: u64,
        rejoins: u64,
        pass: u64,
        kind: ExpiryKind,
        thread: i32,
        sequence: u64,
    ) -> Expiry {
        Expiry {
            turn,
            wakes,
            rejoins,
            pass,
            kind,
            thread: DetTid::from_raw(thread),
            sequence,
            steps: 0,
        }
    }

    fn mark(turn: u64, wakes: u64, rejoins: u64, pass: u64) -> LogLine {
        LogLine::ExpiryPass {
            turn,
            wakes,
            rejoins,
            pass,
        }
    }

    #[test]
    fn written_log_reads_back() {
        let dir = tempfile::tempdir().unwrap();
        let mut writer = ExpiryWriter::create(dir.path()).unwrap();
        assert_eq!(read(dir.path()).unwrap().lines, VecDeque::new());
        writer.append_expiry_pass(4, 0, 0, 0).unwrap();
        writer
            .append(&expiry(4, 0, 0, 0, ExpiryKind::Sleep, 3, 1))
            .unwrap();
        // Two expiries at one point keep their order, and a readmission
        // between them shows in the second's count.
        writer.append_expiry_pass(9, 0, 0, 0).unwrap();
        writer
            .append(&expiry(9, 0, 0, 0, ExpiryKind::Futex, 5, 2))
            .unwrap();
        writer
            .append(&expiry(9, 0, 1, 0, ExpiryKind::Sleep, 3, 2))
            .unwrap();
        writer.append_expiry_pass(9, 1, 1, 0).unwrap();
        writer
            .append(&expiry(9, 1, 1, 0, ExpiryKind::Sigtimedwait, 3, 3))
            .unwrap();
        writer.append_expiry_pass(12, 1, 2, 0).unwrap();
        writer
            .append(&expiry(12, 1, 2, 0, ExpiryKind::Accept, 7, 1))
            .unwrap();
        writer
            .append(&expiry(12, 1, 2, 0, ExpiryKind::Socket, 8, 4))
            .unwrap();
        // A pass whose only due expiry's waiter takes EINTR first writes
        // its mark with no expiry line after it.
        writer.append_expiry_pass(15, 1, 2, 0).unwrap();
        // One point spanning two passes: the second pass's mark and pops
        // carry pass 1.
        writer.append_expiry_pass(18, 1, 2, 0).unwrap();
        writer
            .append(&expiry(18, 1, 2, 0, ExpiryKind::Sleep, 3, 5))
            .unwrap();
        writer.append_expiry_pass(18, 1, 2, 1).unwrap();
        writer
            .append(&expiry(18, 1, 2, 1, ExpiryKind::Futex, 5, 6))
            .unwrap();
        assert_eq!(
            read(dir.path()).unwrap().lines,
            VecDeque::from([
                mark(4, 0, 0, 0),
                LogLine::Expiry(expiry(4, 0, 0, 0, ExpiryKind::Sleep, 3, 1)),
                mark(9, 0, 0, 0),
                LogLine::Expiry(expiry(9, 0, 0, 0, ExpiryKind::Futex, 5, 2)),
                LogLine::Expiry(expiry(9, 0, 1, 0, ExpiryKind::Sleep, 3, 2)),
                mark(9, 1, 1, 0),
                LogLine::Expiry(expiry(9, 1, 1, 0, ExpiryKind::Sigtimedwait, 3, 3)),
                mark(12, 1, 2, 0),
                LogLine::Expiry(expiry(12, 1, 2, 0, ExpiryKind::Accept, 7, 1)),
                LogLine::Expiry(expiry(12, 1, 2, 0, ExpiryKind::Socket, 8, 4)),
                mark(15, 1, 2, 0),
                mark(18, 1, 2, 0),
                LogLine::Expiry(expiry(18, 1, 2, 0, ExpiryKind::Sleep, 3, 5)),
                mark(18, 1, 2, 1),
                LogLine::Expiry(expiry(18, 1, 2, 1, ExpiryKind::Futex, 5, 6)),
            ])
        );
    }

    #[test]
    fn malformed_logs_are_refused() {
        let missing = tempfile::tempdir().unwrap();
        assert!(read(missing.path()).is_err());
        for text in [
            "",
            "hermit-expiries 2\n",
            "hermit-rejoins 1\n",
            // Cut short: the last line has no newline.
            "hermit-expiries 1\n7 0 0 0 sleep 3:4",
            "hermit-expiries 1\n7 0 0 0 sleep\n",
            "hermit-expiries 1\n7 0 0 sleep 3:4\n",
            "hermit-expiries 1\n7 0 0 x sleep 3:4\n",
            "hermit-expiries 1\n7 0 0 0 nap 3:4\n",
            "hermit-expiries 1\n7 0 0 0 sleep 3\n",
            "hermit-expiries 1\n7 0 0 0 sleep 3:x\n",
            "hermit-expiries 1\n7 0 0 0 sleep 3:4 5:6\n",
            "hermit-expiries 1\n7 0 0 0 expiry-pass extra\n",
            // Points only advance, with their marks present.
            "hermit-expiries 1\n7 0 0 0 expiry-pass\n7 0 0 0 sleep 3:4\n6 0 0 0 expiry-pass\n6 0 0 0 sleep 3:5\n",
            "hermit-expiries 1\n7 1 0 0 expiry-pass\n7 1 0 0 sleep 3:4\n7 0 0 0 expiry-pass\n7 0 0 0 sleep 3:5\n",
            "hermit-expiries 1\n7 0 0 1 expiry-pass\n7 0 0 1 sleep 3:4\n7 0 0 0 expiry-pass\n7 0 0 0 sleep 3:5\n",
            // Readmission counts only grow.
            "hermit-expiries 1\n7 0 0 0 expiry-pass\n7 0 2 0 sleep 3:4\n7 0 0 0 expiry-pass\n7 0 1 0 sleep 3:5\n",
            // Every expiry belongs to a marked pass.
            "hermit-expiries 1\n7 0 0 0 sleep 3:4\n",
            "hermit-expiries 1\n7 0 0 0 expiry-pass\n7 0 0 1 sleep 3:4\n",
            // And so does every sigchld line, with a numeric child.
            "hermit-expiries 1\n7 0 0 0 sigchld 200\n",
            "hermit-expiries 1\n7 0 0 0 expiry-pass\n7 0 0 1 sigchld 200\n",
            "hermit-expiries 1\n7 0 0 0 expiry-pass\n7 0 0 0 sigchld\n",
            "hermit-expiries 1\n7 0 0 0 expiry-pass\n7 0 0 0 sigchld x\n",
            "hermit-expiries 1\n7 0 0 0 expiry-pass\n7 0 0 0 sigchld 200 extra\n",
            // Markers, arrivals and idles are shaped, and an idle line's
            // pass holds a signal marker.
            "hermit-expiries 1\n7 0 0 0 signal 5:10\n",
            "hermit-expiries 1\n7 0 0 0 signal 5:10:x\n",
            "hermit-expiries 1\n7 0 0 0 signal 5:x:t\n",
            "hermit-expiries 1\n7 0 0 0 arrival 5\n",
            "hermit-expiries 1\n7 0 0 0 idle\n",
            "hermit-expiries 1\n7 0 0 0 idle x\n",
            "hermit-expiries 1\n7 0 0 0 idle 5\n",
            "hermit-expiries 1\n7 0 0 0 expiry-pass\n7 0 0 0 idle 5\n",
            // Outcomes are shaped.
            "hermit-expiries 1\nsiginfo\n",
            "hermit-expiries 1\nsiginfo x 5:10:0:0:1000\n",
            "hermit-expiries 1\nsiginfo 0 5:10:0:0\n",
            "hermit-expiries 1\nsiginfo 0 5:10:0:0:1000:7:8\n",
            "hermit-expiries 1\nlost\n",
            "hermit-expiries 1\nlost 0 1\n",
            "hermit-expiries 1\ndiscarded 0\n",
            "hermit-expiries 1\ntaken x\n",
        ] {
            assert!(parse(text).is_err(), "{text:?}");
        }
    }

    #[test]
    fn sigchld_and_pilock_round_trip_at_their_merged_place() {
        let dir = tempfile::tempdir().unwrap();
        let mut writer = ExpiryWriter::create(dir.path()).unwrap();
        writer.append_expiry_pass(9, 0, 1, 0).unwrap();
        writer
            .append_sigchld(9, 0, 1, 0, DetPid::from_raw(200))
            .unwrap();
        writer
            .append(&expiry(9, 0, 1, 0, ExpiryKind::Pilock, 5, 2))
            .unwrap();
        drop(writer);
        assert_eq!(
            read(dir.path()).unwrap().lines,
            VecDeque::from([
                mark(9, 0, 1, 0),
                LogLine::Sigchld {
                    turn: 9,
                    wakes: 0,
                    rejoins: 1,
                    pass: 0,
                    child: DetPid::from_raw(200),
                },
                LogLine::Expiry(expiry(9, 0, 1, 0, ExpiryKind::Pilock, 5, 2)),
            ])
        );
    }

    /// A timer firing's line carries its step count, which replay forwards
    /// the timer by (a one-shot's is 0), and reads back unchanged.
    #[test]
    fn timer_kind_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let mut writer = ExpiryWriter::create(dir.path()).unwrap();
        writer.append_expiry_pass(9, 0, 1, 0).unwrap();
        let periodic = Expiry {
            steps: 3,
            ..expiry(9, 0, 1, 0, ExpiryKind::Timer, 3, 2)
        };
        let one_shot = expiry(9, 0, 1, 0, ExpiryKind::Timer, 4, 1);
        writer.append(&periodic).unwrap();
        writer.append(&one_shot).unwrap();
        drop(writer);
        assert_eq!(
            read(dir.path()).unwrap().lines,
            VecDeque::from([
                mark(9, 0, 1, 0),
                LogLine::Expiry(periodic),
                LogLine::Expiry(one_shot),
            ])
        );
    }

    /// The step count is a `timer` line's third word and no other kind's: a
    /// timer line without it, or another kind's line with one, or a count
    /// that is not a number, is a named refusal.
    #[test]
    fn a_step_count_belongs_to_a_timer_line_alone() {
        assert_eq!(
            Expiry::parse("timer 3:2 3", 9, 0, 1, 0).map(|expiry| expiry.steps),
            Ok(3)
        );
        for line in ["timer 3:2", "sleep 3:2 1", "timer 3:2 x", "timer 3:2 1 1"] {
            assert!(Expiry::parse(line, 9, 0, 1, 0).is_err(), "{line:?}");
        }
    }

    /// An exact duplicate of an expiry line names one wait ending twice:
    /// the same thread and sequence at the same point, pass and
    /// readmission count. Record writes each pop once, so such a log is
    /// damaged, and the parser refuses it by quoting the repeated line.
    /// Two different waits ending at one point, and the line once, are
    /// still read.
    #[test]
    fn an_exact_duplicate_expiry_line_is_refused_by_name() {
        let header = "hermit-expiries 1\n7 0 0 0 expiry-pass\n";
        for line in ["7 0 0 0 sleep 3:4", "7 0 0 0 timer 3:4 1"] {
            let once = format!("{header}{line}\n");
            assert!(parse(&once).is_ok(), "{once:?}");
            let twice = format!("{header}{line}\n{line}\n");
            match parse(&twice) {
                Ok(parsed) => panic!("{twice:?} was read as {:?}", parsed.lines),
                Err(err) => assert!(err.contains(&format!("{line:?}")), "{twice:?}: {err}"),
            }
        }
        let two_waits = format!("{header}7 0 0 0 sleep 3:4\n7 0 0 0 futex 5:2\n");
        assert!(parse(&two_waits).is_ok(), "{two_waits:?}");
    }

    /// A log holding a line of a kind no longer written (an outside
    /// signal's `signal` marker, an `arrival`, an `idle`, or a marker's
    /// outcome line) is refused, naming the kind, wherever it sits in an
    /// otherwise readable log: replay never reads such a log as if the
    /// line were absent. Each line has the exact shape that kind was
    /// written in.
    #[test]
    fn lines_of_kinds_no_longer_written_are_refused_by_name() {
        let readable = "hermit-expiries 1\n9 0 0 0 expiry-pass\n9 0 0 0 sleep 3:1\n";
        assert!(parse(readable).is_ok(), "{readable:?}");
        for (kind, line) in [
            ("signal", "9 0 0 0 signal 5:10:t"),
            ("signal", "9 0 0 0 signal 6:10:p"),
            ("arrival", "9 0 0 0 arrival 5:10"),
            ("idle", "9 0 0 0 idle 250000000"),
            ("siginfo", "siginfo 0 5:10:0:0:1000"),
            ("siginfo", "siginfo 0 5:10:-1:0:1000:7"),
            ("lost", "lost 0"),
            ("taken", "taken 0"),
            ("race", "race 0"),
            ("discarded", "discarded 0 5"),
        ] {
            for text in [
                format!("{readable}{line}\n"),
                format!("hermit-expiries 1\n{line}\n9 0 0 0 expiry-pass\n9 0 0 0 sleep 3:1\n"),
            ] {
                match parse(&text) {
                    Ok(parsed) => panic!("{text:?} was read as {:?}", parsed.lines),
                    Err(err) => assert!(err.contains(kind), "{text:?}: {err}"),
                }
            }
        }
    }

    #[test]
    fn a_refusal_names_what_replay_would_have_done() {
        let refusal = ExpiryRefusal {
            reason: "the expiry log ends with thread 3's sleep still parked".to_owned(),
        };
        assert_eq!(
            refusal.to_string(),
            "hermit replay refused to continue: the expiry log ends with thread 3's sleep \
             still parked, so a timed wait would end at a different point than in the recording"
        );
    }
}
