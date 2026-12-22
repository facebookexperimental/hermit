/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Linux's `seq_file` iterator (fs/seq_file.c at v7.3) for one open file
//! description of a process's `uid_map` or `gid_map`, whose records can
//! change between two operations on the description: the map has none until
//! it is written, once, and from then on the extents it was written with,
//! never others (`map_write`, kernel/user_namespace.c at v7.3). Linux's
//! `start` and `next` read the map's extent count each time
//! (`m_start` and `m_next`, kernel/user_namespace.c:676-717), so each
//! operation here takes the records as the map's `show` renders them now,
//! one line each (`uid_m_show`, "%10u %10u %10u\n").
//!
//! The iterator keeps its record index and the bytes it buffered apart from
//! the byte position, as Linux does: a read or a seek that traversed while
//! the map had no records leaves the iterator at the first record, so once
//! the map is written, a read that continues there shows the map from its
//! first byte, at whatever position the traversal left.

use reverie::syscalls::Errno;

/// The page `seq_read_iter` renders a fill into: `m->size`, which it sets to
/// `PAGE_SIZE`, the kernel's page size, when it first allocates the buffer
/// (fs/seq_file.c:209-214). That is 4 KiB on x86_64 and 4, 16 or 64 KiB on
/// aarch64, so the page is the runtime page size
/// ([`crate::page::page_size`]), never a constant. After a fill's first
/// record, another joins it only while the fill stays shorter than the page
/// (`seq_vprintf`'s `m->count + len < m->size`, fs/seq_file.c:387-399).
/// Linux grows the page only for a first record that does not fit in it
/// (fs/seq_file.c:240-248), and an id map's record is 33 bytes, so for an id
/// map the page never grows.
fn seq_page() -> usize {
    usize::try_from(crate::page::page_size()).expect("the page size fits in usize")
}

/// The records `rendered` holds, as a `show` renders them: one line each,
/// with its newline.
fn records(rendered: &[u8]) -> impl Iterator<Item = &[u8]> {
    rendered.split_inclusive(|byte| *byte == b'\n')
}

/// Linux's `seq_file` state for one open file description of a process's
/// `uid_map` or `gid_map`, apart from the file position (`f_pos`), which the
/// description's cursor holds: where the iterator's state belongs
/// (`m->read_pos`), the record its next `start` shows (`m->index`), and the
/// bytes the last `show`s rendered that no read has copied yet (`m->buf`
/// from `m->from`, `m->count` long).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct SeqCursor {
    /// `m->read_pos`: the byte position the state below belongs to. A read
    /// or a seek anywhere else traverses there first.
    read_pos: usize,
    /// `m->index`, as the offset in the rendered records at which record
    /// `m->index` starts: every record that ends at or before it has been
    /// shown. A map's records never change once it has any, so the offset
    /// names the same record at every later operation. 0 while no record has
    /// been shown, whatever `read_pos` is. Past the end of the records once
    /// all of them have been shown.
    next_record: usize,
    /// `m->buf` from `m->from`, `m->count` bytes: the end of what the last
    /// `show`s rendered that no read has copied. It ends at `next_record`.
    buffered: Vec<u8>,
}

impl SeqCursor {
    /// `traverse` (fs/seq_file.c:91-141): from the first record, show each
    /// in turn up to the one that holds `offset`, and keep its bytes from
    /// `offset` on. With no records, the iterator stays at the first record,
    /// whatever `offset` is; past the end of the records, it is past them
    /// all.
    fn traverse(&mut self, rendered: &[u8], offset: usize) {
        self.next_record = 0;
        self.buffered.clear();
        if offset == 0 {
            return;
        }
        let mut position = 0;
        for record in records(rendered) {
            let end = position + record.len();
            if end > offset {
                self.buffered = record[offset - position..].to_vec();
                self.next_record = end;
                return;
            }
            position = end;
            if position == offset {
                self.next_record = position;
                return;
            }
        }
        // Every record was shown short of `offset`: `m->index` is past the
        // last. Kept at `offset` itself, which is past the end too, so the
        // iterator is where its position says ([`Self::shared_form`]).
        if position > 0 {
            self.next_record = offset;
        }
    }

    /// The fill `seq_read_iter` renders for a read that still wants `wanted`
    /// bytes (fs/seq_file.c:224-283): the record at `next_record`, even if
    /// nothing more is wanted, then each next record while the fill holds
    /// fewer than `wanted` bytes and the record fits in the page, `page`
    /// bytes ([`seq_page`]). Each record rendered moves `next_record` past
    /// it, as each `next` moves `m->index`. Nothing at the end of the records.
    fn fill(&mut self, rendered: &[u8], wanted: usize, page: usize) -> Vec<u8> {
        let mut fill: Vec<u8> = Vec::new();
        for record in records(rendered.get(self.next_record..).unwrap_or_default()) {
            if !fill.is_empty() && (fill.len() >= wanted || fill.len() + record.len() >= page) {
                break;
            }
            fill.extend_from_slice(record);
            self.next_record += record.len();
        }
        fill
    }

