//! Byte view and bounded edit/export input. Byte addresses are u64 and never
//! text indices. Opening and refreshing a page only run on the file worker.
use crate::{
    layout::Layout,
    model::{Field, Lang},
};
use forma_text::{PagedDocument, MAX_BOUNDED_EXPORT_BYTES};
use std::{
    path::{Component, Path, PathBuf},
    sync::Arc,
};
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
    pub fn editable(&self) -> bool {
        cfg!(target_os = "linux")
            && (1..=MAX_BOUNDED_EXPORT_BYTES).contains(&self.len())
            && self.selected < self.len()
            && self.byte(self.selected).is_some()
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
pub const MAX_FOLDER_BYTES: usize = 1024;
pub const MAX_NAME_BYTES: usize = 255;

pub fn edit_value(s: &str) -> Option<u8> {
    (s.len() == 2 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| u8::from_str_radix(s, 16).ok())
        .flatten()
}

pub fn valid_folder(s: &str) -> bool {
    let path = Path::new(s);
    s.len() <= MAX_FOLDER_BYTES
        && !s.chars().any(char::is_control)
        && path.is_absolute()
        && path
            .components()
            .all(|p| matches!(p, Component::RootDir | Component::Normal(_)))
}

fn valid_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MAX_NAME_BYTES
        && !matches!(s, "." | "..")
        && !s.contains('/')
        && !s.chars().any(char::is_control)
}

pub struct Target {
    folder: String,
    name: String,
}
impl Target {
    pub fn new(folder: &str, name: &str) -> Option<Self> {
        (valid_folder(folder) && valid_name(name)).then(|| Self {
            folder: folder.to_owned(),
            name: name.to_owned(),
        })
    }
    pub fn folder(&self) -> &str {
        &self.folder
    }
    pub fn name(&self) -> &str {
        &self.name
    }
    pub fn path(&self) -> PathBuf {
        Path::new(&self.folder).join(&self.name)
    }
}

