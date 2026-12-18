//! Shaping and cached raster masks. We use installed fonts through fontdb and
//! rustybuzz/swash: no bundled proprietary font or external glyph web service.
use crate::{layout::Rect, scene::Scene, theme::*};
use cosmic_text::{
    Attrs, Buffer, CacheKey, Family, FontSystem, Metrics, Shaping, SwashCache, SwashContent,
    Weight, Wrap,
};
use std::collections::HashMap;
use std::rc::Rc;
pub const ATLAS_SIZE: usize = 2048;
#[derive(Clone, Copy, Hash, PartialEq, Eq)]
pub enum Face {
    Ui,
    Medium,
    Code,
}
#[derive(Clone, Copy)]
struct Glyph {
    key: CacheKey,
    x: i32,
    y: i32,
    byte: usize,
}
pub struct Run {
    glyphs: Vec<Glyph>,
    pub width: f32,
    pub carets: Vec<f32>,
}
impl Run {
    /// Nearest column boundary in this shaped run, in physical pixels.
    pub fn hit(&self, x: f32) -> u64 {
        self.carets
            .iter()
            .enumerate()
            .min_by(|(_, a), (_, b)| ((*a - x).abs()).total_cmp(&(*b - x).abs()))
            .map_or(0, |(i, _)| i as u64)
    }
}
#[derive(Clone, Copy)]
struct Slot {
    left: i32,
    top: i32,
    uv: [u16; 4],
}
/// Consent/receipt text must not silently lose a glyph or draw clipped.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RequiredText {
    DoesNotFit,
    GlyphUnavailable,
    AtlasRetry,
}
pub struct Text {
    fonts: FontSystem,
    medium_weight: Weight,
    raster: SwashCache,
    slots: HashMap<CacheKey, Option<Slot>>,
    runs: HashMap<(String, u32, u32, Face), Rc<Run>>,
    pub atlas: Vec<u8>,
    pub generation: u64,
    shelf_x: usize,
    shelf_y: usize,
    shelf_h: usize,
    exhausted: bool,
}
impl Text {
    pub fn new() -> Self {
        let mut fonts = FontSystem::new();
        // fontdb's CSS defaults may point to a family not installed on a
        // minimal Linux machine. Pick from actual families, never shell out.
        let family = |candidates: &[&str]| {
            candidates
                .iter()
                .find(|c| {
                    fonts
                        .db()
                        .faces()
                        .any(|f| f.families.iter().any(|(n, _)| n.eq_ignore_ascii_case(c)))
                })
                .map(|c| (*c).to_owned())
        };
        let ui = family(&[
            "Inter",
            "Segoe UI Variable",
            "Segoe UI",
            "SF Pro Text",
            "Noto Sans",
            "DejaVu Sans",
            "Liberation Sans",
        ]);
        let code = family(&[
            "JetBrains Mono",
            "Cascadia Code",
            "Fira Code",
            "Menlo",
            "Consolas",
            "DejaVu Sans Mono",
            "Liberation Mono",
        ]);
        // cosmic-text 0.12 matches the requested weight exactly for the
        // default family. A missing 600 face must not pick an unrelated serif.
        let medium_weight = ui
            .as_ref()
            .and_then(|name| {
                fonts
                    .db()
                    .faces()
                    .filter(|f| {
                        f.style == cosmic_text::Style::Normal
                            && f.families.iter().any(|(n, _)| n == name)
                    })
                    .map(|f| f.weight)
                    .min_by_key(|w| (w.0.abs_diff(600), w.0.abs_diff(500)))
            })
            .unwrap_or(Weight::NORMAL);
        if let Some(f) = ui {
            fonts.db_mut().set_sans_serif_family(f);
        }
        if let Some(f) = code {
            fonts.db_mut().set_monospace_family(f);
        }
        Self {
            fonts,
            medium_weight,
            raster: SwashCache::new(),
            slots: HashMap::new(),
            runs: HashMap::new(),
            atlas: vec![0; ATLAS_SIZE * ATLAS_SIZE],
            generation: 1,
            shelf_x: 1,
            shelf_y: 1,
            shelf_h: 0,
            exhausted: false,
        }
    }
    pub fn begin(&mut self) {
        if self.exhausted {
            self.slots.clear();
            self.atlas.fill(0);
            self.shelf_x = 1;
            self.shelf_y = 1;
            self.shelf_h = 0;
            self.exhausted = false;
            self.generation += 1;
        }
    }
    pub fn shape(&mut self, text: &str, face: Face, size: f32, height: f32, scale: f32) -> Rc<Run> {
        let px = size * scale;
        let lh = height * scale;
        let key = (text.to_owned(), px.to_bits(), lh.to_bits(), face);
        if let Some(r) = self.runs.get(&key) {
            return r.clone();
        }
        let run = Rc::new(self.shape_once(text, face, size, height, scale));
        // Each entry is one bounded visible fragment or a short chrome label.
        if self.runs.len() >= 512 {
            self.runs.clear();
        }
        self.runs.insert(key, run.clone());
        run
    }
    /// Terminal transcript and setup fields never become text cache keys.
    /// Glyph atlas entries are individual font masks, not readable lines.
    pub fn shape_once(
        &mut self,
        text: &str,
        face: Face,
        size: f32,
        height: f32,
        scale: f32,
    ) -> Run {
        let px = size * scale;
        let lh = height * scale;
        let mut buf = Buffer::new(&mut self.fonts, Metrics::new(px, lh));
        let attrs = Attrs::new()
            .family(if face == Face::Code {
                Family::Monospace
            } else {
                Family::SansSerif
            })
            .weight(if face == Face::Medium {
                self.medium_weight
            } else {
                Weight::NORMAL
            });
        buf.set_size(&mut self.fonts, None, Some(lh * 2.));
        buf.set_wrap(&mut self.fonts, Wrap::None);
        buf.set_tab_width(&mut self.fonts, 4);
        buf.set_text(&mut self.fonts, text, attrs, Shaping::Advanced);
        buf.shape_until_scroll(&mut self.fonts, false);
        let mut offsets: Vec<_> = text.char_indices().map(|(i, _)| i).collect();
        offsets.push(text.len());
        let mut carets = vec![0.; offsets.len()];
        let mut glyphs = Vec::new();
        let mut width: f32 = 0.;
        if let Some(line) = buf.layout_runs().next() {
            width = line.line_w;
            for g in line.glyphs {
                let p = g.physical((0., line.line_y), 1.);
                glyphs.push(Glyph {
                    key: p.cache_key,
                    x: p.x,
                    y: p.y,
                    byte: g.start,
                });
                let a = offsets.partition_point(|i| *i < g.start);
                let b = offsets.partition_point(|i| *i < g.end);
                if a < b && b < carets.len() {
                    let range = b - a;
                    for (n, f) in carets[a..=b].iter_mut().enumerate() {
                        let t = n as f32 / range as f32;
                        *f = g.x + g.w * if g.level.is_rtl() { 1. - t } else { t };
                    }
                }
            }
        }
        Run {
            glyphs,
            width,
            carets,
        }
    }
    fn slot(&mut self, k: CacheKey) -> Option<Slot> {
        if let Some(s) = self.slots.get(&k) {
            return *s;
        }
        let result = if let Some(im) = self.raster.get_image_uncached(&mut self.fonts, k) {
            let w = im.placement.width as usize;
            let h = im.placement.height as usize;
            if w == 0 || h == 0 || w + 2 >= ATLAS_SIZE || h + 2 >= ATLAS_SIZE {
                None
            } else {
                if self.shelf_x + w + 1 >= ATLAS_SIZE {
                    self.shelf_x = 1;
                    self.shelf_y += self.shelf_h + 1;
                    self.shelf_h = 0;
                }
                if self.shelf_y + h + 1 >= ATLAS_SIZE {
                    self.exhausted = true;
                    return None;
                }
                let (x, y) = (self.shelf_x, self.shelf_y);
                self.shelf_x += w + 1;
                self.shelf_h = self.shelf_h.max(h);
                for i in 0..h {
                    let dst =
                        &mut self.atlas[(y + i) * ATLAS_SIZE + x..(y + i) * ATLAS_SIZE + x + w];
                    match im.content {
                        SwashContent::Mask => dst.copy_from_slice(&im.data[i * w..(i + 1) * w]),
                        SwashContent::Color => {
                            for (o, p) in dst
                                .iter_mut()
                                .zip(im.data[i * w * 4..(i + 1) * w * 4].chunks_exact(4))
                            {
                                *o = p[3];
                            }
                        }
                        SwashContent::SubpixelMask => {
                            for (o, p) in dst
                                .iter_mut()
                                .zip(im.data[i * w * 4..(i + 1) * w * 4].chunks_exact(4))
                            {
                                *o = (u16::from(p[0]) + u16::from(p[1]) + u16::from(p[2]))
                                    .div_ceil(3) as u8;
                            }
                        }
                    }
                }
                self.generation += 1;
                Some(Slot {
                    left: im.placement.left,
                    top: im.placement.top,
                    uv: [x as u16, y as u16, w as u16, h as u16],
                })
            }
        } else {
            None
        };
        self.slots.insert(k, result);
        result
    }
    pub(crate) fn atlas_needs_redraw(&self) -> bool {
        self.exhausted
    }