    /// One `seq_read_iter` (fs/seq_file.c:172-298), as `seq_read` runs it for
    /// a read of up to `len` bytes at position `pos`, over `rendered`, the
    /// records the map's `show` renders now. A read at 0 starts the
    /// iterator again, and one anywhere but where the iterator is traverses
    /// there. Then it copies the bytes an earlier read left buffered and, if
    /// it copied all of them, renders a fill and copies from it, keeping what
    /// it does not copy. `copy` copies the bytes it is given to the caller's
    /// destination, after any it copied before in this read, and returns how
    /// many it copied: all, or fewer where the destination faults. The bytes
    /// copied; 0 at the end of the records; EFAULT where none could be copied
    /// although some were there to copy. Its fills render into the kernel's
    /// page (`seq_page`).
    pub(crate) fn read(
        &mut self,
        rendered: &[u8],
        pos: usize,
        len: usize,
        copy: impl FnMut(&[u8]) -> usize,
    ) -> Result<usize, Errno> {
        self.read_with_page(rendered, pos, len, seq_page(), copy)
    }

    /// [`Self::read`] on a kernel whose page is `page` bytes: the tests run
    /// it at x86_64's 4 KiB and at aarch64's 16 and 64 KiB, whatever page the
    /// host has.
    fn read_with_page(
        &mut self,
        rendered: &[u8],
        pos: usize,
        len: usize,
        page: usize,
        mut copy: impl FnMut(&[u8]) -> usize,
    ) -> Result<usize, Errno> {
        if len == 0 {
            return Ok(0);
        }
        if pos == 0 {
            self.next_record = 0;
            self.buffered.clear();
        }
        if pos != self.read_pos {
            self.traverse(rendered, pos);
            self.read_pos = pos;
        }
        let mut copy_up_to = |bytes: &[u8], limit: usize| {
            let offered = &bytes[..bytes.len().min(limit)];
            if offered.is_empty() {
                0
            } else {
                copy(offered).min(offered.len())
            }
        };
        let mut copied = 0;
        if !self.buffered.is_empty() {
            copied = copy_up_to(&self.buffered, len);
            self.buffered.drain(..copied);
        }
        if self.buffered.is_empty() {
            let fill = self.fill(rendered, len - copied, page);
            let taken = copy_up_to(&fill, len - copied);
            self.buffered = fill[taken..].to_vec();
            copied += taken;
        }
        if copied == 0 {
            return if self.buffered.is_empty() {
                Ok(0)
            } else {
                Err(Errno::EFAULT)
            };
        }
        self.read_pos += copied;
        // An iterator that has shown every record is at its position, as one
        // that traversed past the end is ([`Self::traverse`]).
        if self.buffered.is_empty() && !rendered.is_empty() && self.next_record >= rendered.len() {
            self.next_record = self.read_pos;
        }
        Ok(copied)
    }

    /// Whether `seq_lseek` to `offset` traverses: anywhere but where the
    /// iterator is.
    pub(crate) fn seek_traverses(&self, offset: usize) -> bool {
        offset != self.read_pos
    }

    /// `seq_lseek` to `offset` (fs/seq_file.c:309-342), SEEK_SET, or SEEK_CUR
    /// already added to the file position and found not negative: anywhere
    /// but where the iterator is, it traverses there, over `rendered`, the
    /// records the map's `show` renders now ([`Self::seek_traverses`]).
    pub(crate) fn seek(&mut self, rendered: &[u8], offset: usize) {
        if self.seek_traverses(offset) {
            self.traverse(rendered, offset);
            self.read_pos = offset;
        }
    }

    /// This state as a shared record sequence carries it between the
    /// processes a fork made where Detcore runs in each guest process
    /// (`ProcfsSequence`'s `read_pos` and `contents`): `m->read_pos`, and
    /// the buffered bytes, `None` while no record has been shown. The
    /// sequence has no place for `m->index`, so it carries a state only
    /// where the index follows from the other two: none shown, or shown up to
    /// `m->read_pos` plus the bytes buffered. That is every state but one a
    /// read leaves when it continues an iterator that traversed while the map
    /// had no records, after the map was written, without reaching the end
    /// of the map ([`Self::read_leaves_unshared`]). `None` for such a state.
    pub(crate) fn shared_form(&self) -> Option<(usize, Option<Vec<u8>>)> {
        if self.next_record == 0 {
            return Some((self.read_pos, None));
        }
        (self.next_record - self.buffered.len() == self.read_pos)
            .then(|| (self.read_pos, Some(self.buffered.clone())))
    }

