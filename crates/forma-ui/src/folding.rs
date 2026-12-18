//! Revision-scoped, viewport-independent code folding. The source document
//! and its undo history never change when rows are hidden. The immutable
//! worker map remains distinct from mutable collapse and visibility state.
#[path = "folding/wire.rs"]
mod wire;

use crate::lexical::{Language, MAX_INPUT_BYTES};
use forma_text::Document;
use std::ops::{Range, RangeInclusive};
pub use wire::{FoldMap, FoldRange};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Revision {
    pub tab: u64,
    pub generation: u64,
    pub language: Option<Language>,
    pub source_bytes: u64,
    pub source_rows: u64,
}
impl Revision {
    fn eligible(self) -> bool {
        self.language.is_some_and(Language::supports_structure)
            && self.source_bytes <= MAX_INPUT_BYTES as u64
            && self.source_rows > 0
            && self.source_rows <= self.source_bytes + 1
    }
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Ticket {
    revision: Revision,
    sequence: u64,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Status {
    Plain,
    Pending,
    Ready,
    Partial,
    Unavailable,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SourcePosition {
    Visible(u64),
    Hidden {
        anchor_source: u64,
        anchor_display: u64,
    },
}
#[derive(Debug)]
pub struct Header<'a> {
    pub range: &'a FoldRange,
    pub collapsed: bool,
}

// A union of disjoint consecutive hidden source rows. There is one record per
// visible folded region, not one record per hidden row or entire source file.
#[derive(Clone, Copy, Debug)]
struct Hidden {
    start: u64,
    end: u64,
    earlier: u64,
}
impl Hidden {
    fn display_boundary(self) -> u64 {
        self.start - self.earlier
    }
    fn accumulated(self) -> u64 {
        self.earlier + (self.end - self.start)
    }
}
struct Installed {
    map: FoldMap,
    collapsed: Vec<bool>,
    hidden: Vec<Hidden>,
}
impl Installed {
    fn rebuild(&mut self) {
        self.hidden.clear();
        // Existing lexical nesting is not flattened in the map. Only the
        // projected collapsed intervals are unioned, preserving child choices.
        for (r, &yes) in self.map.ranges().iter().zip(&self.collapsed) {
            if !yes {
                continue;
            }
            let start = u64::from(r.header) + 1;
            let end = u64::from(r.last) + 1;
            if let Some(last) = self.hidden.last_mut() {
                if start <= last.end {
                    last.end = last.end.max(end);
                    continue;
                }
            }
            let earlier = self.hidden.last().map_or(0, |h| h.accumulated());
            self.hidden.push(Hidden {
                start,
                end,
                earlier,
            });
        }
    }
}

#[derive(Default)]
pub struct FoldState {
    current: Option<Revision>,
    pending: Option<Ticket>,
    sequence: u64,
    // Distinguishes two equally sized projections with different hidden rows.
    projection_epoch: u64,
    installed: Option<Installed>,
    unavailable: bool,
}
impl FoldState {
    /// Any replacement, edit, undo, redo or language change uses a new
    /// Revision. The conservative policy clears folded rows immediately.
    pub fn observe(&mut self, current: Revision) -> bool {
        if self.current == Some(current) {
            return false;
        }
        self.current = Some(current);
        self.projection_epoch = self.projection_epoch.wrapping_add(1);
        self.pending = None;
        self.installed = None;
        self.unavailable = false;
        true
    }

    /// Issue precisely one current ticket; another request supersedes it
    /// even if the document has not changed in the meantime.
    pub fn begin(&mut self, current: Revision) -> Option<Ticket> {
        self.observe(current);
        if !current.eligible() {
            return None;
        }
        self.sequence = self.sequence.checked_add(1)?;
        let ticket = Ticket {
            revision: current,
            sequence: self.sequence,
        };
        self.pending = Some(ticket);
        self.unavailable = false;
        Some(ticket)
    }

    /// Cancel a scheduled worker handoff. Preserve a valid map of this
    /// same revision, but consume the proof that a late response is allowed.
    pub fn cancel_pending(&mut self, current: Revision) -> bool {
        self.observe(current);
        self.pending.take().is_some()
    }

    /// True if the current request was consumed. None or an incompatible map
    /// leaves an unfolded fallback (or keeps a previously valid map of this
    /// *same* revision). A result is never rebound to a different snapshot.
    pub fn apply(&mut self, ticket: Ticket, current: Revision, response: Option<FoldMap>) -> bool {
        self.observe(current);
        if self.pending != Some(ticket) || ticket.revision != current {
            return false;
        }
        self.pending = None;
        let found = response.filter(|m| {
            current.language == Some(m.language)
                && current.source_bytes == u64::from(m.bytes)
                && current.source_rows == u64::from(m.rows)
        });
        let Some(map) = found else {
            self.unavailable = true;
            return true;
        };
        let old = self.installed.take();
        // A refresh of exactly the same geometry in the same revision can
        // preserve choices. We never guess where offsets moved across edits.
        let (collapsed, hidden) = old
            .filter(|i| i.map.ranges() == map.ranges())
            .map(|i| (i.collapsed, i.hidden))
            .unwrap_or_else(|| (vec![false; map.ranges().len()], Vec::new()));
        self.installed = Some(Installed {
            map,
            collapsed,
            hidden,
        });
        self.projection_epoch = self.projection_epoch.wrapping_add(1);
        self.unavailable = false;
        true
    }

    pub fn projection_epoch(&self) -> u64 {
        self.projection_epoch
    }

    /// Paint an unmodified identity projection even if the event handler has
    /// not yet called observe after an edit or tab change.
    pub fn view(&self, current: Revision) -> FoldView<'_> {
        let matches = self.current == Some(current);
        let installed = matches.then_some(self.installed.as_ref()).flatten();
        let status = if let Some(i) = installed {
            if i.map.complete() {
                Status::Ready
            } else {
                Status::Partial
            }
        } else if matches && self.pending.is_some() {
            Status::Pending
        } else if matches && self.unavailable {
            Status::Unavailable
        } else {
            Status::Plain
        };
        FoldView {
            rows: current.source_rows,
            installed,
            status,
        }
    }

    /// Returns the new collapse state. A hidden header isn't a UI action
    /// target; the user first opens the enclosing visible fold.
    pub fn toggle_source(&mut self, current: Revision, source: u64) -> Option<bool> {
        self.observe(current);
        let id = self.view(current).header_index(source)?;
        let i = self.installed.as_mut()?;
        i.collapsed[id] = !i.collapsed[id];
        let value = i.collapsed[id];
        i.rebuild();
        self.projection_epoch = self.projection_epoch.wrapping_add(1);
        Some(value)
    }

    pub fn reveal_source(&mut self, current: Revision, source: u64) -> usize {
        self.reveal_rows(current, source..=source)
    }

    /// Expose *all* selected source rows, including intervening hidden rows.
    /// Folds elsewhere and previously open ranges are unaffected.
    pub fn reveal_rows(&mut self, current: Revision, rows: RangeInclusive<u64>) -> usize {
        self.observe(current);
        if rows.is_empty() || *rows.end() >= current.source_rows {
            return 0;
        }
        let Some(i) = self.installed.as_mut() else {
            return 0;
        };
        let mut opened = 0;
        for (r, yes) in i.map.ranges().iter().zip(&mut i.collapsed) {
            if *yes && u64::from(r.header) < *rows.end() && *rows.start() <= u64::from(r.last) {
                *yes = false;
                opened += 1;
            }
        }
        if opened != 0 {
            i.rebuild();
            self.projection_epoch = self.projection_epoch.wrapping_add(1);
        }
        opened
    }

    /// A zero-length range is a caret jump; both ends of a selection remain
    /// visible even if the latter is at column zero of the final source row.
    /// The caller supplies the live document revision, not the request key.
    pub fn reveal_bytes(
        &mut self,
        current: Revision,
        doc: &Document,
        selection: Range<u64>,
    ) -> usize {
        self.observe(current);
        if doc.len_bytes() != current.source_bytes
            || doc.line_count() != current.source_rows
            || selection.start > selection.end
        {
            return 0;
        }
        let Some((first, _)) = doc.position(selection.start) else {
            return 0;
        };
        let Some((last, _)) = doc.position(selection.end) else {
            return 0;
        };
        self.reveal_rows(current, first..=last)
    }
}

/// Read-only row mapping for one viewport. Queries are logarithmic in fold
/// boundaries, not in line count, and never materialize source text.
pub struct FoldView<'a> {
    rows: u64,
    installed: Option<&'a Installed>,
    status: Status,
}
impl<'a> FoldView<'a> {
    pub fn status(&self) -> Status {
        self.status
    }

