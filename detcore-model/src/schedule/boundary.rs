/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Explicit slice-boundary protocol. A complete typed stream keeps ordinary
//! events and actual scheduling boundaries in one causal order.
//!
//! A boundary is evidence of an existing scheduling request, not an instruction
//! or permission to introduce a request. Its identity must come from the actual
//! semantic callback, before the completed slice is reset. Replay expectations
//! cannot supply observed identities. The controller must report any error here
//! as a failed replay, irrespective of the legacy `die_on_desync` setting.

use std::collections::BTreeMap;
use std::fmt;

use reverie_syscalls::Sysno;
use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde::de;

use super::InstructionPointer;
use super::SchedEvent;
use super::SigWrapper;
use crate::pid::DetTid;
use crate::time::LogicalTime;

pub mod anchor_table;
pub mod position;

use anchor_table::AnchorEntry;
use anchor_table::AnchorTable;
use position::Capability;
use position::PositionRefusal;

/// Stable owner identity. These are logical generations, never host PIDs or
/// addresses. Exec advances the address-space generation; thread creation must
/// allocate a new thread identity even if a deterministic TID is reused.
#[derive(
    Clone,
    Copy,
    Debug,
    Eq,
    PartialEq,
    Ord,
    PartialOrd,
    Serialize,
    Deserialize
)]
#[serde(deny_unknown_fields)]
pub struct Owner {
    /// Current deterministic TID, which Linux can rebind on non-leader exec.
    pub tid: DetTid,
    /// Incarnation of the current TID slot, including an exec replacement.
    pub thread_generation: u64,
    /// Logical thread's creation TID, retained when exec rebinds its current TID.
    pub birth_tid: DetTid,
    /// Creation incarnation; a later thread reusing that TID is distinct.
    pub birth_generation: u64,
    /// Creator component of the actual model address-space identity.
    pub address_space_creator: DetTid,
    /// Exec-generation component of the actual model address-space identity.
    pub address_space_generation: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Phase {
    Prehook,
    Posthook,
    /// Existing no-RCB maximum body, after its time/ordinary-event update.
    TimerMaximum,
}

/// The mechanism actually delivered to Detcore. RIP availability does not
/// distinguish these causes, and stripping a timestamp must not erase them.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Cause {
    SoftwareCheckin,
    PmuTimer,
    NoRcbTimer,
    ExplicitSchedYield,
}

/// A semantic entry into Detcore. Hidden backend stops, injected-call retries
/// and dropped host signals are not entries. A signal delivery number comes
/// from the already selected logical delivery, not its host arrival time.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Entry {
    Syscall {
        syscall: Sysno,
        occurrence: u64,
    },
    Rdtsc,
    Cpuid,
    PmuTimer,
    NoRcbTimer,
    ThreadStart,
    Exec,
    SignalEntry {
        signal: SigWrapper,
        occurrence: u64,
        announced: bool,
    },
    Signal {
        signal: SigWrapper,
        occurrence: u64,
        announced: bool,
        delivery: u64,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Identity {
    pub owner: Owner,
    pub cause: Cause,
    pub phase: Phase,
    pub entry: Entry,
    /// Committed guest branch count within this address-space generation.
    pub committed_rcbs: u64,
    /// One-based semantic check-in number, independent of host callbacks.
    pub checkin: u64,
    /// One-based completed slice number. Adjacent zero-RCB slices at the same
    /// check-in have different slice numbers.
    pub slice: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Boundary {
    pub identity: Identity,
    /// Always one. A boundary must never be run-length encoded.
    pub count: u32,
    pub start_rip: Option<InstructionPointer>,
    pub end_rip: Option<InstructionPointer>,
    pub end_time: Option<LogicalTime>,
}

/// The stored stream index includes boundary records. Keeping a single stream
/// prevents an inspector from accidentally indexing only guest operations.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Record {
    Event(SchedEvent),
    TimesliceEnd(Boundary),
}

impl Record {
    /// Match one complete stored record. Only evidence absent from the stored
    /// record is optional; all semantic identity and count fields are exact.
    pub fn check_observation(&self, index: usize, observed: &Record) -> Result<(), Error> {
        let mut comparable = observed.clone();
        match (self, &mut comparable) {
            (Record::Event(e), Record::Event(o)) => {
                if e.end_time.is_none() {
                    o.end_time = None;
                }
                if e.start_rip.is_none() {
                    o.start_rip = None;
                }
                if e.end_rip.is_none() {
                    o.end_rip = None;
                }
            }
            (Record::TimesliceEnd(e), Record::TimesliceEnd(o)) => {
                if e.end_time.is_none() {
                    o.end_time = None;
                }
                if e.start_rip.is_none() {
                    o.start_rip = None;
                }
                if e.end_rip.is_none() {
                    o.end_rip = None;
                }
            }
            _ => {}
        }
        if self != &comparable {
            return Err(Error::Mismatch {
                index,
                expected: Box::new(self.clone()),
                observed: Box::new(observed.clone()),
            });
        }
        Ok(())
    }
}

/// A separate envelope prevents an old `PreemptionRecord` reader from silently
/// ignoring a new metadata field, including for a recording with zero markers.
/// No implicit conversion to a vector of legacy events is provided.
///
/// A version-1 stream carries the records alone. A version-2 stream also
/// carries its stop-anchor table ([`AnchorMark`]). The records, and how a
/// replay compares them, are the same in both versions.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Schedule {
    records: Vec<Record>,
    /// `None` in a version-1 stream, which carries no anchor table.
    anchors: Option<Vec<AnchorMark>>,
}

/// One stop anchor of a version-2 stream: the stored index of the last record
/// emitted before a resumption point, with the grant mark and the committed
/// virtual time as they stand there. A resumption point is a scheduler commit,
/// or a thread's guest code resuming from a check-in.
///
/// The grant mark is the number of the last COMMIT turn, or `None` before the
/// first commit. Both marks are recording metadata: a replay checks where the
/// anchors fall, never these values against its own counters.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AnchorMark {
    pub index: u64,
    pub granted: Option<u64>,
    /// `None` only once times are stripped (`Schedule::strip_times`): a
    /// stream states a time at every anchor or at none.
    pub committed_time: Option<LogicalTime>,
}

/// The version-1 fields, as `ScheduleVisitor` collects them for
/// `Schedule::from_wire`. Nothing deserializes it as a whole: the
/// hand-written reader is the only reader.
#[derive(Clone, Debug, Serialize)]
struct Wire {
    protocol: String,
    version: u32,
    record_count: usize,
    boundary_count: usize,
    records: Vec<Record>,
}

/// A validated borrowed wire view; serialization never copies the record tape.
/// A version-1 view writes no `anchors` key, so its bytes are those of every
/// stream written before version 2 existed.
#[derive(Serialize)]
#[serde(rename = "Wire")]
pub struct BorrowedSchedule<'a> {
    protocol: &'static str,
    version: u32,
    record_count: usize,
    boundary_count: usize,
    records: &'a [Record],
    #[serde(skip_serializing_if = "Option::is_none")]
    anchors: Option<&'a [AnchorMark]>,
}

const PROTOCOL: &str = "hermit-slice-boundaries";
/// A stream without a stop-anchor table.
const VERSION: u32 = 1;
/// A stream with a stop-anchor table.
pub const ANCHORED_VERSION: u32 = 2;

/// Named failures, carrying the stored stream index where applicable. These
/// are errors, not recovery hints, skipped edits or successful partial replays.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Error {
    UnsupportedProtocol {
        protocol: String,
        version: u32,
    },
    RecordCount {
        declared: usize,
        actual: usize,
    },
    BoundaryCount {
        declared: usize,
        actual: usize,
    },
    InvalidBoundary {
        index: usize,
        reason: &'static str,
    },
    InvalidEvent {
        index: usize,
        reason: &'static str,
    },
    Mismatch {
        index: usize,
        expected: Box<Record>,
        observed: Box<Record>,
    },
    Exhausted {
        index: usize,
        observed: Box<Record>,
    },
    Incomplete {
        index: usize,
        remaining: usize,
    },
    UnsupportedEdit {
        operation: &'static str,
    },
    /// A version-1 stream that carries an anchor table, or a version-2 stream
    /// that carries none.
    AnchorTableVersion {
        version: u32,
        carries_table: bool,
    },
    /// An anchor table that no recording could produce. `index` is the stored
    /// index of the anchor where the fault shows.
    InvalidAnchor {
        index: u64,
        reason: &'static str,
    },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "slice-boundary protocol refusal: {self:?}")
    }
}

impl std::error::Error for Error {}

/// Whether this build reads streams of `protocol` at `version`.
fn supported(protocol: &str, version: u32) -> bool {
    protocol == PROTOCOL && (version == VERSION || version == ANCHORED_VERSION)
}

