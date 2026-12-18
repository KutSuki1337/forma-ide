//! Bounded result list; only relative paths and 1-based positions are painted.
//! File names bypass the normal text-run cache and are never actionable paths.
use super::*;
use crate::{
    db_schema,
    project_find::{Panel, State},
};

const ROW: f32 = 26.;
const HEAD: f32 = 26.;
#[derive(Clone, Copy)]
pub(crate) struct Geometry {
    pub panel: Rect,
    pub list: Rect,
}
impl Geometry {
    pub(crate) fn new(bounds: Rect) -> Self {
        let w = (bounds.w - 24.).clamp(1., 940.);
        let h = (bounds.h - 24.).clamp(1., 560.);
        let panel = Rect::new((bounds.w - w) / 2., (bounds.h - h) / 2., w, h);
        let list = Rect::new(panel.x + 12., panel.y + 98., panel.w - 24., panel.h - 155.);
        Self { panel, list }
    }
    pub(crate) fn rows(self) -> usize {
        ((self.list.h - HEAD - 3.) / ROW).floor().max(1.) as usize
    }
}

fn path_line(t: &mut Text, f: &mut Frame, r: Rect, text: &str, color: Ink) {
    if r.w < 8. || r.h <= 0. {
        return;
    }
    let scale = f.scene.scale;
    let run = t.shape_once(text, Face::Code, 12.5, ROW, scale);
    let full = run.width / scale;
    if full <= r.w {
        f.scene.clip(r);
        t.draw(&mut f.scene, r.x, r.y, &run, color, &[]);
    } else {
        f.scene.clip(Rect::new(r.x, r.y, 13., r.h));
        label(
            t,
            &mut f.scene,
            r.x,
            r.y,
            13.,
            r.h,
            "…",
            Face::Code,
            12.5,
            MUTED,
        );
        f.scene.clip(Rect::new(r.x + 13., r.y, r.w - 13., r.h));
        t.draw(&mut f.scene, r.right() - full, r.y, &run, color, &[]);
    }
}
fn printable_path(full: &str) -> String {
    // Keep the tail (usually the distinguishing filename) even when a long
    // raw path would exceed the inert display's shaping budget.
    if full.len() <= 360 {
        db_schema::display(full)
    } else {
        let i = full.ceil_char_boundary(full.len() - 335);
        format!("…{}", db_schema::display(&full[i..]))
    }
}

