/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! The stop anchors of one recorded run, and target resolution over them.
//!
//! An [`AnchorTable`] lists a recording's stop anchors in stream order. Each
//! anchor carries its witness record, its grant mark and its committed virtual
//! time. A target resolves against the table to the first stopped state that
//! satisfies it. A target that no anchor satisfies is refused by name, never
//! served by a nearby state. The table also says which marks the recording
//! carries, and a target that needs a mark the recording lacks is refused as a
//! missing capability.

use std::cmp::Ordering;

use super::Record;
use super::position::Anchor;
use super::position::Capability;
use super::position::Position;
use super::position::PositionRefusal;
use super::position::Target;
use crate::time::LogicalTime;

/// One stop anchor of a recording.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AnchorEntry {
    /// The anchor record's stored index in the complete stream.
    pub index: u64,
    /// The anchor record, as stored.
    pub witness: Record,
    /// The anchor's grant mark: the number of the last COMMIT turn in its
    /// stopped state, or `None` before the first commit.
    pub granted: Option<u64>,
    /// Committed virtual time in the anchor's stopped state, when the recording
    /// carries it.
    pub committed_time: Option<LogicalTime>,
}

/// A recording's stop anchors in stream order, with the marks it carries.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AnchorTable {
    entries: Vec<AnchorEntry>,
    stream_len: u64,
    grant_marks: bool,
    committed_times: bool,
}

impl AnchorTable {
    /// Build a table, refusing one that no recording could produce:
    /// - anchor indices strictly increase and lie inside the stream;
    /// - grant marks, when the recording carries them, never decrease and never
    ///   disappear after the first commit; otherwise no anchor has one;
    /// - committed times, when the recording carries them, are on every anchor
    ///   and never decrease; otherwise no anchor has one.
    pub fn new(
        entries: Vec<AnchorEntry>,
        stream_len: u64,
        grant_marks: bool,
        committed_times: bool,
    ) -> Result<Self, PositionRefusal> {
        check_marks(
            entries
                .iter()
                .map(|entry| (entry.index, entry.granted, entry.committed_time)),
            stream_len,
            grant_marks,
            committed_times,
        )
        .map_err(|(index, reason)| malformed(index, reason))?;
        Ok(AnchorTable {
            entries,
            stream_len,
            grant_marks,
            committed_times,
        })
    }

    pub fn entries(&self) -> &[AnchorEntry] {
        &self.entries
    }

    /// The number of records in the complete stream, anchors and others.
    pub fn stream_len(&self) -> u64 {
        self.stream_len
    }

    /// Resolve a target to the first stopped state that satisfies it.
    pub fn resolve(&self, target: &Target) -> Result<Position, PositionRefusal> {
        match target {
            Target::Record(index) => self.resolve_record(*index),
            Target::Exact(position) => self.resolve_exact(position),
            Target::Turn(turn) => {
                if !self.grant_marks {
                    return Err(missing(Capability::GrantMarks));
                }
                // The first anchor whose last commit is numbered `turn` or more:
                // that commit was made after the previous anchor and at or before
                // this one, so this is the first stopped state at or after it.
                self.first(target, |entry| {
                    entry.granted.is_some_and(|granted| granted >= *turn)
                })
            }
            Target::VirtualTime(time) => {
                if !self.committed_times {
                    return Err(missing(Capability::CommittedTime));
                }
                self.first(target, |entry| {
                    entry
                        .committed_time
                        .is_some_and(|committed| committed >= *time)
                })
            }
            Target::Choice(_) => Err(missing(Capability::ChoiceLinks)),
        }
    }

    fn resolve_record(&self, index: u64) -> Result<Position, PositionRefusal> {
        if index >= self.stream_len {
            return Err(PositionRefusal::BeyondTheStream {
                index,
                stream_len: self.stream_len,
            });
        }
        match self
            .entries
            .binary_search_by_key(&index, |entry| entry.index)
        {
            Ok(found) => Ok(position_of(&self.entries[found])),
            Err(insertion) => Err(PositionRefusal::NotAStopAnchor {
                index,
                before: insertion.checked_sub(1).map_or(Anchor::Start, |before| {
                    Anchor::Record(self.entries[before].index)
                }),
                after: self
                    .entries
                    .get(insertion)
                    .map(|after| Anchor::Record(after.index)),
            }),
        }
    }