    /// Draw one complete shaped modal line or roll back its display-list
    /// entries. Ordinary editor drawing intentionally has its own policy.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn draw_required(
        &mut self,
        s: &mut Scene,
        x: f32,
        y: f32,
        bounds: Rect,
        text: &str,
        run: &Run,
        ink: Ink,
    ) -> Result<(), RequiredText> {
        fn contains(outer: Rect, inner: Rect) -> bool {
            inner.x >= outer.x
                && inner.y >= outer.y
                && inner.right() <= outer.right()
                && inner.bottom() <= outer.bottom()
        }

        let checkpoint = s.quads.len();
        let result = (|| {
            if self.exhausted {
                return Err(RequiredText::AtlasRetry);
            }
            if text.chars().any(char::is_control) || run.carets.len() != text.chars().count() + 1 {
                return Err(RequiredText::GlyphUnavailable);
            }
            let scale = s.scale;
            let end = x * scale + run.width;
            let right = bounds.right() * scale;
            if !end.is_finite() || !right.is_finite() || end > right {
                return Err(RequiredText::DoesNotFit);
            }
            let viewport = Rect::new(0., 0., s.w as f32, s.h as f32);
            let bounds = bounds.scaled(scale);
            let ox = (x * scale).round();
            let oy = (y * scale).round();
            let mut visible = false;
            for g in &run.glyphs {
                let Some(ch) = text.get(g.byte..).and_then(|line| line.chars().next()) else {
                    return Err(RequiredText::GlyphUnavailable);
                };
                if !ch.is_whitespace() && g.key.glyph_id == 0 {
                    return Err(RequiredText::GlyphUnavailable);
                }
                let Some(t) = self.slot(g.key) else {
                    if self.exhausted {
                        return Err(RequiredText::AtlasRetry);
                    }
                    // Ordinary separators can advance without an ink mask.
                    if ch.is_whitespace() {
                        continue;
                    }
                    return Err(RequiredText::GlyphUnavailable);
                };
                let gx = ox + (g.x + t.left) as f32;
                let gy = oy + (g.y - t.top) as f32;
                let ink_box = Rect::new(gx, gy, f32::from(t.uv[2]), f32::from(t.uv[3]));
                if !contains(bounds, ink_box) || !contains(viewport, ink_box) {
                    return Err(RequiredText::DoesNotFit);
                }
                let index = s.quads.len();
                s.glyph(gx, gy, t.uv, ink);
                if s.quads
                    .get(index)
                    .is_none_or(|q| !contains(q.clip, ink_box))
                {
                    return Err(RequiredText::DoesNotFit);
                }
                visible |= !ch.is_whitespace();
            }
            if !visible && !text.chars().all(char::is_whitespace) {
                return Err(RequiredText::GlyphUnavailable);
            }
            Ok(())
        })();
        if result.is_err() {
            s.quads.truncate(checkpoint);
        }
        result
    }

    pub fn draw(
        &mut self,
        s: &mut Scene,
        x: f32,
        y: f32,
        r: &Run,
        ink: Ink,
        spans: &[(usize, usize, Ink)],
    ) {
        let ox = (x * s.scale).round();
        let oy = (y * s.scale).round();
        for g in &r.glyphs {
            if let Some(t) = self.slot(g.key) {
                let i = spans.partition_point(|v| v.1 <= g.byte);
                let c = spans.get(i).filter(|v| v.0 <= g.byte).map_or(ink, |v| v.2);
                s.glyph(
                    ox + (g.x + t.left) as f32,
                    oy + (g.y - t.top) as f32,
                    t.uv,
                    c,
                );
            }
        }
    }
}

