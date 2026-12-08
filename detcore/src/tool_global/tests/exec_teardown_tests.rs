/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::fmt::Write;
use std::sync::Arc;
use std::task::Poll;

use super::*;
use crate::types::ExactChildWaitState;

const PARENT: DetTid = DetTid::from_raw(1);
const LEADER: DetTid = DetTid::from_raw(17);
const WORKER: DetTid = DetTid::from_raw(19);

fn state(tids: &[DetTid]) -> (GlobalState, DetTime) {
    let config = Config {
        sequentialize_threads: true,
        ..Config::default()
    }
    .with_backend(|backend| {
        backend.needs_killed_thread_rpc_cancellation = false;
    });
    let state = GlobalState::initialize(&config, false);
    {
        let mut sched = state.sched.lock().unwrap();
        sched.thread_tree.add_child(PARENT, PARENT, true);
        sched.thread_tree.add_child(PARENT, LEADER, true);
        for tid in tids.iter().copied().filter(|tid| *tid != LEADER) {
            sched.thread_tree.add_child(LEADER, tid, false);
        }
    }
    let time = DetTime::new(&config);
    for tid in tids {
        install_test_registration(&state, *tid, Ivar::new());
        state
            .sched
            .lock()
            .unwrap()
            .install_test_exec_incarnation(*tid, MmId::initial(LEADER));
        state.global_time.lock().unwrap().update_global_time(
            *tid,
            time.as_nanos(),
            time.inherited_nanos(),
        );
    }
    (state, time)
}

fn deregistration(tid: DetTid, mm: MmId, count: u64) -> ThreadDeregistration {
    let mut stats = TimesliceStats::default();
    stats.record(41);
    ThreadDeregistration {
        dettid: tid,
        detpid: LEADER,
        mm,
        thread_start_entered: true,
        vfork_origin: None,
        timeslice_stats: stats,
        slice_ran_past_bound: false,
        syscall_count: count,
        syscall_histogram: Default::default(),
        chaos_epochs: Vec::new(),
        killed_by_group_signal: false,
        passed_descriptors_out: false,
        wait_status: 0,
    }
}

#[tokio::test]
async fn subsequent_leader_exec_cancellation_consumes_prepared_incarnation() {
    let (state, mut time) = state(&[LEADER]);
    let mm0 = MmId::initial(LEADER);
    let mm1 = mm0.for_exec(LEADER);
    let mm2 = mm1.for_exec(LEADER);
    let sender = Tid::from_raw(LEADER.as_raw());

    // Bind mm1 through the actual successful leader-exec RPC, then prepare a
    // second exec. Cancellation comes after local state selected candidate mm2.
    for (mm, request, expected) in [
        (
            mm0,
            GlobalRequest::PrepareExec(LEADER, mm0, Default::default()),
            GlobalResponse::PrepareExec(()),
        ),
        (
            mm1,
            GlobalRequest::MarkPastFirstExecve(LEADER, None, None, None, None),
            GlobalResponse::MarkPastFirstExecve(Default::default()),
        ),
        (
            mm1,
            GlobalRequest::PrepareExec(LEADER, mm1, Default::default()),
            GlobalResponse::PrepareExec(()),
        ),
    ] {
        assert_eq!(
            state.receive_rpc(sender, (time.clone(), mm, request)).await,
            (None, expected)
        );
    }
    {
        let sched = state.sched.lock().unwrap();
        assert!(sched.rpc_incarnation_matches(LEADER, mm1));
        assert!(!sched.rpc_incarnation_matches(LEADER, mm2));
        assert!(sched.next_turns.contains_key(&LEADER));
    }
    let before = state.global_time.lock().unwrap().as_nanos();
    time.add_syscall_with_cost(123);
    let mut cleanup = Box::pin(state.receive_rpc(
        sender,
        (
            time,
            mm2,
            GlobalRequest::DeregisterThread(deregistration(LEADER, mm2, 9)),
        ),
    ));
    assert_eq!(
        futures::poll!(&mut cleanup),
        Poll::Ready((None, GlobalResponse::DeregisterThread(())))
    );
    assert!(state.pending_exec_states.lock().unwrap().is_empty());
    let mut sched = state.sched.lock().unwrap();
    assert!(
        !sched.next_turns.contains_key(&LEADER),
        "candidate-mm cleanup must not strand the registered caller"
    );
    assert!(!sched.priorities.contains_key(&LEADER));
    assert_eq!(sched.per_thread_syscalls.get(&LEADER), Some(&9));
    assert_eq!(
        sched.per_thread_timeslice.get(&LEADER),
        Some(&deregistration(LEADER, mm1, 9).timeslice_stats)
    );
    assert_eq!(
        sched.exact_child_wait_state(PARENT, LEADER),
        ExactChildWaitState::LogicallyExited
    );
    assert_eq!(sched.turn, 0);
    assert_eq!(
        state.global_time.lock().unwrap().as_nanos(),
        before + LogicalTime::from_nanos(123)
    );
}

