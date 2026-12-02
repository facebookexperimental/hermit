/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Positions in one deterministic run, and the targets a seek may name.
//!
//! A position names a stopped state. Its anchor is either the start of the
//! run or a *stop anchor*: the last record Detcore emitted at an actual guest
//! stop, identified by its stored index in the complete slice-boundary stream
//! (see [`crate::schedule::boundary`]). That index is the global chronological
//! key. The anchor record itself is only a witness, checked on use: sorting by
//! its owner or check-in fields would wrongly group one owner's records around
//! another owner's.
//!
//! The sub-turn offsets (`rcbs`, `insn`) name a state between two anchors.
//! They are part of the type so that it is complete, but stopping at them
//! needs exact stops, which this module does not provide.

use std::cmp::Ordering;
use std::fmt;

use serde::Deserialize;
use serde::Serialize;

use crate::schedule::boundary;
use crate::schedule::boundary::Record;
use crate::time::LogicalTime;

/// Where a position's offsets are counted from.
///
/// `Start` orders before every record anchor, and record anchors order by
/// their stored index.
#[derive(
    Clone,
    Copy,
    Debug,
    Eq,
    PartialEq,
    Ord,
    PartialOrd,
    Hash,
    Serialize,
    Deserialize
)]
pub enum Anchor {
    /// The state before the first guest instruction. This is not the position
    /// after the first record.
    Start,
    /// The stored index of a stop-anchor record in the complete stream.
    Record(u64),
}

/// Where the next anchor's stopped state lies, counted in the offsets of the
/// anchor before it. A canonical position lies strictly before it.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct Span {
    /// Conditional branches retired from the earlier anchor to the next one.
    pub rcbs: u64,
    /// Instructions retired after the last of those branches.
    pub insn: u64,
}

/// A stopped state in one deterministic run.
///
/// Equality and order use the anchor, the witness and the offsets. The grant
/// mark is recording metadata, used for display and for turn targets, so it
/// takes no part in either: comparing it would reintroduce raw-turn parity
/// between a recording and its replay. Two positions at one anchor whose
/// witnesses differ come from different streams, and are incomparable.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(try_from = "PositionWire")]
pub struct Position {
    anchor: Anchor,
    witness: Option<Record>,
    rcbs: u64,
    insn: u64,
    granted: Option<u64>,
}

/// The serialized form, checked on the way in so that a malformed position
/// cannot be built by deserializing it.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PositionWire {
    anchor: Anchor,
    witness: Option<Record>,
    rcbs: u64,
    insn: u64,
    granted: Option<u64>,
}

impl TryFrom<PositionWire> for Position {
    type Error = PositionRefusal;

    fn try_from(wire: PositionWire) -> Result<Self, Self::Error> {
        let well_formed = match wire.anchor {
            Anchor::Start => wire.witness.is_none() && wire.granted.is_none(),
            Anchor::Record(_) => wire.witness.is_some(),
        };
        if !well_formed {
            return Err(PositionRefusal::MalformedPosition {
                anchor: wire.anchor,
            });
        }
        Ok(Position {
            anchor: wire.anchor,
            witness: wire.witness,
            rcbs: wire.rcbs,
            insn: wire.insn,
            granted: wire.granted,
        })
    }
}

impl Position {
    /// The start of the run. It has no witness and no grant mark.
    pub fn start() -> Self {
        Position {
            anchor: Anchor::Start,
            witness: None,
            rcbs: 0,
            insn: 0,
            granted: None,
        }
    }

    /// The stopped state at the stop-anchor record stored at `index`.
    ///
    /// `granted` is the anchor's grant mark: the number of the last COMMIT
    /// turn as it stands in that stopped state, or `None` before the first
    /// commit.
    pub fn at_anchor(index: u64, witness: Record, granted: Option<u64>) -> Self {
        Position {
            anchor: Anchor::Record(index),
            witness: Some(witness),
            rcbs: 0,
            insn: 0,
            granted,
        }
    }

    /// The same anchor with sub-turn offsets. Check the result with
    /// [`Position::check_canonical`] before using it.
    pub fn with_offsets(mut self, rcbs: u64, insn: u64) -> Self {
        self.rcbs = rcbs;
        self.insn = insn;
        self
    }

    pub fn anchor(&self) -> Anchor {
        self.anchor
    }

    pub fn witness(&self) -> Option<&Record> {
        self.witness.as_ref()
    }

    pub fn rcbs(&self) -> u64 {
        self.rcbs
    }