    fn resolve_exact(&self, position: &Position) -> Result<Position, PositionRefusal> {
        if !position.is_at_anchor() {
            return Err(missing(Capability::SubTurnStops));
        }
        match position.anchor() {
            Anchor::Start => Ok(Position::start()),
            Anchor::Record(index) => {
                let found = self.resolve_record(index)?;
                if found.witness() == position.witness() {
                    Ok(found)
                } else {
                    Err(PositionRefusal::WitnessMismatch {
                        anchor: position.anchor(),
                        source: None,
                    })
                }
            }
        }
    }

    fn first(
        &self,
        target: &Target,
        satisfies: impl Fn(&AnchorEntry) -> bool,
    ) -> Result<Position, PositionRefusal> {
        self.entries
            .iter()
            .find(|entry| satisfies(entry))
            .map(position_of)
            .ok_or_else(|| PositionRefusal::NoStopAtOrAfter {
                target: Box::new(target.clone()),
            })
    }

    /// The checkpoint to restore for `target`: the one with the greatest
    /// position at or before it, or `None` when every checkpoint lies after it.
    ///
    /// The target and every checkpoint must belong to this recording: each is
    /// the start, or a stop anchor of this table whose witness is the stored
    /// record. Anything else came from another stream, and it is refused before
    /// any ordering, so a foreign position is never chosen because its index
    /// happens to sort lower.
    pub fn nearest_checkpoint<'a>(
        &self,
        checkpoints: &'a [Position],
        target: &Position,
    ) -> Result<Option<&'a Position>, PositionRefusal> {
        self.check_member(target)?;
        let mut best: Option<&'a Position> = None;
        for checkpoint in checkpoints {
            self.check_member(checkpoint)?;
            match checkpoint.partial_cmp(target) {
                Some(Ordering::Less | Ordering::Equal) => {}
                Some(Ordering::Greater) => continue,
                None => return Err(other_stream(checkpoint)),
            }
            let later = match best {
                None => true,
                Some(current) => match checkpoint.partial_cmp(current) {
                    Some(order) => order == Ordering::Greater,
                    None => return Err(other_stream(checkpoint)),
                },
            };
            if later {
                best = Some(checkpoint);
            }
        }
        Ok(best)
    }

    /// Refuse a position that is not this recording's. A member is the start,
    /// or a stop anchor of this table carrying the stored witness, at any
    /// offsets.
    fn check_member(&self, position: &Position) -> Result<(), PositionRefusal> {
        match position.anchor() {
            Anchor::Start => Ok(()),
            Anchor::Record(index) => {
                let stored = self.resolve_record(index)?;
                if stored.witness() == position.witness() {
                    Ok(())
                } else {
                    Err(other_stream(position))
                }
            }
        }
    }
}

fn position_of(entry: &AnchorEntry) -> Position {
    Position::at_anchor(entry.index, entry.witness.clone(), entry.granted)
}

fn missing(capability: Capability) -> PositionRefusal {
    PositionRefusal::CapabilityMissing { capability }
}

fn malformed(index: u64, reason: &'static str) -> PositionRefusal {
    PositionRefusal::MalformedAnchorTable { index, reason }
}

/// One anchor's marks, as the checks read them: its stored index, its grant
/// mark and its committed time.
pub(super) type Marks = (u64, Option<u64>, Option<LogicalTime>);

