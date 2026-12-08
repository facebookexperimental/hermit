/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! The existing serial scheduler's selected-turn boundary.
//!
//! Selection happens in the caller. This boundary waits for that exact task's
//! request, revalidates it, then commits, grants and requeues in the established
//! order. Both serial daemon paths use it. A resource grant still authorizes
//! the handler's effects and its subsequent guest computation; it is not a
//! compute-only lease and must not be issued concurrently as one.

use std::sync::Arc;
use std::sync::Mutex;

use tracing::debug;
use tracing::trace;

use super::SchedRequest;
use super::SchedResponse;
use super::Scheduler;
use super::SkipTurn;
use super::ThreadExited;
use super::until_backend_failure;
use crate::ivar::Ivar;
use crate::resources::Resources;
use crate::types::DetTid;
use crate::types::GlobalTime;

/// Complete the selected transaction. Keeping the await and post-await checks
/// together also lets native controls hold the real request wait open while
/// consuming cleanup races with the daemon.
pub(crate) async fn finish_selected_turn(
    sched: Arc<Mutex<Scheduler>>,
    global_time: Arc<Mutex<GlobalTime>>,
    next_dtid: DetTid,
    req: Ivar<SchedRequest>,
    resp: Ivar<SchedResponse>,
) -> Result<Resources, SkipTurn> {
    // Step 1B: wait for the selected thread to make its request.
    trace!(
        "[sched-daemon] waiting for next thread (dtid {}) to park...",
        next_dtid
    );
    let rsrcs: Resources = match until_backend_failure(&sched, req.get()).await? {
        Err(ThreadExited) => {
            debug!(
                "[sched-daemon] woke up on request {}, but fizzling because next thread, {}, exited.",
                &req, &next_dtid
            );
            // The selected thread died while we awaited its request, so this turn
            // is skipped without reaching step4-6. `step3_peek` opened a
            // tentative_pop for `next_dtid`; close it here (undo, since the turn
            // did not commit) before returning. Otherwise the tentative selection
            // outlives the turn, and the next pass's step2 removal drain calls
            // `remove_tid` while `tentative_selection` is still `Some`, tripping
            // the run queue's transaction guard -- the "reconnect panic moved one
            // pass" defect. The dead thread's buffered removal drains
            // deterministically on the next pass, once this undo has closed the
            // window.
            let mut sched = sched.lock().unwrap();
            if !sched.backend_failed() {
                sched.run_queue.undo_tentative_pop();
            }
            return Err(SkipTurn);
        }
        Ok(r) => r,
    };
    trace!("[sched-daemon] daemon woke up on {}...", &req);

    // Since the scheduler is asynchronous, we need to check our assumptions.  Polling is
    // sufficient here because the thread cannot be racing with us to exit since we know
    // it is *already* parked.
    let mut mg = sched.lock().unwrap();
    if mg.backend_failed() {
        return Err(SkipTurn);
    }
    mg.abort_turn_if_thread_vanished(next_dtid)?;
    // A terminal verdict recorded while the lock was released (for example
    // by the exec reconnect handler) ends the run after this turn: do not
    // commit or grant it, so no guest runs concurrently with the exit.
    if mg.terminal_deadlock.is_some() {
        mg.run_queue.undo_tentative_pop();
        return Err(SkipTurn);
    }

    // The logical COMMIT point for the turn is during step4:
    mg.step4_resource_block(next_dtid, &rsrcs, &resp)?;
    mg.step5_guest_unblock(next_dtid, &rsrcs, &resp)?;
    mg.note_granted_turn(&rsrcs, &global_time);
    let requeue = mg.requeue_after(&rsrcs);
    mg.step6_reenquue(next_dtid, requeue);
    if let Some(call) = rsrcs.as_exit_syscall() {
        mg.step7_simulate_exit_posthook(next_dtid, call, &global_time);
    }
    Ok(rsrcs)
}