    pub fn insn(&self) -> u64 {
        self.insn
    }

    pub fn granted(&self) -> Option<u64> {
        self.granted
    }

    /// True when the position is its anchor's stopped state itself.
    pub fn is_at_anchor(&self) -> bool {
        self.rcbs == 0 && self.insn == 0
    }

    /// Refuse offsets that reach or pass the next anchor's stopped state: such
    /// a state has to be named from that later anchor. `next` is `None` when no
    /// anchor follows.
    pub fn check_canonical(&self, next: Option<Span>) -> Result<(), PositionRefusal> {
        match next {
            Some(span) if (self.rcbs, self.insn) >= (span.rcbs, span.insn) => {
                Err(PositionRefusal::InvalidPosition {
                    anchor: self.anchor,
                    rcbs: self.rcbs,
                    insn: self.insn,
                    next: span,
                })
            }
            _ => Ok(()),
        }
    }

    /// Check a live observation against this position's stored witness, with
    /// the stream's own rule: only evidence absent from the stored record is
    /// optional (see [`Record::check_observation`]). The start has no record,
    /// so any observation there is a mismatch.
    pub fn check_observed(&self, observed: &Record) -> Result<(), PositionRefusal> {
        match (self.anchor, &self.witness) {
            (Anchor::Record(index), Some(stored)) => {
                let index_for_report = usize::try_from(index).unwrap_or(usize::MAX);
                stored
                    .check_observation(index_for_report, observed)
                    .map_err(|source| PositionRefusal::WitnessMismatch {
                        anchor: self.anchor,
                        source: Some(Box::new(source)),
                    })
            }
            _ => Err(PositionRefusal::WitnessMismatch {
                anchor: self.anchor,
                source: None,
            }),
        }
    }
}

impl PartialEq for Position {
    fn eq(&self, other: &Self) -> bool {
        self.anchor == other.anchor
            && self.witness == other.witness
            && self.rcbs == other.rcbs
            && self.insn == other.insn
    }
}

impl Eq for Position {}

impl PartialOrd for Position {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        if self.anchor == other.anchor && self.witness != other.witness {
            return None;
        }
        Some((self.anchor, self.rcbs, self.insn).cmp(&(other.anchor, other.rcbs, other.insn)))
    }
}

/// What a seek, a stop or a restore may name.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Target {
    /// The endpoint of the record stored at this index. Supported only where
    /// that record is a stop anchor.
    Record(u64),
    /// A canonical position. Non-zero offsets need exact stops.
    Exact(Position),
    /// A COMMIT turn number, as Hermit's log prints it: the first stopped state
    /// at or after the first commit numbered this or more.
    Turn(u64),
    /// The first stopped state whose committed virtual time is at or after
    /// this value.
    VirtualTime(LogicalTime),
    /// The first stopped state after choice request `i` is answered.
    Choice(u64),
}

/// A capability that a target or a policy can need, named in refusals.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum Capability {
    /// The complete slice-boundary stream (`--strict-schedule-boundaries`).
    CompleteStream,
    /// Stop-anchor marks in that stream.
    AnchorMarks,
    /// Grant marks (the last COMMIT turn) on those anchors.
    GrantMarks,
    /// Committed virtual time on the stream's records.
    CommittedTime,
    /// Links from choice answers to stored indices.
    ChoiceLinks,
    /// Exact stops at sub-turn offsets.
    SubTurnStops,
}

/// A named refusal. These are errors, never hints to try a nearby state.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PositionRefusal {
    /// The record at `index` is not a stop anchor. `before` is the latest
    /// anchor before it and `after` the first anchor after it, if any.
    NotAStopAnchor {
        index: u64,
        before: Anchor,
        after: Option<Anchor>,
    },
    /// Offsets that reach or pass the next anchor's stopped state.
    InvalidPosition {
        anchor: Anchor,
        rcbs: u64,
        insn: u64,
        next: Span,
    },
    /// A witness or grant mark that does not fit the anchor: a record anchor
    /// needs its record, and the start has neither a record nor a grant mark.
    MalformedPosition { anchor: Anchor },
    /// The observed or named record does not match the stored witness.
    /// `source` is the stream's own mismatch, when a live observation was
    /// checked. It is `None` at the start, which has no record, and for a
    /// position whose witness is not the record this recording stores at its
    /// anchor, such as another recording's position.
    WitnessMismatch {
        anchor: Anchor,
        source: Option<Box<boundary::Error>>,
    },
    /// The target needs a capability that this run or recording lacks.
    CapabilityMissing { capability: Capability },
    /// A record index past the end of the stream, which holds `stream_len`
    /// records.
    BeyondTheStream { index: u64, stream_len: u64 },
    /// No stopped state of the recording satisfies the target: the recording
    /// ends before one would. The target is boxed, because an exact target
    /// holds a whole position and would make every refusal that large.
    NoStopAtOrAfter { target: Box<Target> },
    /// An anchor table that no recording could produce. `index` is the anchor
    /// where the fault shows.
    MalformedAnchorTable { index: u64, reason: &'static str },
}

