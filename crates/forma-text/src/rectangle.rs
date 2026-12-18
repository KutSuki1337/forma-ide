//! Rectangular selection in zero-based logical text cells. A core cell is
//! not a device pixel, shaped glyph advance, or reordered bidi position.
//! Extended grapheme clusters, not UTF-8 bytes/scalars, are indivisible.
use crate::{
    BatchResult, Document, EditBatchPlan, Error, Revision, TextEdit, MAX_BATCH_BYTES,
    MAX_BATCH_EDITS, MAX_BATCH_TEXT_BYTES,
};
use std::{
    fmt,
    ops::Range,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

pub const MAX_RECT_COLUMN: u64 = 1024 * 1024;
pub const MAX_RECT_LINE_BYTES: u64 = 1024 * 1024;
pub const MAX_RECT_SCAN_BYTES: u64 = 4 * 1024 * 1024;
pub const MAX_RECT_TAB_WIDTH: u8 = 32;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CellPoint {
    pub row: u64,
    pub column: u64,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RectangleBounds {
    /// Rows are inclusive; cells are half-open [left, right).
    pub top: u64,
    pub bottom: u64,
    pub left: u64,
    pub right: u64,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RectangleRow {
    pub row: u64,
    /// Existing normalized UTF-8 bytes, not including a line separator.
    pub range: Range<u64>,
    /// Actual selected/caret cell boundaries after grapheme and tab snapping.
    pub start_cell: u64,
    pub end_cell: u64,
    pub line_cells: u64,
    /// Virtual cells between the end of real text and the requested left edge.
    pub pad_left: u64,
    /// Virtual cells inside the requested rectangle, never part of range.
    pub pad_right: u64,
}

#[derive(Clone)]
pub struct RectangleSelection {
    base: Arc<Revision>,
    anchor: CellPoint,
    active: CellPoint,
    bounds: RectangleBounds,
    rows: Vec<RectangleRow>,
}

impl fmt::Debug for RectangleSelection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RectangleSelection")
            .field("anchor", &self.anchor)
            .field("active", &self.active)
            .field("bounds", &self.bounds)
            .field("rows", &self.rows.len())
            .finish_non_exhaustive()
    }
}
impl RectangleSelection {
    pub fn anchor(&self) -> CellPoint {
        self.anchor
    }
    pub fn active(&self) -> CellPoint {
        self.active
    }
    pub fn bounds(&self) -> RectangleBounds {
        self.bounds
    }
    pub fn rows(&self) -> &[RectangleRow] {
        &self.rows
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RectanglePadding {
    /// Short rows insert at their real end, without supplying virtual text.
    Clamp,
    /// Insert ASCII spaces before *nonempty* text pasted in virtual cells.
    Space,
}
#[derive(Clone, Copy, Debug)]
pub enum RectangleText<'a> {
    /// The same single-line text for each row.
    Uniform(&'a str),
    /// Exactly one single-line string per source row, in ascending row order.
    Rows(&'a [&'a str]),
}

fn active(cancel: &AtomicBool) -> Result<(), Error> {
    if cancel.load(Ordering::Relaxed) {
        Err(Error::Cancelled)
    } else {
        Ok(())
    }
}

fn line_geometry(
    normalized: &str,
    row: u64,
    start: u64,
    bounds: RectangleBounds,
    tab: u64,
    cancel: &AtomicBool,
) -> Result<RectangleRow, Error> {
    let (left, right) = (bounds.left, bounds.right);
    let mut col = 0;
    let mut beginning = None;
    let mut ending = None;
    for (count, (byte, cluster)) in normalized.grapheme_indices(true).enumerate() {
        if count.is_multiple_of(256) {
            active(cancel)?;
        }
        let edge = if cluster == "\t" {
            col + tab - col % tab
        } else {
            // Standard, non-CJK width per extended grapheme. A standalone
            // zero-width cluster still owns one selectable fallback cell.
            col + UnicodeWidthStr::width(cluster).max(1) as u64
        };
        let idx = byte as u64;
        let next = (byte + cluster.len()) as u64;
        if beginning.is_none() && left < edge {
            beginning = if left == right && left - col > edge - left {
                Some((next, edge)) // Equal distance favors the leading edge.
            } else {
                Some((idx, col))
            };
        }
        if ending.is_none() && left != right && right <= edge {
            ending = Some(if right == col {
                (idx, col)
            } else {
                (next, edge)
            });
        }
        col = edge;
    }
    let eof = (normalized.len() as u64, col);
    let (lo, start_cell) = beginning.unwrap_or(eof);
    let (hi, end_cell) = if left == right {
        (lo, start_cell)
    } else {
        ending.unwrap_or(eof)
    };
    Ok(RectangleRow {
        row,
        range: (start + lo)..(start + hi),
        start_cell,
        end_cell,
        line_cells: col,
        pad_left: left.saturating_sub(col),
        pad_right: right.saturating_sub(left.max(col)),
    })
}

// Edits can create a *new* grapheme over the logical caret, e.g. inserting
// ZWJ between existing emoji. Snap to the new trailing grapheme edge, on
// the prepared result. A logical line boundary is always a safe caret.
fn trailing_caret(
    revision: &Revision,
    at: u64,
    scanned: &mut u64,
    cancel: &AtomicBool,
) -> Result<u64, Error> {
    active(cancel)?;
    let (row, _) = revision
        .rope
        .position(at)
        .ok_or(Error::InvalidRange { start: at, end: at })?;
    let range = revision
        .rope
        .row_range(row)
        .ok_or(Error::InvalidRange { start: at, end: at })?;
    if at == range.start || at == range.end {
        return Ok(at);
    }
    let bytes = range.end - range.start;
    *scanned += bytes;
    if bytes > MAX_RECT_LINE_BYTES + MAX_BATCH_TEXT_BYTES as u64
        || *scanned > MAX_RECT_SCAN_BYTES + MAX_BATCH_BYTES as u64
    {
        return Err(Error::Limit(
            "превышен лимит проверки новых границ прямоугольника",
        ));
    }
    let start = range.start;
    let row = revision.rope.range_text(range);
    let offset = (at - start) as usize;
    for (count, (byte, cluster)) in row.grapheme_indices(true).enumerate() {
        if count.is_multiple_of(256) {
            active(cancel)?;
        }
        if byte == offset {
            return Ok(at);
        }
        let edge = byte + cluster.len();
        if edge > offset {
            return Ok(start + edge as u64);
        }
    }
    Err(Error::InvalidRange { start: at, end: at })
}

impl Document {
    /// Plan a rectangle over original logical rows. Nonzero-width edges
    /// inside a cluster snap out; a zero-width caret snaps to the nearer
    /// cluster edge, leading on ties. A tab occupies the cells up to the
    /// next stop. Clusters use narrow-ambiguous Unicode width individually;
    /// shaping/ligatures, font metrics and bidi reordering belong to the UI.
    ///
    /// Reversed corners are preserved for interaction and normalized for
    /// scanning. Short rows stay virtual until an optional padded edit.
    /// Oversized spans/rows are rejected before materializing the selected
    /// line fragments; no full-document flattening is required.
    pub fn rectangle(
        &self,
        anchor: CellPoint,
        active_point: CellPoint,
        tab_width: u8,
        cancel: &AtomicBool,
    ) -> Result<RectangleSelection, Error> {
        active(cancel)?;
        if !(1..=MAX_RECT_TAB_WIDTH).contains(&tab_width) {
            return Err(Error::InvalidRectangle(
                "ширина табуляции должна быть от 1 до 32 ячеек",
            ));
        }
        let bounds = RectangleBounds {
            top: anchor.row.min(active_point.row),
            bottom: anchor.row.max(active_point.row),
            left: anchor.column.min(active_point.column),
            right: anchor.column.max(active_point.column),
        };
        if bounds.bottom >= self.line_count() {
            return Err(Error::InvalidRectangle(
                "строка прямоугольника за пределами буфера",
            ));
        }
        if bounds.right > MAX_RECT_COLUMN {
            return Err(Error::Limit(
                "колонка прямоугольника превышает 1 048 576 ячеек",
            ));
        }
        let count = bounds.bottom - bounds.top + 1;
        if count > MAX_BATCH_EDITS as u64 {
            return Err(Error::Limit("прямоугольник превышает 1024 строки"));
        }

        // Bound both individual line size and total original bytes before
        // allocating line contents or doing expensive grapheme segmentation.
        let mut scanned = 0;
        let mut amounts = Vec::with_capacity(count as usize);
        for row in bounds.top..=bounds.bottom {
            active(cancel)?;
            let r = self
                .current
                .rope
                .row_range(row)
                .ok_or(Error::InvalidRectangle(
                    "строка прямоугольника за пределами буфера",
                ))?;
            let n = r.end - r.start;
            if n > MAX_RECT_LINE_BYTES {
                return Err(Error::Limit("строка прямоугольника превышает 1 МиБ"));
            }
            scanned += n;
            if scanned > MAX_RECT_SCAN_BYTES {
                return Err(Error::Limit(
                    "исходный текст прямоугольника превышает 4 МиБ",
                ));
            }
            amounts.push((row, r));
        }
        let mut result = RectangleSelection {
            base: self.current.clone(),
            anchor,
            active: active_point,
            bounds,
            rows: Vec::with_capacity(count as usize),
        };
        for (row, r) in amounts {
            active(cancel)?;
            let start = r.start;
            let text = self.current.rope.range_text(r);
            result.rows.push(line_geometry(
                &text,
                row,
                start,
                bounds,
                u64::from(tab_width),
                cancel,
            )?);
        }
        active(cancel)?;
        Ok(result)
    }

    /// Convert a validated same-revision rectangle into one normal batch.
    /// Never pads deletions; optional padding only spans cells before the
    /// requested first column, not empty virtual cells on the right.
    pub fn prepare_rectangle_edit(
        &self,
        selection: &RectangleSelection,
        text: RectangleText<'_>,
        padding: RectanglePadding,
        cancel: &AtomicBool,
    ) -> Result<EditBatchPlan, Error> {
        active(cancel)?;
        if !Arc::ptr_eq(&self.current, &selection.base) {
            return Err(Error::StaleEdit);
        }
        if matches!(text, RectangleText::Rows(rows) if rows.len() != selection.rows.len()) {
            return Err(Error::InvalidRectangle(
                "число строк текста не совпадает с прямоугольником",
            ));
        }
        let mut total = 0;
        let mut pieces = Vec::with_capacity(selection.rows.len());
        for (i, row) in selection.rows.iter().enumerate() {
            active(cancel)?;
            let value = match text {
                RectangleText::Uniform(s) => s,
                RectangleText::Rows(rows) => rows[i],
            };
            let spaces = if value.is_empty() || padding == RectanglePadding::Clamp {
                0
            } else {
                row.pad_left as usize
            };
            if value.len() > MAX_BATCH_TEXT_BYTES.saturating_sub(spaces) {
                return Err(Error::Limit("строка текста с отступом превышает 1 МиБ"));
            }
            total += spaces + value.len();
            if total > MAX_BATCH_BYTES {
                return Err(Error::Limit("суммарный текст с отступом превышает 4 МиБ"));
            }
            if value.contains(['\n', '\r']) {
                return Err(Error::InvalidRectangle(
                    "текст одной строки прямоугольника не может содержать перевод строки",
                ));
            }
            pieces.push((row.range.clone(), spaces, value));
        }
        let mut edits = Vec::with_capacity(pieces.len());
        for (range, spaces, value) in pieces {
            active(cancel)?;
            let mut s = String::with_capacity(spaces + value.len());
            s.extend(std::iter::repeat_n(' ', spaces));
            s.push_str(value);
            edits.push(TextEdit { range, text: s });
        }
        let mut plan = self.prepare_edit_batch(&edits, cancel)?;
        if plan.report().changed {
            let mut scanned = 0;
            plan.map_carets(|revision, at| trailing_caret(revision, at, &mut scanned, cancel))?;
        }
        active(cancel)?;
        Ok(plan)
    }

    pub fn edit_rectangle(
        &mut self,
        selection: &RectangleSelection,
        text: RectangleText<'_>,
        padding: RectanglePadding,
        cancel: &AtomicBool,
    ) -> Result<BatchResult, Error> {
        let plan = self.prepare_rectangle_edit(selection, text, padding, cancel)?;
        active(cancel)?;
        self.apply_edit_batch(plan)
    }
}
