/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * Licensed under the BSD-style license in the root LICENSE file.
 */

//! Complete INFO records of one local operation, scoped to its future's polls.
//!
//! The CLI's existing bounded record formatter owns formatting, fields and
//! span snapshots. The controller owns operation identities, causal edges and
//! canonical publication. This module does neither formatting nor scheduling.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::future::Future;
use std::io;
use std::pin::pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;

static INSTALLED: OnceLock<()> = OnceLock::new();
type Emitter = Arc<dyn Fn(&[u8]) -> io::Result<()> + Send + Sync>;
static EMITTER: OnceLock<Emitter> = OnceLock::new();
const MAX_OPERATION_BYTES: usize = 16 * 1024 * 1024;

thread_local! {
    // Set only during one poll or a synchronous controller emission. No
    // thread-local guard remains installed when a future returns Pending.
    static CURRENT: RefCell<Option<PendingInfo>> = const { RefCell::new(None) };
}

#[derive(Debug, Default)]
struct Records {
    bytes: usize,
    records: Vec<Vec<u8>>,
    sealed: bool,
    failed: Option<&'static str>,
}

/// A controller-retained operation owns this collection through completion.
/// Cloning a scope cannot publish or retire that operation's native custody.
#[derive(Debug, Clone)]
pub struct PendingInfo(Arc<Mutex<Records>>);

struct Restore(Option<PendingInfo>);

impl Drop for Restore {
    fn drop(&mut self) {
        let previous = self.0.take();
        CURRENT.with(|current| *current.borrow_mut() = previous);
    }
}

fn error(reason: &'static str) -> io::Error {
    io::Error::other(reason)
}

/// Called by the explicit owned-file logger only after it has installed the
/// complete-record INFO sink. Other loggers never select this protocol.
pub fn installed() -> io::Result<()> {
    INSTALLED
        .set(())
        .map_err(|_| error("parallel-info-capture-installed-twice"))
}

/// Unit-model setup only; production still requires the actual capture logger.
#[cfg(test)]
pub(crate) fn install_capture_for_tests() {
    INSTALLED.get_or_init(|| ());
}

/// Install the selected logger's exact-byte sink. One run owns one sink; a
/// second installation must never redirect already retained records.
pub fn install_emitter(emitter: Emitter) -> io::Result<()> {
    EMITTER
        .set(emitter)
        .map_err(|_| error("parallel-info-emitter-installed-twice"))
}

/// Publish complete canonical records without re-entering capture or rebuilding
/// tracing events against span fields that may since have changed.
pub fn emit_committed(records: &[Vec<u8>]) -> io::Result<()> {
    // A completed operation with no enabled INFO records has nothing to send.
    if records.is_empty() {
        return Ok(());
    }
    let emitter = EMITTER
        .get()
        .ok_or_else(|| error("parallel-info-emitter-not-installed"))?;
    for record in records {
        emitter(record)?;
    }
    Ok(())
}

/// Check the installed owned-file logger even when the journal has no records.
/// Called only after all INFO producers are quiescent. An empty emitter request
/// checks its sticky formatter/writer status and flushes; it emits no record.
/// Unlike `emit_committed(&[])`, this requires the real installed runtime sink.
pub fn check_sink() -> io::Result<()> {
    EMITTER
        .get()
        .ok_or_else(|| error("parallel-info-emitter-not-installed"))?(b"")
}

impl PendingInfo {
    /// Start one bounded operation collection after the real capture logger
    /// has installed its sink. Construction never certifies native completion.
    pub fn new() -> io::Result<Self> {
        if INSTALLED.get().is_none() {
            return Err(error("parallel-info-capture-not-installed"));
        }
        Ok(Self(Arc::new(Mutex::new(Records::default()))))
    }

    /// Scope a synchronous operation such as emitting checked own checkpoints.
    /// Formatting occurs before the collection lock is taken.
    pub fn during<T>(&self, operation: impl FnOnce() -> T) -> T {
        let previous = CURRENT.with(|current| current.borrow_mut().replace(self.clone()));
        let _restore = Restore(previous);
        operation()
    }

    /// Scope each poll, including Ready/error/unwind, independently. A different
    /// guest polled on this executor thread cannot inherit this operation.
    pub async fn scope<F: Future>(&self, future: F) -> F::Output {
        let mut future = pin!(future);
        std::future::poll_fn(|cx| self.during(|| future.as_mut().poll(cx))).await
    }

