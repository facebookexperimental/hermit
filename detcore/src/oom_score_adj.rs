/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! The guest's `oom_score_adj`, which Detcore keeps per process itself.
//!
//! A process's `/proc/<pid>/oom_score_adj` and its legacy scale
//! `/proc/<pid>/oom_adj` show and set a value Detcore records, never the
//! kernel's, whose starting value is whatever the process that launched
//! Hermit had: host state. As Linux keeps it in `signal_struct`
//! (fs/proc/base.c at v6.12):
//!
//! - every process starts at 0, a fork child copies its parent's value and
//!   minimum (`copy_signal`), and an exec keeps them;
//! - a write is parsed as `oom_score_adj_write` and `oom_adj_write` parse
//!   it (#n1270, #n1211: at most 12 bytes, `kstrtoint(strstrip(buffer), 0)`,
//!   the range, the legacy scaling) and applied as `__set_oom_adj` applies it
//!   (#n1118): lowering below the minimum (or, through `oom_adj`, below the
//!   current value) needs `CAP_SYS_RESOURCE` in the initial user namespace,
//!   a writer with it also sets the minimum, and the value reaches every
//!   other process that shares the target's address space, unless the
//!   target or that process is a `vfork` child that has not yet exec'd; the
//!   target is the process the file's spelling named at its open, the
//!   writer's own or another's;
//! - a read formats the value at that read (`oom_score_adj_read`,
//!   `oom_adj_read`, #n1254 and #n1096).
//!
//! Named divergence: the kernel's OOM killer never sees the guest's value
//! (the kernel's own value stays the launcher's), and `/proc/<pid>/oom_score`,
//! which the kernel computes from host memory, is refused by name.
//!
//! Determinism: the record changes only at the guest's own writes and
//! clones, in its turn, and starts from fixed values.

use std::collections::BTreeMap;
use std::sync::Mutex;

use reverie::Errno;

use crate::types::DetPid;
use crate::types::MmId;

/// `OOM_SCORE_ADJ_MIN` and `OOM_SCORE_ADJ_MAX` (include/uapi/linux/oom.h).
const OOM_SCORE_ADJ_MIN: i32 = -1000;
const OOM_SCORE_ADJ_MAX: i32 = 1000;
/// `OOM_DISABLE`, `OOM_ADJUST_MIN` and `OOM_ADJUST_MAX`, the legacy scale.
const OOM_DISABLE: i32 = -17;
const OOM_ADJUST_MIN: i32 = -16;
const OOM_ADJUST_MAX: i32 = 15;
/// `PROC_NUMBUF - 1`: the most bytes of a write the kernel reads.
pub(crate) const WRITE_BYTES: usize = 12;

/// Which of the files a read or write reaches.
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    Hash,
    serde::Serialize,
    serde::Deserialize
)]
pub(crate) enum OomFile {
    /// `oom_score_adj`.
    ScoreAdj,
    /// `oom_adj`, the legacy scale.
    Adj,
    /// `oom_score`, computed from host memory: refused by name.
    Score,
}

impl OomFile {
    /// The file's name in a task directory.
    pub(crate) fn name(self) -> &'static str {
        match self {
            OomFile::ScoreAdj => "oom_score_adj",
            OomFile::Adj => "oom_adj",
            OomFile::Score => "oom_score",
        }
    }
}

/// One process's value and minimum (`signal_struct::oom_score_adj`,
/// `oom_score_adj_min`), with what decides whom a write reaches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ProcessOom {
    adj: i16,
    min: i16,
    /// The process's address space.
    mm: MmId,
    /// A `vfork` child that has not yet exec'd (`task->vfork_done`).
    vfork_child: bool,
}

/// Every guest process's `oom_score_adj`, shared by every task of the run,
/// keyed by process.
#[derive(Debug, Default)]
pub(crate) struct OomRecord {
    processes: Mutex<BTreeMap<DetPid, ProcessOom>>,
}

