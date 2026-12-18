//! A single lexical opener in the existing crumb lane. This draws no editor
//! row, selection, fold control or hit target.
use super::{label, Face, Frame, Model, Rect, Text};
use crate::theme::*;

const MAX_COLUMNS: usize = 160;

pub(super) fn draw(f: &mut Frame, t: &mut Text, m: &Model) -> bool {
    let l = f.layout;
    let code_x = l.code_x();
    let width = l.editor.right() - code_x - 8.;
    if !m.sticky_scroll
        || m.page.is_some()
        || m.block.is_some()
        || m.overlay.is_some()
        || width < 140.
    {
        return false;
    }
    let folds = m.fold_view();
    let Some(header) = folds.sticky_header_at(&m.doc, m.first_row) else {
        return false;
    };
    let Some(line) = m.doc.line_slice(u64::from(header.header), 0, MAX_COLUMNS) else {
        return false;
    };
    if !line.chars().any(|ch| ch.is_alphanumeric() || ch == '_') {
        // Do not guess a prior signature for an opener on a delimiter-only
        // line (e.g. a brace on its own or the end of a multiline signature).
        return false;
    }
    let title: String = line
        .chars()
        .map(|ch| match ch {
            '\t' => ' ',
            ch if ch.is_control()
                || matches!(ch, '\u{061c}' | '\u{200e}'..='\u{200f}'
                | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}') =>
            {
                '·'
            }
            ch => ch,
        })
        .collect();
    let lane = Rect::new(l.editor.x, l.crumbs.y, l.editor.w, l.crumbs.h);
    f.scene.clip(lane);
    f.scene.box_(lane, 0., RAISED);
    f.scene
        .box_(Rect::new(lane.x, lane.bottom() - 1., lane.w, 1.), 0., EDGE);
    f.scene.box_(
        Rect::new(lane.x + 7., lane.y + 7., 2., lane.h - 14.),
        1.,
        AMBER,
    );
    let number = (header.header + 1).to_string();
    let scale = f.scene.scale;
    let run = t.shape(&number, Face::Code, 12., lane.h, scale);
    t.draw(
        &mut f.scene,
        code_x - run.width / scale - 12.,
        lane.y,
        &run,
        MUTED,
        &[],
    );
    label(
        t,
        &mut f.scene,
        code_x,
        lane.y,
        width,
        lane.h,
        &title,
        Face::Code,
        13.,
        SECONDARY,
    );
    f.scene.full_clip();
    true
}
