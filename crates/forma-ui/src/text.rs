//! Shaping and cached raster masks. We use installed fonts through fontdb and
//! rustybuzz/swash: no bundled proprietary font or external glyph web service.
use crate::{scene::Scene, theme::*};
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
        let run = Rc::new(Run {
            glyphs,
            width,
            carets,
        });
        // Each entry is one bounded visible fragment or a short chrome label.
        if self.runs.len() >= 512 {
            self.runs.clear();
        }
        self.runs.insert(key, run.clone());
        run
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
/// Fast line-local Rust coloration only; not a parser, never used for edits.
pub fn rust_spans(t: &str) -> Vec<(usize, usize, Ink)> {
    let a = t.as_bytes();
    let mut i = 0;
    let mut spans = Vec::new();
    while i < a.len() {
        let st = i;
        let color;
        if a[i..].starts_with(b"//") {
            spans.push((i, t.len(), COMMENT));
            break;
        }
        if a[i] == b'"' {
            i += 1;
            while i < a.len() {
                match a[i] {
                    b'\\' => i = (i + 2).min(a.len()),
                    b'"' => {
                        i += 1;
                        break;
                    }
                    _ => i += 1,
                }
            }
            color = STRING;
        } else if a[i].is_ascii_digit() {
            i += 1;
            while i < a.len() && (a[i].is_ascii_alphanumeric() || a[i] == b'_') {
                i += 1
            }
            color = NUMBER;
        } else if a[i].is_ascii_alphabetic() || a[i] == b'_' {
            i += 1;
            while i < a.len() && (a[i].is_ascii_alphanumeric() || a[i] == b'_') {
                i += 1
            }
            let word = &t[st..i];
            let tail = t[i..].trim_start();
            color = match word {
                "fn" | "let" | "pub" | "use" | "impl" | "match" | "mut" | "if" | "else" | "for"
                | "while" | "loop" | "enum" | "struct" | "trait" | "mod" | "const" | "static"
                | "crate" | "self" | "Self" | "return" | "async" | "await" | "move" | "dyn"
                | "in" | "as" | "where" | "ref" | "break" | "continue" | "type" | "true"
                | "false" => KEYWORD,
                "str" | "bool" | "usize" | "i32" | "u32" | "u64" | "f32" | "f64" | "u8" => TYPE,
                _ if tail.starts_with('(') || tail.starts_with('!') => CALL,
                _ if a[st].is_ascii_uppercase() => TYPE,
                _ => continue,
            };
        } else {
            i += 1;
            continue;
        }
        spans.push((st, i, color));
    }
    spans
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn no_partial_utf8_token() {
        let a = "fn hello世界() { let s = \"λ\"; } // конец";
        for (l, r, _) in rust_spans(a) {
            assert!(a.is_char_boundary(l) && a.is_char_boundary(r));
        }
    }
}
