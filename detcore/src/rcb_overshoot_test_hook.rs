/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! TEST-ONLY, compiled only with the `rcb-overshoot-test-hook` feature: one
//! skid-overshoot report that no host timing decides.
//!
//! A test of how Hermit classes a run that has a skid-overshoot report beside
//! another outcome cannot get the report from a real late timer event,
//! because whether an event is late is host timing. With this feature, a
//! guest thread that names itself [`RCB_OVERSHOOT_TEST_MARKER`] with
//! `prctl(PR_SET_NAME, ...)` makes Detcore file one report in that call's
//! callback, through the function a late precise timer event reports with
//! (`report_rcb_overshoot`): the same records, the same count, the same
//! `HERMIT_SKID_OVERSHOOT` line, and the same panic under
//! `--panic-on-rcb-overshoot`. The guest decides where the report comes, so it
//! comes at the same point of the same run every time.
//!
//! It is a Cargo feature, not `cfg(test)`: any build that enables it, an
//! `--all-features` build or one that names the feature, compiles it in. It
//! is absent from every shipped recipe: no default feature and no manifest
//! enables it, and Buck builds Detcore without it, so no shipped build files
//! such a report. A test build enables it explicitly, and a test that relies
//! on it names the marker, which exists only with it.

use reverie::Tid;

use crate::procfs::task_stat::TaskComm;

/// The thread name that marks the callback: a guest thread that gives itself
/// this name with `prctl(PR_SET_NAME, ...)` gets one skid-overshoot report
/// filed in that call's callback. It is at most 15 bytes and holds no NUL, so
/// `PR_SET_NAME` stores it whole.
pub const RCB_OVERSHOOT_TEST_MARKER: &str = "hermit-skidtest";

/// Files one skid-overshoot report for thread `tid` when `comm`, the name a
/// `PR_SET_NAME` call has just given the thread, is
/// [`RCB_OVERSHOOT_TEST_MARKER`]; any other name files none. The report names
/// `clock`, the thread's clock value at the call, as both the target and the
/// clock reached: no branch ran past a timer, and the report says so.
pub(crate) fn at_set_task_name(
    panic_on_rcb_overshoot: bool,
    tid: Tid,
    clock: u64,
    comm: &TaskComm,
) {
    if comm.as_bytes() == RCB_OVERSHOOT_TEST_MARKER.as_bytes() {
        crate::report_rcb_overshoot(panic_on_rcb_overshoot, tid, clock, clock, 0, 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::procfs::task_stat::TASK_COMM_LEN;
    use crate::skid_overshoots::SkidOvershootCounts;
    use crate::skid_overshoots::take_skid_overshoots;
    use crate::skid_overshoots::tests::lock_global_skid_overshoots;

    #[test]
    fn pr_set_name_stores_the_marker_whole() {
        let marker = RCB_OVERSHOOT_TEST_MARKER.as_bytes();
        assert!(marker.len() < TASK_COMM_LEN, "{marker:?}");
        assert!(!marker.contains(&0), "{marker:?}");
        assert_eq!(TaskComm::new(marker).as_bytes(), marker);
    }

    /// The marker files exactly one report, counted as one event, with no
    /// Reverie detail; a name that is only close to it files none.
    #[test]
    fn the_marker_files_one_report_and_no_other_name_files_any() {
        let _lock = lock_global_skid_overshoots();
        let _ = take_skid_overshoots();
        let tid = Tid::from_raw(7);
        let marker = RCB_OVERSHOOT_TEST_MARKER.as_bytes();
        let mut changed = marker.to_vec();
        changed[0] ^= 1;
        for other in [&marker[..marker.len() - 1], &changed[..], b"".as_slice()] {
            at_set_task_name(false, tid, 1_000, &TaskComm::new(other));
        }
        assert_eq!(
            take_skid_overshoots(),
            (SkidOvershootCounts::default(), vec![])
        );
        at_set_task_name(false, tid, 1_000, &TaskComm::new(marker));
        assert_eq!(
            take_skid_overshoots(),
            (
                SkidOvershootCounts {
                    events: 1,
                    reports: 1,
                },
                vec![]
            )
        );
    }

    /// Under `--panic-on-rcb-overshoot` the marker's report panics with the
    /// marker text, as a late timer event's does, before it records anything.
    #[test]
    #[should_panic(expected = "HERMIT_SKID_OVERSHOOT prehook: PMU RCB overshoot!")]
    fn under_panic_on_rcb_overshoot_the_marker_panics() {
        at_set_task_name(
            true,
            Tid::from_raw(7),
            1_000,
            &TaskComm::new(RCB_OVERSHOOT_TEST_MARKER.as_bytes()),
        );
    }
}