/// Whether this build reads a slice-boundary stream whose header states
/// `protocol` and `version`. A reader that cannot decode a stream can still
/// refuse it by its header alone. That reaches further than decoding: decoding
/// refuses a foreign stream by name only when no other error comes before its
/// header, while a refusal by header alone also names a stream whose decoding
/// fails first elsewhere (for example a body read before its header that this
/// build cannot parse).
pub fn reads_stream(protocol: &str, version: u32) -> bool {
    supported(protocol, version)
}

/// Reads the header before the body, under this compatibility contract:
/// - A stream of another protocol, or of a version this build does not read,
///   whose header comes first, as every writer puts it, is refused by name
///   (`UnsupportedProtocol`), also when that version adds fields or reshapes
///   the body: once the header shows a foreign stream, the rest of its fields
///   are skipped rather than parsed.
/// - Otherwise a malformed stream is refused exactly as the derived version-1
///   reader refused it, but for the one exception below. These are refused at
///   the key, before the value is read: an unknown name; a key of a type that
///   no field identifier has; an index past the version-1 fields, among them
///   the anchor table's (`ANCHORS_INDEX`) unless the stream is already known
///   to be version 2; and the anchor table's name in a stream already known to
///   be version 1. Duplicate, missing and wrong-type fields are refused alike,
///   and so are short or wrong-type positional streams.
/// - The exception is the anchor table's name before the version. A
///   serde_json::Value sorts its keys, which puts `anchors` first in a
///   version-2 stream, so the table is read there. A version-1 stream that
///   carries it is refused later, at its value or as `AnchorTableVersion`,
///   where the derived reader refused it at the key.
/// - So in a document whose header follows the body, an unknown key is refused
///   at that key and a reshaped body fails as the parse error it is. A version
///   this build does not read is refused by name only when no such error comes
///   first.
impl<'de> Deserialize<'de> for Schedule {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_struct("Wire", WIRE_FIELDS, ScheduleVisitor)
    }
}

const WIRE_FIELDS: &[&str] = &[
    "protocol",
    "version",
    "record_count",
    "boundary_count",
    "records",
    "anchors",
];

/// The fields the derived version-1 reader named in its refusals.
const V1_FIELDS: &[&str] = &[
    "protocol",
    "version",
    "record_count",
    "boundary_count",
    "records",
];

enum WireField {
    Protocol,
    Version,
    RecordCount,
    BoundaryCount,
    Records,
    Anchors,
    Unknown(String),
    /// An index past the version-1 fields, from a format that sends field
    /// indices. Whether it names the anchor table (`ANCHORS_INDEX`) depends
    /// on the version, which only the stream's reader knows.
    Index(u64),
}

/// The anchor table's index in `WIRE_FIELDS`, the first past the version-1
/// fields. It names the table only in a stream known to be version 2.
const ANCHORS_INDEX: u64 = 5;

impl<'de> Deserialize<'de> for WireField {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct FieldVisitor;
        // A field comes by its name, as a string or as bytes, or by its index
        // in WIRE_FIELDS, as the derived reader took it. The stream's reader
        // refuses an unknown name or an index past its fields at the key,
        // unless the header has already shown the stream foreign. A key of a
        // type that no field identifier has is refused here, as the derived
        // reader refused it.
        impl de::Visitor<'_> for FieldVisitor {
            type Value = WireField;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("field identifier")
            }
            fn visit_u64<E: de::Error>(self, index: u64) -> Result<WireField, E> {
                Ok(match index {
                    0 => WireField::Protocol,
                    1 => WireField::Version,
                    2 => WireField::RecordCount,
                    3 => WireField::BoundaryCount,
                    4 => WireField::Records,
                    other => WireField::Index(other),
                })
            }
            fn visit_str<E: de::Error>(self, name: &str) -> Result<WireField, E> {
                self.visit_bytes(name.as_bytes())
            }
            fn visit_bytes<E: de::Error>(self, name: &[u8]) -> Result<WireField, E> {
                Ok(match name {
                    b"protocol" => WireField::Protocol,
                    b"version" => WireField::Version,
                    b"record_count" => WireField::RecordCount,
                    b"boundary_count" => WireField::BoundaryCount,
                    b"records" => WireField::Records,
                    b"anchors" => WireField::Anchors,
                    other => WireField::Unknown(String::from_utf8_lossy(other).into_owned()),
                })
            }
        }
        deserializer.deserialize_identifier(FieldVisitor)
    }
}

struct ScheduleVisitor;

impl<'de> de::Visitor<'de> for ScheduleVisitor {
    type Value = Schedule;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("struct Wire")
    }

    fn visit_map<A: de::MapAccess<'de>>(self, mut map: A) -> Result<Schedule, A::Error> {
        let mut protocol: Option<String> = None;
        let mut version: Option<u32> = None;
        let mut record_count: Option<usize> = None;
        let mut boundary_count: Option<usize> = None;
        let mut records: Option<Vec<Record>> = None;
        let mut anchors: Option<Vec<AnchorMark>> = None;
        while let Some(field) = map.next_key::<WireField>()? {
            let foreign = protocol.as_deref().is_some_and(|name| name != PROTOCOL)
                || version.is_some_and(|number| !supported(PROTOCOL, number));
            // The fields a refusal names: the derived version-1 reader's,
            // unless the stream is known to be version 2.
            let named = if version == Some(ANCHORED_VERSION) {
                WIRE_FIELDS
            } else {
                V1_FIELDS
            };
            match field {
                WireField::Protocol => next_once(&mut map, &mut protocol, "protocol")?,
                WireField::Version => next_once(&mut map, &mut version, "version")?,
                // A foreign stream's body may have a shape this build cannot
                // parse: skip it, and refuse the stream by its header below.
                _ if foreign => {
                    map.next_value::<de::IgnoredAny>()?;
                }
                WireField::Index(ANCHORS_INDEX) if version == Some(ANCHORED_VERSION) => {
                    next_once(&mut map, &mut anchors, "anchors")?
                }
                // Refused at the key, before the value is read, as the derived
                // reader refused it.
                WireField::Unknown(name) => return Err(de::Error::unknown_field(&name, named)),
                WireField::Index(index) => {
                    return Err(de::Error::invalid_value(
                        de::Unexpected::Unsigned(index),
                        &format!("field index 0 <= i < {}", named.len()).as_str(),
                    ));
                }
                WireField::Anchors if version == Some(VERSION) => {
                    return Err(de::Error::unknown_field("anchors", V1_FIELDS));
                }
                WireField::RecordCount => next_once(&mut map, &mut record_count, "record_count")?,
                WireField::BoundaryCount => {
                    next_once(&mut map, &mut boundary_count, "boundary_count")?
                }
                WireField::Records => next_once(&mut map, &mut records, "records")?,
                WireField::Anchors => next_once(&mut map, &mut anchors, "anchors")?,
            }
        }
        let protocol = protocol.ok_or_else(|| de::Error::missing_field("protocol"))?;
        let version = version.ok_or_else(|| de::Error::missing_field("version"))?;
        if !supported(&protocol, version) {
            return Err(de::Error::custom(Error::UnsupportedProtocol {
                protocol,
                version,
            }));
        }
        let wire = Wire {
            protocol,
            version,
            record_count: record_count.ok_or_else(|| de::Error::missing_field("record_count"))?,
            boundary_count: boundary_count
                .ok_or_else(|| de::Error::missing_field("boundary_count"))?,
            records: records.ok_or_else(|| de::Error::missing_field("records"))?,
        };
        Schedule::from_wire(wire, anchors).map_err(de::Error::custom)
    }

    /// A positional encoding holds the five version-1 fields in order, then,
    /// in version 2 only, the anchor table as the optional value the writer
    /// wrote (`BorrowedSchedule::anchors`).
    fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<Schedule, A::Error> {
        // A short stream is refused as the derived reader refused it.
        const FIVE: &str = "struct Wire with 5 elements";
        let protocol: String = next_element(&mut seq, 0, &FIVE)?;
        let version: u32 = next_element(&mut seq, 1, &FIVE)?;
        if !supported(&protocol, version) {
            return Err(de::Error::custom(Error::UnsupportedProtocol {
                protocol,
                version,
            }));
        }
        let wire = Wire {
            protocol,
            version,
            record_count: next_element(&mut seq, 2, &FIVE)?,
            boundary_count: next_element(&mut seq, 3, &FIVE)?,
            records: next_element(&mut seq, 4, &FIVE)?,
        };
        let anchors: Option<Vec<AnchorMark>> = if version == ANCHORED_VERSION {
            next_element(&mut seq, 5, &"struct Wire with 6 elements")?
        } else {
            None
        };
        Schedule::from_wire(wire, anchors).map_err(de::Error::custom)
    }
}