/// Non-ASCII/control characters and quotes are unambiguous in the review.
/// This display representation is never sent to the filesystem.
pub fn raw_name(s: &str) -> String {
    let mut out = String::from("\"");
    out.extend(s.chars().flat_map(char::escape_default));
    out.push('"');
    out
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Work {
    Edit,
    Undo,
    Redo,
    Export,
}
pub enum Dialog {
    Edit {
        address: u64,
        old: u8,
        field: Field,
    },
    Folder(Field),
    Name {
        folder: String,
        field: Field,
    },
    Review {
        target: Target,
        review: Review,
    },
    Working {
        work: Work,
        cancelling: bool,
    },
    Outcome {
        id: u64,
        message: &'static str,
        ascii_message: &'static str,
        warning: bool,
    },
}
impl Dialog {
    pub fn field_mut(&mut self) -> Option<(&mut Field, usize)> {
        match self {
            Self::Edit { field, .. } => Some((field, 2)),
            Self::Folder(field) => Some((field, MAX_FOLDER_BYTES)),
            Self::Name { field, .. } => Some((field, MAX_NAME_BYTES)),
            _ => None,
        }
    }
}

/// The exact effective size, scale and locale affect review pagination or
/// which glyphs fit. A former layout gives no credit to a new one.
#[derive(Clone, Copy, Eq, PartialEq)]
pub struct ReviewGeometry {
    bounds: [u32; 2],
    scale: u32,
    lang: Lang,
}
impl ReviewGeometry {
    pub fn new(layout: Layout, scale: f32, lang: Lang) -> Self {
        Self {
            bounds: [layout.bounds.w.to_bits(), layout.bounds.h.to_bits()],
            scale: scale.to_bits(),
            lang,
        }
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub struct ReviewFrame {
    key: u64,
    epoch: u64,
    geometry: ReviewGeometry,
    pages: usize,
    page: usize,
}

pub struct Review {
    key: u64,
    epoch: Option<u64>,
    layout: Option<(ReviewGeometry, usize)>,
    page: usize,
    covered: usize,
    presented: Option<ReviewFrame>,
}
impl Review {
    pub fn new(key: u64) -> Self {
        Self {
            key,
            epoch: Some(0),
            layout: None,
            page: 0,
            covered: 0,
            presented: None,
        }
    }

    pub fn bind(&mut self, geometry: ReviewGeometry, pages: usize, reset: bool) -> bool {
        let next = Some((geometry, pages));
        if !reset && self.layout == next {
            return false;
        }
        self.epoch = self.epoch.and_then(|epoch| epoch.checked_add(1));
        self.layout = next;
        self.page = 0;
        self.covered = 0;
        self.presented = None;
        true
    }

    pub fn page(&self) -> usize {
        self.page
    }

    pub fn stamp(&self, geometry: ReviewGeometry, pages: usize) -> Option<ReviewFrame> {
        (self.layout == Some((geometry, pages)) && self.page < pages).then_some(ReviewFrame {
            key: self.key,
            epoch: self.epoch?,
            geometry,
            pages,
            page: self.page,
        })
    }

    pub fn matches_frame(&self, frame: ReviewFrame) -> bool {
        self.stamp(frame.geometry, frame.pages) == Some(frame) && frame.page <= self.covered
    }

    /// Called only for a fully drawn page in a successfully presented frame.
    /// Coverage is a contiguous prefix, never inferred from the page index.
    pub fn present(&mut self, frame: ReviewFrame) -> bool {
        if !self.matches_frame(frame) {
            return false;
        }
        if self.presented == Some(frame) {
            return false;
        }
        if frame.page == self.covered {
            self.covered += 1;
        }
        self.presented = Some(frame);
        true
    }

    pub fn current_is_presented(&self, frame: Option<ReviewFrame>) -> bool {
        self.presented.is_some() && self.presented == frame
    }

    pub fn can_step(&self, forward: bool) -> bool {
        self.presented.is_some()
            && if forward {
                self.layout.is_some_and(|(_, pages)| self.page + 1 < pages)
            } else {
                self.page > 0
            }
    }

    pub fn step(&mut self, forward: bool) -> bool {
        if !self.can_step(forward) {
            return false;
        }
        self.page = if forward {
            self.page + 1
        } else {
            self.page - 1
        };
        self.presented = None;
        true
    }

    pub fn can_create(&self) -> bool {
        self.presented.is_some()
            && self
                .layout
                .is_some_and(|(_, pages)| self.page + 1 == pages && self.covered == pages)
    }
}

pub const REVIEW_ROW: f32 = 16.;
pub fn review_width(layout: Layout) -> f32 {
    (layout.bounds.w - 24.).clamp(120., 540.)
}
pub fn review_rows(layout: Layout) -> usize {
    ((layout.bounds.h - 137.) / REVIEW_ROW)
        .floor()
        .clamp(1., 9.) as usize
}
pub fn review_lines(layout: Layout, l: Lang, target: &Target) -> Vec<String> {
    let cols = ((review_width(layout) - 36.) / 8.).floor().max(12.) as usize;
    [
        format!(
            "{} {}",
            l.t("Name:", "Имя:", "名称："),
            raw_name(target.name())
        ),
        format!(
            "{} {}",
            l.t("Folder:", "Папка:", "文件夹："),
            raw_name(target.folder())
        ),
    ]
    .into_iter()
    .flat_map(|line| {
        let chars: Vec<_> = line.chars().collect();
        chars
            .chunks(cols)
            .map(|p| p.iter().collect::<String>())
            .collect::<Vec<_>>()
    })
    .collect()
}
pub fn review_last(layout: Layout, l: Lang, target: &Target) -> usize {
    review_lines(layout, l, target).len().saturating_sub(1) / review_rows(layout)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn review_looks_at_every_presented_page_in_order() {
        let layout = Layout::new(360., 260., true, 1);
        let geometry = ReviewGeometry::new(layout, 1., Lang::En);
        let mut review = Review::new(23);
        assert!(review.bind(geometry, 3, false));
        let first = review.stamp(geometry, 3).unwrap();
        assert!(!review.step(true));
        assert!(!review.can_create());
        assert!(review.present(first));
        assert!(review.current_is_presented(Some(first)));
        assert!(review.step(true));
        assert!(!review.current_is_presented(Some(first)));
        assert!(!review.present(first));
        assert!(!review.step(true));
        assert!(review.present(review.stamp(geometry, 3).unwrap()));
        assert!(review.step(true));
        assert_eq!(review.page(), 2);
        // Being at the final page is not the same as seeing it.
        assert!(!review.can_create());
        let last = review.stamp(geometry, 3).unwrap();
        assert!(review.present(last));
        assert!(review.can_create());
        assert!(review.current_is_presented(Some(last)));
        assert!(review.step(false));
        assert!(!review.can_create());
    }

    #[test]
    fn reflow_and_scale_reset_coverage_and_never_qualify_an_old_frame() {
        let one = Layout::new(360., 260., true, 1);
        let two = Layout::new(640., 470., true, 1);
        let narrow = ReviewGeometry::new(one, 1., Lang::En);
        let wide = ReviewGeometry::new(two, 1., Lang::En);
        let scaled = ReviewGeometry::new(two, 1.5, Lang::En);
        let mut review = Review::new(24);
        review.bind(narrow, 2, false);
        assert!(review.present(review.stamp(narrow, 2).unwrap()));
        assert!(review.step(true));
        let previous = review.stamp(narrow, 2).unwrap();
        assert!(review.present(previous));
        assert!(review.can_create());

        assert!(review.bind(wide, 1, false));
        assert_eq!(review.page(), 0);
        assert!(!review.can_create());
        assert!(!review.current_is_presented(Some(previous)));
        assert!(!review.present(previous));
        let now = review.stamp(wide, 1).unwrap();
        assert!(review.present(now));
        assert!(review.can_create());
        assert!(!review.bind(wide, 1, false));
        assert!(review.can_create());

        assert!(review.bind(scaled, 1, false));
        assert!(!review.present(now));
        assert!(!review.can_create());
        assert!(review.bind(wide, 1, false));
        assert!(!review.present(now));
        let refreshed = review.stamp(wide, 1).unwrap();
        assert!(review.present(refreshed));
        assert!(review.can_create());
        // A native resize/scale event also invalidates a same-key frame.
        assert!(review.bind(wide, 1, true));
        assert!(!review.present(refreshed));
        assert!(!review.can_create());

        let mut other = Review::new(25);
        other.bind(wide, 1, false);
        assert!(!other.present(review.stamp(wide, 1).unwrap()));
    }

    #[test]
    fn byte_requires_two_ascii_hex_digits() {
        for (src, value) in [("00", 0), ("ff", 255), ("A9", 169)] {
            assert_eq!(edit_value(src), Some(value));
        }
        for src in [
            "", "A", "000", "0x0A", "+1", " A", "AA ", "AA\n", "ＦＦ", "gh",
        ] {
            assert_eq!(edit_value(src), None, "{src:?}");
        }
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn review_keeps_raw_name_and_path_unmodified() {
        let name = " e\u{301} file.bin ";
        let target = Target::new("/tmp/explicit private", name).unwrap();
        assert_eq!(target.path().file_name().unwrap(), name);
        assert!(raw_name(target.name()).contains(r"\u{301}"));
        assert_eq!(target.folder(), "/tmp/explicit private");
        for bad in ["../bad", "/", ".", "..", "a\0b", "abc\n", ""] {
            assert!(Target::new("/tmp", bad).is_none());
        }
        assert!(Target::new("relative", name).is_none());
        assert!(Target::new("/tmp/../other", name).is_none());
        let layout = Layout::new(280., 200., true, 1);
        let long_name = "é".repeat(100);
        let long = Target::new("/tmp", &long_name).unwrap();
        assert!(review_last(layout, Lang::En, &long) > 0);
        let raw_rows = review_lines(layout, Lang::En, &long).join("");
        assert!(raw_rows.contains(&raw_name(&long_name)));
    }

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
