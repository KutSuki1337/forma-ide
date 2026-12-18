//! UI model for a read-only byte viewer. The byte address is always u64 and is
//! never an editor string index. The **only** disk reads here (open/window)
//! execute on the file worker, not in hit-testing, painting or key handlers.
use crate::layout::Layout;
use forma_text::PagedDocument;
use std::{path::Path, sync::Arc};
pub const CACHE: usize = 8192;
pub const HEADER: f32 = 39.;
pub struct Page {
    pub file: Arc<PagedDocument>,
    pub base: u64,
    pub data: Vec<u8>,
    pub top: u64,
    pub selected: u64,
}
impl Page {
    pub fn open(path: &Path) -> Result<Self, String> {
        let file = Arc::new(PagedDocument::open(path).map_err(|e| e.to_string())?);
        Self::window(file, 0, 0)
    }
    pub fn window(file: Arc<PagedDocument>, top: u64, selected: u64) -> Result<Self, String> {
        let base = top.min(file.len_bytes());
        let data = file.read_window(base, CACHE).map_err(|e| e.to_string())?;
        Ok(Self {
            file,
            base,
            data,
            top: base,
            selected,
        })
    }
    pub fn len(&self) -> u64 {
        self.file.len_bytes()
    }
    pub fn byte(&self, a: u64) -> Option<u8> {
        self.data
            .get(usize::try_from(a.checked_sub(self.base)?).ok()?)
            .copied()
    }
    pub fn set_cached(&mut self, top: u64, selected: u64, count: u64) -> bool {
        if top < self.base
            || top.saturating_add(count).min(self.len())
                > self.base.saturating_add(self.data.len() as u64)
        {
            return false;
        }
        self.top = top;
        self.selected = selected;
        true
    }
}
#[derive(Clone, Copy)]
pub struct Grid {
    pub cols: u64,
    pub rows: u64,
    pub row_height: f32,
    pub glyph: f32,
    pub address_w: f32,
    pub step: f32,
    pub ascii: bool,
}
impl Grid {
    pub fn new(layout: Layout, zoom: f32, len: u64) -> Self {
        let glyph = 13. * zoom;
        let cell = glyph * 0.68;
        let step = cell * 3.;
        let digits = format!("{:X}", len.saturating_sub(1)).len().max(8);
        let address_w = cell * (digits + 1) as f32 + 14.;
        let available = layout.editor.w - address_w - 24.;
        let cols = if available >= 16. * step {
            16
        } else if available >= 8. * step {
            8
        } else if available >= 4. * step {
            4
        } else {
            1
        };
        let row_height = (glyph * 1.6).max(16.);
        let rows = ((layout.editor.h - HEADER - 26.) / row_height)
            .floor()
            .clamp(1., 128.) as u64;
        Self {
            cols,
            rows,
            row_height,
            glyph,
            address_w,
            step,
            ascii: available >= cols as f32 * (step + cell) + 20.,
        }
    }
    pub fn count(self) -> u64 {
        self.cols * self.rows
    }
    pub fn view_for(self, current: u64, target: u64, top_anchor: bool) -> u64 {
        let row = target / self.cols * self.cols;
        let current = current / self.cols * self.cols;
        if top_anchor || row < current {
            row
        } else if row >= current.saturating_add(self.count()) {
            row.saturating_sub(self.count() - self.cols)
        } else {
            current
        }
    }
}
pub fn parse_address(s: &str, len: u64) -> Result<u64, ()> {
    let s = s.trim();
    let n = if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16).map_err(|_| ())?
    } else {
        if !s.bytes().all(|c| c.is_ascii_digit()) {
            return Err(());
        }
        s.parse::<u64>().map_err(|_| ())?
    };
    (n < len).then_some(n).ok_or(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_address_over_32_bits() {
        assert_eq!(parse_address("0x100000011", 100 << 30), Ok(4_294_967_313));
        assert_eq!(parse_address("4294967313", 100 << 30), Ok(4_294_967_313));
        for s in ["-3", "+4", "", "0x", "18446744073709551616", "99"] {
            assert!(parse_address(s, 99).is_err());
        }
    }
    #[test]
    fn navigation_preserves_u64_and_bounds() {
        let l = Layout::new(1366., 768., true, 1);
        let g = Grid::new(l, 1., 100 << 30);
        assert!(g.count() <= CACHE as u64);
        let marker = (90u64 << 30) + 37;
        let top = g.view_for(0, marker, false);
        assert!(top > 1u64 << 32);
        assert!(top <= marker && marker < top + g.count());
    }
}