/// Read one field's value, refusing a field that appears twice.
fn next_once<'de, A: de::MapAccess<'de>, T: Deserialize<'de>>(
    map: &mut A,
    slot: &mut Option<T>,
    name: &'static str,
) -> Result<(), A::Error> {
    if slot.is_some() {
        return Err(de::Error::duplicate_field(name));
    }
    *slot = Some(map.next_value()?);
    Ok(())
}

/// Read the element at `position` of a positional encoding.
fn next_element<'de, A: de::SeqAccess<'de>, T: Deserialize<'de>>(
    seq: &mut A,
    position: usize,
    expected: &dyn de::Expected,
) -> Result<T, A::Error> {
    seq.next_element()?
        .ok_or_else(|| de::Error::invalid_length(position, expected))
}

impl Serialize for Schedule {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.borrowed().serialize(serializer)
    }
}

fn boundary_count(records: &[Record]) -> usize {
    records
        .iter()
        .filter(|record| matches!(record, Record::TimesliceEnd(_)))
        .count()
}

impl Boundary {
    /// Validate the mandatory shape without imposing a stream position. The
    /// full schedule separately checks ordering and generation transitions.
    pub fn validate_shape(&self, index: usize) -> Result<(), Error> {
        let boundary = self;
        let id = self.identity;
        let invalid = |reason| Error::InvalidBoundary { index, reason };
        if boundary.count != 1 {
            return Err(invalid("boundary count must be one"));
        }
        if id.owner.tid.as_raw() <= 0
            || id.owner.birth_tid.as_raw() <= 0
            || id.owner.address_space_creator.as_raw() <= 0
            || id.checkin == 0
            || id.slice == 0
        {
            return Err(invalid("nonpositive owner or zero occurrence"));
        }
        match id.entry {
            Entry::Syscall { occurrence: 0, .. }
            | Entry::Signal { delivery: 0, .. }
            | Entry::Signal { occurrence: 0, .. }
            | Entry::SignalEntry { occurrence: 0, .. } => {
                return Err(invalid("zero syscall or signal occurrence"));
            }
            Entry::Signal { signal, .. } | Entry::SignalEntry { signal, .. }
                if !(1..=64).contains(&signal.raw()) =>
            {
                return Err(invalid("invalid logical signal"));
            }
            _ => {}
        }
        if (matches!(id.entry, Entry::SignalEntry { .. }) && id.phase != Phase::Prehook)
            || (matches!(id.entry, Entry::Signal { .. }) && id.phase != Phase::Posthook)
        {
            return Err(invalid("signal entry/delivery phase mismatch"));
        }
        if id.phase == Phase::TimerMaximum && id.entry != Entry::NoRcbTimer {
            return Err(invalid(
                "maximum-body phase requires the actual no-RCB timer",
            ));
        }
        let cause_matches = match id.cause {
            Cause::PmuTimer => id.entry == Entry::PmuTimer,
            Cause::NoRcbTimer => id.entry == Entry::NoRcbTimer,
            Cause::ExplicitSchedYield => matches!(
                id.entry,
                Entry::Syscall {
                    syscall: Sysno::sched_yield,
                    ..
                }
            ),
            Cause::SoftwareCheckin => !matches!(id.entry, Entry::PmuTimer | Entry::NoRcbTimer),
        };
        if !cause_matches {
            return Err(invalid("cause disagrees with actual semantic entry"));
        }
        Ok(())
    }
}

impl Schedule {
    /// A version-1 stream: the records alone.
    pub fn new(records: Vec<Record>) -> Result<Self, Error> {
        Self::validate_records(&records)?;
        Ok(Self {
            records,
            anchors: None,
        })
    }

    /// A version-2 stream: the records and their stop-anchor table.
    pub fn with_anchors(records: Vec<Record>, anchors: Vec<AnchorMark>) -> Result<Self, Error> {
        Self::validate_records(&records)?;
        Self::validate_anchors(&records, &anchors)?;
        Ok(Self {
            records,
            anchors: Some(anchors),
        })
    }

    /// Validate the same tape without cloning it for a recording writer.
    pub fn borrow_records(records: &[Record]) -> Result<BorrowedSchedule<'_>, Error> {
        Self::validate_records(records)?;
        Ok(BorrowedSchedule::new(records, None))
    }

    /// Validate a version-2 tape and its anchor table without cloning either.
    pub fn borrow_with_anchors<'a>(
        records: &'a [Record],
        anchors: &'a [AnchorMark],
    ) -> Result<BorrowedSchedule<'a>, Error> {
        Self::validate_records(records)?;
        Self::validate_anchors(records, anchors)?;
        Ok(BorrowedSchedule::new(records, Some(anchors)))
    }

    fn borrowed(&self) -> BorrowedSchedule<'_> {
        BorrowedSchedule::new(&self.records, self.anchors.as_deref())
    }

    /// Validate a parsed stream: its header, its declared counts, its records,
    /// and in version 2 its anchor table.
    fn from_wire(wire: Wire, anchors: Option<Vec<AnchorMark>>) -> Result<Self, Error> {
        if !supported(&wire.protocol, wire.version) {
            return Err(Error::UnsupportedProtocol {
                protocol: wire.protocol,
                version: wire.version,
            });
        }
        if (wire.version == ANCHORED_VERSION) != anchors.is_some() {
            return Err(Error::AnchorTableVersion {
                version: wire.version,
                carries_table: anchors.is_some(),
            });
        }
        if wire.record_count != wire.records.len() {
            return Err(Error::RecordCount {
                declared: wire.record_count,
                actual: wire.records.len(),
            });
        }
        let actual = boundary_count(&wire.records);
        if wire.boundary_count != actual {
            return Err(Error::BoundaryCount {
                declared: wire.boundary_count,
                actual,
            });
        }
        match anchors {
            None => Self::new(wire.records),
            Some(anchors) => Self::with_anchors(wire.records, anchors),
        }
    }

    /// The anchor table's own checks (`anchor_table::check_marks`): indices
    /// strictly increase inside the stream; grant marks never decrease and
    /// never disappear after the first commit; committed times are on every
    /// anchor or on none, and never decrease.
    fn validate_anchors(records: &[Record], anchors: &[AnchorMark]) -> Result<(), Error> {
        anchor_table::check_marks(
            anchors
                .iter()
                .map(|mark| (mark.index, mark.granted, mark.committed_time)),
            records.len() as u64,
            true,
            anchors.iter().all(|mark| mark.committed_time.is_some()),
        )
        .map_err(|(index, reason)| Error::InvalidAnchor { index, reason })
    }

    fn validate_records(records: &[Record]) -> Result<(), Error> {
        let mut previous: BTreeMap<Owner, Identity> = BTreeMap::new();
        let mut latest_owner: BTreeMap<DetTid, Owner> = BTreeMap::new();
        let mut latest_birth: BTreeMap<(DetTid, u64), Owner> = BTreeMap::new();
        for (index, record) in records.iter().enumerate() {
            if let Record::Event(event) = record {
                if event.dettid.as_raw() <= 0 || event.count == 0 {
                    return Err(Error::InvalidEvent {
                        index,
                        reason: "event owner and count must be positive",
                    });
                }
                // A slice-boundary recording stops at every timeslice end: its
                // writer notes no background starts, so it states a format
                // below the one that may mark an end taken without a stop.
                if event.stopless {
                    return Err(Error::InvalidEvent {
                        index,
                        reason: "a slice-boundary recording marks no event `stopless`",
                    });
                }
                continue;
            }
            let Record::TimesliceEnd(boundary) = record else {
                unreachable!();
            };
            let id = boundary.identity;
            let invalid = |reason| Error::InvalidBoundary { index, reason };
            boundary.validate_shape(index)?;
            if let Some(last) = latest_owner.get(&id.owner.tid)
                && (id.owner.thread_generation < last.thread_generation
                    || (id.owner.thread_generation == last.thread_generation
                        && (id.owner.birth_tid != last.birth_tid
                            || id.owner.birth_generation != last.birth_generation
                            || id.owner.address_space_generation < last.address_space_generation
                            || (id.owner.address_space_generation
                                == last.address_space_generation
                                && id.owner.address_space_creator != last.address_space_creator))))
            {
                return Err(invalid("owner generation moved backwards"));
            }
            let birth = (id.owner.birth_tid, id.owner.birth_generation);
            if let Some(last) = latest_birth.get(&birth)
                && (id.owner.address_space_generation < last.address_space_generation
                    || (id.owner.address_space_generation == last.address_space_generation
                        && id.owner != *last))
            {
                return Err(invalid(
                    "logical survivor moved without a new exec incarnation",
                ));
            }
            if let Some(last) = previous.get(&id.owner) {
                if last.slice.checked_add(1) != Some(id.slice) {
                    return Err(invalid("missing, duplicated or reordered slice occurrence"));
                }
                if id.checkin < last.checkin || id.committed_rcbs < last.committed_rcbs {
                    return Err(invalid("check-in or guest RCB count moved backwards"));
                }
                if id.checkin == last.checkin
                    && (id.entry != last.entry
                        || id.phase != last.phase
                        || id.committed_rcbs != last.committed_rcbs)
                {
                    return Err(invalid("one semantic check-in has conflicting identities"));
                }
            } else if id.slice != 1 {
                return Err(invalid("first completed slice must be one"));
            }
            previous.insert(id.owner, id);
            latest_owner.insert(id.owner.tid, id.owner);
            latest_birth.insert(birth, id.owner);
        }
        Ok(())
    }

    pub fn records(&self) -> &[Record] {
        &self.records
    }

    /// The stop-anchor table, in a version-2 stream.
    pub fn anchors(&self) -> Option<&[AnchorMark]> {
        self.anchors.as_deref()
    }

    /// The table that target resolution reads, built from this stream. Each
    /// anchor's witness is the record stored at its index. A version-1 stream
    /// carries no anchor marks, and is refused as lacking that capability.
    pub fn anchor_table(&self) -> Result<AnchorTable, PositionRefusal> {
        let Some(anchors) = &self.anchors else {
            return Err(PositionRefusal::CapabilityMissing {
                capability: Capability::AnchorMarks,
            });
        };
        let stream_len = self.records.len() as u64;
        let entries = anchors
            .iter()
            .map(|mark| {
                let witness = usize::try_from(mark.index)
                    .ok()
                    .and_then(|index| self.records.get(index))
                    .ok_or(PositionRefusal::BeyondTheStream {
                        index: mark.index,
                        stream_len,
                    })?;
                Ok(AnchorEntry {
                    index: mark.index,
                    witness: witness.clone(),
                    granted: mark.granted,
                    committed_time: mark.committed_time,
                })
            })
            .collect::<Result<Vec<_>, PositionRefusal>>()?;
        AnchorTable::new(
            entries,
            stream_len,
            true,
            anchors.iter().all(|mark| mark.committed_time.is_some()),
        )
    }

    /// Only the optional outer timestamps are stripped: each record's, and
    /// each anchor's committed time. Semantic identity, both RIP observations
    /// and grant marks remain, including in a boundary-only recording.
    pub fn strip_times(&mut self) {
        for record in &mut self.records {
            match record {
                Record::Event(event) => event.end_time = None,
                Record::TimesliceEnd(boundary) => boundary.end_time = None,
            }
        }
        for mark in self.anchors.iter_mut().flatten() {
            mark.committed_time = None;
        }
    }

    /// Boundary-aware schedule editing is not implemented. Refuse before an
    /// editor receives mutable output or loses the explicit protocol header.
    /// This applies even when this particular recording contains zero markers.
    pub fn into_legacy_events(self) -> Result<Vec<SchedEvent>, Error> {
        Err(Error::UnsupportedEdit {
            operation: "discard protocol into legacy event vector",
        })
    }

    pub fn edit(&mut self, operation: Edit) -> Result<(), Error> {
        Err(Error::UnsupportedEdit {
            operation: operation.name(),
        })
    }

    pub fn cursor(&self) -> Cursor<'_> {
        Cursor {
            schedule: self,
            next: 0,
        }
    }
}

