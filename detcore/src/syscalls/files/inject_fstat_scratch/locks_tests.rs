/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! The passes `Detcore::drain_procfs` takes over `/proc/locks`, where a replay
//! must take each decision from the recording, a pass that follows another may
//! not stand unchecked, a refusal stays with the open file description, and
//! the reason a refusal reports is the one selected (`ScriptedLocksHost` is
//! the host; the capture tests of the parent module drive the same drain).

use super::*;

/// The locks of the guest, then `others` more of another process that the
/// reader still sees (they are not the guest's).
fn with_others(mut guest: Vec<HostLock>, others: u64) -> Vec<HostLock> {
    guest.extend((0..others).map(|inode| HostLock::foreign(7000 + inode)));
    guest
}

/// `host`, whose list loses `count` locks, one after the other from position
/// `at`, just before the read numbered `read`.
fn release_before(
    mut host: ScriptedLocksHost,
    read: usize,
    at: usize,
    count: usize,
) -> ScriptedLocksHost {
    for _ in 0..count {
        host = host.change_before_read(read, HostChange::Remove(at));
    }
    host
}

/// A policy check of a capture that was refused: where the run ends, the
/// refusal is the typed one and nothing is reported to the global state; where
/// it goes on, the read fails with `EOPNOTSUPP` and the refusal is reported
/// once, as a refusal of `read`.
fn assert_refused_as_the_policy_says(outcome: &Outcome, fail_closed: bool) {
    let reported = outcome.host.reported_unsupported.lock().unwrap().clone();
    if fail_closed {
        assert!(
            ends_the_run(&outcome.captured),
            "the read was not refused: {:?}",
            outcome
                .captured
                .as_ref()
                .map(|capture| capture_line_count(capture))
        );
        assert!(reported.is_empty(), "{reported:?}");
    } else {
        assert!(
            matches!(outcome.captured, Err(Error::Errno(Errno::EOPNOTSUPP))),
            "{:?}",
            outcome
                .captured
                .as_ref()
                .map(|capture| capture_line_count(capture))
        );
        assert_eq!(reported, ["read"]);
    }
}

/// A capture of several walks on a descriptor that cannot seek is refused
/// after its first pass. A replay must end the capture where the recording
/// did, whatever the descriptor the replay holds would answer: the rewind is
/// in the recording with its result, and the event after it is left for what
/// the guest does next.
#[tokio::test]
async fn a_replay_ends_a_capture_where_the_recording_refused_the_rewind() {
    let live = capture_locks_as(
        ScriptedLocksHost::new(seen_locks(130)).without_seek(),
        false,
        true,
    )
    .await;
    assert!(ends_the_run(&live.captured), "the live capture was served");
    let mut events = live.host.recorded.clone();
    assert_eq!(
        events.last(),
        Some(&LocksEvent::Rewind(Err(Errno::ESPIPE))),
        "the recording does not hold the refused rewind: {events:?}"
    );
    events.push(LocksEvent::Next);
    // The descriptor the replay holds can seek.
    let replay = capture_locks_as(
        ScriptedLocksHost::new(seen_locks(130)).replaying(events),
        true,
        true,
    )
    .await;
    assert!(
        ends_the_run(&replay.captured),
        "the replay served the capture"
    );
    assert_eq!(
        replay.host.next_event(),
        Some(&LocksEvent::Next),
        "the replay took an event past the refused rewind"
    );
}

/// The other way round: a capture of two passes, with the rewind between them
/// in the recording, replays on a descriptor that cannot seek, from the
/// recording alone, and takes every event of it and no more.
#[tokio::test]
async fn a_replay_takes_the_passes_the_recording_holds_on_a_descriptor_that_cannot_seek() {
    let list = seen_locks(130);
    let live = capture_locks_as(ScriptedLocksHost::new(list.clone()), false, true).await;
    let capture = live.captured.expect("the live capture is served");
    let mut events = live.host.recorded.clone();
    // Two passes of three reads each, and the rewind between them.
    assert_eq!(
        events.len(),
        7,
        "the recording of a capture of two passes: {events:?}"
    );
    assert_eq!(events[3], LocksEvent::Rewind(Ok(())));
    events.push(LocksEvent::Next);
    let replay = capture_locks_as(
        ScriptedLocksHost::new(list)
            .without_seek()
            .replaying(events),
        true,
        true,
    )
    .await;
    assert_eq!(
        replay.captured.expect("the replay serves the capture"),
        capture
    );
    assert_eq!(replay.host.next_event(), Some(&LocksEvent::Next));
}