    fn append(&self, bytes: &[u8]) -> io::Result<()> {
        let mut state = self.0.lock().map_err(|_| error("parallel-info-poisoned"))?;
        if let Some(reason) = state.failed {
            return Err(error(reason));
        }
        let reason = if state.sealed {
            Some("parallel-info-after-seal")
        } else if state
            .bytes
            .checked_add(bytes.len())
            .is_none_or(|n| n > MAX_OPERATION_BYTES)
        {
            Some("parallel-info-operation-capacity-exhausted")
        } else {
            None
        };
        if let Some(reason) = reason {
            state.failed = Some(reason);
            return Err(error(reason));
        }
        // Reserve before modifying the collection. A failed allocation is a
        // named whole-run refusal, never partial retention or a dropped line.
        let mut owned = Vec::new();
        if owned.try_reserve_exact(bytes.len()).is_err() || state.records.try_reserve(1).is_err() {
            let reason = "parallel-info-allocation-failed";
            state.failed = Some(reason);
            return Err(error(reason));
        }
        owned.extend_from_slice(bytes);
        state.bytes += bytes.len();
        state.records.push(owned);
        Ok(())
    }

    /// Seal only after the real operation completion. The controller retains
    /// these complete bytes until its authenticated canonical cut. Reusing a
    /// scope after sealing permanently fails the collection.
    pub fn seal(&self) -> io::Result<Vec<Vec<u8>>> {
        let mut state = self.0.lock().map_err(|_| error("parallel-info-poisoned"))?;
        if let Some(reason) = state.failed {
            return Err(error(reason));
        }
        if state.sealed {
            return Err(error("parallel-info-already-sealed"));
        }
        state.sealed = true;
        Ok(std::mem::take(&mut state.records))
    }

    /// Recheck before publication as well: a stale producer cannot append after
    /// the seal and leave a previously extracted prefix looking complete.
    pub fn check_sealed(&self) -> io::Result<()> {
        let state = self.0.lock().map_err(|_| error("parallel-info-poisoned"))?;
        if let Some(reason) = state.failed {
            Err(error(reason))
        } else if !state.sealed {
            Err(error("parallel-info-not-sealed"))
        } else {
            Ok(())
        }
    }
}

/// Called with one complete enabled INFO record by the existing formatter.
/// false means there is no local operation: the caller writes the same bytes
/// to its ordinary synchronous sink. Errors must fail the run, never fall back
/// to emitting a record that would escape its canonical operation order.
pub fn retain_info(bytes: &[u8]) -> io::Result<bool> {
    let owner = CURRENT.with(|current| current.borrow().clone());
    match owner {
        Some(owner) => owner.append(bytes).map(|()| true),
        None => Ok(false),
    }
}

/// Canonical order of operation groups: exact own entry time, deterministic
/// thread identity, and that owner's strictly increasing log-group sequence.
pub(crate) type InfoKey = (u64, i32, u64);

const MAX_JOURNAL_BYTES: usize = 64 * 1024 * 1024;
// Positive charges also bound pending/empty groups and retained owner history.
// This is buffer admission accounting, not an allocator/RSS measurement.
const JOURNAL_GROUP_CHARGE: usize = 256;
const JOURNAL_OWNER_CHARGE: usize = 128;

#[derive(Debug)]
enum JournalGroup {
    Pending,
    Complete {
        records: Vec<Vec<u8>>,
        charge: usize,
    },
}

/// Bounded complete-operation-group INFO ordering for the initial prototype.
///
/// LIMITATION: this is not a per-line streaming normalizer. It preserves every
/// byte and the order inside each group; it cannot interleave individual lines
/// from distinct operations. The controller must prove that grouping is valid
/// and supply each publication cut only after all native work is quiescent.
/// This journal neither derives a cut nor certifies a causal dependency graph.
///
/// The 64 MiB admission budget charges retained Vec capacities plus fixed group
/// and owner-history costs. Allocator overhead is not an RSS guarantee. A named
/// failure is sticky: a partially published prefix can never become success on
/// a later flush. On sink failure the failed group and its suffix remain
/// retained for diagnosis; a capacity refusal never accepts the oversized input.
#[derive(Debug)]
pub(crate) struct CanonicalJournal {
    groups: BTreeMap<InfoKey, JournalGroup>,
    owners: BTreeMap<i32, (u64, u64)>,
    used: usize,
    limit: usize,
    cut: Option<InfoKey>,
    finished: bool,
    publishing: bool,
    failure: Option<String>,
}