impl<'a> BorrowedSchedule<'a> {
    fn new(records: &'a [Record], anchors: Option<&'a [AnchorMark]>) -> Self {
        Self {
            protocol: PROTOCOL,
            version: if anchors.is_some() {
                ANCHORED_VERSION
            } else {
                VERSION
            },
            record_count: records.len(),
            boundary_count: boundary_count(records),
            records,
            anchors,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Edit {
    Split,
    Search,
    Minimize,
}

impl Edit {
    fn name(self) -> &'static str {
        match self {
            Self::Split => "split boundary schedule",
            Self::Search => "search boundary schedule",
            Self::Minimize => "minimize boundary schedule",
        }
    }
}

/// Strict protocol cursor. A failed observation never advances it. There is
/// deliberately no fast-forward or permissive-desync option. Production
/// integration must route these errors through the controller refusal path.
pub struct Cursor<'a> {
    schedule: &'a Schedule,
    next: usize,
}

impl Cursor<'_> {
    pub fn stored_index(&self) -> usize {
        self.next
    }

    pub fn expected(&self) -> Option<&Record> {
        self.schedule.records.get(self.next)
    }

    pub fn observe(&mut self, observed: &Record) -> Result<(), Error> {
        let Some(expected) = self.expected() else {
            return Err(Error::Exhausted {
                index: self.next,
                observed: Box::new(observed.clone()),
            });
        };
        expected.check_observation(self.next, observed)?;
        self.next += 1;
        Ok(())
    }