impl fmt::Display for PositionRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PositionRefusal::NotAStopAnchor {
                index,
                before,
                after,
            } => write!(
                f,
                "NOT A STOP ANCHOR: record {index} is not the last record of a guest stop \
                 (the nearest anchors are {before:?} before it and {after:?} after it)"
            ),
            PositionRefusal::InvalidPosition {
                anchor,
                rcbs,
                insn,
                next,
            } => write!(
                f,
                "INVALID POSITION: offsets rcbs={rcbs} insn={insn} from {anchor:?} reach or \
                 pass the next anchor, at rcbs={} insn={}",
                next.rcbs, next.insn
            ),
            PositionRefusal::MalformedPosition { anchor } => write!(
                f,
                "MALFORMED POSITION: the witness or grant mark does not fit anchor {anchor:?}"
            ),
            PositionRefusal::WitnessMismatch {
                anchor,
                source: Some(source),
            } => write!(f, "WITNESS MISMATCH at {anchor:?}: {source}"),
            PositionRefusal::WitnessMismatch {
                anchor: Anchor::Start,
                source: None,
            } => write!(
                f,
                "WITNESS MISMATCH at {:?}: the start has no record to match",
                Anchor::Start
            ),
            PositionRefusal::WitnessMismatch {
                anchor,
                source: None,
            } => write!(
                f,
                "WITNESS MISMATCH at {anchor:?}: the position's witness is not the record this \
                 recording stores there"
            ),
            PositionRefusal::CapabilityMissing { capability } => {
                write!(f, "CAPABILITY MISSING: {capability:?}")
            }
            PositionRefusal::BeyondTheStream { index, stream_len } => write!(
                f,
                "BEYOND THE STREAM: record {index} is past the stream's {stream_len} records"
            ),
            PositionRefusal::NoStopAtOrAfter { target } => write!(
                f,
                "NO STOP AT OR AFTER {target:?}: the recording ends before any stopped state \
                 satisfies it"
            ),
            PositionRefusal::MalformedAnchorTable { index, reason } => {
                write!(f, "MALFORMED ANCHOR TABLE at record {index}: {reason}")
            }
        }
    }
}

impl std::error::Error for PositionRefusal {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pid::DetTid;
    use crate::schedule::InstructionPointer;
    use crate::schedule::SchedEvent;

    fn record(tid: i32, count: u32) -> Record {
        Record::Event(SchedEvent::branches(DetTid::from_raw(tid), count))
    }

    #[test]
    fn order_follows_the_stored_index_never_the_owner() {
        // Owner 3 runs, then owner 4, then owner 3 again.
        let a1 = Position::at_anchor(0, record(3, 10), Some(0));
        let b1 = Position::at_anchor(1, record(4, 20), Some(1));
        let a2 = Position::at_anchor(2, record(3, 30), Some(2));
        let mut sorted = vec![a2.clone(), b1.clone(), a1.clone()];
        sorted.sort_by(|x, y| x.partial_cmp(y).expect("one stream: comparable"));
        assert_eq!(sorted, vec![a1, b1.clone(), a2.clone()]);
        // Grouping by owner would put a2 before b1. That order is refused.
        assert!(b1 < a2);
        assert_eq!(a2.partial_cmp(&b1), Some(Ordering::Greater));
    }

    #[test]
    fn positions_that_differ_only_in_insn_are_unequal_and_ordered() {
        let at = Position::at_anchor(5, record(3, 10), Some(4));
        let later = at.clone().with_offsets(0, 1);
        assert_ne!(at, later);
        assert!(at < later);
        assert!(at.is_at_anchor());
        assert!(!later.is_at_anchor());
    }

    #[test]
    fn the_start_orders_first_and_has_no_witness_or_grant_mark() {
        let start = Position::start();
        assert_eq!(start.anchor(), Anchor::Start);
        assert!(start.witness().is_none());
        assert_eq!(start.granted(), None);
        assert!(start < Position::at_anchor(0, record(3, 1), None));
    }