    fn hidden(&self) -> &[Hidden] {
        self.installed.map_or(&[], |i| &i.hidden)
    }

    pub fn visible_rows(&self) -> u64 {
        self.rows - self.hidden().last().map_or(0, |h| h.accumulated())
    }

    pub fn source_row(&self, display: u64) -> Option<u64> {
        if display >= self.visible_rows() {
            return None;
        }
        let h = self.hidden();
        let i = h.partition_point(|s| s.display_boundary() <= display);
        Some(display + h[..i].last().map_or(0, |s| s.accumulated()))
    }

    pub fn display_row(&self, source: u64) -> Option<SourcePosition> {
        if source >= self.rows {
            return None;
        }
        let h = self.hidden();
        let i = h.partition_point(|s| s.start <= source);
        let Some(s) = h[..i].last() else {
            return Some(SourcePosition::Visible(source));
        };
        if source < s.end {
            Some(SourcePosition::Hidden {
                anchor_source: s.start - 1,
                anchor_display: s.display_boundary() - 1,
            })
        } else {
            Some(SourcePosition::Visible(source - s.accumulated()))
        }
    }

    /// Relative vertical motion counts visible rows. An existing hidden
    /// position is treated as its visible anchor; explicit jumps reveal it.
    pub fn move_visible(&self, source: u64, delta: i64) -> Option<u64> {
        let display = match self.display_row(source)? {
            SourcePosition::Visible(row) => row,
            SourcePosition::Hidden { anchor_display, .. } => anchor_display,
        };
        self.source_row(
            display
                .saturating_add_signed(delta)
                .min(self.visible_rows() - 1),
        )
    }

