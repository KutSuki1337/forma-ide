//! LTR logical display-cell layout used explicitly for column selection.
//! Shape each whole grapheme in its assigned cells, not every code point.
use super::{token_color, Face, Frame, Model, Rect, Text};
use crate::{highlights::Paint, model::column, theme::*};
use forma_text::{CellPoint, RectanglePadding};

impl Frame {
    pub fn column_hit(&self, x: f32, y: f32, m: &Model) -> Option<CellPoint> {
        let l = self.layout;
        if !l.editor.contains(x, y)
            || x < l.code_x() - self.cell_step * 0.5
            || x >= l.editor.right() - 8.
        {
            return None;
        }
        let display = m.first_row + ((y - l.editor.y) / (LINE * m.zoom)).floor() as u64;
        let row = m.fold_view().source_row(display)?;
        let origin = if let Some(b) = &m.block {
            b.mark.first_cell
        } else if m.first_col == 0 {
            0
        } else {
            column::cell_at(&m.doc, row, m.first_col)?
        };
        Some(CellPoint {
            row,
            column: (origin + ((x - l.code_x()) / self.cell_step).round() as u64)
                .min(column::COLUMN_LIMIT),
        })
    }
}
pub(super) fn draw(f: &mut Frame, t: &mut Text, m: &Model, paint: Paint<'_>) {
    let Some(b) = &m.block else {
        return;
    };
    let l = f.layout;
    let s = f.scene.scale;
    let fs = CODE_SIZE * m.zoom;
    let h = LINE * m.zoom;
    let x = l.code_x();
    let step = f.cell_step;
    let first = b.mark.first_cell;
    let cols = ((l.editor.right() - x - 8.) / step).ceil().max(1.) as u64;
    let last = first.saturating_add(cols);
    let at_x = |c: u64| x + (c as i64 - first as i64) as f32 * step;
    let bounds = b.selection.bounds();
    let folds = m.fold_view();
    for visible in 0..l.rows(m.zoom) {
        let Some(row) = folds.source_row(m.first_row + visible as u64) else {
            break;
        };
        let y = l.editor.y + visible as f32 * h;
        let body = Rect::new(x, y, (l.editor.right() - x - 8.).max(0.), h);
        f.scene.clip(l.editor);
        if row == b.mark.active.row {
            f.scene
                .box_(Rect::new(l.editor.x, y, l.editor.w, h), 0., CURRENT);
        }
        let number = t.shape(&(row + 1).to_string(), Face::Code, (fs - 1.).max(10.), h, s);
        t.draw(
            &mut f.scene,
            l.editor.x + l.gutter - 4. - number.width / s,
            y,
            &number,
            if row == b.mark.active.row {
                AMBER
            } else {
                LINENO
            },
            &[],
        );
        if folds
            .foldable_at(row)
            .is_some_and(|header| header.collapsed)
        {
            let arrow = t.shape("›", Face::Medium, fs, h, s);
            t.draw(&mut f.scene, l.editor.x + 1., y, &arrow, AMBER, &[]);
        }
        f.scene.clip(body);
        let selected = row
            .checked_sub(bounds.top)
            .and_then(|i| b.selection.rows().get(i as usize));
        if let Some(region) = selected.filter(|_| b.armed) {
            let sx = at_x(region.start_cell);
            let ex = at_x(region.end_cell);
            if ex > sx {
                f.scene
                    .box_(Rect::new(sx, y + 1., ex - sx, h - 2.), 0., SELECTION);
            }
            if region.pad_right > 0 {
                let v0 = region.line_cells + region.pad_left;
                let v1 = v0 + region.pad_right;
                // Virtual area differs from material source cells even if the
                // clipboard row or delete operation is empty.
                let a = at_x(v0);
                let z = at_x(v1);
                f.scene.box_(Rect::new(a, y + 2., z - a, h - 4.), 0., HOVER);
                for c in v0.max(first)..v1.min(last) {
                    f.scene.box_(
                        Rect::new(at_x(c) + step * 0.4, y + h * 0.72, 2., 1.),
                        0.,
                        MUTED,
                    );
                }
            }
            if f.editor_capture && bounds.left == bounds.right {
                let real = at_x(region.start_cell);
                f.scene.box_(Rect::new(real, y + 3., 1., h - 6.), 0., AMBER);
            }
            let edge = at_x(b.mark.active.column);
            if f.editor_capture {
                f.scene.box_(
                    Rect::new(
                        edge,
                        y + 1.,
                        if row == b.mark.active.row { 2. } else { 1. },
                        h - 2.,
                    ),
                    0.,
                    CARET,
                );
                if row == b.mark.active.row {
                    f.caret = Rect::new(edge, y, 2., h);
                }
            }
        }
        let Some((byte, text)) = column::line(&m.doc, row) else {
            let note = t.shape(
                m.lang.t(
                    "Long line · Esc for regular view",
                    "Длинная строка · Esc: обычный вид",
                    "长行 · Esc 返回普通视图",
                ),
                Face::Ui,
                12.,
                h,
                s,
            );
            t.draw(&mut f.scene, x, y, &note, MUTED, &[]);
            continue;
        };
        let spans = paint
            .lexical
            .map(|v| v.line_spans(byte..byte + text.len() as u64, &text))
            .unwrap_or_default();
        for (r, offset, g) in column::cells(&text) {
            if r.start >= last {
                break;
            }
            if r.end <= first || g == " " {
                continue;
            }
            let gx = at_x(r.start);
            let gw = (r.end - r.start) as f32 * step;
            if g == "\t" {
                let a = gx + 2.;
                let z = gx + gw - 3.;
                if z > a {
                    f.scene
                        .box_(Rect::new(a, y + h * 0.57, z - a, 1.), 0., GUIDE);
                    f.scene
                        .box_(Rect::new(z - 1., y + h * 0.57 - 2., 1., 5.), 0., GUIDE);
                }
                continue;
            }
            let k = spans.partition_point(|(_, z, _)| *z <= offset);
            let ink = spans
                .get(k)
                .filter(|(a, _, _)| *a <= offset)
                .map(|(_, _, k)| token_color(*k))
                .unwrap_or(CODE);
            let shown = if g.chars().any(|c| {
                c.is_control() || matches!(c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}')
            }) {
                "·"
            } else {
                g
            };
            let run = t.shape(shown, Face::Code, fs, h, s);
            let left = gx.max(body.x);
            let right = (gx + gw).min(body.right());
            if left >= right {
                continue;
            }
            f.scene.clip(Rect::new(left, y, right - left, h));
            t.draw(
                &mut f.scene,
                gx + ((gw - run.width / s) * 0.5).max(0.),
                y,
                &run,
                ink,
                &[],
            );
            f.scene.clip(body);
        }
        if !m.preedit.is_empty() && row == b.mark.active.row {
            let tx = at_x(b.mark.active.column);
            let run = t.shape(&m.preedit, Face::Code, fs, h, s);
            t.draw(&mut f.scene, tx, y, &run, AMBER, &[]);
            f.scene
                .box_(Rect::new(tx, y + h - 2., run.width / s, 1.), 0., AMBER);
        }
    }
    f.scene.clip(l.editor);
    let visible = (l.editor.h / h).max(1.);
    let total = folds.visible_rows() as f32;
    if total > visible {
        let hh = (l.editor.h * visible / total).clamp(18., l.editor.h.max(18.));
        let y = l.editor.y + (l.editor.h - hh) * m.first_row as f32 / (total - visible).max(1.);
        f.scene
            .box_(Rect::new(l.editor.right() - 7., y, 5., hh), 2.5, EDGE);
    }
    f.scene.full_clip();
}
pub(super) fn status(m: &Model) -> String {
    let b = m.block.as_ref().unwrap();
    let k = b.selection.bounds();
    if !b.armed {
        return m
            .lang
            .t(
                "Column grid · blocked",
                "Столбец · заблокирован",
                "列网格 · 已禁用",
            )
            .into();
    }
    let label = m.lang.t("Column grid", "Столбец", "列网格");
    let padding = if b.mark.padding == RectanglePadding::Space {
        m.lang.t("F8: pad on", "F8: отступ вкл.", "F8: 补空格")
    } else {
        m.lang.t("F8: clamp", "F8: без отступа", "F8: 不补空格")
    };
    format!(
        "{label}  {} × {}   ·   {padding}",
        k.bottom - k.top + 1,
        k.right - k.left
    )
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::{layout::Layout, scene::Scene};
    #[test]
    fn zero_cell_has_a_natural_half_cell_target_not_the_entire_gutter() {
        let m = Model::new();
        let l = Layout::new(1180., 740., true, 1);
        let x = l.code_x();
        let y = l.editor.y + 9.;
        let f = Frame {
            terminal_size: None,
            editor_capture: true,
            find_field: None,
            review_max: 0,
            cell_step: 9.,
            byte_cells: Vec::new(),
            hex_review: None,
            hex_receipt: None,
            scene: Scene::new(1180, 740, 1.),
            layout: l,
            hits: Vec::new(),
            rows: Vec::new(),
            caret: Rect::default(),
            animating: false,
        };
        assert_eq!(
            f.column_hit(x - 2., y, &m),
            Some(CellPoint { row: 0, column: 0 })
        );
        assert_eq!(f.column_hit(x - 6., y, &m), None);
        assert_eq!(
            f.column_hit(x + 26.8, y, &m),
            Some(CellPoint { row: 0, column: 3 })
        );
    }
}