    pub fn finish(self) -> Result<(), Error> {
        let remaining = self.schedule.records.len() - self.next;
        if remaining == 0 {
            Ok(())
        } else {
            Err(Error::Incomplete {
                index: self.next,
                remaining,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schedule::Op;

    #[test]
    fn birth_identity_is_required_and_cannot_move_without_exec() {
        let first = boundary();
        let bytes = serde_json::to_value(&first).unwrap();
        for missing in ["birth_tid", "birth_generation"] {
            let mut old = bytes.clone();
            old["identity"]["owner"]
                .as_object_mut()
                .unwrap()
                .remove(missing);
            assert!(serde_json::from_value::<Boundary>(old).is_err());
        }
        let mut changed = first.clone();
        changed.identity.owner.tid = DetTid::from_raw(4);
        assert!(
            Schedule::new(vec![
                Record::TimesliceEnd(first.clone()),
                Record::TimesliceEnd(changed.clone())
            ])
            .is_err()
        );
        changed.identity.owner.address_space_creator = DetTid::from_raw(4);
        changed.identity.owner.address_space_generation += 1;
        assert!(
            Schedule::new(vec![
                Record::TimesliceEnd(first.clone()),
                Record::TimesliceEnd(changed.clone())
            ])
            .is_ok()
        );
        let mut retired = first.clone();
        retired.identity.slice += 1;
        assert!(
            Schedule::new(vec![
                Record::TimesliceEnd(first),
                Record::TimesliceEnd(changed),
                Record::TimesliceEnd(retired)
            ])
            .is_err()
        );
    }

    fn boundary() -> Boundary {
        Boundary {
            identity: Identity {
                owner: Owner {
                    tid: DetTid::from_raw(3),
                    thread_generation: 0,
                    birth_tid: DetTid::from_raw(3),
                    birth_generation: 0,
                    address_space_creator: DetTid::from_raw(3),
                    address_space_generation: 0,
                },
                cause: Cause::SoftwareCheckin,
                phase: Phase::Posthook,
                entry: Entry::Syscall {
                    syscall: Sysno::write,
                    occurrence: 7,
                },
                committed_rcbs: 83,
                checkin: 10,
                slice: 1,
            },
            count: 1,
            start_rip: InstructionPointer::new(0x1000),
            end_rip: InstructionPointer::new(0x1002),
            end_time: Some(LogicalTime::from_rcbs(83)),
        }
    }

    fn one() -> Schedule {
        Schedule::new(vec![Record::TimesliceEnd(boundary())]).unwrap()
    }

    #[test]
    fn borrowed_wire_preserves_owned_bytes_and_the_complete_validator() {
        for schedule in [Schedule::new(vec![]).unwrap(), one()] {
            let wire = Wire {
                protocol: PROTOCOL.into(),
                version: VERSION,
                record_count: schedule.records.len(),
                boundary_count: boundary_count(&schedule.records),
                records: schedule.records.clone(),
            };
            let expected = serde_json::to_vec(&wire).unwrap();
            assert_eq!(serde_json::to_vec(&schedule).unwrap(), expected);
            assert_eq!(
                serde_json::to_vec(&Schedule::borrow_records(schedule.records()).unwrap()).unwrap(),
                expected
            );
        }
        let mut invalid = one().records;
        invalid.extend(invalid.clone());
        assert!(Schedule::new(invalid.clone()).is_err());
        assert!(Schedule::borrow_records(&invalid).is_err());
    }

    #[test]
    fn envelope_round_trip_preserves_every_field() {
        let schedule = one();
        let encoded = serde_json::to_vec(&schedule).unwrap();
        assert_eq!(
            serde_json::from_slice::<Schedule>(&encoded).unwrap(),
            schedule
        );
        assert_eq!(
            serde_json::to_vec(&serde_json::from_slice::<Schedule>(&encoded).unwrap()).unwrap(),
            encoded
        );
    }

    #[test]
    fn empty_schedule_still_requires_supported_protocol() {
        let original = Schedule::new(vec![]).unwrap();
        let value = serde_json::to_value(&original).unwrap();
        assert_eq!(value["protocol"], PROTOCOL);
        assert_eq!(value["version"], VERSION);
        for key in ["protocol", "version", "record_count", "boundary_count"] {
            let mut bad = value.clone();
            bad.as_object_mut().unwrap().remove(key);
            assert!(
                serde_json::from_value::<Schedule>(bad).is_err(),
                "missing {key}"
            );
        }
        for bad_version in [0, 2, 3, u32::MAX] {
            let mut bad = value.clone();
            bad["version"] = bad_version.into();
            assert!(serde_json::from_value::<Schedule>(bad).is_err());
        }
        let mut bad = value;
        bad["protocol"] = "unknown".into();
        assert!(serde_json::from_value::<Schedule>(bad).is_err());
    }

    #[test]
    fn deleting_sole_boundary_cannot_select_legacy_replay() {
        let mut bad = serde_json::to_value(one()).unwrap();
        bad["records"] = serde_json::json!([]);
        assert!(serde_json::from_value::<Schedule>(bad.clone()).is_err());
        bad["record_count"] = 0.into();
        assert!(serde_json::from_value::<Schedule>(bad.clone()).is_err());
        bad["boundary_count"] = 0.into();
        let empty: Schedule = serde_json::from_value(bad).unwrap();
        assert!(matches!(
            empty.clone().into_legacy_events(),
            Err(Error::UnsupportedEdit { .. })
        ));
        assert!(matches!(
            empty.cursor().observe(&Record::TimesliceEnd(boundary())),
            Err(Error::Exhausted { index: 0, .. })
        ));
    }

    #[test]
    fn malformed_fields_are_not_ignored() {
        let value = serde_json::to_value(one()).unwrap();
        for pointer in [
            "",
            "/records/0/TimesliceEnd",
            "/records/0/TimesliceEnd/identity",
            "/records/0/TimesliceEnd/identity/owner",
        ] {
            let mut bad = value.clone();
            bad.pointer_mut(pointer)
                .unwrap()
                .as_object_mut()
                .unwrap()
                .insert("future_field".into(), true.into());
            assert!(
                serde_json::from_value::<Schedule>(bad).is_err(),
                "unknown field at {pointer}"
            );
        }
        let mut bad = value.clone();
        bad["records"][0]["TimesliceEnd"]["identity"]["cause"] = "Unknown".into();
        assert!(serde_json::from_value::<Schedule>(bad).is_err());
        let encoded = serde_json::to_vec(&one()).unwrap();
        assert!(serde_json::from_slice::<Schedule>(&encoded[..encoded.len() - 1]).is_err());
    }

    #[test]
    fn counts_and_cause_are_validated_on_deserialization() {
        for count in [0, 2, u32::MAX] {
            let mut bad = serde_json::to_value(one()).unwrap();
            bad["records"][0]["TimesliceEnd"]["count"] = count.into();
            assert!(serde_json::from_value::<Schedule>(bad).is_err());
        }
        for cause in [
            Cause::PmuTimer,
            Cause::NoRcbTimer,
            Cause::ExplicitSchedYield,
        ] {
            let mut b = boundary();
            b.identity.cause = cause;
            assert!(Schedule::new(vec![Record::TimesliceEnd(b)]).is_err());
        }
        for (cause, entry) in [
            (Cause::PmuTimer, Entry::PmuTimer),
            (Cause::NoRcbTimer, Entry::NoRcbTimer),
            (
                Cause::ExplicitSchedYield,
                Entry::Syscall {
                    syscall: Sysno::sched_yield,
                    occurrence: 1,
                },
            ),
        ] {
            let mut b = boundary();
            b.identity.cause = cause;
            b.identity.entry = entry;
            assert!(Schedule::new(vec![Record::TimesliceEnd(b)]).is_ok());
        }
    }

    #[test]
    fn every_mandatory_identity_field_is_exact_before_cursor_advance() {
        let original = boundary();
        let schedule = one();
        let mut mutations = vec![];
        let mut b = original.clone();
        b.identity.owner.tid = DetTid::from_raw(4);
        mutations.push(b);
        let mut b = original.clone();
        b.identity.owner.thread_generation += 1;
        mutations.push(b);
        let mut b = original.clone();
        b.identity.owner.address_space_generation += 1;
        mutations.push(b);
        let mut b = original.clone();
        b.identity.cause = Cause::ExplicitSchedYield;
        mutations.push(b);
        let mut b = original.clone();
        b.identity.phase = Phase::Prehook;
        mutations.push(b);
        let mut b = original.clone();
        b.identity.committed_rcbs += 1;
        mutations.push(b);
        let mut b = original.clone();
        b.identity.checkin += 1;
        mutations.push(b);
        let mut b = original.clone();
        b.identity.slice += 1;
        mutations.push(b);
        let mut b = original.clone();
        b.identity.entry = Entry::Syscall {
            syscall: Sysno::read,
            occurrence: 7,
        };
        mutations.push(b);
        let mut b = original.clone();
        b.identity.entry = Entry::Syscall {
            syscall: Sysno::write,
            occurrence: 8,
        };
        mutations.push(b);
        let mut b = original.clone();
        b.count = 2;
        mutations.push(b);
        let mut b = original.clone();
        b.end_rip = InstructionPointer::new(0x2000);
        mutations.push(b);
        let mut b = original.clone();
        b.start_rip = None;
        mutations.push(b);
        let mut b = original.clone();
        b.end_time = None;
        mutations.push(b);
        let mut cursor = schedule.cursor();
        for mutation in mutations {
            assert!(matches!(
                cursor.observe(&Record::TimesliceEnd(mutation)),
                Err(Error::Mismatch { index: 0, .. })
            ));
            assert_eq!(cursor.stored_index(), 0);
        }
        cursor.observe(&Record::TimesliceEnd(original)).unwrap();
        cursor.finish().unwrap();
    }

    #[test]
    fn strip_times_retains_payload_and_rip_evidence() {
        let mut schedule = one();
        let before = schedule.clone();
        schedule.strip_times();
        let mut expected = boundary();
        expected.end_time = None;
        assert_eq!(schedule.records(), &[Record::TimesliceEnd(expected)]);
        let mut cursor = schedule.cursor();
        cursor.observe(&before.records()[0]).unwrap();
        cursor.finish().unwrap();
        let mut wrong_rcb = boundary();
        wrong_rcb.identity.committed_rcbs += 1;
        assert!(
            schedule
                .cursor()
                .observe(&Record::TimesliceEnd(wrong_rcb))
                .is_err()
        );
    }

    #[test]
    fn adjacent_zero_rcb_boundaries_are_distinct_and_cannot_be_duplicated() {
        let first = boundary();
        let mut second = first.clone();
        second.identity.slice = 2;
        let schedule = Schedule::new(vec![
            Record::TimesliceEnd(first.clone()),
            Record::TimesliceEnd(second.clone()),
        ])
        .unwrap();
        let mut cursor = schedule.cursor();
        cursor
            .observe(&Record::TimesliceEnd(first.clone()))
            .unwrap();
        assert!(
            cursor
                .observe(&Record::TimesliceEnd(first.clone()))
                .is_err()
        );
        assert_eq!(cursor.stored_index(), 1);
        cursor.observe(&Record::TimesliceEnd(second)).unwrap();
        cursor.finish().unwrap();
        assert!(
            Schedule::new(vec![
                Record::TimesliceEnd(first.clone()),
                Record::TimesliceEnd(first)
            ])
            .is_err()
        );
    }

    #[test]
    fn missing_and_reordered_slices_are_refused_even_with_equal_rcbs() {
        let first = boundary();
        for slice in [0, 1, 3, u64::MAX] {
            let mut second = first.clone();
            second.identity.slice = slice;
            assert!(
                Schedule::new(vec![
                    Record::TimesliceEnd(first.clone()),
                    Record::TimesliceEnd(second)
                ])
                .is_err()
            );
        }
    }

    #[test]
    fn repeated_site_requires_actual_checkin_and_syscall_occurrence() {
        let first = boundary();
        let mut second = first.clone();
        second.identity.slice += 1;
        second.identity.checkin += 1;
        second.identity.entry = Entry::Syscall {
            syscall: Sysno::write,
            occurrence: 8,
        };
        let mut schedule = Schedule::new(vec![
            Record::TimesliceEnd(first.clone()),
            Record::TimesliceEnd(second.clone()),
        ])
        .unwrap();
        schedule.strip_times();
        let mut cursor = schedule.cursor();
        cursor
            .observe(&Record::TimesliceEnd(first.clone()))
            .unwrap();
        let mut stale = first;
        stale.identity.slice = 2;
        assert!(cursor.observe(&Record::TimesliceEnd(stale)).is_err());
        assert_eq!(cursor.stored_index(), 1);
        cursor.observe(&Record::TimesliceEnd(second)).unwrap();
    }

    #[test]
    fn exec_generation_does_not_accept_an_old_boundary() {
        let old = boundary();
        let mut new = old.clone();
        new.identity.owner.address_space_generation += 1;
        new.identity.committed_rcbs = 0;
        new.identity.checkin = 1;
        let schedule = Schedule::new(vec![
            Record::TimesliceEnd(old.clone()),
            Record::TimesliceEnd(new.clone()),
        ])
        .unwrap();
        let mut cursor = schedule.cursor();
        cursor.observe(&Record::TimesliceEnd(old.clone())).unwrap();
        assert!(cursor.observe(&Record::TimesliceEnd(old)).is_err());
        cursor.observe(&Record::TimesliceEnd(new)).unwrap();
        cursor.finish().unwrap();
    }

    #[test]
    fn serialized_stream_cannot_return_to_an_old_generation() {
        let old = boundary();
        let mut new = old.clone();
        new.identity.owner.address_space_generation += 1;
        new.identity.committed_rcbs = 0;
        new.identity.checkin = 1;
        let mut stale = old.clone();
        stale.identity.slice = 2;
        assert!(
            Schedule::new(vec![
                Record::TimesliceEnd(old),
                Record::TimesliceEnd(new),
                Record::TimesliceEnd(stale),
            ])
            .is_err()
        );
    }

    #[test]
    fn recorded_cause_is_not_inferred_from_rip_or_rcb() {
        let mut timer = boundary();
        timer.identity.cause = Cause::PmuTimer;
        timer.identity.entry = Entry::PmuTimer;
        let schedule = Schedule::new(vec![Record::TimesliceEnd(timer)]).unwrap();
        assert!(
            schedule
                .cursor()
                .observe(&Record::TimesliceEnd(boundary()))
                .is_err()
        );
    }

    #[test]
    fn missing_extra_and_skipped_records_cannot_report_completion() {
        assert!(matches!(
            one().cursor().finish(),
            Err(Error::Incomplete {
                index: 0,
                remaining: 1
            })
        ));
        let schedule = one();
        let mut cursor = schedule.cursor();
        cursor.observe(&Record::TimesliceEnd(boundary())).unwrap();
        assert!(matches!(
            cursor.observe(&Record::TimesliceEnd(boundary())),
            Err(Error::Exhausted { index: 1, .. })
        ));
        assert_eq!(cursor.stored_index(), 1);
        let event = Record::Event(SchedEvent::branches(DetTid::from_raw(3), 83));
        let schedule = Schedule::new(vec![
            event.clone(),
            Record::TimesliceEnd(boundary()),
            event.clone(),
        ])
        .unwrap();
        let mut cursor = schedule.cursor();
        cursor.observe(&event).unwrap();
        assert!(cursor.observe(&event).is_err());
        assert_eq!(cursor.stored_index(), 1);
        assert!(cursor.finish().is_err());
    }

    #[test]
    fn stored_indices_include_boundaries() {
        let event = Record::Event(SchedEvent::branches(DetTid::from_raw(3), 83));
        let schedule = Schedule::new(vec![
            event.clone(),
            Record::TimesliceEnd(boundary()),
            event.clone(),
        ])
        .unwrap();
        let mut cursor = schedule.cursor();
        for (index, record) in schedule.records().iter().enumerate() {
            assert_eq!(cursor.stored_index(), index);
            assert_eq!(cursor.expected(), Some(record));
            cursor.observe(record).unwrap();
        }
        assert_eq!(cursor.stored_index(), 3);
        cursor.finish().unwrap();
    }

    #[test]
    fn unsupported_edits_fail_before_output_changes() {
        for mut schedule in [one(), Schedule::new(vec![]).unwrap()] {
            let before = serde_json::to_vec(&schedule).unwrap();
            for edit in [Edit::Split, Edit::Search, Edit::Minimize] {
                assert!(matches!(
                    schedule.edit(edit),
                    Err(Error::UnsupportedEdit { .. })
                ));
                assert_eq!(serde_json::to_vec(&schedule).unwrap(), before);
            }
            assert!(schedule.into_legacy_events().is_err());
        }
    }

    #[test]
    fn legacy_operation_tags_are_unchanged() {
        for (op, json, tag) in [
            (Op::Branch, "\"Branch\"", 0),
            (Op::Rdtsc, "\"Rdtsc\"", 1),
            (Op::Cpuid, "\"Cpuid\"", 2),
            (Op::OtherInstructions, "\"OtherInstructions\"", 4),
        ] {
            assert_eq!(serde_json::to_string(&op).unwrap(), json);
            assert_eq!(
                bincode::serde::encode_to_vec(op, bincode::config::standard()).unwrap(),
                vec![tag]
            );
        }
    }

    fn time(nanos: u64) -> Option<LogicalTime> {
        Some(LogicalTime::from_nanos(nanos))
    }

    fn mark(index: u64, granted: Option<u64>, committed_time: Option<LogicalTime>) -> AnchorMark {
        AnchorMark {
            index,
            granted,
            committed_time,
        }
    }

    /// Thread 3's two branch batches, then its slice end.
    fn tape() -> Vec<Record> {
        let tid = DetTid::from_raw(3);
        vec![
            Record::Event(SchedEvent::branches(tid, 10)),
            Record::Event(SchedEvent::branches(tid, 5)),
            Record::TimesliceEnd(boundary()),
        ]
    }

    fn anchored() -> Schedule {
        Schedule::with_anchors(
            tape(),
            vec![mark(1, None, time(10)), mark(2, Some(4), time(20))],
        )
        .unwrap()
    }

    /// A version-1 stream is written as every stream before version 2 was,
    /// byte for byte, with no `anchors` key. It carries no anchor table, so
    /// position targets over it are refused as a missing capability.
    #[test]
    fn a_version_1_stream_keeps_its_bytes_and_carries_no_anchor_table() {
        // As a build before version 2 wrote it (the empty-schedule envelope
        // that detcore's writer tests pin).
        let written_before = r#"{"protocol":"hermit-slice-boundaries","version":1,"record_count":0,"boundary_count":0,"records":[]}"#;
        let read: Schedule = serde_json::from_str(written_before).unwrap();
        assert_eq!(read, Schedule::new(vec![]).unwrap());
        assert_eq!(serde_json::to_string(&read).unwrap(), written_before);
        let value = serde_json::to_value(one()).unwrap();
        assert_eq!(value["version"], VERSION);
        assert!(value.get("anchors").is_none());
        assert_eq!(one().anchors(), None);
        assert_eq!(
            one().anchor_table(),
            Err(PositionRefusal::CapabilityMissing {
                capability: Capability::AnchorMarks,
            })
        );
    }

    /// A version-2 stream keeps its anchor table, byte for byte, through a
    /// round trip: borrowed or owned, textual or positional.
    #[test]
    fn a_version_2_stream_round_trips_its_anchor_table() {
        let schedule = anchored();
        let encoded = serde_json::to_vec(&schedule).unwrap();
        let value: serde_json::Value = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(value["version"], ANCHORED_VERSION);
        assert_eq!(value["anchors"][1]["granted"], 4);
        let read: Schedule = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(read, schedule);
        assert_eq!(serde_json::to_vec(&read).unwrap(), encoded);
        let borrowed =
            Schedule::borrow_with_anchors(schedule.records(), schedule.anchors().unwrap()).unwrap();
        assert_eq!(serde_json::to_vec(&borrowed).unwrap(), encoded);
        let config = bincode::config::standard();
        for original in [one(), anchored()] {
            // A positional read consumes exactly what was written, and a value
            // written after the stream still reads in place.
            let positional = bincode::serde::encode_to_vec(&original, config).unwrap();
            let (decoded, consumed): (Schedule, usize) =
                bincode::serde::decode_from_slice(&positional, config).unwrap();
            assert_eq!((decoded, consumed), (original.clone(), positional.len()));
            let followed = bincode::serde::encode_to_vec((&original, 7u32), config).unwrap();
            let ((decoded, after), consumed): ((Schedule, u32), usize) =
                bincode::serde::decode_from_slice(&followed, config).unwrap();
            assert_eq!((decoded, after, consumed), (original, 7, followed.len()));
        }
    }

    /// A stream of another protocol, or of a version this build does not
    /// read, whose header comes first, as every writer puts it, is refused by
    /// name before its body is parsed: also when that version adds a field or
    /// reshapes the body. In a header-last document, an unknown key is refused
    /// at its key, as the derived reader refused it. A stream this build reads
    /// is still refused on an unknown or a duplicate field.
    #[test]
    fn a_stream_of_an_unknown_version_is_refused_by_name_before_its_body() {
        let body = r#""record_count":0,"boundary_count":0,"records":[]"#;
        for version in [0, 3, 99, u32::MAX] {
            let header = format!(r#""protocol":"{PROTOCOL}","version":{version}"#);
            let unsupported =
                format!("UnsupportedProtocol {{ protocol: \"{PROTOCOL}\", version: {version} }}");
            for stream in [
                format!("{{{header},{body}}}"),
                format!(r#"{{{header},{body},"future_field":true}}"#),
                format!(
                    r#"{{{header},"record_count":"one","boundary_count":[],"records":{{"FutureRecord":1}},"anchors":"a later table"}}"#
                ),
            ] {
                let refusal = serde_json::from_str::<Schedule>(&stream)
                    .unwrap_err()
                    .to_string();
                assert!(refusal.contains(&unsupported), "{stream}: {refusal}");
            }
            // A sorted JSON value puts the header after the body. Without an
            // unknown key, the version is still refused by name; an unknown
            // key is refused at that key, as the derived reader refused it.
            let sorted: serde_json::Value =
                serde_json::from_str(&format!("{{{header},{body}}}")).unwrap();
            let refusal = serde_json::from_value::<Schedule>(sorted.clone())
                .unwrap_err()
                .to_string();
            assert!(refusal.contains(&unsupported), "{refusal}");
            let mut with_unknown = sorted;
            with_unknown["another_field"] = 1.into();
            let refusal = serde_json::from_value::<Schedule>(with_unknown)
                .unwrap_err()
                .to_string();
            assert!(
                refusal.starts_with("unknown field `another_field`"),
                "{refusal}"
            );
        }
        let foreign = format!(r#"{{"protocol":"another-protocol","version":1,{body}}}"#);
        let refusal = serde_json::from_str::<Schedule>(&foreign)
            .unwrap_err()
            .to_string();
        assert!(
            refusal.contains("UnsupportedProtocol { protocol: \"another-protocol\", version: 1 }"),
            "{refusal}"
        );
        for version in [VERSION, ANCHORED_VERSION] {
            let mut known = serde_json::to_value(anchored()).unwrap();
            known["version"] = version.into();
            known["future_field"] = true.into();
            let refusal = serde_json::from_value::<Schedule>(known)
                .unwrap_err()
                .to_string();
            assert!(
                refusal.contains("unknown field `future_field`"),
                "{refusal}"
            );
        }
        let duplicate = format!(r#"{{"protocol":"{PROTOCOL}","version":1,"version":1,{body}}}"#);
        let refusal = serde_json::from_str::<Schedule>(&duplicate)
            .unwrap_err()
            .to_string();
        assert!(refusal.contains("duplicate field `version`"), "{refusal}");
    }

    /// The anchor table and the version agree: a version-1 stream carries no
    /// table, and a version-2 stream carries one, possibly empty.
    #[test]
    fn the_anchor_table_and_the_version_must_agree() {
        let mut v1_with_table = serde_json::to_value(one()).unwrap();
        v1_with_table["anchors"] = serde_json::json!([]);
        let mut v2_without_table = serde_json::to_value(one()).unwrap();
        v2_without_table["version"] = ANCHORED_VERSION.into();
        for (stream, version, carries_table) in [
            (v1_with_table, VERSION, true),
            (v2_without_table, ANCHORED_VERSION, false),
        ] {
            let refusal = serde_json::from_value::<Schedule>(stream)
                .unwrap_err()
                .to_string();
            let expected = Error::AnchorTableVersion {
                version,
                carries_table,
            };
            assert!(refusal.contains(&format!("{expected:?}")), "{refusal}");
        }
        let empty_table = Schedule::with_anchors(tape(), vec![]).unwrap();
        let encoded = serde_json::to_vec(&empty_table).unwrap();
        assert_eq!(
            serde_json::from_slice::<Schedule>(&encoded).unwrap(),
            empty_table
        );
        assert_eq!(empty_table.anchors(), Some(&[][..]));
    }

    /// An anchor table that no recording could produce is refused by name,
    /// with the anchor table's own checks, whether it is built, borrowed or
    /// read.
    #[test]
    fn an_anchor_table_that_no_recording_could_produce_is_refused() {
        for (marks, index, reason) in [
            (
                vec![mark(3, None, time(1))],
                3,
                "an anchor lies past the end of the stream",
            ),
            (
                vec![mark(1, None, time(1)), mark(1, None, time(1))],
                1,
                "anchor indices do not increase",
            ),
            (
                vec![mark(0, Some(5), time(1)), mark(2, Some(4), time(1))],
                2,
                "grant marks decrease",
            ),
            (
                vec![mark(0, Some(5), time(1)), mark(2, None, time(1))],
                2,
                "a grant mark disappears after the first commit",
            ),
            (
                vec![mark(0, None, time(9)), mark(2, None, time(8))],
                2,
                "committed time decreases",
            ),
            (
                vec![mark(0, None, None), mark(2, None, time(8))],
                2,
                "committed time present on some anchors and absent on others",
            ),
        ] {
            let expected = Error::InvalidAnchor { index, reason };
            assert_eq!(
                Schedule::with_anchors(tape(), marks.clone()),
                Err(expected.clone())
            );
            assert_eq!(
                Schedule::borrow_with_anchors(&tape(), &marks).err(),
                Some(expected.clone())
            );
            let mut stream = serde_json::to_value(anchored()).unwrap();
            stream["anchors"] = serde_json::to_value(&marks).unwrap();
            let refusal = serde_json::from_value::<Schedule>(stream)
                .unwrap_err()
                .to_string();
            assert!(refusal.contains(&format!("{expected:?}")), "{refusal}");
        }
        // Marks a recording could produce: none before the first commit, then
        // equal marks at stops with no commit between them, and equal times.
        assert!(
            Schedule::with_anchors(
                tape(),
                vec![
                    mark(0, None, time(5)),
                    mark(1, Some(2), time(5)),
                    mark(2, Some(2), time(7)),
                ],
            )
            .is_ok()
        );
    }

    /// Stripping times strips each anchor's committed time with the records',
    /// and keeps the grant marks. A stripped stream still reads back, and its
    /// table no longer offers committed times.
    #[test]
    fn strip_times_strips_anchor_times_and_keeps_grant_marks() {
        let mut schedule = anchored();
        schedule.strip_times();
        assert_eq!(
            schedule.anchors(),
            Some(&[mark(1, None, None), mark(2, Some(4), None)][..])
        );
        let encoded = serde_json::to_vec(&schedule).unwrap();
        assert_eq!(
            serde_json::from_slice::<Schedule>(&encoded).unwrap(),
            schedule
        );
        let table = schedule.anchor_table().unwrap();
        assert_eq!(
            table.resolve(&position::Target::VirtualTime(LogicalTime::ZERO)),
            Err(PositionRefusal::CapabilityMissing {
                capability: Capability::CommittedTime,
            })
        );
        assert_eq!(
            table
                .resolve(&position::Target::Turn(4))
                .map(|found| found.anchor()),
            Ok(position::Anchor::Record(2))
        );
    }

    /// The table that target resolution reads is built from the stream itself:
    /// each witness is the record stored at its anchor's index.
    #[test]
    fn the_anchor_table_is_built_from_the_stored_records() {
        let schedule = anchored();
        let table = schedule.anchor_table().unwrap();
        assert_eq!(table.stream_len(), 3);
        assert_eq!(table.entries().len(), 2);
        for (entry, mark) in table.entries().iter().zip(schedule.anchors().unwrap()) {
            assert_eq!(entry.index, mark.index);
            assert_eq!(
                entry.witness,
                schedule.records()[usize::try_from(mark.index).unwrap()]
            );
            assert_eq!(
                (entry.granted, entry.committed_time),
                (mark.granted, mark.committed_time)
            );
        }
        assert_eq!(
            table.resolve(&position::Target::Record(2)),
            Ok(position::Position::at_anchor(
                2,
                Record::TimesliceEnd(boundary()),
                Some(4)
            ))
        );
        assert_eq!(
            table
                .resolve(&position::Target::VirtualTime(LogicalTime::from_nanos(11)))
                .map(|found| found.anchor()),
            Ok(position::Anchor::Record(2))
        );
        assert!(matches!(
            table.resolve(&position::Target::Record(0)),
            Err(PositionRefusal::NotAStopAnchor { index: 0, .. })
        ));
    }

    /// A map key by index or by bytes, as a positional or binary format sends
    /// one, or a key of a type that no field identifier has.
    #[derive(Clone, Copy)]
    enum Key {
        Index(u64),
        Bytes(&'static [u8]),
        Bool(bool),
        Signed(i64),
    }

    impl<'de> Deserializer<'de> for Key {
        type Error = serde_json::Error;
        fn deserialize_any<V: de::Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
            match self {
                Key::Index(index) => visitor.visit_u64(index),
                Key::Bytes(name) => visitor.visit_bytes(name),
                Key::Bool(value) => visitor.visit_bool(value),
                Key::Signed(value) => visitor.visit_i64(value),
            }
        }
        serde::forward_to_deserialize_any! {
            bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
            bytes byte_buf option unit unit_struct newtype_struct seq tuple
            tuple_struct map struct enum identifier ignored_any
        }
    }

    impl serde::de::IntoDeserializer<'_, serde_json::Error> for Key {
        type Deserializer = Key;
        fn into_deserializer(self) -> Key {
            self
        }
    }

    /// The pinned derived reader that `Schedule` read through before version
    /// 2: the version-1 `Wire`, as serde_derive 1.0.229 generated its reader.
    /// It is the reference for the version-1 compatibility contract.
    mod frozen {
        use serde::Deserialize;

        use super::Record;

        #[derive(Debug, Deserialize)]
        #[serde(deny_unknown_fields)]
        pub(super) struct Wire {
            pub(super) protocol: String,
            pub(super) version: u32,
            pub(super) record_count: usize,
            pub(super) boundary_count: usize,
            pub(super) records: Vec<Record>,
        }
    }

    /// A field also comes by its index, or by its name as bytes, as the
    /// derived reader took it from formats that send those: an index-keyed, a
    /// byte-keyed and a mixed map all read. An out-of-range index or an
    /// unknown name is refused at its key, and so is a field named twice in
    /// two forms.
    #[test]
    fn a_field_comes_by_name_or_index_as_the_derived_reader_took_it() {
        use serde::de::value::MapDeserializer;

        let read = |entries: Vec<(Key, serde_json::Value)>| {
            Schedule::deserialize(MapDeserializer::<_, serde_json::Error>::new(
                entries.into_iter(),
            ))
        };
        let empty = || {
            vec![
                serde_json::json!(PROTOCOL),
                serde_json::json!(VERSION),
                serde_json::json!(0),
                serde_json::json!(0),
                serde_json::json!([]),
            ]
        };
        let names: [&'static [u8]; 5] = [
            b"protocol",
            b"version",
            b"record_count",
            b"boundary_count",
            b"records",
        ];
        let by_index = (0..).map(Key::Index).zip(empty()).collect();
        assert_eq!(read(by_index).unwrap(), Schedule::new(vec![]).unwrap());
        let by_bytes = names.into_iter().map(Key::Bytes).zip(empty()).collect();
        assert_eq!(read(by_bytes).unwrap(), Schedule::new(vec![]).unwrap());
        let mixed = vec![
            Key::Index(0),
            Key::Bytes(b"version"),
            Key::Index(2),
            Key::Bytes(b"boundary_count"),
            Key::Index(4),
        ];
        let mixed = mixed.into_iter().zip(empty()).collect();
        assert_eq!(read(mixed).unwrap(), Schedule::new(vec![]).unwrap());
        // Version 2 by index: index 5 is the anchor table.
        let v2 = serde_json::to_value(anchored()).unwrap();
        let fields = [
            "protocol",
            "version",
            "record_count",
            "boundary_count",
            "records",
            "anchors",
        ]
        .map(|key| v2[key].clone());
        let v2_by_index = (0..).map(Key::Index).zip(fields).collect();
        assert_eq!(read(v2_by_index).unwrap(), anchored());
        // Refused: an unknown index, an unknown byte name, a field named twice
        // in two forms, and a foreign version given by index.
        let with = |extra: (Key, serde_json::Value)| {
            let mut entries: Vec<_> = (0..).map(Key::Index).zip(empty()).collect();
            entries.push(extra);
            read(entries).unwrap_err().to_string()
        };
        let refusal = with((Key::Index(9), serde_json::json!(true)));
        assert_eq!(
            refusal,
            "invalid value: integer `9`, expected field index 0 <= i < 5"
        );
        let refusal = with((Key::Bytes(b"future_field"), serde_json::json!(true)));
        assert!(
            refusal.contains("unknown field `future_field`"),
            "{refusal}"
        );
        let refusal = with((Key::Bytes(b"protocol"), serde_json::json!(PROTOCOL)));
        assert!(refusal.contains("duplicate field `protocol`"), "{refusal}");
        let mut foreign = empty();
        foreign[1] = serde_json::json!(3);
        let refusal = read((0..).map(Key::Index).zip(foreign).collect())
            .unwrap_err()
            .to_string();
        assert!(refusal.contains("UnsupportedProtocol"), "{refusal}");
    }

    /// The version-1 contract: a malformed version-1 stream is refused
    /// exactly as the pinned derived reader (`frozen::Wire`) refused it, with
    /// the same error at the same place. These are refused at the key, before
    /// a later duplicate or wrong-type value could be reported: an unknown
    /// name; an index past the version-1 fields, the anchor table's among
    /// them unless the stream is known to be version 2; a key of a type that
    /// no field identifier has; and an `anchors` key in a stream known to be
    /// version 1. Duplicate, missing and wrong-type fields, and short or
    /// wrong-type positional streams, are refused alike. A valid stream reads
    /// alike.
    #[test]
    fn a_malformed_version_1_stream_is_refused_as_the_derived_reader_refused_it() {
        use serde::de::value::MapDeserializer;

        let header = format!(r#""protocol":"{PROTOCOL}","version":1"#);
        let body = r#""record_count":0,"boundary_count":0,"records":[]"#;
        for text in [
            // An unknown name, then a duplicate or a wrong type.
            format!(r#"{{{header},"future":true,"version":1,{body}}}"#),
            format!(
                r#"{{{header},"future":true,"record_count":"x","boundary_count":0,"records":[]}}"#
            ),
            // A version-1 stream naming the anchor table.
            format!(r#"{{{header},"anchors":[],{body}}}"#),
            // Duplicate, missing and wrong-type fields.
            format!(r#"{{{header},"version":1,{body}}}"#),
            format!(r#"{{{header},"record_count":0,"boundary_count":0}}"#),
            format!(r#"{{{header},"record_count":"x","boundary_count":0,"records":[]}}"#),
            // Short and wrong-type positional streams.
            format!(r#"["{PROTOCOL}",1,0]"#),
            format!(r#"["{PROTOCOL}",1,"x",0,[]]"#),
        ] {
            let derived = serde_json::from_str::<frozen::Wire>(&text)
                .unwrap_err()
                .to_string();
            let read = serde_json::from_str::<Schedule>(&text)
                .unwrap_err()
                .to_string();
            assert_eq!(read, derived, "{text}");
        }
        // From a format that sends field indices, or keys of other types: a
        // key, then a wrong-type value. Every case is compared before the
        // test fails, so that a failure lists each case that differs.
        let keyed = |key: Key, version: u32, before_version: bool| {
            let mut entries = vec![
                (Key::Index(0), serde_json::json!(PROTOCOL)),
                (Key::Index(1), serde_json::json!(version)),
                (Key::Index(2), serde_json::json!("x")),
            ];
            let at = if before_version { 1 } else { 2 };
            entries.insert(at, (key, serde_json::json!(true)));
            entries
        };
        let mut differing = Vec::new();
        for (case, key, version, before_version) in [
            ("index 9", Key::Index(9), VERSION, false),
            ("index 5 in version 1", Key::Index(5), VERSION, false),
            ("index 5 before version 1", Key::Index(5), VERSION, true),
            (
                "index 5 before version 2",
                Key::Index(5),
                ANCHORED_VERSION,
                true,
            ),
            ("a boolean key", Key::Bool(true), VERSION, false),
            ("a signed key", Key::Signed(-1), VERSION, false),
        ] {
            let derived = frozen::Wire::deserialize(MapDeserializer::<_, serde_json::Error>::new(
                keyed(key, version, before_version).into_iter(),
            ))
            .unwrap_err()
            .to_string();
            let read = Schedule::deserialize(MapDeserializer::<_, serde_json::Error>::new(
                keyed(key, version, before_version).into_iter(),
            ))
            .unwrap_err()
            .to_string();
            if read != derived {
                differing.push(format!("{case}: read {read:?}, derived {derived:?}"));
            }
        }
        assert!(differing.is_empty(), "{differing:#?}");
        // A valid stream reads alike.
        let valid = format!("{{{header},{body}}}");
        let derived: frozen::Wire = serde_json::from_str(&valid).unwrap();
        let read: Schedule = serde_json::from_str(&valid).unwrap();
        assert_eq!(
            (
                derived.protocol.as_str(),
                derived.version,
                derived.record_count,
                derived.boundary_count,
                derived.records.as_slice()
            ),
            (
                PROTOCOL,
                VERSION,
                read.records().len(),
                boundary_count(read.records()),
                read.records()
            )
        );
    }
}