    fn header_index(&self, source: u64) -> Option<usize> {
        if !matches!(self.display_row(source), Some(SourcePosition::Visible(_))) {
            return None;
        }
        let all = self.installed?.map.ranges();
        let i = all.partition_point(|r| u64::from(r.header) < source);
        // Any other range beginning on this row is nested in or shares the
        // same visual extent as this outermost range. One gutter action.
        all.get(i).filter(|r| u64::from(r.header) == source)?;
        Some(i)
    }

    pub fn foldable_at(&self, source: u64) -> Option<Header<'a>> {
        let id = self.header_index(source)?;
        let i = self.installed?;
        Some(Header {
            range: &i.map.ranges()[id],
            collapsed: i.collapsed[id],
        })
    }

    /// There is one sticky opener, and only for a complete current lexical
    /// block. Find the last range started before the first displayed line,
    /// then follow its validated byte-nesting chain, not neighboring rows.
    pub(crate) fn sticky_header_at(
        &self,
        doc: &Document,
        display_top: u64,
    ) -> Option<&'a FoldRange> {
        let installed = self.installed.filter(|i| {
            self.status == Status::Ready
                && matches!(i.map.language, Language::Rust | Language::Python)
                && u64::from(i.map.bytes) == doc.len_bytes()
                && u64::from(i.map.rows) == doc.line_count()
        })?;
        let source_top = self.source_row(display_top)?;
        let at = doc.line_start(source_top)?;
        let ranges = installed.map.ranges();
        let mut id = ranges
            .partition_point(|r| u64::from(r.bytes.start) < at)
            .checked_sub(1)?;
        loop {
            let range = &ranges[id];
            if range.kind == wire::Kind::Block
                && at < u64::from(range.bytes.end)
                && !installed.collapsed[id]
                && matches!(self.display_row(u64::from(range.header)),
                    Some(SourcePosition::Visible(row)) if row < display_top)
            {
                return Some(range);
            }
            id = range.parent?;
        }
    }
}

#[cfg(test)]
#[path = "folding/tests.rs"]
mod tests;
