//! Optional incremental sparse line map for the *physical byte* view. This
//! counts ASCII CR, LF and CRLF, including across chunk/piece boundaries.
//! It is suitable for UTF-8/ASCII-compatible single-byte encodings; do not
//! use it as a UTF-16 line map. A window never needs this index to be built.
use super::{check_cancel, Block, Error, PagedDocument, Snapshot};
use std::sync::{atomic::AtomicBool, Arc};

const BASE_STRIDE: u64 = 4 * 1024 * 1024;
const MAX_CHECKPOINTS: u64 = 65_536;

#[derive(Clone, Copy, Debug, Default)]
struct Point {
    byte: u64,
    row: u64,
    row_start: u64,
    pending_cr: bool,
}

impl Point {
    fn new_row(&mut self, emit: &mut impl FnMut(u64, u64) -> bool) -> bool {
        self.row += 1;
        self.row_start = self.byte;
        emit(self.row, self.byte)
    }
    fn finish_cr(&mut self, emit: &mut impl FnMut(u64, u64) -> bool) -> bool {
        if self.pending_cr {
            self.pending_cr = false;
            self.new_row(emit)
        } else {
            true
        }
    }
    fn zeros(&mut self, n: u64, emit: &mut impl FnMut(u64, u64) -> bool) -> bool {
        if n > 0 && !self.finish_cr(emit) {
            return false;
        }
        self.byte += n;
        true
    }
    fn bytes(&mut self, mut raw: &[u8], emit: &mut impl FnMut(u64, u64) -> bool) -> bool {
        while !raw.is_empty() {
            if self.pending_cr {
                if raw[0] == b'\n' {
                    self.byte += 1;
                    self.pending_cr = false;
                    if !self.new_row(emit) {
                        return false;
                    }
                    raw = &raw[1..];
                    continue;
                }
                if !self.finish_cr(emit) {
                    return false;
                }
            }
            let n = raw
                .iter()
                .position(|b| matches!(b, b'\r' | b'\n'))
                .unwrap_or(raw.len());
            self.byte += n as u64;
            raw = &raw[n..];
            if let Some((&eol, rest)) = raw.split_first() {
                self.byte += 1;
                if eol == b'\r' {
                    self.pending_cr = true;
                } else if !self.new_row(emit) {
                    return false;
                }
                raw = rest;
            }
        }
        true
    }
    fn consume(&mut self, block: Block<'_>, emit: &mut impl FnMut(u64, u64) -> bool) -> bool {
        match block {
            Block::Bytes(bytes) => self.bytes(bytes, emit),
            Block::Zeros(n) => self.zeros(n, emit),
        }
    }
}

/// A bounded map anchored to one immutable overlay revision. Advancing the
/// index is explicit and interruptible. It never stores one offset per line.
#[derive(Debug)]
pub struct SparseLineIndex {
    revision: Arc<Snapshot>,
    total: u64,
    stride: u64,
    points: Vec<Point>,
    head: Point,
}
impl SparseLineIndex {
    pub fn scanned_bytes(&self) -> u64 {
        self.head.byte
    }
    pub fn total_bytes(&self) -> u64 {
        self.total
    }
    pub fn is_complete(&self) -> bool {
        self.head.byte == self.total
    }
    /// Includes the initial line even for an empty document. A trailing CR
    /// at a partial scan boundary is counted only after disambiguation.
    pub fn known_line_count(&self) -> u64 {
        self.head.row + 1
    }
    pub fn checkpoint_count(&self) -> usize {
        self.points.len()
    }
}

impl PagedDocument {
    /// O(1); does not read the file. Changes which return to this exact undo
    /// revision can reuse its index. Other revisions must start a fresh map.
    pub fn new_line_index(&self) -> SparseLineIndex {
        let total = self.len_bytes();
        let stride = BASE_STRIDE.max(total.div_ceil(MAX_CHECKPOINTS));
        SparseLineIndex {
            revision: self.current.clone(),
            total,
            stride,
            points: vec![Point::default()],
            head: Point::default(),
        }
    }