pub(super) fn show(f: &mut Frame, t: &mut Text, m: &Model, v: &Panel, i: &mut Interact, dt: f32) {
    let g = Geometry::new(f.layout.bounds);
    let a = g.panel;
    let l = m.lang;
    f.scene.clip(a);
    f.scene.border(a, 9., 1., EDGE, MODAL);
    let b_w = if a.w >= 410. { 153. } else { 28. };
    let b_x = a.right() - 48. - b_w;
    let start = a.x + if a.w >= 240. { 41. } else { 11. };
    if a.w >= 240. {
        icon(
            &mut f.scene,
            Icon::Search,
            Rect::new(a.x + 14., a.y + 12., 20., 20.),
            AMBER,
        );
    }
    bold(
        t,
        f,
        Rect::new(start, a.y + 7., b_x - start - 8., 33.),
        l.t("Find in Project", "Поиск в проекте", "项目查找"),
        TEXT,
    );
    let b = button(
        f,
        m,
        i,
        dt,
        Rect::new(b_x, a.y + 8., b_w, 29.),
        Cmd::ProjectFind,
        Style::Button,
        false,
    );
    if b_w < 50. {
        ico(f, Icon::Search, b, 15., SECONDARY);
    } else {
        ui(
            t,
            f,
            b.inset(9., 0.),
            l.t("New search…", "Новый поиск…", "新建搜索…"),
            SECONDARY,
        );
    }
    let b = button(
        f,
        m,
        i,
        dt,
        Rect::new(a.right() - 37., a.y + 8., 27., 29.),
        Cmd::Cancel,
        Style::Plain,
        false,
    );
    ico(f, Icon::Close, b, 15., SECONDARY);
    f.scene
        .box_(Rect::new(a.x + 13., a.y + 46., a.w - 26., 1.), 0., BORDER);
    ui(
        t,
        f,
        Rect::new(a.x + 15., a.y + 47., a.w - 30., 22.),
        l.t(
            "LITERAL · RESULT LIST ONLY · NO EDITOR OPEN",
            "ТЕКСТ · ТОЛЬКО СПИСОК · БЕЗ ОТКРЫТИЯ В РЕДАКТОРЕ",
            "字面量 · 仅预览 · 不在编辑器中打开文件",
        ),
        AMBER,
    );
    if a.w >= 740. && !v.folder_label.is_empty() {
        let x = a.x + a.w * 0.56;
        path_line(
            t,
            f,
            Rect::new(x, a.y + 45., a.right() - x - 16., 22.),
            &v.folder_label,
            SECONDARY,
        );
        f.scene.clip(a);
    }
    let info = Rect::new(a.x + 15., a.y + 71., a.w - 30., 25.);
    match &v.state {
        State::Closed => {}
        State::Pending => {
            ui(
                t,
                f,
                info,
                l.t(
                    "Searching selected folder…",
                    "Поиск в выбранной папке…",
                    "正在搜索所选目录…",
                ),
                SECONDARY,
            );
        }
        State::Failed(reason) => {
            let sentence = reason.text(l);
            let scale = f.scene.scale;
            let run = t.shape(sentence, Face::Ui, 13., 21., scale);
            if run.width <= info.w * scale {
                ui(t, f, info, sentence, ERROR);
            } else {
                let mut tail = sentence;
                for r in 0..4 {
                    if tail.is_empty() {
                        break;
                    }
                    let mut end = 0;
                    for (n, c) in tail.char_indices().take(180) {
                        let stop = n + c.len_utf8();
                        if t.shape(&tail[..stop], Face::Ui, 13., 21., scale).width > info.w * scale
                        {
                            break;
                        }
                        end = stop;
                    }
                    if end == 0 {
                        break;
                    }
                    if end < tail.len() {
                        if let Some((word_end, _)) = tail[..end]
                            .char_indices()
                            .rfind(|(i, c)| *i > 0 && c.is_whitespace())
                        {
                            end = word_end;
                        }
                    }
                    ui(
                        t,
                        f,
                        Rect::new(info.x, info.y + r as f32 * 22., info.w, 21.),
                        &tail[..end],
                        ERROR,
                    );
                    tail = tail[end..].trim_start();
                }
            }
        }
        State::Ready(data) => {
            let left = if data.limited {
                format!(
                    "{} · {}",
                    l.t("Limited", "Лимит", "已达限制"),
                    data.matches.len()
                )
            } else {
                format!(
                    "{} · {}",
                    l.t("Matches", "Совпадения", "匹配"),
                    data.matches.len()
                )
            };
            let skipped = format!(
                "{} · {}",
                l.t("Skipped", "Пропущено", "已跳过"),
                data.skipped
            );
            let right = if a.w >= 540. {
                format!(
                    "{skipped} · {} {}",
                    data.read_files,
                    l.t("files read", "прочитано", "已读文件")
                )
            } else {
                skipped
            };
            let lw = if a.w >= 440. { 171. } else { a.w * 0.39 };
            bold(
                t,
                f,
                Rect::new(info.x, info.y, lw, info.h),
                &left,
                if data.limited { AMBER } else { TEXT },
            );
            ui(
                t,
                f,
                Rect::new(info.x + lw + 6., info.y, info.w - lw - 6., info.h),
                &right,
                SECONDARY,
            );
            if data.matches.is_empty() {
                ui(
                    t,
                    f,
                    Rect::new(info.x, a.y + 106., info.w, 27.),
                    if data.limited {
                        l.t(
                            "No matches within the scan limit.",
                            "В проверенной части совпадений нет.",
                            "扫描限制内没有匹配。",
                        )
                    } else {
                        l.t(
                            "No matches in the scanned files.",
                            "В проверенных файлах совпадений нет.",
                            "已扫描的文件中没有匹配。",
                        )
                    },
                    SECONDARY,
                );
            } else {
                results(f, t, m, v, i, dt, g);
            }
        }
    }
    f.scene.clip(a);
    if let Some(item) = v.results().get(v.selected) {
        let r = Rect::new(a.x + 15., a.bottom() - 52., a.w - 30., 24.);
        path_line(t, f, r, &printable_path(&item.file), SECONDARY);
        f.scene.clip(a);
    }
    ui(
        t,
        f,
        Rect::new(a.x + 15., a.bottom() - 25., a.w - 30., 22.),
        l.t(
            "↑↓ navigate · Esc closes · No source lines displayed",
            "↑↓ выбор · Esc закрывает · Строки файла не показаны",
            "↑↓ 导航 · Esc 关闭 · 不显示源文件行",
        ),
        MUTED,
    );
    f.scene.full_clip();
}