impl OomRecord {
    /// The record of a run whose first process is `pid`, at 0.
    pub(crate) fn of_first_process(pid: DetPid, mm: MmId) -> std::sync::Arc<Self> {
        let record = Self::default();
        record.lock().insert(
            pid,
            ProcessOom {
                adj: 0,
                min: 0,
                mm,
                vfork_child: false,
            },
        );
        std::sync::Arc::new(record)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<DetPid, ProcessOom>> {
        self.processes
            .lock()
            .expect("oom_score_adj record poisoned")
    }

    /// `child`, a process `parent`'s clone makes, copies the parent's value
    /// and minimum (`copy_signal`), in address space `mm`.
    pub(crate) fn inherit(&self, parent: DetPid, child: DetPid, mm: MmId, vfork_child: bool) {
        let mut processes = self.lock();
        let (adj, min) = processes
            .get(&parent)
            .map_or((0, 0), |state| (state.adj, state.min));
        processes.insert(
            child,
            ProcessOom {
                adj,
                min,
                mm,
                vfork_child,
            },
        );
    }

    /// `pid` exec'd into address space `mm`: no longer a `vfork` child, and
    /// its value and minimum kept.
    pub(crate) fn at_exec(&self, pid: DetPid, mm: MmId) {
        if let Some(state) = self.lock().get_mut(&pid) {
            state.mm = mm;
            state.vfork_child = false;
        }
    }

    /// The process's value; `None` for one the record does not know.
    pub(crate) fn value(&self, pid: DetPid) -> Option<i16> {
        self.lock().get(&pid).map(|state| state.adj)
    }

    /// `__set_oom_adj` (fs/proc/base.c #n1118) for a write to process
    /// `target`'s file, the writer's own or another's, by a writer with
    /// `CAP_SYS_RESOURCE` in the initial user namespace (`capable`) or not:
    /// the minimum and the current value compared are the target's, and the
    /// capability is the writer's (`capable()`, `has_capability_noaudit(current,
    /// ...)`). `ESRCH` for a target the record does not know.
    pub(crate) fn set(
        &self,
        target: DetPid,
        value: i32,
        legacy: bool,
        capable: bool,
    ) -> Result<(), Errno> {
        let mut processes = self.lock();
        let state = *processes.get(&target).ok_or(Errno::ESRCH)?;
        let lowers = if legacy {
            value < i32::from(state.adj)
        } else {
            // `(short)oom_adj`: the value is in range, so the cast is exact.
            value < i32::from(state.min)
        };
        if lowers && !capable {
            return Err(Errno::EACCES);
        }
        let value = value as i16;
        let sets_min = !legacy && capable;
        // Every other process sharing the target's address space, unless the
        // target or it is a vfork child (`!task->vfork_done`,
        // `!p->vfork_done && process_shares_mm(p, mm)`).
        let sharers: Vec<DetPid> = if state.vfork_child {
            Vec::new()
        } else {
            processes
                .iter()
                .filter(|(pid, other)| {
                    **pid != target && other.mm == state.mm && !other.vfork_child
                })
                .map(|(pid, _)| *pid)
                .collect()
        };
        for pid in std::iter::once(target).chain(sharers) {
            let process = processes.get_mut(&pid).expect("listed above");
            process.adj = value;
            if sets_min {
                process.min = value;
            }
        }
        Ok(())
    }
}

/// The bytes a read of `file` formats for value `adj` (`oom_score_adj_read`,
/// `oom_adj_read`), or the named refusal of `oom_score`.
pub(crate) fn render(file: OomFile, adj: i16) -> Result<Vec<u8>, String> {
    let adj = i32::from(adj);
    match file {
        OomFile::ScoreAdj => Ok(format!("{adj}\n").into_bytes()),
        OomFile::Adj => {
            let legacy = if adj == OOM_SCORE_ADJ_MAX {
                OOM_ADJUST_MAX
            } else {
                (adj * -OOM_DISABLE) / OOM_SCORE_ADJ_MAX
            };
            Ok(format!("{}\n", legacy.min(OOM_ADJUST_MAX)).into_bytes())
        }
        OomFile::Score => Err(
            "oom_score: Linux computes it from the host's memory and the \
                               kernel's own oom_score_adj, so Detcore refuses it by name"
                .to_owned(),
        ),
    }
}

/// The value a write of `bytes` (at most [`WRITE_BYTES`] of them, as the
/// kernel reads) to `file` sets, in the `oom_score_adj` scale, as
/// `oom_score_adj_write` and `oom_adj_write` parse and scale it.
pub(crate) fn parse_write(file: OomFile, bytes: &[u8]) -> Result<i32, Errno> {
    let bytes = &bytes[..bytes.len().min(WRITE_BYTES)];
    // The buffer is NUL-terminated after the copy: text stops at a NUL.
    let text = bytes.split(|byte| *byte == 0).next().unwrap_or_default();
    let value = kstrtoint(strstrip(text))?;
    match file {
        OomFile::ScoreAdj => {
            if !(OOM_SCORE_ADJ_MIN..=OOM_SCORE_ADJ_MAX).contains(&value) {
                return Err(Errno::EINVAL);
            }
            Ok(value)
        }
        OomFile::Adj => {
            if !(OOM_ADJUST_MIN..=OOM_ADJUST_MAX).contains(&value) && value != OOM_DISABLE {
                return Err(Errno::EINVAL);
            }
            Ok(if value == OOM_ADJUST_MAX {
                OOM_SCORE_ADJ_MAX
            } else {
                (value * OOM_SCORE_ADJ_MAX) / -OOM_DISABLE
            })
        }
        OomFile::Score => Err(Errno::EINVAL),
    }
}

/// `strstrip`: the text without leading and trailing whitespace (`isspace`).
fn strstrip(text: &[u8]) -> &[u8] {
    let space = |byte: &u8| matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c);
    let start = text.iter().position(|b| !space(b)).unwrap_or(text.len());
    let end = text
        .iter()
        .rposition(|b| !space(b))
        .map_or(start, |i| i + 1);
    &text[start..end]
}