    fn validate_index(&self, index: &SparseLineIndex, cancel: &AtomicBool) -> Result<(), Error> {
        check_cancel(cancel)?;
        if !Arc::ptr_eq(&self.current, &index.revision) {
            return Err(Error::StaleIndex);
        }
        self.verify()
    }

    /// Examine no more than `budget` logical bytes; return actual advance.
    /// No synchronous full-file scan is necessary. A cancellation or failed
    /// access leaves the last successful index prefix intact.
    pub fn index_next(
        &self,
        index: &mut SparseLineIndex,
        budget: u64,
        cancel: &AtomicBool,
    ) -> Result<u64, Error> {
        self.validate_index(index, cancel)?;
        let from = index.head.byte;
        let end = from.saturating_add(budget).min(index.total);
        if from == end {
            return Ok(0);
        }
        let mut head = index.head;
        let mut staged = Vec::new();
        self.visit_blocks(from..end, cancel, |event| {
            let len = match &event {
                Block::Bytes(b) => b.len() as u64,
                Block::Zeros(n) => *n,
            };
            let mut used = 0;
            while used < len {
                check_cancel(cancel)?;
                let room = index.stride - head.byte % index.stride;
                let n = room.min(len - used);
                let mut all = |_, _| true;
                match &event {
                    Block::Bytes(b) => {
                        head.bytes(&b[used as usize..(used + n) as usize], &mut all);
                    }
                    Block::Zeros(_) => {
                        head.zeros(n, &mut all);
                    }
                }
                used += n;
                if n == room {
                    staged.push(head);
                }
            }
            Ok(true)
        })?;
        if end == index.total {
            head.finish_cr(&mut |_, _| true);
            if staged.last().is_some_and(|p| p.byte == end) {
                *staged.last_mut().unwrap() = head;
            }
        }
        index.points.extend(staged);
        index.head = head;
        Ok(end - from)
    }

    /// Look up the byte offset of an indexed row. None means it does not
    /// exist in the indexed prefix. Use is_complete() to distinguish EOF.
    pub fn indexed_line_start(
        &self,
        index: &SparseLineIndex,
        row: u64,
        cancel: &AtomicBool,
    ) -> Result<Option<u64>, Error> {
        self.validate_index(index, cancel)?;
        if row > index.head.row {
            return Ok(None);
        }
        if row == index.head.row {
            return Ok(Some(index.head.row_start));
        }
        let at = index
            .points
            .partition_point(|p| p.row <= row)
            .saturating_sub(1);
        let mut p = index.points[at];
        if row == p.row {
            return Ok(Some(p.row_start));
        }
        let stop = index.points.get(at + 1).map_or(index.head.byte, |p| p.byte);
        let mut found = None;
        self.visit_blocks(p.byte..stop, cancel, |b| {
            Ok(p.consume(b, &mut |r, pos| {
                if r == row {
                    found = Some(pos);
                    false
                } else {
                    true
                }
            }))
        })?;
        Ok(found)
    }

    /// (row, physical byte column) at an offset within the scanned prefix.
    /// At the LF byte of a CRLF the preceding row still applies. An unresolved
    /// trailing CR at an incomplete prefix yields None until the next scan.
    pub fn indexed_position(
        &self,
        index: &SparseLineIndex,
        offset: u64,
        cancel: &AtomicBool,
    ) -> Result<Option<(u64, u64)>, Error> {
        self.validate_index(index, cancel)?;
        if offset > index.total {
            return Err(Error::InvalidByteRange {
                start: offset,
                end: offset,
            });
        }
        if offset > index.head.byte {
            return Ok(None);
        }
        let mut p = if offset == index.head.byte {
            index.head
        } else {
            index.points[index
                .points
                .partition_point(|p| p.byte <= offset)
                .saturating_sub(1)]
        };
        if p.byte < offset {
            self.visit_blocks(p.byte..offset, cancel, |b| {
                Ok(p.consume(b, &mut |_, _| true))
            })?;
        }
        if p.pending_cr {
            if offset == index.head.byte && !index.is_complete() {
                return Ok(None);
            }
            if offset == index.total || self.read_bounded(offset, 1)?[0] != b'\n' {
                p.finish_cr(&mut |_, _| true);
            }
        }
        Ok(Some((p.row, offset - p.row_start)))
    }
}