/// A capture that never settled and was refused is refused again by a replay,
/// after the same eight passes and no more: every pass, and the rewind between
/// two of them, is in the recording, and the replay's decisions are functions
/// of what it holds.
#[tokio::test]
async fn a_replay_ends_an_unsettled_capture_where_the_recording_refused_it() {
    let mut host = ScriptedLocksHost::new(seen_locks(130));
    for pass in 0..10 {
        host = host.change_before_read(
            3 * pass + 1,
            HostChange::Insert(0, HostLock::seen(9100 + pass as u64)),
        );
    }
    let live = capture_locks_as(host, false, true).await;
    assert!(ends_the_run(&live.captured), "the live capture was served");
    let mut events = live.host.recorded.clone();
    // Eight passes of three reads each, and seven rewinds between them.
    assert_eq!(events.len(), 31, "the recording: {} events", events.len());
    events.push(LocksEvent::Next);
    // The replay's host holds a different list: it is never asked.
    let replay = capture_locks_as(
        ScriptedLocksHost::new(seen_locks(3)).replaying(events),
        true,
        true,
    )
    .await;
    assert!(
        ends_the_run(&replay.captured),
        "the replay served the capture"
    );
    assert!(
        refused_with(&replay, &["in 8 passes"]),
        "{:?}",
        replay.refusals
    );
    assert_eq!(replay.host.next_event(), Some(&LocksEvent::Next));
}

/// A list that natively shows a row of the guest's twice has no pass of
/// several reads that stands. After two such passes the host releases the
/// locks of other processes, so that the list fits in one read: that pass shows
/// the same row twice, and a pass that follows another is not taken for one
/// walk's snapshot unchecked. It does not stand, and neither does any other,
/// so the read is refused by name after eight passes.
#[tokio::test]
async fn a_pass_of_one_walk_that_follows_a_repeat_does_not_stand_unchecked() {
    let mut guest = seen_locks(40);
    guest.insert(21, guest[20].clone());
    // Pass 1 is reads 0 to 2, pass 2 reads 3 to 5: pass 2 is the one that
    // shows the repeat. Pass 3 begins at read 6, after the host released the 90
    // locks that follow the guest's 41 rows.
    let host = release_before(ScriptedLocksHost::new(with_others(guest, 90)), 6, 41, 90);
    let outcome = capture_locks_as(host, false, true).await;
    assert!(
        ends_the_run(&outcome.captured),
        "the capture was served with {:?} lines",
        outcome
            .captured
            .as_ref()
            .map(|capture| capture_line_count(capture))
    );
    // Eight passes, so seven rewinds; the passes after the second were of one
    // walk each.
    assert_eq!(
        outcome.host.rewinds,
        7,
        "passes taken: {}",
        outcome.host.rewinds + 1
    );
    // The explanation the refusal gives says what holds of every such capture:
    // it does not say that each of the eight passes took several reads, when the
    // last six each took one.
    assert!(
        refused_with(
            &outcome,
            &["in 8 passes over it, none showed the guest the same rows of its own"]
        ),
        "{:?}",
        outcome.refusals
    );
}

/// The control of the test above: a pass of one walk that follows a pass the
/// host disturbed, and shows no row twice, stands, after the ledger has been
/// asked about it.
#[tokio::test]
async fn a_clean_pass_of_one_walk_that_follows_a_repeat_stands_once_checked() {
    let guest = seen_locks(40);
    // The host takes a lock ahead of the first pass's walk before its second
    // read, which makes that pass print a record again; before the second
    // pass it releases that lock and every lock of other processes, and the
    // pass is one walk.
    let host = ScriptedLocksHost::new(with_others(guest.clone(), 90))
        .change_before_read(1, HostChange::Insert(0, HostLock::seen(9001)))
        .change_before_read(3, HostChange::Remove(0));
    let host = release_before(host, 3, 40, 90);
    let outcome = capture_locks_as(host, false, true).await;
    let rows = captured_lines(&outcome.captured.expect("the capture is served"));
    assert_eq!(rows, printed_lines(&guest));
    assert_eq!(outcome.host.rewinds, 1);
    assert_eq!(
        outcome.host.queries.load(Ordering::SeqCst),
        1,
        "the pass of one walk was not checked"
    );
}