#[cfg(test)]
mod required_tests {
    use super::*;

    #[test]
    fn required_text_draw_is_atomic_and_retries_an_exhausted_atlas() {
        let mut text = Text::new();
        let message = "Copy published. Check it before relying on it.";
        let run = text.shape_once(message, Face::Ui, 12., 20., 1.);
        let mut scene = Scene::new(450, 64, 1.);
        let bounds = Rect::new(6., 6., 438., 30.);
        text.exhausted = true;
        let checkpoint = scene.quads.len();
        assert_eq!(
            text.draw_required(&mut scene, 8., 8., bounds, message, &run, ERROR),
            Err(RequiredText::AtlasRetry)
        );
        assert_eq!(scene.quads.len(), checkpoint);
        assert!(text.atlas_needs_redraw());
        text.begin();
        assert!(!text.atlas_needs_redraw());
        assert_eq!(
            text.draw_required(&mut scene, 8., 8., bounds, message, &run, ERROR),
            Ok(())
        );
        assert!(scene.quads.len() > checkpoint);
        let before_clipped = scene.quads.len();
        scene.clip(Rect::new(6., 6., 60., 30.));
        assert_eq!(
            text.draw_required(&mut scene, 8., 8., bounds, message, &run, ERROR),
            Err(RequiredText::DoesNotFit)
        );
        assert_eq!(scene.quads.len(), before_clipped);
    }
}