impl Default for CanonicalJournal {
    fn default() -> Self {
        Self {
            groups: BTreeMap::new(),
            owners: BTreeMap::new(),
            used: 0,
            limit: MAX_JOURNAL_BYTES,
            cut: None,
            finished: false,
            publishing: false,
            failure: None,
        }
    }
}

impl CanonicalJournal {
    fn live(&self) -> Result<(), String> {
        if let Some(reason) = &self.failure {
            Err(reason.clone())
        } else if self.publishing {
            Err("parallel-info-journal-publication-unwound".to_owned())
        } else if self.finished {
            Err("parallel-info-journal-already-finished".to_owned())
        } else {
            Ok(())
        }
    }

    fn refuse<T>(&mut self, reason: impl Into<String>) -> Result<T, String> {
        let reason = self.failure.get_or_insert_with(|| reason.into());
        Err(reason.clone())
    }

    fn charge(&mut self, amount: usize) -> Result<(), String> {
        let Some(next) = self
            .used
            .checked_add(amount)
            .filter(|next| *next <= self.limit)
        else {
            return self.refuse("parallel-info-journal-capacity-exhausted");
        };
        self.used = next;
        Ok(())
    }

    pub(crate) fn reserve(&mut self, key: InfoKey) -> Result<(), String> {
        self.live()?;
        if self.groups.contains_key(&key) || self.owners.get(&key.1) == Some(&(key.0, key.2)) {
            return self.refuse("parallel-info-journal-duplicate-key");
        }
        if self.cut.is_some_and(|cut| key < cut) {
            return self.refuse("parallel-info-journal-key-before-published-cut");
        }
        if self
            .owners
            .get(&key.1)
            .is_some_and(|&(clock, sequence)| key.0 < clock || key.2 <= sequence)
        {
            return self.refuse("parallel-info-journal-owner-order-regressed");
        }
        let owner_charge = if self.owners.contains_key(&key.1) {
            0
        } else {
            JOURNAL_OWNER_CHARGE
        };
        self.charge(JOURNAL_GROUP_CHARGE + owner_charge)?;
        self.groups.insert(key, JournalGroup::Pending);
        self.owners.insert(key.1, (key.0, key.2));
        Ok(())
    }

    pub(crate) fn complete(&mut self, key: InfoKey, records: Vec<Vec<u8>>) -> Result<(), String> {
        self.live()?;
        match self.groups.get(&key) {
            Some(JournalGroup::Pending) => {}
            Some(JournalGroup::Complete { .. }) => {
                return self.refuse("parallel-info-journal-completed-twice");
            }
            None => return self.refuse("parallel-info-journal-unreserved-completion"),
        }
        // Count capacity rather than length: unused backing storage and empty
        // record headers cannot bypass the finite admission budget.
        let charge = records
            .capacity()
            .checked_mul(std::mem::size_of::<Vec<u8>>())
            .and_then(|headers| {
                records
                    .iter()
                    .try_fold(headers, |n, record| n.checked_add(record.capacity()))
            });
        let Some(charge) = charge else {
            return self.refuse("parallel-info-journal-capacity-exhausted");
        };
        self.charge(charge)?;
        self.groups
            .insert(key, JournalGroup::Complete { records, charge });
        Ok(())
    }

    pub(crate) fn completed(&mut self, key: InfoKey, records: Vec<Vec<u8>>) -> Result<(), String> {
        self.reserve(key)?;
        self.complete(key, records)
    }

    /// Publish only completed groups strictly below the authenticated cut.
    /// Any pending group in that prefix refuses before writing even one byte.
    pub(crate) fn flush_before(&mut self, cut: InfoKey) -> Result<(), String> {
        self.flush_with(Some(cut), |records| {
            emit_committed(records).map_err(|e| e.to_string())
        })
    }

    /// Seal after authenticated scheduler termination. All operation groups
    /// must already have been published at ordered effect cuts. Shutdown is
    /// not a new cut and cannot append leftover records after terminal INFO.
    pub(crate) fn seal_empty(&mut self) -> Result<(), String> {
        if let Some(reason) = &self.failure {
            return Err(reason.clone());
        }
        if self.publishing {
            return self.refuse("parallel-info-journal-publication-unwound");
        }
        if !self.groups.is_empty() {
            return self.refuse("parallel-info-journal-unpublished-at-exit");
        }
        self.finished = true;
        Ok(())
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.groups.is_empty()
    }

