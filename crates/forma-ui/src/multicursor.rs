//! Secondary selections are transient tab state. The live document only sees
//! a verified, simultaneous batch expressed against a single pre-edit revision.
use super::{Model, SourcePosition};
use forma_text::{TextEdit, MAX_BATCH_BYTES as TOTAL_BYTES, MAX_BATCH_TEXT_BYTES as ITEM_BYTES};
use std::ops::Range;
use std::sync::atomic::AtomicBool;

const LIMIT: usize = 64;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Caret {
    pub cursor: u64,
    pub anchor: u64,
    pub wanted: Option<u64>,
}
impl Caret {
    pub fn point(at: u64) -> Self {
        Self {
            cursor: at,
            anchor: at,
            wanted: None,
        }
    }
    pub fn range(self) -> Range<u64> {
        self.anchor.min(self.cursor)..self.anchor.max(self.cursor)
    }
}
pub(super) enum Motion {
    Horizontal(bool),
    Vertical(i64),
    Edge { end: bool, whole: bool },
}
fn touches(a: &Range<u64>, b: &Range<u64>) -> bool {
    if a.is_empty() {
        b.start <= a.start && a.start <= b.end
    } else if b.is_empty() {
        a.start <= b.start && b.start <= a.end
    } else {
        a.start < b.end && b.start < a.end
    }
}
impl Model {
    pub fn primary(&self) -> Caret {
        Caret {
            cursor: self.cursor,
            anchor: self.anchor,
            wanted: self.wanted_col,
        }
    }
    pub fn carets(&self) -> impl Iterator<Item = Caret> + '_ {
        std::iter::once(self.primary()).chain(self.extras.iter().copied())
    }
    pub fn clear_extra(&mut self) {
        self.block = None;
        self.extras.clear();
    }
    pub(super) fn assign(&mut self, mut cs: Vec<Caret>) {
        if cs.is_empty() {
            return;
        }
        // Preserve the primary and insertion order when independent; merge
        // exact duplicates and ambiguous overlap BEFORE building any edit.
        let mut i = 0;
        while i < cs.len() {
            let mut j = i + 1;
            while j < cs.len() {
                let a = cs[i].range();
                let b = cs[j].range();
                if touches(&a, &b) {
                    let lo = a.start.min(b.start);
                    let hi = a.end.max(b.end);
                    let forward = cs[i].cursor >= cs[i].anchor;
                    cs[i].anchor = if forward { lo } else { hi };
                    cs[i].cursor = if forward { hi } else { lo };
                    cs.remove(j);
                    j = i + 1;
                } else {
                    j += 1;
                }
            }
            i += 1;
        }
        let first = cs.remove(0);
        self.cursor = first.cursor;
        self.anchor = first.anchor;
        self.wanted_col = first.wanted;
        self.extras = cs;
    }
    /// A duplicate pointer caret toggles away; modifier+arrow never removes
    /// an existing caret at an edge. Returning its slot enables Alt-drag.
    pub fn add_caret(&mut self, at: u64, toggle: bool) -> Option<usize> {
        if self.page.is_some() || self.doc.position(at).is_none() {
            return None;
        }
        if let Some(i) = self
            .extras
            .iter()
            .position(|c| c.range().contains(&at) || (c.cursor == at && c.anchor == at))
        {
            if toggle && self.extras[i].range().is_empty() {
                self.extras.remove(i);
            }
            return None;
        }
        if self.carets().any(|c| touches(&c.range(), &(at..at))) {
            return None;
        }
        if self.extras.len() + 1 >= LIMIT {
            self.err(self.lang.t(
                "Up to 64 cursors in one tab",
                "Не более 64 курсоров во вкладке",
                "每个标签页最多 64 个光标",
            ));
            return None;
        }
        self.extras.push(Caret::point(at));
        Some(self.extras.len() - 1)
    }
    pub fn extend_extra(&mut self, i: usize, at: u64) {
        let Some(old) = self.extras.get(i).copied() else {
            return;
        };
        if self.doc.position(at).is_none() {
            return;
        }
        let candidate = Caret {
            cursor: at,
            anchor: old.anchor,
            wanted: None,
        };
        let r = candidate.range();
        if self
            .carets()
            .enumerate()
            .any(|(n, c)| n != i + 1 && touches(&c.range(), &r))
        {
            return;
        }
        self.extras[i] = candidate;
    }
    pub fn add_vertical(&mut self, dy: i64) -> Option<u64> {
        let c = self
            .extras
            .last()
            .copied()
            .unwrap_or_else(|| self.primary());
        let (row, col) = self.doc.position(c.cursor)?;
        let target = self.fold_view().move_visible(row, dy)?;
        if target == row {
            return None;
        }
        let desired = c.wanted.unwrap_or(col);
        let at = self.doc.offset_at(target, desired)?;
        let i = self.add_caret(at, false)?;
        self.extras[i].wanted = Some(desired);
        Some(at)
    }
    pub fn project_extras(&mut self) {
        if self.extras.is_empty() {
            return;
        }
        let mut out = vec![self.primary()];
        for &c in &self.extras {
            let (row, col) = self.doc.position(c.cursor).unwrap_or_default();
            let a = self.doc.position(c.anchor).map_or(row, |p| p.0);
            let d = match self.fold_view().display_row(row) {
                Some(SourcePosition::Hidden { anchor_source, .. }) => Caret::point(
                    self.doc
                        .offset_at(anchor_source, col)
                        .unwrap_or(self.cursor),
                ),
                _ if matches!(
                    self.fold_view().display_row(a),
                    Some(SourcePosition::Hidden { .. })
                ) =>
                {
                    Caret::point(c.cursor)
                }
                _ => c,
            };
            out.push(d);
        }
        self.assign(out);
    }
    pub(super) fn move_many(&mut self, motion: Motion, extend: bool) {
        let mut out = Vec::with_capacity(self.extras.len() + 1);
        for mut c in self.carets() {
            let (row, col) = self.doc.position(c.cursor).unwrap_or_default();
            let next = match motion {
                Motion::Horizontal(left) => {
                    let r = c.range();
                    let at = if !extend && !r.is_empty() {
                        Some(if left { r.start } else { r.end })
                    } else if left {
                        self.doc.previous_offset(c.cursor)
                    } else {
                        self.doc.next_offset(c.cursor)
                    };
                    c.wanted = None;
                    at.and_then(|at| {
                        match self
                            .doc
                            .position(at)
                            .and_then(|(r, _)| self.fold_view().display_row(r))
                        {
                            Some(SourcePosition::Hidden {
                                anchor_source,
                                anchor_display,
                            }) => {
                                if left {
                                    self.doc.offset_at(anchor_source, u64::MAX)
                                } else {
                                    self.fold_view()
                                        .source_row(anchor_display + 1)
                                        .and_then(|r| self.doc.offset_at(r, 0))
                                }
                            }
                            _ => Some(at),
                        }
                    })
                }
                Motion::Vertical(d) => {
                    let x = c.wanted.unwrap_or(col);
                    c.wanted = Some(x);
                    self.fold_view()
                        .move_visible(row, d)
                        .and_then(|r| self.doc.offset_at(r, x))
                }
                Motion::Edge { end, whole } => {
                    c.wanted = None;
                    if whole {
                        Some(if end { self.doc.len_bytes() } else { 0 })
                    } else {
                        self.doc.offset_at(row, if end { u64::MAX } else { 0 })
                    }
                }
            };
            if let Some(at) = next {
                c.cursor = at;
                if !extend {
                    c.anchor = at;
                }
            }
            out.push(c);
        }
        self.assign(out);
    }
    pub fn copy_many(&self) -> Option<String> {
        let mut rows: Vec<_> = self
            .carets()
            .map(Caret::range)
            .filter(|r| !r.is_empty())
            .collect();
        if rows.is_empty() {
            return None;
        }
        rows.sort_by_key(|r| r.start);
        let budget = rows.iter().try_fold(rows.len() - 1, |sum, r| {
            sum.checked_add((r.end - r.start) as usize)
        })?;
        if budget > TOTAL_BYTES {
            return None;
        }
        let mut text = String::with_capacity(budget);
        for (i, r) in rows.into_iter().enumerate() {
            if i > 0 {
                text.push('\n');
            }
            text.push_str(&self.doc.slice(r).ok()?);
        }
        Some(text)
    }
    pub(super) fn edit_many(&mut self, text: &str, erase: Option<bool>) {
        if self.page.is_some() {
            return;
        }
        let cs: Vec<_> = self.carets().collect();
        if text.len() > ITEM_BYTES || text.len().saturating_mul(cs.len()) > TOTAL_BYTES {
            self.err(self.lang.t(
                "Multi-cursor input exceeds its byte limit; nothing changed",
                "Лимит множественного ввода превышен; изменений нет",
                "多光标输入超出字节限制；未进行更改",
            ));
            return;
        }
        let mut edits = Vec::with_capacity(cs.len());
        let mut mapping = Vec::with_capacity(cs.len());
        let key = self.fold_revision();
        let top = self.source_at_top();
        let mut reopened = 0;
        for c in &cs {
            let mut r = c.range();
            if r.is_empty() {
                match erase {
                    Some(true) => r.start = self.doc.previous_offset(c.cursor).unwrap_or(c.cursor),
                    Some(false) => r.end = self.doc.next_offset(c.cursor).unwrap_or(c.cursor),
                    None => {}
                }
            }
            if text.is_empty() && r.is_empty() && erase.is_some() {
                // A stationary edge delete can touch an adjacent real deletion.
                // Pure-cut no-op anchors are included in the batch itself so
                // CR/LF seam normalization remaps them exactly.
                mapping.push(None);
                continue;
            }
            if erase.is_some() && c.range().is_empty() {
                for off in [r.start, r.end] {
                    if let Some((row, _)) = self.doc.position(off) {
                        reopened += self.folds.reveal_source(key, row);
                    }
                }
            }
            reopened += self.folds.reveal_bytes(key, &self.doc, r.clone());
            mapping.push(Some(edits.len()));
            edits.push(TextEdit {
                range: r,
                text: text.to_owned(),
            });
        }
        if reopened > 0 {
            self.first_row = self.display_for(top);
            self.err(self.lang.t(
                "Folded text revealed. Repeat the edit to change it.",
                "Скрытые строки раскрыты. Повторите правку для изменения.",
                "已展开折叠文本。再次编辑以更改。",
            ));
            return;
        }
        if edits.is_empty() {
            return;
        }
        let before = self.selection();
        match self.doc.edit_batch(&edits, &AtomicBool::new(false)) {
            Ok(result) if result.changed => {
                let mut out = Vec::with_capacity(cs.len());
                for index in &mapping {
                    let at = match index {
                        Some(j) => result.carets[*j],
                        None if erase == Some(true) => 0,
                        None if erase == Some(false) => self.doc.len_bytes(),
                        None => 0,
                    };
                    out.push(Caret::point(at));
                }
                self.assign(out);
                if self.undo.len() >= 256 {
                    self.undo.remove(0);
                }
                self.undo.push((before, self.selection()));
                self.redo.clear();
                self.edited(top);
            }
            Ok(result) => {
                if !result.carets.is_empty() && mapping.iter().all(Option::is_some) {
                    self.assign(result.carets.into_iter().map(Caret::point).collect());
                }
            }
            Err(_) => self.err(self.lang.t(
                "Selections overlap or the edit exceeds a limit; nothing changed",
                "Пересечение выделений или превышен лимит; изменений нет",
                "选区重叠或编辑超限；未进行更改",
            )),
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use forma_text::Document;
    fn model(raw: &[u8]) -> Model {
        let mut m = Model::new();
        m.doc = Document::from_bytes(raw).unwrap();
        m
    }
    fn utf16(s: &str) -> Vec<u8> {
        [
            &[0xff, 0xfe][..],
            &s.encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<_>>(),
        ]
        .concat()
    }
    fn positions(m: &Model) -> Vec<(u64, u64)> {
        m.carets()
            .map(|c| m.doc.position(c.cursor).unwrap())
            .collect()
    }
    #[test]
    fn unicode_multiedit_undo_restores_all_caret_coordinates_and_eols() {
        let src = "α1\r\nβ2\r中3";
        let mut m = model(&utf16(src));
        m.select_to(m.doc.offset_at(0, 1).unwrap(), false);
        m.add_vertical(1).unwrap();
        m.add_vertical(1).unwrap();
        assert_eq!(positions(&m), [(0, 1), (1, 1), (2, 1)]);
        m.insert("🧪λ");
        assert_eq!(m.doc.to_bytes().unwrap(), utf16("α🧪λ1\r\nβ🧪λ2\r中🧪λ3"));
        assert_eq!(positions(&m), [(0, 3), (1, 3), (2, 3)]);
        m.history(true);
        assert_eq!(positions(&m), [(0, 1), (1, 1), (2, 1)]);
        assert_eq!(m.doc.to_bytes().unwrap(), utf16(src));
        assert!(!m.doc.is_dirty());
        m.history(false);
        m.erase(true);
        assert_eq!(m.doc.text(), "α🧪1\nβ🧪2\n中🧪3");
        m.clear_extra();
        m.insert("x");
        assert_eq!(m.doc.text(), "α🧪x1\nβ🧪2\n中🧪3");
    }
    #[test]
    fn directional_selections_copy_cut_paste_and_deduplicate_points() {
        let mut m = model(b"one red\ntwo blue\nthree green");
        m.select_to(3, true);
        let i = m.add_caret(8, true).unwrap();
        m.extend_extra(i, 11);
        assert_eq!(m.copy_many().as_deref(), Some("one\ntwo"));
        m.insert("");
        assert_eq!(m.doc.text(), " red\n blue\nthree green");
        m.history(true);
        assert_eq!(m.copy_many().as_deref(), Some("one\ntwo"));
        m.insert("q");
        assert_eq!(m.doc.text(), "q red\nq blue\nthree green");
        m.history(true);
        m.home_end(true, true, false);
        assert!(m.extras.is_empty());
        assert_eq!(m.cursor, m.doc.len_bytes());
    }
    #[test]
    fn limits_and_edge_deletes_cannot_partially_commit() {
        let mut m = model(b"abcdef");
        m.add_caret(1, true).unwrap();
        m.erase(true);
        assert_eq!(m.doc.text(), "bcdef");
        assert!(m.extras.is_empty());
        m.history(true);
        assert_eq!(m.doc.text(), "abcdef");
        assert_eq!(m.extras.len(), 1);
        m.insert(&"x".repeat(ITEM_BYTES + 1));
        assert_eq!(m.doc.text(), "abcdef");
        assert_eq!(m.extras.len(), 1);
        assert!(!m.doc.is_dirty());
        assert!(m.add_caret(1, true).is_none());
        assert!(m.extras.is_empty());
    }
    #[test]
    fn empty_single_clipboard_after_leaving_many_preserves_real_undo_coordinates() {
        let mut m = model(b"abc\nd\nefgh");
        m.select_to(3, false);
        m.move_v(1, false);
        assert_eq!(m.wanted_col, Some(3));
        m.add_vertical(1).unwrap();
        let before: Vec<_> = m.carets().collect();
        m.insert("!");
        m.clear_extra();
        m.insert("");
        m.history(true);
        assert_eq!(m.doc.text(), "abc\nd\nefgh");
        assert_eq!(m.carets().collect::<Vec<_>>(), before);
        m.history(false);
        assert_eq!(m.doc.text(), "abc\nd!\nefg!h");
        assert_eq!(m.extras.len(), 1);
    }
    #[test]
    fn over_budget_multi_selection_is_not_partially_copied_or_cut() {
        let mut m = model(&vec![b'a'; TOTAL_BYTES + 3]);
        m.select_to(TOTAL_BYTES as u64, true);
        let i = m.add_caret(TOTAL_BYTES as u64 + 1, true).unwrap();
        m.extend_extra(i, TOTAL_BYTES as u64 + 2);
        assert!(m.copy_many().is_none());
        assert_eq!(m.doc.len_bytes(), TOTAL_BYTES as u64 + 3);
        assert!(!m.doc.is_dirty());
    }
    #[test]
    fn cut_keeps_stationary_caret_after_a_physical_cr_lf_seam() {
        let mut m = model(b"A\rX\nBtail");
        m.select_to(2, false);
        m.select_to(3, true);
        m.add_caret(m.doc.len_bytes(), true).unwrap();
        m.insert("");
        assert_eq!(m.doc.to_bytes().unwrap(), b"A\r\nBtail");
        assert_eq!(m.extras[0].cursor, m.doc.len_bytes());
        m.history(true);
        assert_eq!(m.doc.to_bytes().unwrap(), b"A\rX\nBtail");
    }
}
