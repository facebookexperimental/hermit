/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! The probe of the host's `/proc/<pid>/mem` forced-write policy
//! (`detcore_model::proc_mem`), run once per Hermit process, in its outer
//! process, before any guest container exists.
//!
//! Inside the guest's container `/proc` may be the read-only fallback, where
//! the probe's open fails; the host's own `/proc` is where its policy shows.
//! So every launch arms the probe before it clones the container or starts
//! its tracer ([`arm`]), and a container child the process clones afterwards
//! inherits the answer with the rest of its memory. A launch whose first arm
//! comes inside a read-only `/proc` gets a failed probe, which names the
//! failure and serves nothing.

use std::os::unix::fs::FileExt;
use std::sync::OnceLock;

use detcore_model::proc_mem::ProcMemForce;
use detcore_model::proc_mem::ProcMemProbe;
use detcore_model::proc_mem::ProcMemProbeStep;
use detcore_model::proc_mem::proc_mem_force_from;

static HOST: OnceLock<ProcMemForce> = OnceLock::new();

/// Probe the host once, now, and keep the answer for this process and every
/// child it clones afterwards; later calls return the first answer.
pub fn arm() -> ProcMemForce {
    HOST.get_or_init(|| proc_mem_force_from(observe())).clone()
}

/// The forced-write decision a launch runs with: a replay keeps the one its
/// configuration holds (its recording's, or none for a recording that made
/// none), and any other launch takes this host's probe (`probed`, from
/// [`arm`]). So a replay never takes the replaying host's decision, whichever
/// path launches it.
pub fn decision(replaying: bool, held: &ProcMemForce, probed: ProcMemForce) -> ProcMemForce {
    if replaying { held.clone() } else { probed }
}

/// The probe itself: one byte written into a private read-only anonymous page
/// of this process's own, mapped only for the probe and unmapped after,
/// through its own `/proc/self/mem`; then the page read back.
fn observe() -> ProcMemProbe {
    const BYTE: u8 = 0xa5;
    // SAFETY: sysconf has no preconditions.
    let len = usize::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).unwrap_or(4096);
    // SAFETY: a fresh private anonymous mapping that nothing else refers
    // to, unmapped below.
    let page = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_READ,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
            -1,
            0,
        )
    };
    if page == libc::MAP_FAILED {
        return ProcMemProbe::Failed {
            step: ProcMemProbeStep::Map,
            errno: std::io::Error::last_os_error().raw_os_error().unwrap_or(0),
        };
    }
    let observed = match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/proc/self/mem")
    {
        Err(error) => ProcMemProbe::Failed {
            step: ProcMemProbeStep::Open,
            errno: error.raw_os_error().unwrap_or(0),
        },
        Ok(mem) => match mem.write_at(&[BYTE], page as u64) {
            Err(error) => ProcMemProbe::Failed {
                step: ProcMemProbeStep::Write,
                errno: error.raw_os_error().unwrap_or(0),
            },
            Ok(written) => ProcMemProbe::Wrote {
                written,
                // SAFETY: the page is mapped and readable until the munmap
                // below.
                read_back: unsafe { std::ptr::read_volatile(page as *const u8) } == BYTE,
            },
        },
    };
    // SAFETY: the mapping made above, which nothing refers to any more.
    unsafe { libc::munmap(page, len) };
    observed
}

#[cfg(test)]
mod decision_tests {
    use super::*;

    #[test]
    fn a_replay_keeps_its_recordings_decision_and_a_run_takes_the_probe() {
        let probed = ProcMemForce::Always;
        assert_eq!(
            decision(true, &ProcMemForce::NotProbed, probed.clone()),
            ProcMemForce::NotProbed
        );
        assert_eq!(
            decision(true, &ProcMemForce::NotForced, probed.clone()),
            ProcMemForce::NotForced
        );
        assert_eq!(
            decision(false, &ProcMemForce::NotProbed, probed.clone()),
            probed
        );
    }
}