    fn flush_with(
        &mut self,
        cut: Option<InfoKey>,
        mut emit: impl FnMut(&[Vec<u8>]) -> Result<(), String>,
    ) -> Result<(), String> {
        self.live()?;
        if let (Some(previous), Some(next)) = (self.cut, cut)
            && next < previous
        {
            return self.refuse("parallel-info-journal-cut-regressed");
        }
        let in_prefix = |key: &InfoKey| cut.is_none_or(|cut| *key < cut);
        if self
            .groups
            .iter()
            .take_while(|(key, _)| in_prefix(key))
            .any(|(_, group)| matches!(group, JournalGroup::Pending))
        {
            return self.refuse("parallel-info-journal-pending-before-cut");
        }
        while let Some((&key, group)) = self.groups.first_key_value() {
            if !in_prefix(&key) {
                break;
            }
            let JournalGroup::Complete { records, charge } = group else {
                // The full prefix was checked without releasing custody.
                return self.refuse("parallel-info-journal-prefix-became-pending");
            };
            // If the sink unwinds, this flag remains set and forbids retrying
            // an unknown partial write even if a caller catches the panic.
            self.publishing = true;
            let result = emit(records);
            self.publishing = false;
            if let Err(error) = result {
                // The sink may have written a partial group. Never retry it,
                // remove its retained bytes, or report a subsequent success.
                return self.refuse(format!("parallel-info-journal-publication-failed: {error}"));
            }
            let charge = *charge;
            self.groups.remove(&key);
            self.used -= JOURNAL_GROUP_CHARGE + charge;
        }
        match cut {
            Some(cut) => self.cut = Some(cut),
            None => self.finished = true,
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::task::Context;
    use std::task::Poll;
    use std::task::Waker;

    use super::*;

    fn batch() -> PendingInfo {
        INSTALLED.get_or_init(|| ());
        PendingInfo::new().unwrap()
    }

    fn two_polls(first: &'static [u8], second: &'static [u8]) -> impl Future<Output = ()> {
        let mut first_poll = true;
        std::future::poll_fn(move |cx| {
            if std::mem::replace(&mut first_poll, false) {
                assert!(retain_info(first).unwrap());
                cx.waker().wake_by_ref();
                Poll::Pending
            } else {
                assert!(retain_info(second).unwrap());
                Poll::Ready(())
            }
        })
    }

    #[test]
    fn interleaved_future_polls_keep_complete_records_with_their_owner() {
        let a = batch();
        let b = batch();
        let mut first = pin!(a.scope(two_polls(b" INFO A first\n", b" INFO A second\n")));
        let mut second = pin!(b.scope(two_polls(b" INFO B first\n", b" INFO B second\n")));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(first.as_mut().poll(&mut cx).is_pending());
        assert!(!retain_info(b" INFO ordinary between polls\n").unwrap());
        assert!(second.as_mut().poll(&mut cx).is_pending());
        assert!(!retain_info(b" INFO ordinary again\n").unwrap());
        assert!(second.as_mut().poll(&mut cx).is_ready());
        assert!(first.as_mut().poll(&mut cx).is_ready());
        assert_eq!(
            a.seal().unwrap(),
            [b" INFO A first\n".to_vec(), b" INFO A second\n".to_vec()]
        );
        assert_eq!(
            b.seal().unwrap(),
            [b" INFO B first\n".to_vec(), b" INFO B second\n".to_vec()]
        );
        a.check_sealed().unwrap();
        b.check_sealed().unwrap();
    }

    #[test]
    fn unwind_restores_outer_scope_and_then_no_scope() {
        let a = batch();
        let b = batch();
        a.during(|| {
            assert!(retain_info(b"outer before\n").unwrap());
            let panic = std::panic::catch_unwind(|| {
                b.during(|| {
                    assert!(retain_info(b"inner before panic\n").unwrap());
                    panic!("deliberate formatter callback panic");
                })
            });
            assert!(panic.is_err());
            assert!(retain_info(b"outer after\n").unwrap());
        });
        assert!(!retain_info(b"ordinary after unwind\n").unwrap());
        assert_eq!(
            a.seal().unwrap(),
            [b"outer before\n".to_vec(), b"outer after\n".to_vec()]
        );
        assert_eq!(b.seal().unwrap(), [b"inner before panic\n".to_vec()]);
    }

    #[test]
    fn late_record_invalidates_a_previously_sealed_prefix() {
        let a = batch();
        a.during(|| assert!(retain_info(b"complete first record\n").unwrap()));
        let prefix = a.seal().unwrap();
        a.check_sealed().unwrap();
        let error = a.during(|| retain_info(b"too late\n")).unwrap_err();
        assert_eq!(error.to_string(), "parallel-info-after-seal");
        assert_eq!(prefix, [b"complete first record\n".to_vec()]);
        assert_eq!(
            a.check_sealed().unwrap_err().to_string(),
            "parallel-info-after-seal"
        );
    }

    #[test]
    fn capacity_failure_never_returns_an_accepted_partial_batch() {
        let a = batch();
        let exact = vec![b'x'; MAX_OPERATION_BYTES];
        a.during(|| assert!(retain_info(&exact).unwrap()));
        let error = a.during(|| retain_info(b"over capacity")).unwrap_err();
        assert_eq!(
            error.to_string(),
            "parallel-info-operation-capacity-exhausted"
        );
        assert_eq!(
            a.seal().unwrap_err().to_string(),
            "parallel-info-operation-capacity-exhausted"
        );
    }
}

#[cfg(test)]
mod journal_tests {
    use super::*;

    fn records(bytes: &[u8]) -> Vec<Vec<u8>> {
        vec![bytes.to_vec()]
    }

    #[test]
    fn terminal_seal_refuses_pending_and_complete_unpublished_groups() {
        for complete in [false, true] {
            let mut journal = CanonicalJournal::default();
            let key = (10, 3, 1);
            journal.reserve(key).unwrap();
            if complete {
                journal
                    .complete(key, records(b"must not be lost\n"))
                    .unwrap();
            }
            assert_eq!(
                journal.seal_empty().unwrap_err(),
                "parallel-info-journal-unpublished-at-exit"
            );
            assert_eq!(journal.groups.len(), 1, "refusal retains the group");
            assert_eq!(
                journal
                    .flush_with(None, |_| panic!("terminal refusal must be sticky"))
                    .unwrap_err(),
                "parallel-info-journal-unpublished-at-exit"
            );
        }
    }

    #[test]
    fn terminal_seal_requires_health_even_when_empty_and_never_emits() {
        let mut failed = CanonicalJournal {
            limit: 0,
            ..Default::default()
        };
        assert_eq!(
            failed.reserve((10, 3, 1)).unwrap_err(),
            "parallel-info-journal-capacity-exhausted"
        );
        assert!(failed.is_empty());
        assert_eq!(
            failed.seal_empty().unwrap_err(),
            "parallel-info-journal-capacity-exhausted"
        );

        let mut healthy = CanonicalJournal::default();
        healthy.completed((10, 3, 1), records(b"exact\n")).unwrap();
        let mut bytes = Vec::new();
        healthy
            .flush_with(Some((11, 3, 2)), |group| {
                bytes.extend(group.iter().flatten().copied());
                Ok(())
            })
            .unwrap();
        assert_eq!(bytes, b"exact\n");
        healthy.seal_empty().unwrap();
        healthy.seal_empty().unwrap();
        assert_eq!(
            healthy.reserve((11, 3, 2)).unwrap_err(),
            "parallel-info-journal-already-finished"
        );
    }

    #[test]
    fn completion_order_does_not_choose_published_bytes() {
        let a = (10, 3, 1);
        let b = (10, 5, 1);
        let c = (20, 3, 2);
        for completion in [[c, b, a], [b, a, c], [a, c, b]] {
            let mut journal = CanonicalJournal::default();
            // Reservation may interleave owners in either physical order.
            for key in [b, a, c] {
                journal.reserve(key).unwrap();
            }
            for key in completion {
                let bytes: &[u8] = match key {
                    key if key == a => b" INFO A first\nA continuation\0\n",
                    key if key == b => b" INFO B\n",
                    _ => b" INFO C\n",
                };
                journal.complete(key, records(bytes)).unwrap();
            }
            let mut actual = Vec::new();
            journal
                .flush_with(Some(c), |group| {
                    actual.extend(group.iter().flatten().copied());
                    Ok(())
                })
                .unwrap();
            assert_eq!(actual, b" INFO A first\nA continuation\0\n INFO B\n");
            assert!(!journal.is_empty());
            journal
                .flush_with(None, |group| {
                    actual.extend(group.iter().flatten().copied());
                    Ok(())
                })
                .unwrap();
            assert_eq!(
                actual,
                b" INFO A first\nA continuation\0\n INFO B\n INFO C\n"
            );
            assert!(journal.is_empty());
            assert_eq!(
                journal.reserve((30, 3, 3)).unwrap_err(),
                "parallel-info-journal-already-finished"
            );
        }
    }

    #[test]
    fn pending_prefix_refuses_before_any_complete_prefix_is_written() {
        let mut journal = CanonicalJournal::default();
        journal.completed((10, 3, 1), records(b"A\n")).unwrap();
        journal.reserve((20, 5, 1)).unwrap();
        assert_eq!(
            journal
                .flush_with(Some((30, 3, 2)), |_| panic!("no partial prefix"))
                .unwrap_err(),
            "parallel-info-journal-pending-before-cut"
        );
        assert_eq!(journal.groups.len(), 2);
        assert_eq!(
            journal.seal_empty().unwrap_err(),
            "parallel-info-journal-pending-before-cut"
        );
        let mut unfinished = CanonicalJournal::default();
        unfinished.reserve((10, 3, 1)).unwrap();
        assert_eq!(
            unfinished
                .flush_with(None, |_| panic!("finish requires completion"))
                .unwrap_err(),
            "parallel-info-journal-pending-before-cut"
        );
    }

    #[test]
    fn pending_higher_group_survives_a_strictly_lower_cut() {
        let mut journal = CanonicalJournal::default();
        let high = (20, 5, 1);
        journal.reserve(high).unwrap();
        journal.completed((10, 3, 1), records(b"A\n")).unwrap();
        let mut actual = Vec::new();
        journal
            .flush_with(Some(high), |group| {
                actual.extend(group.iter().flatten().copied());
                Ok(())
            })
            .unwrap();
        assert_eq!(actual, b"A\n");
        assert!(matches!(journal.groups[&high], JournalGroup::Pending));
        journal.complete(high, records(b"B\n")).unwrap();
        journal
            .flush_with(None, |group| {
                actual.extend(group.iter().flatten().copied());
                Ok(())
            })
            .unwrap();
        assert_eq!(actual, b"A\nB\n");
    }

    #[test]
    fn duplicates_and_owner_or_cut_regressions_refuse() {
        for (next, reason) in [
            ((10, 3, 2), "parallel-info-journal-duplicate-key"),
            ((9, 3, 3), "parallel-info-journal-owner-order-regressed"),
            ((11, 3, 1), "parallel-info-journal-owner-order-regressed"),
            ((11, 3, 2), "parallel-info-journal-owner-order-regressed"),
        ] {
            let mut journal = CanonicalJournal::default();
            journal.reserve((10, 3, 2)).unwrap();
            assert_eq!(journal.reserve(next).unwrap_err(), reason);
        }
        let mut journal = CanonicalJournal::default();
        journal.completed((10, 3, 1), records(b"A\n")).unwrap();
        assert_eq!(
            journal
                .complete((10, 3, 1), records(b"again\n"))
                .unwrap_err(),
            "parallel-info-journal-completed-twice"
        );
        let mut journal = CanonicalJournal::default();
        assert_eq!(
            journal
                .complete((10, 3, 1), records(b"unreserved\n"))
                .unwrap_err(),
            "parallel-info-journal-unreserved-completion"
        );
        for stale_reservation in [false, true] {
            let mut journal = CanonicalJournal::default();
            journal
                .flush_with(Some((20, 3, 1)), |_| unreachable!())
                .unwrap();
            let error = if stale_reservation {
                journal.reserve((19, 7, 1)).unwrap_err()
            } else {
                journal
                    .flush_with(Some((19, 7, 1)), |_| unreachable!())
                    .unwrap_err()
            };
            assert_eq!(
                error,
                if stale_reservation {
                    "parallel-info-journal-key-before-published-cut"
                } else {
                    "parallel-info-journal-cut-regressed"
                }
            );
        }
    }

    #[test]
    fn capacity_is_finite_and_failed_completion_accepts_no_records() {
        assert_eq!(CanonicalJournal::default().limit, 64 * 1024 * 1024);
        let mut bytes = Vec::with_capacity(32);
        bytes.push(b'x'); // Spare capacity is retained storage too.
        let records = vec![bytes];
        let record_charge =
            records.capacity() * std::mem::size_of::<Vec<u8>>() + records[0].capacity();
        let initial = JOURNAL_GROUP_CHARGE + JOURNAL_OWNER_CHARGE;
        let mut journal = CanonicalJournal {
            limit: initial + record_charge - 1,
            ..Default::default()
        };
        let key = (10, 3, 1);
        journal.reserve(key).unwrap();
        assert_eq!(
            journal.complete(key, records).unwrap_err(),
            "parallel-info-journal-capacity-exhausted"
        );
        assert_eq!(journal.used, initial);
        assert!(matches!(journal.groups[&key], JournalGroup::Pending));
        assert_eq!(
            journal
                .flush_with(None, |_| panic!("capacity failure must not publish"))
                .unwrap_err(),
            "parallel-info-journal-capacity-exhausted"
        );

        let mut journal = CanonicalJournal {
            limit: 2 * JOURNAL_GROUP_CHARGE + JOURNAL_OWNER_CHARGE,
            ..Default::default()
        };
        journal.completed((10, 3, 1), Vec::new()).unwrap();
        journal.completed((11, 3, 2), Vec::new()).unwrap();
        assert_eq!(
            journal.reserve((12, 3, 3)).unwrap_err(),
            "parallel-info-journal-capacity-exhausted"
        );
        assert_eq!(journal.groups.len(), 2);

        let exact = vec![vec![b'x'; 32]];
        let exact_charge = exact.capacity() * std::mem::size_of::<Vec<u8>>() + exact[0].capacity();
        let mut journal = CanonicalJournal {
            limit: initial + exact_charge,
            ..Default::default()
        };
        journal.completed((10, 3, 1), exact).unwrap();
        assert_eq!(journal.used, journal.limit);
        journal.flush_with(Some((11, 3, 2)), |_| Ok(())).unwrap();
        assert_eq!(journal.used, JOURNAL_OWNER_CHARGE);
        // Successful publication releases group storage, not anti-reuse history.
        journal.completed((11, 3, 2), vec![vec![b'x'; 32]]).unwrap();
        assert_eq!(journal.used, journal.limit);
    }

    #[test]
    fn sink_partial_failure_keeps_failed_group_and_never_retries() {
        let mut journal = CanonicalJournal::default();
        journal
            .completed((10, 3, 1), records(b"complete-prefix\n"))
            .unwrap();
        journal
            .completed(
                (20, 5, 1),
                vec![b"partial-group\n".to_vec(), b"unwritten\n".to_vec()],
            )
            .unwrap();
        journal.completed((30, 3, 2), records(b"suffix\n")).unwrap();
        let mut written = Vec::new();
        let error = journal
            .flush_with(None, |group| {
                written.extend_from_slice(&group[0]);
                if group.len() == 2 {
                    Err("deliberate sink failure after its first record".to_owned())
                } else {
                    Ok(())
                }
            })
            .unwrap_err();
        assert_eq!(written, b"complete-prefix\npartial-group\n");
        assert!(error.starts_with("parallel-info-journal-publication-failed:"));
        assert!(!journal.groups.contains_key(&(10, 3, 1)));
        match &journal.groups[&(20, 5, 1)] {
            JournalGroup::Complete { records, .. } => assert_eq!(
                records,
                &[b"partial-group\n".to_vec(), b"unwritten\n".to_vec()]
            ),
            JournalGroup::Pending => panic!("failed completed bytes must stay retained"),
        }
        assert!(journal.groups.contains_key(&(30, 3, 2)));
        assert_eq!(
            journal
                .flush_with(None, |_| panic!("must not retry a partial group"))
                .unwrap_err(),
            error
        );
        assert!(!journal.is_empty());
    }

    #[test]
    fn caught_sink_unwind_cannot_retry_an_unknown_prefix() {
        let mut journal = CanonicalJournal::default();
        journal
            .completed((10, 3, 1), records(b"partial\n"))
            .unwrap();
        let mut written = Vec::new();
        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = journal.flush_with(None, |group| {
                written.extend_from_slice(&group[0]);
                panic!("deliberate sink unwind after writing");
            });
        }));
        assert!(panic.is_err());
        assert_eq!(written, b"partial\n");
        assert_eq!(
            journal
                .flush_with(None, |_| panic!("must not retry"))
                .unwrap_err(),
            "parallel-info-journal-publication-unwound"
        );
        assert!(!journal.is_empty());
    }
}