#[derive(Clone, Default)]
struct InfoRecords(Arc<Mutex<Vec<String>>>);

impl tracing::Subscriber for InfoRecords {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        if *event.metadata().level() != tracing::Level::INFO {
            return;
        }
        struct Message(String);
        impl tracing::field::Visit for Message {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                if field.name() == "message" {
                    write!(self.0, "{value:?}").unwrap();
                }
            }
        }
        let mut message = Message(String::new());
        event.record(&mut message);
        self.0.lock().unwrap().push(message.0);
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

#[tokio::test]
async fn cancelled_transferred_exec_retires_unobserved_peer_before_late_callback() {
    if !crate::scheduler::exec_teardown_tests::in_isolated_log_test(
        module_path!(),
        "cancelled_transferred_exec_retires_unobserved_peer_before_late_callback",
    ) {
        return;
    }
    let early_peer = DetTid::from_raw(23);
    let late_peer = DetTid::from_raw(18);
    let (state, time) = state(&[LEADER, WORKER, early_peer, late_peer]);
    let mm = MmId::initial(LEADER);
    let candidate = mm.for_exec(LEADER);
    assert_eq!(
        state
            .receive_rpc(
                Tid::from_raw(WORKER.as_raw()),
                (
                    time.clone(),
                    mm,
                    GlobalRequest::PrepareExec(LEADER, mm, Default::default())
                ),
            )
            .await,
        (None, GlobalResponse::PrepareExec(()))
    );
    let records = InfoRecords::default();
    let _capture = tracing::subscriber::set_default(records.clone());
    for (tid, count) in [(early_peer, 5), (LEADER, 3)] {
        assert_eq!(
            state
                .receive_rpc(
                    Tid::from_raw(tid.as_raw()),
                    (
                        time.clone(),
                        mm,
                        GlobalRequest::DeregisterThread(deregistration(tid, mm, count))
                    ),
                )
                .await,
            (None, GlobalResponse::DeregisterThread(()))
        );
    }
    assert!(records.0.lock().unwrap().is_empty());
    {
        let sched = state.sched.lock().unwrap();
        assert!(sched.exec_sibling_retirement_observed(LEADER, LEADER, mm));
        assert!(!sched.exec_sibling_retirement_observed(late_peer, LEADER, mm));
        assert!(sched.next_turns.contains_key(&late_peer));
    }
    let mut cleanup = Box::pin(state.receive_rpc(
        Tid::from_raw(LEADER.as_raw()),
        (
            time.clone(),
            candidate,
            GlobalRequest::RetireExec {
                thread: deregistration(WORKER, candidate, 7),
                signaled: true,
            },
        ),
    ));
    assert_eq!(
        futures::poll!(&mut cleanup),
        Poll::Ready((None, GlobalResponse::RetireExec(true)))
    );
    let expected: Vec<_> = [LEADER, late_peer, early_peer, WORKER].into_iter().map(|tid| {
        format!("logically_kill: Scheduler removing all knowledge of [det]tid {tid} in pid {LEADER}..")
    }).collect();
    assert_eq!(*records.0.lock().unwrap(), expected);
    {
        let mut sched = state.sched.lock().unwrap();
        for tid in [LEADER, WORKER, early_peer, late_peer] {
            assert!(!sched.next_turns.contains_key(&tid));
        }
        assert_eq!(sched.per_thread_syscalls.get(&WORKER), Some(&7));
        assert!(!sched.per_thread_syscalls.contains_key(&late_peer));
        assert_eq!(
            sched.exact_child_wait_state(PARENT, LEADER),
            ExactChildWaitState::LogicallyExited
        );
        assert_eq!(sched.turn, 0);
    }
    assert!(state.pending_exec_states.lock().unwrap().is_empty());
    assert!(state.completed_exec_transfers.lock().unwrap().is_empty());
    // The late physical owner still contributes its final stats, without
    // performing another logical removal or adding an arrival-ordered INFO.
    assert_eq!(
        state
            .receive_rpc(
                Tid::from_raw(late_peer.as_raw()),
                (
                    time,
                    mm,
                    GlobalRequest::DeregisterThread(deregistration(late_peer, mm, 11))
                ),
            )
            .await,
        (None, GlobalResponse::DeregisterThread(()))
    );
    assert_eq!(*records.0.lock().unwrap(), expected);
    let sched = state.sched.lock().unwrap();
    assert_eq!(sched.per_thread_syscalls.get(&late_peer), Some(&11));
    assert_eq!(sched.per_thread_syscalls.values().sum::<u64>(), 26);
    assert_eq!(
        sched
            .per_thread_timeslice
            .values()
            .map(|stats| stats.count)
            .sum::<u64>(),
        4
    );
    assert_eq!(sched.turn, 0);
}