    /// The state a shared record sequence carries ([`Self::shared_form`]).
    pub(crate) fn from_shared(read_pos: usize, buffered: Option<Vec<u8>>) -> Self {
        match buffered {
            None => Self {
                read_pos,
                next_record: 0,
                buffered: Vec::new(),
            },
            Some(buffered) => Self {
                read_pos,
                next_record: read_pos + buffered.len(),
                buffered,
            },
        }
    }

    /// Whether a read of up to `len` bytes at `pos`, over `rendered`, would
    /// leave a state no shared record sequence carries
    /// ([`Self::shared_form`]): it continues, with no traversal, an iterator
    /// that a read or a seek left at a position other than 0 while the map
    /// had no records, and the map has records now, which the read shows
    /// from the first.
    pub(crate) fn read_leaves_unshared(&self, rendered: &[u8], pos: usize, len: usize) -> bool {
        len != 0
            && pos != 0
            && pos == self.read_pos
            && self.next_record == 0
            && !rendered.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One record of `uid_m_show` (33 bytes).
    fn row(first: u32, lower: u32, count: u32) -> Vec<u8> {
        format!("{first:10} {lower:10} {count:10}\n").into_bytes()
    }

    /// A map of `n` single-id extents, `i` to `100000 + i`.
    fn map_of(n: u32) -> Vec<u8> {
        (0..n).flat_map(|i| row(i, 100_000 + i, 1)).collect()
    }

    /// Reads up to `len` bytes at `pos`, copying everything it is offered.
    fn read_all(cursor: &mut SeqCursor, rendered: &[u8], pos: usize, len: usize) -> Vec<u8> {
        let mut out = Vec::new();
        let result = cursor.read(rendered, pos, len, |bytes| {
            out.extend_from_slice(bytes);
            bytes.len()
        });
        assert_eq!(result, Ok(out.len()));
        out
    }

    // x86_64's page, and the 16 KiB and 64 KiB pages an aarch64 kernel can
    // have besides 4 KiB.
    const PAGE_4K: usize = 4 * 1024;
    const PAGE_16K: usize = 16 * 1024;
    const PAGE_64K: usize = 64 * 1024;

    /// Reads up to `len` bytes at `pos` on a kernel whose page is `page`
    /// bytes, copying everything it is offered.
    fn read_all_in(
        cursor: &mut SeqCursor,
        page: usize,
        rendered: &[u8],
        pos: usize,
        len: usize,
    ) -> Vec<u8> {
        let mut out = Vec::new();
        let result = cursor.read_with_page(rendered, pos, len, page, |bytes| {
            out.extend_from_slice(bytes);
            bytes.len()
        });
        assert_eq!(result, Ok(out.len()));
        out
    }

    #[test]
    fn records_are_lines_and_an_empty_map_has_none() {
        assert_eq!(records(b"").count(), 0);
        let map = map_of(3);
        let lines: Vec<&[u8]> = records(&map).collect();
        assert_eq!(lines.len(), 3);
        assert!(lines.iter().all(|line| line.len() == 33));
    }

    #[test]
    fn reads_continue_and_a_read_at_zero_starts_again() {
        let map = row(0, 1000, 1);
        let mut cursor = SeqCursor::default();
        assert_eq!(read_all(&mut cursor, &map, 0, 5), map[..5]);
        assert_eq!(read_all(&mut cursor, &map, 5, 100), map[5..]);
        assert_eq!(read_all(&mut cursor, &map, 33, 100), b"");
        assert_eq!(read_all(&mut cursor, &map, 0, 100), map);
    }

    #[test]
    fn a_positioned_read_after_the_map_is_written_continues_the_empty_iterator() {
        // pread(A, 5) on an unwritten map, the map written through B, then
        // pread(A, 5) again: the first traversal left the iterator at the
        // first record and at 5, so the second continues there and shows
        // the whole first row.
        let mut cursor = SeqCursor::default();
        assert_eq!(read_all(&mut cursor, b"", 5, 64), b"");
        let map = row(0, 0, 1);
        assert_eq!(read_all(&mut cursor, &map, 5, 64), map);
    }

    #[test]
    fn a_seek_traverses_when_it_happens_not_at_the_next_read() {
        // Read A while the map is empty, lseek(A, 5), write the map through
        // B, read A: the seek traversed the empty map, so the read shows the
        // whole first row.
        let mut cursor = SeqCursor::default();
        assert_eq!(read_all(&mut cursor, b"", 0, 64), b"");
        assert!(cursor.seek_traverses(5));
        cursor.seek(b"", 5);
        let map = row(0, 0, 1);
        assert_eq!(read_all(&mut cursor, &map, 5, 64), map);
        // The same seek after the write traverses the written map instead,
        // and the read gets the row from byte 5.
        let mut cursor = SeqCursor::default();
        cursor.seek(&map, 5);
        assert_eq!(read_all(&mut cursor, &map, 5, 64), map[5..]);
    }

    #[test]
    fn a_seek_to_where_the_iterator_is_keeps_what_it_buffered() {
        let map = row(0, 1000, 1);
        let mut cursor = SeqCursor::default();
        assert_eq!(read_all(&mut cursor, &map, 0, 5), map[..5]);
        assert!(!cursor.seek_traverses(5));
        // No records passed: a traversal would have found none, but this
        // seek does not traverse, so the buffered rest is still there.
        cursor.seek(b"", 5);
        assert_eq!(read_all(&mut cursor, &map, 5, 100), map[5..]);
    }

    #[test]
    fn a_zero_length_read_changes_nothing() {
        let map = row(0, 1000, 1);
        let mut cursor = SeqCursor::default();
        read_all(&mut cursor, &map, 0, 5);
        let before = cursor.clone();
        assert_eq!(cursor.read(&map, 17, 0, |_| unreachable!()), Ok(0));
        assert_eq!(cursor, before);
    }

    #[test]
    fn a_fill_stops_short_of_the_page() {
        // 124 rows are 4092 bytes; a 125th would reach the page's 4096.
        let map = map_of(200);
        let mut cursor = SeqCursor::default();
        let first = read_all_in(&mut cursor, PAGE_4K, &map, 0, 10_000);
        assert_eq!(first, map[..124 * 33]);
        let second = read_all_in(&mut cursor, PAGE_4K, &map, first.len(), 10_000);
        assert_eq!(second, map[124 * 33..]);
        // A traversal into a row buffers its rest, which the read copies
        // before a fill of up to 124 more rows.
        let mut cursor = SeqCursor::default();
        let from_100 = read_all_in(&mut cursor, PAGE_4K, &map, 100, 10_000);
        assert_eq!(from_100, map[100..132 + 124 * 33]);
    }

    #[test]
    fn a_200_extent_map_fills_one_read_on_a_16_or_64_kib_page() {
        // 200 rows are 6600 bytes, which one fill of a 16 KiB or 64 KiB page
        // holds whole, where x86_64's 4 KiB page stops at 124 rows (4092
        // bytes).
        let map = map_of(200);
        for page in [PAGE_16K, PAGE_64K] {
            let mut cursor = SeqCursor::default();
            let fill = read_all_in(&mut cursor, page, &map, 0, 10_000);
            assert_eq!(fill.len(), 200 * 33, "a {page}-byte page");
            assert_eq!(fill, map);
        }
        let mut cursor = SeqCursor::default();
        let fill = read_all_in(&mut cursor, PAGE_4K, &map, 0, 10_000);
        assert_eq!(fill, map[..124 * 33]);
    }

    #[test]
    fn a_fill_stops_short_of_a_16_kib_page() {
        // 496 rows are 16368 bytes; a 497th would reach the page's 16384.
        let map = map_of(2500);
        let mut cursor = SeqCursor::default();
        let first = read_all_in(&mut cursor, PAGE_16K, &map, 0, 100_000);
        assert_eq!(first.len(), 496 * 33);
        assert_eq!(first, map[..496 * 33]);
        let second = read_all_in(&mut cursor, PAGE_16K, &map, first.len(), 100_000);
        assert_eq!(second, map[496 * 33..2 * 496 * 33]);
        // A traversal into a row buffers its rest, which the read copies
        // before a fill of up to 496 more rows.
        let mut cursor = SeqCursor::default();
        let from_100 = read_all_in(&mut cursor, PAGE_16K, &map, 100, 100_000);
        assert_eq!(from_100, map[100..132 + 496 * 33]);
    }

    #[test]
    fn a_fill_stops_short_of_a_64_kib_page() {
        // 1985 rows are 65505 bytes; a 1986th would reach the page's 65536.
        let map = map_of(2500);
        let mut cursor = SeqCursor::default();
        let first = read_all_in(&mut cursor, PAGE_64K, &map, 0, 100_000);
        assert_eq!(first.len(), 1985 * 33);
        assert_eq!(first, map[..1985 * 33]);
        let second = read_all_in(&mut cursor, PAGE_64K, &map, first.len(), 100_000);
        assert_eq!(second, map[1985 * 33..]);
        // A traversal into a row buffers its rest, which the read copies
        // before a fill of up to 1985 more rows.
        let mut cursor = SeqCursor::default();
        let from_100 = read_all_in(&mut cursor, PAGE_64K, &map, 100, 100_000);
        assert_eq!(from_100, map[100..132 + 1985 * 33]);
    }

    #[test]
    fn the_read_renders_into_the_runtime_page() {
        // The read Detcore serves fills the page this kernel has: shorter
        // than the page with no room for one more row, and the same bytes as
        // a read told that page. On a 4 KiB x86_64 host this is the 4 KiB
        // fill; on a 16 or 64 KiB aarch64 host it runs that page's fill.
        let page = usize::try_from(crate::page::page_size()).expect("the page size fits in usize");
        // More rows than one page holds, and a read that wants more than a
        // page.
        let rows = u32::try_from(page / 33 + 2).expect("the rows fit in u32");
        let map = map_of(rows);
        let mut cursor = SeqCursor::default();
        let fill = read_all(&mut cursor, &map, 0, 2 * page);
        assert!(
            fill.len() < page && fill.len() + 33 >= page,
            "{} bytes on a {page}-byte page",
            fill.len()
        );
        let mut told = SeqCursor::default();
        assert_eq!(fill, read_all_in(&mut told, page, &map, 0, 2 * page));
    }

    #[test]
    fn a_read_that_its_buffer_satisfies_renders_the_next_row() {
        // seq_read_iter renders the next record even when the buffered bytes
        // filled the read, and the next read copies that record before its
        // own fill: 125 rows in one read.
        let map = map_of(200);
        let mut cursor = SeqCursor::default();
        assert_eq!(read_all_in(&mut cursor, PAGE_4K, &map, 0, 40), map[..40]);
        assert_eq!(read_all_in(&mut cursor, PAGE_4K, &map, 40, 26), map[40..66]);
        let next = read_all_in(&mut cursor, PAGE_4K, &map, 66, 10_000);
        assert_eq!(next, map[66..66 + 33 + 124 * 33]);
    }

    #[test]
    fn a_faulting_copy_keeps_the_fill() {
        // A fill no byte of which could be copied stays buffered, and the
        // position does not move: the next read copies that fill before one
        // of its own, so it returns more rows than one fill's 124.
        let map = map_of(200);
        let mut cursor = SeqCursor::default();
        assert_eq!(read_all_in(&mut cursor, PAGE_4K, &map, 0, 33), map[..33]);
        assert_eq!(
            cursor.read_with_page(&map, 33, 10_000, PAGE_4K, |_| 0),
            Err(Errno::EFAULT)
        );
        assert_eq!(
            read_all_in(&mut cursor, PAGE_4K, &map, 33, 10_000),
            map[33..]
        );
        // A copy that stops partway keeps the rest.
        let map = map_of(3);
        let mut cursor = SeqCursor::default();
        assert_eq!(
            cursor.read(&map, 0, 99, |bytes| bytes.len().min(10)),
            Ok(10)
        );
        assert_eq!(read_all(&mut cursor, &map, 10, 99), map[10..]);
    }

    #[test]
    fn the_shared_form_carries_what_reads_and_seeks_leave() {
        let map = map_of(3);
        let mut cursor = SeqCursor::default();
        let round_trips = |cursor: &SeqCursor| {
            let (read_pos, buffered) = cursor.shared_form().expect("shared");
            SeqCursor::from_shared(read_pos, buffered) == *cursor
        };
        assert!(round_trips(&cursor));
        read_all(&mut cursor, &map, 0, 40);
        assert!(round_trips(&cursor));
        cursor.seek(&map, 70);
        assert!(round_trips(&cursor));
        cursor.seek(&map, 1000);
        assert!(round_trips(&cursor));
        // A traversal of the empty map, and the read that continues it once
        // the map is written and reaches its end.
        let mut cursor = SeqCursor::default();
        cursor.seek(b"", 5);
        assert!(round_trips(&cursor));
        assert!(cursor.read_leaves_unshared(&map, 5, 200));
        read_all(&mut cursor, &map, 5, 200);
        assert!(round_trips(&cursor));
        // The one state it cannot carry: that read stopping short of the end.
        let mut cursor = SeqCursor::default();
        cursor.seek(b"", 5);
        read_all(&mut cursor, &map, 5, 10);
        assert_eq!(cursor.shared_form(), None);
    }
}