/// The checks every anchor table passes, whoever builds it: [`AnchorTable::new`],
/// or a stream's own table (`Schedule::with_anchors`). The marks come in stream
/// order. A fault is reported as the stored index where it shows, with its
/// reason:
/// - anchor indices strictly increase and lie inside the stream;
/// - grant marks, when the recording carries them, never decrease and never
///   disappear after the first commit; otherwise no anchor has one;
/// - committed times, when the recording carries them, are on every anchor and
///   never decrease; otherwise no anchor has one.
pub(super) fn check_marks(
    marks: impl IntoIterator<Item = Marks>,
    stream_len: u64,
    grant_marks: bool,
    committed_times: bool,
) -> Result<(), (u64, &'static str)> {
    let mut previous: Option<Marks> = None;
    for (index, granted, committed_time) in marks {
        if index >= stream_len {
            return Err((index, "an anchor lies past the end of the stream"));
        }
        if !grant_marks && granted.is_some() {
            return Err((index, "a grant mark in a recording that carries none"));
        }
        if committed_times != committed_time.is_some() {
            return Err((
                index,
                "committed time present on some anchors and absent on others",
            ));
        }
        if let Some((previous_index, previous_granted, previous_time)) = previous {
            if index <= previous_index {
                return Err((index, "anchor indices do not increase"));
            }
            match (previous_granted, granted) {
                (Some(_), None) => {
                    return Err((index, "a grant mark disappears after the first commit"));
                }
                (Some(earlier), Some(later)) if later < earlier => {
                    return Err((index, "grant marks decrease"));
                }
                _ => {}
            }
            if committed_time < previous_time {
                return Err((index, "committed time decreases"));
            }
        }
        previous = Some((index, granted, committed_time));
    }
    Ok(())
}