#[tokio::test]
async fn inherited_terminal_initialization_is_once_only_across_failed_exec_retry() {
    let (mut state, time) = state(&[LEADER]);
    state.cfg.backend.tool_shares_guest_descriptor_table = true;
    let sender = Tid::from_raw(LEADER.as_raw());
    let mm0 = MmId::initial(LEADER);
    // The pre-exec logging flag is not authority to initialize descriptors.
    state
        .past_first_execve
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let first = state
        .receive_rpc(
            sender,
            (
                time.clone(),
                mm0,
                GlobalRequest::MarkPastFirstExecve(LEADER, None, None, None, None),
            ),
        )
        .await;
    let GlobalResponse::MarkPastFirstExecve(first) = first.1 else {
        panic!("first image completion refused")
    };
    assert!(first.initialize_inherited_stdio);
    let mm1 = mm0.for_exec(LEADER);
    for (mm, request, expected) in [
        (
            mm0,
            GlobalRequest::PrepareExec(LEADER, mm0, Default::default()),
            GlobalResponse::PrepareExec(()),
        ),
        (
            mm1,
            GlobalRequest::CancelExec(LEADER),
            GlobalResponse::CancelExec(()),
        ),
        (
            mm0,
            GlobalRequest::PrepareExec(LEADER, mm0, Default::default()),
            GlobalResponse::PrepareExec(()),
        ),
        (
            mm1,
            GlobalRequest::MarkPastFirstExecve(LEADER, None, None, None, None),
            GlobalResponse::MarkPastFirstExecve(Default::default()),
        ),
    ] {
        assert_eq!(
            state
                .receive_rpc(sender, (time.clone(), mm, request))
                .await
                .1,
            expected
        );
    }
    assert!(state.pending_exec_states.lock().unwrap().is_empty());
    assert!(state.post_exec_fd_blocking.lock().unwrap().is_empty());
}