/// A pass the ledger cannot decide because it fails this once is as
/// undecided as one it never decides: the capture is refused with the
/// reason, not served for a question asked again to be answered.
#[tokio::test]
async fn a_ledger_that_fails_once_does_not_get_the_pass_served() {
    let host = ScriptedLocksHost::new(seen_locks(130))
        .change_before_read(4, HostChange::Insert(130, HostLock::foreign(9100)))
        .with_an_undecided_query(0, "the ledger could not be reached");
    let outcome = capture_locks_as(host, false, true).await;
    assert!(
        ends_the_run(&outcome.captured),
        "the capture was served with {:?} lines",
        outcome
            .captured
            .as_ref()
            .map(|capture| capture_line_count(capture))
    );
    assert!(
        refused_with(&outcome, &["the ledger could not be reached", "pass 2"]),
        "{:?}",
        outcome.refusals
    );
    assert_eq!(outcome.host.queries.load(Ordering::SeqCst), 1);
}

/// A pass of several reads whose rows do not parse as lock lines cannot be
/// decided either, and the drain refuses it by name instead of serving bytes
/// that only a later stage would turn away.
#[tokio::test]
async fn a_pass_whose_rows_do_not_parse_is_refused_by_name() {
    let mut list = seen_locks(130);
    list.push(HostLock {
        lines: vec!["this is not a lock".to_owned()],
        visible: true,
    });
    let outcome = capture_locks_as(ScriptedLocksHost::new(list), false, true).await;
    assert!(
        ends_the_run(&outcome.captured),
        "the capture was served with {:?} lines",
        outcome
            .captured
            .as_ref()
            .map(|capture| capture_line_count(capture))
    );
    assert!(
        refused_with(&outcome, &["do not parse", "pass 2"]),
        "{:?}",
        outcome.refusals
    );
}

/// A read that fails in the middle of a pass ends the capture with its own
/// error. Nothing of the passes before it is served, the file is not read
/// again, and nothing is refused by name: the failure is the host's, not a
/// list that never held still.
#[tokio::test]
async fn a_read_that_fails_in_the_middle_of_a_pass_fails_the_capture_with_its_error() {
    // Pass 1 is reads 0 to 2, and read 4 is the second read of pass 2.
    let host = ScriptedLocksHost::new(seen_locks(130)).failing_read(4, Errno::EIO);
    let outcome = capture_locks_as(host, false, true).await;
    assert!(
        matches!(outcome.captured, Err(Error::Errno(Errno::EIO))),
        "the capture ended with {:?}",
        outcome
            .captured
            .as_ref()
            .map(|capture| capture_line_count(capture))
    );
    assert_eq!(outcome.host.reads, 5);
    assert_eq!(outcome.host.rewinds, 1);
    assert!(outcome.refusals.is_empty(), "{:?}", outcome.refusals);
}

/// A refusal belongs to the open file description. Where the capture could not
/// be rewound, the descriptor is left at the end of the file, and a read that
/// came next would capture nothing and be taken for an empty file. It is
/// refused again, by the same reason, without reading, whichever descriptor of
/// the description the guest reads through.
#[tokio::test]
async fn a_read_after_a_refusal_to_rewind_is_refused_again() {
    let (_, mut guest) = ScriptedGuest::new(true, false);
    guest.locks_host = Some(ScriptedLocksHost::new(seen_locks(130)).without_seek());
    guest.config.panic_on_unsupported_syscalls = false;
    guest.config.exit_on_unsupported_syscall = false;
    let tool = <Detcore as Tool>::new(Pid::from_raw(1), &guest.config);
    let fd = 9;
    guest
        .thread
        .add_fd(fd, OFlag::O_RDONLY, FdType::Regular, None)
        .unwrap();
    guest
        .thread
        .with_detfd(fd, |detfd| {
            let file = ProcfsFile::from_path(Path::new("/proc/locks")).unwrap();
            detfd.set_procfs(file)
        })
        .unwrap();
    let alias = 10;
    guest.thread.dup_fd(fd, alias, OFlag::empty()).unwrap();
    let mut output = [0_u8; 512];
    let buffer = AddrMut::<u8>::from_raw(output.as_mut_ptr() as usize);
    for (label, number) in [
        ("the first read", fd),
        ("the second read", fd),
        ("a read through an alias", alias),
    ] {
        let call = syscalls::Read::new()
            .with_fd(number)
            .with_buf(buffer)
            .with_len(output.len());
        let result = tool.snapshot_procfs(&mut guest, call).await;
        assert!(
            matches!(result, Err(Error::Errno(Errno::EOPNOTSUPP))),
            "{label}: {:?}",
            result.as_ref().map(|capture| capture_line_count(capture))
        );
    }
    let host = guest.locks_host.take().unwrap();
    // Only the first read read the file: its one pass, three reads.
    assert_eq!(host.reads, 3);
}

