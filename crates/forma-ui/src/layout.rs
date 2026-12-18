//! All hit testing/layout use **logical** coordinates. Scale only at the two
//! boundaries: OS input -> logical position, and display list -> native pixels.
use crate::theme::*;
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}
impl Rect {
    pub fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self {
            x,
            y,
            w: w.max(0.),
            h: h.max(0.),
        }
    }
    pub fn right(self) -> f32 {
        self.x + self.w
    }
    pub fn bottom(self) -> f32 {
        self.y + self.h
    }
    pub fn contains(self, x: f32, y: f32) -> bool {
        self.x <= x && x < self.right() && self.y <= y && y < self.bottom()
    }
    pub fn intersects(self, other: Self) -> bool {
        self.x < other.right()
            && other.x < self.right()
            && self.y < other.bottom()
            && other.y < self.bottom()
    }
    pub fn intersection(self, b: Self) -> Self {
        let x = self.x.max(b.x);
        let y = self.y.max(b.y);
        Self::new(
            x,
            y,
            self.right().min(b.right()) - x,
            self.bottom().min(b.bottom()) - y,
        )
    }
    pub fn inset(self, x: f32, y: f32) -> Self {
        Self::new(self.x + x, self.y + y, self.w - 2. * x, self.h - 2. * y)
    }
    pub fn scaled(self, s: f32) -> Self {
        Self::new(self.x * s, self.y * s, self.w * s, self.h * s)
    }
}
#[derive(Clone, Copy, Debug)]
pub struct Layout {
    pub bounds: Rect,
    pub toolbar: Rect,
    pub rail: Rect,
    pub sidebar: Rect,
    pub tab: Rect,
    pub crumbs: Rect,
    pub editor: Rect,
    pub minimap: Rect,
    pub tasks: Rect,
    pub status: Rect,
    pub gutter: f32,
}
impl Layout {
    pub fn new(w: f32, h: f32, sidebar: bool, lines: u64) -> Self {
        let w = w.max(1.);
        let h = h.max(1.);
        let status_h = STATUS_H.min(h / 4.);
        let top = TOP.min(h / 4.);
        let bottom = h - status_h;
        let rail_w = if w >= 410. { RAIL_W } else { 0. };
        let side_w = if sidebar && w >= 760. {
            (w * 0.215).clamp(240., 290.)
        } else {
            0.
        };
        let ex = (rail_w + side_w).min(w);
        let ew = w - ex;
        let tab = TAB.min((bottom - top).max(0.) / 3.);
        let crumb = if h > 330. { 29. } else { 0. };
        let ey = (top + tab + crumb).min(bottom);
        let gutter = (24. + (lines.max(10).ilog10() + 1) as f32 * 9.)
            .clamp(44., 110.)
            .min(ew * 0.25);
        Self {
            bounds: Rect::new(0., 0., w, h),
            toolbar: Rect::new(0., 0., w, top),
            rail: Rect::new(0., top, rail_w, bottom - top),
            sidebar: Rect::new(rail_w, top, side_w, bottom - top),
            tab: Rect::new(ex, top, ew, tab),
            crumbs: Rect::new(ex, top + tab, ew, ey - top - tab),
            tasks: Rect::default(),
            minimap: Rect::default(),
            editor: Rect::new(ex, ey, ew, bottom - ey),
            status: Rect::new(0., bottom, w, status_h),
            gutter,
        }
    }
    pub fn with_tasks(mut self, open: bool) -> Self {
        if open {
            let h = (self.editor.h * 0.36)
                .clamp(94., 250.)
                .min((self.editor.h - 38.).max(0.));
            self.editor.h -= h;
            self.tasks = Rect::new(self.editor.x, self.editor.bottom(), self.editor.w, h);
        }
        self
    }
    /// Shrink only the text viewport: tabs, crumbs and any lower pane retain
    /// their width. All coordinates, including the minimums, are logical.
    pub fn with_minimap(mut self, enabled: bool) -> Self {
        const WIDTH: f32 = 88.;
        const MIN_CODE_AREA: f32 = 420.;
        if enabled
            && self.editor.h >= 160.
            && self.editor.right() - self.code_x() - WIDTH >= MIN_CODE_AREA
        {
            self.editor.w -= WIDTH;
            self.minimap = Rect::new(self.editor.right(), self.editor.y, WIDTH, self.editor.h);
        }
        self
    }
    pub fn fully_visible_rows(self, font_zoom: f32) -> u64 {
        (self.editor.h / (LINE * font_zoom)).floor().max(1.) as u64
    }
    pub fn rows(self, font_zoom: f32) -> usize {
        (self.editor.h / (LINE * font_zoom)).ceil().max(1.) as usize
    }
    pub fn code_x(self) -> f32 {
        self.editor.x + self.gutter + 12.
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn dpi_matrix_preserves_editor_and_clicks() {
        for (w, h) in [
            (1366, 768),
            (1600, 900),
            (1920, 1080),
            (2560, 1440),
            (3440, 1440),
            (3840, 2160),
        ] {
            for s in [1., 1.25, 1.5, 1.75, 2., 2.5, 3.] {
                let l = Layout::new(w as f32 / s, h as f32 / s, true, 9_999);
                assert!(l.editor.w >= 340. && l.editor.h > 100.);
                assert!(!l.sidebar.intersects(l.editor));
                let opened = l.with_tasks(true);
                assert!(opened.tasks.h > 40. && opened.editor.h > 40.);
                assert!(
                    !opened.tasks.intersects(opened.editor)
                        && !opened.tasks.intersects(opened.sidebar)
                );
                assert!((opened.tasks.bottom() - l.editor.bottom()).abs() < 0.001);

                let x = (l.code_x() + 1.) * s;
                let y = (l.editor.y + 1.) * s;
                assert!(l.editor.contains(x / s, y / s));
                assert!(l.status.bottom() <= h as f32 / s + 0.001);
            }
        }
    }
}
