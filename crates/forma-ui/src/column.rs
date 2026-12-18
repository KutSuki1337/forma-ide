//! Explicit logical-cell grid. Coordinates never pretend to be the proportional
//! shaped view's pixel widths. Bounds keep pointer-preview work predictable.
use super::{multi::Caret, Model, SourcePosition};
use forma_text::{CellPoint, Document, RectanglePadding, RectangleSelection, RectangleText};
use std::ops::Range;
use std::sync::atomic::AtomicBool;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

pub const TAB: u8 = 4;
pub const COLUMN_LIMIT: u64 = 16_384;
const ROW_LIMIT: u64 = 64;
const LINE_LIMIT: u64 = 16 * 1024;
const SCAN_LIMIT: u64 = 128 * 1024;
const INSERT_LIMIT: usize = 256 * 1024;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Bookmark {
    pub anchor: CellPoint,
    pub active: CellPoint,
    pub padding: RectanglePadding,
    pub first_cell: u64,
}
pub struct Block {
    pub armed: bool,
    pub mark: Bookmark,
    pub selection: RectangleSelection,
}
pub fn cells(s: &str) -> impl Iterator<Item = (Range<u64>, usize, &str)> {
    let mut col = 0;
    s.grapheme_indices(true).map(move |(byte, cluster)| {
        let start = col;
        col += if cluster == "\t" {
            u64::from(TAB) - col % u64::from(TAB)
        } else {
            UnicodeWidthStr::width(cluster).max(1) as u64
        };
        (start..col, byte, cluster)
    })
}
fn line_bounds(doc: &Document, row: u64) -> Option<Range<u64>> {
    let a = doc.offset_at(row, 0)?;
    let b = doc.offset_at(row, u64::MAX)?;
    (b - a <= LINE_LIMIT).then_some(a..b)
}
pub fn line(doc: &Document, row: u64) -> Option<(u64, String)> {
    let r = line_bounds(doc, row)?;
    let start = r.start;
    Some((start, doc.slice(r).ok()?))
}
pub fn cell_at(doc: &Document, row: u64, scalar: u64) -> Option<u64> {
    let (start, s) = line(doc, row)?;
    let offset = doc.offset_at(row, scalar)? - start;
    let mut end = 0;
    for (r, byte, cluster) in cells(&s) {
        if offset < (byte + cluster.len()) as u64 {
            return Some(r.start);
        }
        end = r.end;
    }
    Some(end)
}
impl Model {
    pub fn column_point(&self) -> Option<CellPoint> {
        let (row, col) = self.pos();
        Some(CellPoint {
            row,
            column: cell_at(&self.doc, row, col)?,
        })
    }
    fn column_bounds(&self, a: CellPoint, b: CellPoint) -> bool {
        let (top, bottom) = (a.row.min(b.row), a.row.max(b.row));
        if bottom >= self.doc.line_count()
            || bottom - top >= ROW_LIMIT
            || a.column.max(b.column) > COLUMN_LIMIT
        {
            return false;
        }
        let v = self.fold_view();
        let (Some(SourcePosition::Visible(first)), Some(SourcePosition::Visible(last))) =
            (v.display_row(top), v.display_row(bottom))
        else {
            return false;
        };
        if last - first != bottom - top {
            return false;
        }
        let mut bytes = 0;
        for r in top..=bottom {
            let Some(range) = line_bounds(&self.doc, r) else {
                return false;
            };
            bytes += range.end - range.start;
            if bytes > SCAN_LIMIT {
                return false;
            }
        }
        true
    }
    fn block_problem(&mut self) {
        if let Some(b) = &mut self.block {
            b.armed = false;
        }
        self.err(self.lang.t(
            "Column limit or folded rows: choose a valid range before editing",
            "Лимит столбца или скрытые строки: перед правкой выберите допустимый диапазон",
            "列选区超限或跨越折叠行；编辑前请重新选择范围",
        ));
    }
    fn set_block(&mut self, mark: Bookmark) -> bool {
        if self.page.is_some() || self.busy || !self.column_bounds(mark.anchor, mark.active) {
            self.block_problem();
            return false;
        }
        let Ok(selection) =
            self.doc
                .rectangle(mark.anchor, mark.active, TAB, &AtomicBool::new(false))
        else {
            self.block_problem();
            return false;
        };
        let row = &selection.rows()[(mark.active.row - selection.bounds().top) as usize];
        let at = if mark.active.column < mark.anchor.column {
            row.range.start
        } else {
            row.range.end
        };
        self.select_to(at, false);
        self.extras.clear();
        self.block = Some(Block {
            mark,
            selection,
            armed: true,
        });
        self.notice = None;
        self.preedit.clear();
        true
    }
    pub(super) fn restore_block(&mut self, state: Option<Bookmark>) {
        self.block = None;
        if let Some(b) = state {
            self.set_block(b);
        }
    }
    pub fn start_block(&mut self, point: CellPoint) -> bool {
        let first = self
            .block
            .as_ref()
            .map(|b| b.mark.first_cell)
            .or_else(|| {
                if self.first_col == 0 {
                    Some(0)
                } else {
                    cell_at(&self.doc, point.row, self.first_col)
                }
            })
            .unwrap_or(0);
        let padding = self
            .block
            .as_ref()
            .map_or(RectanglePadding::Clamp, |b| b.mark.padding);
        self.set_block(Bookmark {
            anchor: point,
            active: point,
            padding,
            first_cell: first,
        })
    }
    pub fn toggle_block(&mut self) {
        if self.block.take().is_none() {
            if let Some(p) = self.column_point() {
                self.start_block(p);
            } else {
                self.block_problem();
            }
        }
    }
    pub fn block_to(&mut self, p: CellPoint, extend: bool) {
        if let Some(b) = &self.block {
            let mut m = b.mark;
            if b.armed && m.active == p && (extend || m.anchor == p) {
                return;
            }
            if !extend {
                m.anchor = p;
            }
            m.active = p;
            self.set_block(m);
        }
    }
    pub fn block_step(&mut self, dx: i64, dy: i64, extend: bool) {
        let Some(b) = &self.block else {
            return;
        };
        let a = b.mark.active;
        let row = self.fold_view().move_visible(a.row, dy).unwrap_or(a.row);
        self.block_to(
            CellPoint {
                row,
                column: a.column.saturating_add_signed(dx).min(COLUMN_LIMIT),
            },
            extend,
        );
    }
    pub fn toggle_pad(&mut self) {
        if let Some(b) = &mut self.block {
            b.mark.padding = match b.mark.padding {
                RectanglePadding::Clamp => RectanglePadding::Space,
                RectanglePadding::Space => RectanglePadding::Clamp,
            };
            self.notice = None;
        }
    }
    pub fn block_copy(&self) -> Option<String> {
        let b = self.block.as_ref()?;
        if !b.armed || b.selection.rows().iter().all(|r| r.range.is_empty()) {
            return None;
        }
        let mut out = String::new();
        for (i, r) in b.selection.rows().iter().enumerate() {
            if i != 0 {
                out.push('\n');
            }
            out.push_str(&self.doc.slice(r.range.clone()).ok()?);
        }
        Some(out)
    }
    pub fn block_no_newline(&mut self) {
        self.err(self.lang.t(
            "Use Esc to insert a line break; column edits stay within rows",
            "Чтобы вставить новую строку, нажмите Esc. Столбец изменяет текст внутри строк",
            "按 Esc 后可插入换行；列编辑只修改各行内部",
        ));
    }
    pub fn block_erase(&mut self, back: bool) {
        let Some(b) = &self.block else {
            return;
        };
        if !b.armed {
            self.block_problem();
            return;
        }
        let original = b.mark;
        if original.anchor.column == original.active.column {
            let at = original.active.column;
            let col = if back {
                at.saturating_sub(1)
            } else {
                (at + 1).min(COLUMN_LIMIT)
            };
            if col == at {
                return;
            }
            let mut m = original;
            m.active.column = col;
            if !self.set_block(m) {
                return;
            }
        }
        let changed = self.block_input_impl("", Some(original));
        if !changed && self.block.as_ref().is_some_and(|b| b.mark != original) {
            let notice = self.notice.take();
            self.set_block(original);
            self.notice = notice;
        }
    }
    pub fn block_input(&mut self, s: &str) {
        self.block_input_impl(s, None);
    }
    fn block_input_impl(&mut self, s: &str, before_mark: Option<Bookmark>) -> bool {
        let Some(b) = &self.block else {
            return false;
        };
        if !b.armed || !self.column_bounds(b.mark.anchor, b.mark.active) {
            self.block_problem();
            return false;
        }
        let mut before = self.selection();
        if let Some(mark) = before_mark {
            before.block = Some(mark);
        }
        let before_top = self.source_at_top();
        let n = b.selection.rows().len();
        let multiline = s.contains(['\n', '\r']);
        let too_big =
            s.len() > INSERT_LIMIT || (!multiline && s.len().saturating_mul(n) > INSERT_LIMIT);
        if too_big {
            self.err(self.lang.t(
                "Column input exceeds 256 KiB; nothing changed",
                "Лимит ввода в столбец 256 КиБ; изменений нет",
                "列输入超过 256 KiB；未作更改",
            ));
            return false;
        }
        let normalized;
        let rows;
        let value = if multiline {
            normalized = s.replace("\r\n", "\n").replace('\r', "\n");
            rows = normalized.split('\n').take(n + 1).collect::<Vec<_>>();
            if rows.len() != n {
                self.err(self.lang.t(
                    "Clipboard row count must match the column selection; nothing changed",
                    "Число строк буфера должно совпадать с выделением; изменений нет",
                    "剪贴板行数须与列选区一致；未作更改",
                ));
                return false;
            }
            RectangleText::Rows(&rows)
        } else {
            RectangleText::Uniform(s)
        };
        let actual_bytes: u64 = b
            .selection
            .rows()
            .iter()
            .enumerate()
            .map(|(i, row)| {
                let item = match value {
                    RectangleText::Uniform(v) => v,
                    RectangleText::Rows(rows) => rows[i],
                };
                item.len() as u64
                    + if !item.is_empty() && b.mark.padding == RectanglePadding::Space {
                        row.pad_left
                    } else {
                        0
                    }
            })
            .sum();
        if actual_bytes > INSERT_LIMIT as u64 {
            self.err(self.lang.t(
                "Column input with padding exceeds 256 KiB; nothing changed",
                "С отступами превышен лимит 256 КиБ; изменений нет",
                "补空格后超过 256 KiB；未作更改",
            ));
            return false;
        }
        let active = (b.mark.active.row - b.selection.bounds().top) as usize;
        let out =
            self.doc
                .edit_rectangle(&b.selection, value, b.mark.padding, &AtomicBool::new(false));
        match out {
            Ok(r) if r.changed => {
                self.block = None;
                let mut cs: Vec<_> = r.carets.into_iter().map(Caret::point).collect();
                let primary = cs.remove(active);
                cs.insert(0, primary);
                self.assign(cs);
                if self.undo.len() >= 256 {
                    self.undo.remove(0);
                }
                self.undo.push((before, self.selection()));
                self.redo.clear();
                self.edited(before_top);
                true
            }
            Ok(_) => false,
            Err(_) => {
                self.err(self.lang.t(
                    "Column edit was not applied; check the encoding and selection limits",
                    "Столбец не изменён: проверьте кодировку и лимиты выделения",
                    "列编辑未应用；请检查编码和选区上限",
                ));
                false
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn p(row: u64, column: u64) -> CellPoint {
        CellPoint { row, column }
    }
    fn model() -> Model {
        let mut m = Model::new();
        m.doc = Document::from_bytes("ab\t界z\r\n中e\u{301}r\rx\n\r\nabcdefgh".as_bytes()).unwrap();
        m
    }
    #[test]
    fn native_display_cells_and_physical_ranges_share_tab_and_grapheme_boundaries() {
        let m = model();
        assert_eq!(
            cells("ab\t界z").map(|(r, _, _)| r).collect::<Vec<_>>(),
            [0..1, 1..2, 2..4, 4..6, 6..7]
        );
        assert_eq!(
            cells("中e\u{301}r").map(|(r, _, _)| r).collect::<Vec<_>>(),
            [0..2, 2..3, 3..4]
        );
        for row in 0..m.doc.line_count() {
            let (base, s) = line(&m.doc, row).unwrap();
            for (r, byte, g) in cells(&s) {
                let a = p(row, r.start);
                let b = p(row, r.end);
                let whole = m.doc.rectangle(a, b, TAB, &AtomicBool::new(false)).unwrap();
                assert_eq!(
                    whole.rows()[0].range,
                    base + byte as u64..base + (byte + g.len()) as u64
                );
            }
        }
    }
    #[test]
    fn reverse_rectangle_copy_explicit_padding_one_undo_redo_and_orientation() {
        let mut m = model();
        let raw = m.doc.to_bytes().unwrap();
        m.start_block(p(4, 5));
        m.block_to(p(0, 2), true);
        assert_eq!(m.block_copy().as_deref(), Some("\t界\ne\u{301}r\n\n\ncde"));
        m.block_input("m\nn");
        assert_eq!(m.doc.to_bytes().unwrap(), raw);
        m.block_input("Q");
        assert_eq!(m.doc.text(), "abQz\n中Q\nxQ\nQ\nabQfgh");
        assert_eq!(m.extras.len(), 4);
        m.history(true);
        assert_eq!(m.doc.to_bytes().unwrap(), raw);
        let b = m.block.as_ref().unwrap();
        assert_eq!((b.mark.anchor, b.mark.active), (p(4, 5), p(0, 2)));
        m.toggle_pad();
        m.block_input("α\r\nβ\nγ\rδ\nε");
        let expected = "abαz\r\n中β\rx γ\n  δ\r\nabεfgh";
        assert_eq!(m.doc.to_bytes().unwrap(), expected.as_bytes());
        m.history(true);
        assert_eq!(m.doc.to_bytes().unwrap(), raw);
        assert_eq!(
            m.block.as_ref().unwrap().mark.padding,
            RectanglePadding::Space
        );
        m.history(false);
        assert_eq!(m.doc.to_bytes().unwrap(), expected.as_bytes());
        assert!(m.block.is_none());
    }
    #[test]
    fn no_fictitious_cells_on_delete_and_whole_grapheme_erase() {
        let mut m = model();
        m.start_block(p(2, 7));
        m.block_to(p(3, 8), true);
        m.toggle_pad();
        let initial = m.doc.to_bytes().unwrap();
        m.block_erase(false);
        assert_eq!(m.doc.to_bytes().unwrap(), initial);
        assert!(!m.doc.can_undo());
        m.start_block(p(1, 3));
        m.block_erase(true);
        assert_eq!(m.doc.line(1).unwrap(), "中r");
        m.history(true);
        assert_eq!(m.doc.to_bytes().unwrap(), initial);
        assert_eq!(m.block.as_ref().unwrap().mark.active, p(1, 3));
    }
    #[test]
    fn oversized_rows_columns_and_inputs_never_partially_commit() {
        let mut m = model();
        m.start_block(p(0, 0));
        m.block_to(p(4, 5), true);
        let before = m.block.as_ref().unwrap().mark;
        m.block_to(p(3, COLUMN_LIMIT + 1), true);
        assert_eq!(m.block.as_ref().unwrap().mark, before);
        assert!(!m.block.as_ref().unwrap().armed);
        assert!(m.block_copy().is_none());
        m.block_input("would otherwise partly replace");
        m.block_erase(false);
        assert!(!m.doc.can_undo());
        m.block_to(before.active, true);
        assert!(m.block.as_ref().unwrap().armed);
        let raw = m.doc.to_bytes().unwrap();
        m.block_input(&"a".repeat(INSERT_LIMIT / 4));
        assert_eq!(m.doc.to_bytes().unwrap(), raw);
        assert!(!m.doc.can_undo());
        m.doc = Document::from_bytes(&vec![b'a'; LINE_LIMIT as usize + 1]).unwrap();
        m.block = None;
        assert!(!m.start_block(p(0, 1)));
        assert!(m.block.is_none());
    }
}