/// The reason a capture that never settles is refused with is the one
/// selected: it names the file and the eight passes, as the log says, and the
/// policy decides what the guest sees.
#[tokio::test]
async fn the_refusal_of_a_capture_that_never_settles_is_reported_as_selected() {
    for fail_closed in [true, false] {
        let mut host = ScriptedLocksHost::new(seen_locks(130));
        for pass in 0..10 {
            host = host.change_before_read(
                3 * pass + 1,
                HostChange::Insert(0, HostLock::seen(9100 + pass as u64)),
            );
        }
        let outcome = capture_locks_as(host, false, fail_closed).await;
        assert!(
            refused_with(&outcome, &["in 8 passes"]),
            "fail closed {fail_closed}: {:?}",
            outcome.refusals
        );
        assert_refused_as_the_policy_says(&outcome, fail_closed);
    }
}

/// The reason a capture that cannot rewind is refused with names the file
/// and the pass after which it could not read the file again.
#[tokio::test]
async fn the_refusal_of_a_capture_that_cannot_rewind_names_the_pass_and_is_reported_as_selected() {
    for fail_closed in [true, false] {
        let host = ScriptedLocksHost::new(seen_locks(130)).without_seek();
        let outcome = capture_locks_as(host, false, fail_closed).await;
        assert!(
            refused_with(&outcome, &["cannot seek back to offset 0", "after pass 1"]),
            "fail closed {fail_closed}: {:?}",
            outcome.refusals
        );
        assert_refused_as_the_policy_says(&outcome, fail_closed);
    }
}

/// A row a pass lacks leaves no signature (`locks_pass_standing` names it as
/// what the check cannot see): a host that releases a lock ahead of the walk's
/// stop position before the second read of each of two passes, and takes it
/// back between them, makes both passes skip the same record, and the two
/// agree. The capture stands without that record, and the test keeps it that
/// way for anyone who changes the rule: the record is lacking where the host
/// did it twice.
#[tokio::test]
async fn two_passes_that_skip_the_same_row_agree_on_a_list_that_lacks_it() {
    let list = seen_locks(130);
    let released = list[0].clone();
    let host = ScriptedLocksHost::new(list.clone())
        .change_before_read(1, HostChange::Remove(0))
        .change_before_read(3, HostChange::Insert(0, released))
        .change_before_read(4, HostChange::Remove(0));
    let (captured, host) = capture_locks(host).await;
    let rows = captured_lines(&captured.expect("the capture is served"));
    let held = printed_lines(&list);
    assert_eq!(
        rows.len(),
        held.len() - 1,
        "{}",
        how_it_differs(&rows, &held)
    );
    let mut distinct = rows.clone();
    distinct.sort();
    distinct.dedup();
    assert_eq!(distinct.len(), rows.len(), "a row is shown twice");
    assert_eq!(host.rewinds, 1, "passes taken: {}", host.rewinds + 1);
}

/// The first pass of a capture needs no pass before it when it is one walk,
/// and a row that the guest's list natively shows twice is then shown twice:
/// there is no restart in one walk to have printed it again.
#[tokio::test]
async fn a_first_pass_of_one_walk_stands_with_a_row_the_list_natively_shows_twice() {
    let mut list = seen_locks(40);
    list.insert(21, list[20].clone());
    let (captured, host) = capture_locks(ScriptedLocksHost::new(list.clone())).await;
    let rows = captured_lines(&captured.expect("the capture is served"));
    assert_eq!(rows, printed_lines(&list));
    assert_eq!((host.reads, host.rewinds), (2, 0));
    assert_eq!(host.queries.load(Ordering::SeqCst), 0);
}