fn other_stream(position: &Position) -> PositionRefusal {
    PositionRefusal::WitnessMismatch {
        anchor: position.anchor(),
        source: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pid::DetTid;
    use crate::schedule::SchedEvent;

    fn record(index: u64) -> Record {
        let count = u32::try_from(index + 1).unwrap();
        Record::Event(SchedEvent::branches(DetTid::from_raw(3), count))
    }

    fn entry(index: u64, granted: Option<u64>, nanos: Option<u64>) -> AnchorEntry {
        AnchorEntry {
            index,
            witness: record(index),
            granted,
            committed_time: nanos.map(LogicalTime::from_nanos),
        }
    }

    fn marked(entries: Vec<AnchorEntry>, stream_len: u64) -> AnchorTable {
        AnchorTable::new(entries, stream_len, true, false).unwrap()
    }

    #[test]
    fn record_targets_resolve_only_at_stop_anchors() {
        let table = marked(
            vec![
                entry(2, None, None),
                entry(5, Some(1), None),
                entry(9, Some(2), None),
            ],
            12,
        );
        let at = table.resolve(&Target::Record(5)).unwrap();
        assert_eq!(at, Position::at_anchor(5, record(5), Some(1)));
        assert_eq!(at.granted(), Some(1));
        for (index, before, after) in [
            (0, Anchor::Start, Some(Anchor::Record(2))),
            (7, Anchor::Record(5), Some(Anchor::Record(9))),
            (11, Anchor::Record(9), None),
        ] {
            assert_eq!(
                table.resolve(&Target::Record(index)),
                Err(PositionRefusal::NotAStopAnchor {
                    index,
                    before,
                    after,
                })
            );
        }
        assert_eq!(
            table.resolve(&Target::Record(12)),
            Err(PositionRefusal::BeyondTheStream {
                index: 12,
                stream_len: 12,
            })
        );
    }

    #[test]
    fn a_turn_target_resolves_at_or_after_its_commit_never_before() {
        let table = marked(
            vec![
                entry(0, None, None),
                entry(2, Some(3), None),
                entry(5, Some(3), None),
                entry(9, Some(7), None),
            ],
            10,
        );
        let at = |turn| table.resolve(&Target::Turn(turn)).map(|p| p.anchor());
        assert_eq!(at(3), Ok(Anchor::Record(2)));
        // Commits 4 to 6 left no anchor of their own (skipped, or internal with
        // no record). Turn 4 resolves at the first anchor after commit 7, never
        // at anchor 5, whose last commit is only 3.
        assert_eq!(at(4), Ok(Anchor::Record(9)));
        assert_ne!(at(4), Ok(Anchor::Record(5)));
        // An anchor before the first commit has no mark and matches nothing.
        assert_eq!(at(0), Ok(Anchor::Record(2)));
        assert_eq!(
            at(8),
            Err(PositionRefusal::NoStopAtOrAfter {
                target: Box::new(Target::Turn(8)),
            })
        );
    }

    #[test]
    fn turn_targets_need_grant_marks() {
        let unmarked = AnchorTable::new(vec![entry(1, None, None)], 4, false, false).unwrap();
        assert_eq!(
            unmarked.resolve(&Target::Turn(1)),
            Err(PositionRefusal::CapabilityMissing {
                capability: Capability::GrantMarks,
            })
        );
        // Record targets do not need the marks.
        assert!(unmarked.resolve(&Target::Record(1)).is_ok());
    }

    #[test]
    fn virtual_time_targets_resolve_at_or_after_and_need_committed_times() {
        let timed = AnchorTable::new(
            vec![
                entry(1, None, Some(100)),
                entry(4, None, Some(250)),
                entry(6, None, Some(250)),
                entry(8, None, Some(900)),
            ],
            9,
            false,
            true,
        )
        .unwrap();
        let at = |nanos| {
            timed
                .resolve(&Target::VirtualTime(LogicalTime::from_nanos(nanos)))
                .map(|p| p.anchor())
        };
        assert_eq!(at(250), Ok(Anchor::Record(4)));
        assert_eq!(at(251), Ok(Anchor::Record(8)));
        assert_eq!(at(0), Ok(Anchor::Record(1)));
        assert_eq!(
            at(901),
            Err(PositionRefusal::NoStopAtOrAfter {
                target: Box::new(Target::VirtualTime(LogicalTime::from_nanos(901))),
            })
        );
        let untimed = marked(vec![entry(1, Some(1), None)], 2);
        assert_eq!(
            untimed.resolve(&Target::VirtualTime(LogicalTime::from_nanos(1))),
            Err(PositionRefusal::CapabilityMissing {
                capability: Capability::CommittedTime,
            })
        );
    }

    #[test]
    fn choice_targets_refuse_until_the_recording_links_them() {
        let table = marked(vec![entry(1, Some(1), None)], 2);
        assert_eq!(
            table.resolve(&Target::Choice(0)),
            Err(PositionRefusal::CapabilityMissing {
                capability: Capability::ChoiceLinks,
            })
        );
    }

    #[test]
    fn exact_targets_need_an_anchor_its_witness_and_no_sub_turn_offsets() {
        let table = marked(vec![entry(3, Some(2), None), entry(6, Some(4), None)], 8);
        let stored = Position::at_anchor(3, record(3), Some(2));
        assert_eq!(
            table.resolve(&Target::Exact(stored.clone())),
            Ok(stored.clone())
        );
        assert_eq!(
            table.resolve(&Target::Exact(Position::start())),
            Ok(Position::start())
        );
        assert_eq!(
            table.resolve(&Target::Exact(Position::at_anchor(3, record(4), Some(2)))),
            Err(PositionRefusal::WitnessMismatch {
                anchor: Anchor::Record(3),
                source: None,
            })
        );
        assert_eq!(
            table.resolve(&Target::Exact(stored.with_offsets(1, 0))),
            Err(PositionRefusal::CapabilityMissing {
                capability: Capability::SubTurnStops,
            })
        );
        assert!(matches!(
            table.resolve(&Target::Exact(Position::at_anchor(4, record(4), None))),
            Err(PositionRefusal::NotAStopAnchor { index: 4, .. })
        ));
    }

    #[test]
    fn a_table_that_no_recording_could_produce_is_refused() {
        // Each refusal names the anchor where the fault shows and its reason,
        // exactly, so that no check can stand in for another.
        let refusal = |entries: Vec<AnchorEntry>, marks: bool, times: bool| {
            AnchorTable::new(entries, 10, marks, times).err()
        };
        let fault = |index, reason| Some(PositionRefusal::MalformedAnchorTable { index, reason });
        assert_eq!(
            refusal(
                vec![entry(3, None, None), entry(3, None, None)],
                true,
                false
            ),
            fault(3, "anchor indices do not increase")
        );
        assert_eq!(
            refusal(
                vec![entry(5, None, None), entry(3, None, None)],
                true,
                false
            ),
            fault(3, "anchor indices do not increase")
        );
        assert_eq!(
            refusal(vec![entry(10, None, None)], true, false),
            fault(10, "an anchor lies past the end of the stream")
        );
        assert_eq!(
            refusal(
                vec![entry(1, Some(4), None), entry(2, Some(3), None)],
                true,
                false
            ),
            fault(2, "grant marks decrease")
        );
        assert_eq!(
            refusal(
                vec![entry(1, Some(4), None), entry(2, None, None)],
                true,
                false
            ),
            fault(2, "a grant mark disappears after the first commit")
        );
        assert_eq!(
            refusal(vec![entry(1, Some(1), None)], false, false),
            fault(1, "a grant mark in a recording that carries none")
        );
        assert_eq!(
            refusal(
                vec![entry(1, None, Some(5)), entry(2, None, None)],
                false,
                true
            ),
            fault(
                2,
                "committed time present on some anchors and absent on others"
            )
        );
        assert_eq!(
            refusal(
                vec![entry(1, None, Some(5)), entry(2, None, Some(4))],
                false,
                true
            ),
            fault(2, "committed time decreases")
        );
        assert_eq!(
            refusal(vec![entry(1, None, Some(5))], false, false),
            fault(
                1,
                "committed time present on some anchors and absent on others"
            )
        );
        // A table a recording could produce is accepted.
        assert_eq!(
            refusal(
                vec![entry(0, None, Some(0)), entry(4, Some(1), Some(7))],
                true,
                true
            ),
            None
        );
    }

    /// A witness refusal states its actual reason: at a record anchor, that the
    /// position's witness is not the stored record; only at the start, that
    /// there is no record to match.
    #[test]
    fn a_witness_refusal_states_its_actual_reason() {
        let table = marked(vec![entry(3, Some(2), None)], 8);
        let foreign = table
            .resolve(&Target::Exact(Position::at_anchor(3, record(4), Some(2))))
            .unwrap_err();
        assert_eq!(
            foreign.to_string(),
            "WITNESS MISMATCH at Record(3): the position's witness is not the record this \
             recording stores there"
        );
        let at_start = Position::start().check_observed(&record(0)).unwrap_err();
        assert_eq!(
            at_start.to_string(),
            "WITNESS MISMATCH at Start: the start has no record to match"
        );
    }

    #[test]
    fn the_nearest_checkpoint_is_the_latest_at_or_before_the_target() {
        let table = marked(
            vec![
                entry(3, Some(3), None),
                entry(5, Some(5), None),
                entry(7, Some(7), None),
            ],
            9,
        );
        let at = |index| table.resolve(&Target::Record(index)).unwrap();
        let checkpoints = vec![Position::start(), at(3), at(7)];
        let nearest = |target: &Position| {
            table
                .nearest_checkpoint(&checkpoints, target)
                .map(|found| found.map(Position::anchor))
        };
        assert_eq!(nearest(&at(7)), Ok(Some(Anchor::Record(7))));
        assert_eq!(nearest(&at(5)), Ok(Some(Anchor::Record(3))));
        assert_eq!(nearest(&at(3)), Ok(Some(Anchor::Record(3))));
        assert_eq!(nearest(&Position::start()), Ok(Some(Anchor::Start)));
        // A checkpoint after the target is never chosen.
        assert_eq!(
            table.nearest_checkpoint(&checkpoints[1..], &Position::start()),
            Ok(None)
        );
        // A checkpoint from another recording is refused before any ordering,
        // even at an anchor that sorts before the target.
        let foreign = vec![Position::at_anchor(3, record(4), Some(3))];
        assert!(matches!(
            table.nearest_checkpoint(&foreign, &at(5)),
            Err(PositionRefusal::WitnessMismatch {
                anchor: Anchor::Record(3),
                source: None,
            })
        ));
        // So is a checkpoint at a record that is not an anchor here.
        let stray = vec![Position::at_anchor(4, record(4), Some(4))];
        assert!(matches!(
            table.nearest_checkpoint(&stray, &at(5)),
            Err(PositionRefusal::NotAStopAnchor { index: 4, .. })
        ));
        // And a target from another recording.
        assert!(matches!(
            table.nearest_checkpoint(&checkpoints, &Position::at_anchor(5, record(6), Some(5))),
            Err(PositionRefusal::WitnessMismatch {
                anchor: Anchor::Record(5),
                source: None,
            })
        ));
    }
}