fn results(
    f: &mut Frame,
    t: &mut Text,
    m: &Model,
    v: &Panel,
    i: &mut Interact,
    dt: f32,
    g: Geometry,
) {
    let a = g.list;
    if a.h < HEAD + 12. {
        return;
    }
    let l = m.lang;
    let narrow = a.w < 445.;
    let column = if narrow { 104. } else { 82. };
    let coords = if narrow { 108. } else { 181. };
    let split = a.right() - coords;
    f.scene.clip(a);
    f.scene.border(a, 6., 1., EDGE, CHROME);
    bold(
        t,
        f,
        Rect::new(a.x + 9., a.y, split - a.x - 12., HEAD),
        l.t("Relative file", "Относительный путь", "相对文件路径"),
        TEXT,
    );
    if narrow {
        ui(
            t,
            f,
            Rect::new(split + 8., a.y, column - 8., HEAD),
            l.t("Line:column", "Строка:столбец", "行:列"),
            SECONDARY,
        );
    } else {
        ui(
            t,
            f,
            Rect::new(split + 8., a.y, column - 8., HEAD),
            l.t("Line", "Строка", "行"),
            SECONDARY,
        );
        ui(
            t,
            f,
            Rect::new(split + column + 9., a.y, column - 8., HEAD),
            l.t("Column", "Столбец", "列"),
            SECONDARY,
        );
    }
    f.scene.box_(
        Rect::new(a.x + 1., a.y + HEAD - 1., a.w - 2., 1.),
        0.,
        BORDER,
    );
    let n = g.rows();
    let start = v.top.min(v.results().len().saturating_sub(n));
    for (idx, hit) in v.results().iter().enumerate().skip(start).take(n) {
        f.scene.clip(a);
        let r = Rect::new(
            a.x + 3.,
            a.y + HEAD + (idx - start) as f32 * ROW,
            a.w - 6.,
            ROW,
        );
        let selected = idx == v.selected;
        let r = button(
            f,
            m,
            i,
            dt,
            r,
            Cmd::ProjectRow(idx),
            if selected {
                Style::Active
            } else {
                Style::Plain
            },
            false,
        );
        let path = Rect::new(r.x + 6., r.y, split - r.x - 10., r.h).intersection(a);
        path_line(
            t,
            f,
            path,
            &printable_path(&hit.file),
            if selected { TEXT } else { SECONDARY },
        );
        f.scene.clip(a);
        if narrow {
            label(
                t,
                &mut f.scene,
                split + 8.,
                r.y,
                column - 8.,
                r.h,
                &format!("{}:{}", hit.line, hit.column),
                Face::Code,
                12.,
                TEXT,
            );
        } else {
            label(
                t,
                &mut f.scene,
                split + 8.,
                r.y,
                column - 8.,
                r.h,
                &hit.line.to_string(),
                Face::Code,
                12.,
                TEXT,
            );
            label(
                t,
                &mut f.scene,
                split + column + 9.,
                r.y,
                column - 8.,
                r.h,
                &hit.column.to_string(),
                Face::Code,
                12.,
                TEXT,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn narrow_geometry_stays_inside_modal() {
        for (w, h) in [(1180., 740.), (600., 450.), (480., 350.), (330., 245.)] {
            let g = Geometry::new(Rect::new(0., 0., w, h));
            assert!(g.list.x >= g.panel.x && g.list.y >= g.panel.y);
            assert!(g.list.right() <= g.panel.right() && g.list.bottom() <= g.panel.bottom());
            assert!(g.rows() >= 1);
        }
    }
}