/// `kstrtoint(text, 0, ...)` (lib/kstrtox.c): an optional sign, then a
/// number in base 16 (`0x`), 8 (a leading `0`) or 10, and at most one
/// trailing newline; EINVAL for anything else, ERANGE outside `int`.
fn kstrtoint(text: &[u8]) -> Result<i32, Errno> {
    let text = text.strip_suffix(b"\n").unwrap_or(text);
    let (negative, digits) = match text {
        [b'-', rest @ ..] => (true, rest),
        [b'+', rest @ ..] => (false, rest),
        _ => (false, text),
    };
    let (radix, digits) = if let Some(rest) = digits
        .strip_prefix(b"0x")
        .or_else(|| digits.strip_prefix(b"0X"))
        .filter(|rest| rest.first().is_some_and(u8::is_ascii_hexdigit))
    {
        (16, rest)
    } else if digits.len() > 1 && digits[0] == b'0' {
        (8, &digits[1..])
    } else {
        (10, digits)
    };
    if digits.is_empty() {
        return Err(Errno::EINVAL);
    }
    let mut value: u64 = 0;
    for byte in digits {
        let digit = (*byte as char).to_digit(radix).ok_or(Errno::EINVAL)?;
        value = value
            .checked_mul(u64::from(radix))
            .and_then(|value| value.checked_add(u64::from(digit)))
            .ok_or(Errno::ERANGE)?;
    }
    let value = if negative {
        -(i64::try_from(value).map_err(|_| Errno::ERANGE)?)
    } else {
        i64::try_from(value).map_err(|_| Errno::ERANGE)?
    };
    i32::try_from(value).map_err(|_| Errno::ERANGE)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mm(creator: i32) -> MmId {
        MmId::initial(DetPid::from_raw(creator))
    }

    #[test]
    fn writes_parse_as_the_kernel_parses_them() {
        let score = |bytes: &[u8]| parse_write(OomFile::ScoreAdj, bytes);
        assert_eq!(score(b"300\n"), Ok(300));
        assert_eq!(score(b"  -1000 \t\n"), Ok(-1000));
        assert_eq!(score(b"0x10"), Ok(16));
        assert_eq!(score(b"010"), Ok(8));
        assert_eq!(score(b"+7"), Ok(7));
        assert_eq!(score(b"1001"), Err(Errno::EINVAL));
        assert_eq!(score(b"-1001"), Err(Errno::EINVAL));
        assert_eq!(score(b"abc"), Err(Errno::EINVAL));
        assert_eq!(score(b""), Err(Errno::EINVAL));
        assert_eq!(score(b"9"), Ok(9));
        assert_eq!(score(b"99999999999"), Err(Errno::ERANGE));
        // Only the first 12 bytes count: "1000" and 8 spaces, then junk.
        assert_eq!(score(b"1000        junk"), Ok(1000));
        // Legacy scale.
        let adj = |bytes: &[u8]| parse_write(OomFile::Adj, bytes);
        assert_eq!(adj(b"15"), Ok(1000));
        assert_eq!(adj(b"-17"), Ok(-1000));
        assert_eq!(adj(b"-16"), Ok(-941));
        assert_eq!(adj(b"1"), Ok(58));
        assert_eq!(adj(b"16"), Err(Errno::EINVAL));
        assert_eq!(adj(b"-18"), Err(Errno::EINVAL));
    }

    #[test]
    fn reads_format_as_the_kernel_formats_them() {
        assert_eq!(render(OomFile::ScoreAdj, -5).unwrap(), b"-5\n");
        assert_eq!(render(OomFile::Adj, 1000).unwrap(), b"15\n");
        assert_eq!(render(OomFile::Adj, 999).unwrap(), b"15\n");
        assert_eq!(render(OomFile::Adj, 58).unwrap(), b"0\n");
        assert_eq!(render(OomFile::Adj, -1000).unwrap(), b"-17\n");
        assert!(render(OomFile::Score, 0).is_err());
    }

    #[test]
    fn set_follows_set_oom_adj() {
        let (parent, child, vforked, other) = (
            DetPid::from_raw(10),
            DetPid::from_raw(11),
            DetPid::from_raw(12),
            DetPid::from_raw(13),
        );
        let record = OomRecord::of_first_process(parent, mm(10));
        // Raising needs nothing; lowering below the minimum needs the
        // capability, which also moves the minimum.
        record.set(parent, 300, false, false).unwrap();
        assert_eq!(record.value(parent), Some(300));
        assert_eq!(record.set(parent, -1, false, false), Err(Errno::EACCES));
        record.set(parent, 100, false, false).unwrap();
        record.set(parent, -500, false, true).unwrap();
        assert_eq!(record.set(parent, -600, false, false), Err(Errno::EACCES));
        record.set(parent, -400, false, false).unwrap();
        // The legacy file compares with the current value, and never moves
        // the minimum.
        assert_eq!(record.set(parent, -450, true, false), Err(Errno::EACCES));
        record.set(parent, -300, true, true).unwrap();
        record.set(parent, -500, false, false).unwrap();
        // A fork child copies the value; a CLONE_VM sharer gets later
        // writes, a vfork child does not, and its own write stays its own.
        record.inherit(parent, child, mm(11), false);
        record.inherit(parent, vforked, mm(10), true);
        record.inherit(parent, other, mm(10), false);
        assert_eq!(record.value(child), Some(-500));
        record.set(parent, 50, false, false).unwrap();
        assert_eq!(record.value(other), Some(50));
        assert_eq!(record.value(vforked), Some(-500));
        assert_eq!(record.value(child), Some(-500));
        record.set(vforked, 70, false, false).unwrap();
        assert_eq!(
            (record.value(vforked), record.value(parent)),
            (Some(70), Some(50))
        );
        // After its exec it no longer shares, and keeps its value.
        record.at_exec(vforked, mm(12));
        record.set(parent, 60, false, false).unwrap();
        assert_eq!(
            (record.value(vforked), record.value(other)),
            (Some(70), Some(60))
        );
    }
}