/// Decision D-3: a process that exits without deregistering while an exec is
/// pending leaves no ExecTeardown and no pending exec state behind, so a
/// later PrepareExec under the same number is not refused.
#[tokio::test]
async fn a_death_with_a_pending_exec_leaves_no_exec_teardown() {
    let (state, time) = state(&[LEADER]);
    let mm0 = MmId::initial(LEADER);
    let sender = Tid::from_raw(LEADER.as_raw());
    assert_eq!(
        state
            .receive_rpc(
                sender,
                (
                    time.clone(),
                    mm0,
                    GlobalRequest::PrepareExec(LEADER, mm0, Default::default())
                )
            )
            .await,
        (None, GlobalResponse::PrepareExec(()))
    );
    assert!(
        state
            .sched
            .lock()
            .unwrap()
            .exec_teardown_pending_for_test(LEADER)
    );
    state.complete_physical_process_exit(LEADER.as_raw());
    assert!(
        !state
            .sched
            .lock()
            .unwrap()
            .exec_teardown_pending_for_test(LEADER)
    );
    assert!(
        !state
            .pending_exec_states
            .lock()
            .unwrap()
            .contains_key(&LEADER)
    );
}

/// Decision D-7: every field of an exec handoff's claim is checked against
/// the coordinator's own sources, and each contradiction names itself.
#[test]
fn exec_cut_claim_mismatch_names_every_contradicted_field() {
    use crate::native_exec::ExecCutClaim;
    use crate::tool_global::exec_cut_claim_mismatch;
    let mm0 = MmId::initial(LEADER);
    let new_mm = mm0.for_exec(LEADER);
    let files = detcore_model::fd::FilesId::initial(LEADER);
    let digest = [7_u8; 32];
    let prepared = PendingExecState {
        caller: LEADER,
        process: LEADER,
        mm: mm0,
        fd_blocking: ExecFdState {
            exec_cut_files: Some(files),
            ..Default::default()
        },
    };
    let claim = ExecCutClaim {
        old_mm: mm0,
        old_files: files,
        config_digest: digest,
    };
    let check = |prepared: Option<&PendingExecState>,
                 dtid: DetTid,
                 request_mm: MmId,
                 claim: &ExecCutClaim,
                 own: Option<[u8; 32]>| {
        exec_cut_claim_mismatch(prepared, dtid, request_mm, claim, own)
    };
    assert_eq!(
        check(Some(&prepared), LEADER, new_mm, &claim, Some(digest)),
        None
    );
    assert_eq!(
        check(None, LEADER, new_mm, &claim, Some(digest)),
        Some("no exec of this process was prepared")
    );
    let another = Some("the prepared exec belongs to another thread or process");
    assert_eq!(
        check(Some(&prepared), WORKER, new_mm, &claim, Some(digest)),
        another
    );
    let other_process = PendingExecState {
        process: WORKER,
        ..prepared.clone()
    };
    assert_eq!(
        check(Some(&other_process), LEADER, new_mm, &claim, Some(digest)),
        another
    );
    let memory = Some("its memory incarnation is not the prepared exec's");
    assert_eq!(
        check(Some(&prepared), LEADER, mm0, &claim, Some(digest)),
        memory
    );
    let other_mm = ExecCutClaim {
        old_mm: new_mm,
        ..claim
    };
    assert_eq!(
        check(Some(&prepared), LEADER, new_mm, &other_mm, Some(digest)),
        memory
    );
    let table = Some("its descriptor table is not the prepared exec's");
    let other_files = ExecCutClaim {
        old_files: files.for_exec(LEADER),
        ..claim
    };
    assert_eq!(
        check(Some(&prepared), LEADER, new_mm, &other_files, Some(digest)),
        table
    );
    let unrecorded = PendingExecState {
        fd_blocking: Default::default(),
        ..prepared.clone()
    };
    assert_eq!(
        check(Some(&unrecorded), LEADER, new_mm, &claim, Some(digest)),
        table
    );
    let config = Some("its configuration digest is not the coordinator's");
    assert_eq!(
        check(Some(&prepared), LEADER, new_mm, &claim, Some([8; 32])),
        config
    );
    assert_eq!(check(Some(&prepared), LEADER, new_mm, &claim, None), config);
}