    #[test]
    fn one_anchor_with_two_witnesses_is_incomparable() {
        let stored = Position::at_anchor(7, record(3, 10), Some(6));
        let other_stream = Position::at_anchor(7, record(3, 11), Some(6));
        assert_ne!(stored, other_stream);
        assert_eq!(stored.partial_cmp(&other_stream), None);
    }

    #[test]
    fn the_grant_mark_takes_no_part_in_equality_or_order() {
        let recorded = Position::at_anchor(7, record(3, 10), Some(6));
        let other_mark = Position::at_anchor(7, record(3, 10), Some(9));
        assert_eq!(recorded, other_mark);
        assert_eq!(recorded.partial_cmp(&other_mark), Some(Ordering::Equal));
    }

    #[test]
    fn canonical_offsets_lie_strictly_before_the_next_anchor() {
        let next = Span { rcbs: 10, insn: 0 };
        let anchor = Position::at_anchor(2, record(3, 10), Some(1));
        assert_eq!(anchor.check_canonical(Some(next)), Ok(()));
        assert_eq!(
            anchor
                .clone()
                .with_offsets(9, 500)
                .check_canonical(Some(next)),
            Ok(())
        );
        for (rcbs, insn) in [(10, 0), (10, 1), (11, 0)] {
            assert_eq!(
                anchor
                    .clone()
                    .with_offsets(rcbs, insn)
                    .check_canonical(Some(next)),
                Err(PositionRefusal::InvalidPosition {
                    anchor: Anchor::Record(2),
                    rcbs,
                    insn,
                    next,
                })
            );
        }
        assert_eq!(
            anchor.with_offsets(u64::MAX, 0).check_canonical(None),
            Ok(())
        );
    }

    #[test]
    fn a_witness_check_keeps_the_streams_exact_rule() {
        let stored = record(3, 10);
        let at = Position::at_anchor(4, stored.clone(), Some(3));
        assert_eq!(at.check_observed(&stored), Ok(()));
        assert!(matches!(
            at.check_observed(&record(3, 11)),
            Err(PositionRefusal::WitnessMismatch {
                anchor: Anchor::Record(4),
                source: Some(_),
            })
        ));
        assert_eq!(
            Position::start().check_observed(&stored),
            Err(PositionRefusal::WitnessMismatch {
                anchor: Anchor::Start,
                source: None,
            })
        );
    }

    #[test]
    fn deserializing_refuses_a_witness_or_mark_that_does_not_fit_its_anchor() {
        let good = Position::at_anchor(1, record(3, 10), Some(0));
        let value = serde_json::to_value(&good).unwrap();
        assert_eq!(
            serde_json::from_value::<Position>(value.clone()).unwrap(),
            good
        );

        let mut no_witness = value;
        no_witness["witness"] = serde_json::Value::Null;
        assert!(serde_json::from_value::<Position>(no_witness).is_err());

        let mut marked_start = serde_json::to_value(Position::start()).unwrap();
        marked_start["granted"] = serde_json::json!(5);
        assert!(serde_json::from_value::<Position>(marked_start).is_err());
    }

    #[test]
    fn deserializing_refuses_a_start_that_carries_a_witness() {
        let mut start = serde_json::to_value(Position::start()).unwrap();
        assert!(serde_json::from_value::<Position>(start.clone()).is_ok());
        start["witness"] = serde_json::to_value(record(3, 10)).unwrap();
        assert!(serde_json::from_value::<Position>(start).is_err());
    }

    #[test]
    fn a_witness_check_lets_only_evidence_absent_from_the_stored_record_be_optional() {
        let bare = record(3, 10);
        let with_rip = Record::Event(
            SchedEvent::branches(DetTid::from_raw(3), 10)
                .with_end_rip(InstructionPointer::new(0x1000).unwrap()),
        );
        // Stored without the RIP: an observation that has one still matches.
        assert_eq!(
            Position::at_anchor(4, bare.clone(), Some(3)).check_observed(&with_rip),
            Ok(())
        );
        // Stored with the RIP: an observation that lacks it does not.
        assert!(matches!(
            Position::at_anchor(4, with_rip, Some(3)).check_observed(&bare),
            Err(PositionRefusal::WitnessMismatch {
                anchor: Anchor::Record(4),
                source: Some(_),
            })
        ));
    }
}
