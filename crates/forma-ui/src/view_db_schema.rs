//! Carbon catalog overlay. Metadata uses uncached text runs, stays in this
//! overlay, and has no access to the editor clipboard or export pathways.
use super::*;
use crate::db_schema::{self, List, State, Viewer};

const ROW: f32 = 26.;
const HEAD: f32 = 26.;

#[derive(Clone, Copy)]
pub(crate) struct Geometry {
    pub panel: Rect,
    pub tables: Rect,
    pub columns: Rect,
}
impl Geometry {
    pub(crate) fn new(bounds: Rect) -> Self {
        let w = (bounds.w - 24.).clamp(1., 940.);
        let h = (bounds.h - 24.).clamp(1., 526.);
        let p = Rect::new((bounds.w - w) / 2., (bounds.h - h) / 2., w, h);
        let body = Rect::new(p.x + 12., p.y + 71., p.w - 24., p.h - 100.);
        let (tables, columns) = if w >= 570. {
            let left = (body.w * 0.34).min(300.);
            (
                Rect::new(body.x, body.y, left, body.h),
                Rect::new(body.x + left + 10., body.y, body.w - left - 10., body.h),
            )
        } else {
            let above = (body.h * 0.35)
                .max(HEAD + ROW)
                .min((body.h - HEAD - ROW - 8.).max(0.));
            (
                Rect::new(body.x, body.y, body.w, above),
                Rect::new(body.x, body.y + above + 8., body.w, body.h - above - 8.),
            )
        };
        Self {
            panel: p,
            tables,
            columns,
        }
    }
    pub(crate) fn rows(self, list: List) -> usize {
        let area = match list {
            List::Tables => self.tables,
            List::Columns => self.columns,
        };
        ((area.h - HEAD - 3.) / ROW).floor().max(1.) as usize
    }
}

fn private_line(t: &mut Text, f: &mut Frame, r: Rect, safe: &str, c: Ink) {
    if r.w < 6. || r.h <= 0. {
        return;
    }
    let scale = f.scene.scale;
    let run = t.shape_once(safe, Face::Code, 12.5, ROW, scale);
    if run.width / scale <= r.w {
        f.scene.clip(r);
        t.draw(&mut f.scene, r.x, r.y, &run, c, &[]);
    } else {
        f.scene.clip(Rect::new(r.x, r.y, r.w - 13., r.h));
        t.draw(&mut f.scene, r.x, r.y, &run, c, &[]);
        f.scene.clip(Rect::new(r.right() - 13., r.y, 13., r.h));
        label(
            t,
            &mut f.scene,
            r.right() - 13.,
            r.y,
            13.,
            r.h,
            "…",
            Face::Code,
            12.5,
            MUTED,
        );
    }
}
fn report_line(t: &mut Text, f: &mut Frame, r: Rect, text: &str, size: f32, c: Ink) -> f32 {
    let scale = f.scene.scale;
    let mut at = 0;
    let mut y = r.y;
    for _ in 0..5 {
        let tail = &text[at..];
        if tail.is_empty() || y + 20. > r.bottom() {
            break;
        }
        let mut end = tail.len();
        if t.shape(tail, Face::Ui, size, 20., scale).width > r.w * scale {
            end = tail
                .char_indices()
                .map(|(i, _)| i)
                .skip(1)
                .chain(std::iter::once(tail.len()))
                .take_while(|&i| {
                    t.shape(&tail[..i], Face::Ui, size, 20., scale).width <= r.w * scale
                })
                .last()
                .unwrap_or_else(|| tail.chars().next().map_or(0, char::len_utf8));
            if let Some((at_space, _)) = tail[..end]
                .char_indices()
                .rfind(|(i, c)| *i > 0 && c.is_whitespace())
            {
                end = at_space;
            }
        }
        label(
            t,
            &mut f.scene,
            r.x,
            y,
            r.w,
            20.,
            &tail[..end],
            Face::Ui,
            size,
            c,
        );
        at += end;
        at += text[at..].len() - text[at..].trim_start().len();
        y += 20.;
    }
    y
}

#[allow(clippy::too_many_arguments)]
pub(super) fn show(f: &mut Frame, t: &mut Text, m: &Model, v: &Viewer, i: &mut Interact, dt: f32) {
    let g = Geometry::new(f.layout.bounds);
    let p = g.panel;
    let l = m.lang;
    f.scene.clip(p);
    f.scene.border(p, 9., 1., EDGE, MODAL);
    if p.w >= 217. {
        icon(
            &mut f.scene,
            Icon::Database,
            Rect::new(p.x + 14., p.y + 12., 21., 21.),
            AMBER,
        );
    }
    let choose_w = if p.w >= 414. { 153. } else { 29. };
    let choose_x = p.right() - choose_w - 48.;
    let title_x = p.x + if p.w >= 217. { 43. } else { 11. };
    bold(
        t,
        f,
        Rect::new(title_x, p.y + 7., choose_x - title_x - 8., 33.),
        l.t("SQLite schema", "Схема SQLite", "SQLite 架构"),
        TEXT,
    );
    let b = button(
        f,
        m,
        i,
        dt,
        Rect::new(choose_x, p.y + 8., choose_w, 29.),
        Cmd::DatabaseOpen,
        Style::Button,
        false,
    );
    if choose_w > 100. {
        ui(
            t,
            f,
            b.inset(9., 0.),
            l.t("Choose snapshot…", "Выбрать снимок…", "选择快照…"),
            SECONDARY,
        );
    } else {
        ico(f, Icon::Folder, b, 15., SECONDARY);
    }
    let b = button(
        f,
        m,
        i,
        dt,
        Rect::new(p.right() - 36., p.y + 8., 26., 29.),
        Cmd::Cancel,
        Style::Plain,
        false,
    );
    ico(f, Icon::Close, b, 15., SECONDARY);
    f.scene
        .box_(Rect::new(p.x + 13., p.y + 47., p.w - 26., 1.), 0., BORDER);
    ui(
        t,
        f,
        Rect::new(p.x + 15., p.y + 49., p.w - 30., 20.),
        l.t(
            "READ-ONLY SNAPSHOT · SCHEMA ONLY",
            "СНИМОК ТОЛЬКО ДЛЯ ЧТЕНИЯ · СХЕМА",
            "只读快照 · 仅架构",
        ),
        AMBER,
    );

    if p.w >= 610. && !v.snapshot_name.is_empty() {
        let x = p.x + p.w * 0.53;
        private_line(
            t,
            f,
            Rect::new(x, p.y + 48., p.right() - x - 15., 22.),
            &v.snapshot_name,
            SECONDARY,
        );
        f.scene.clip(p);
    }

    let message = Rect::new(p.x + 15., p.y + 82., p.w - 30., p.h - 113.);
    match &v.state {
        State::Closed => {}
        State::Loading => {
            ui(
                t,
                f,
                Rect::new(message.x, message.y, message.w, 24.),
                l.t("Reading schema…", "Чтение схемы…", "正在读取架构…"),
                SECONDARY,
            );
        }
        State::Error(e) => {
            let y = report_line(t, f, message, e.text(l), 13., ERROR);
            if e.journal_policy() {
                report_line(
                    t,
                    f,
                    Rect::new(
                        message.x,
                        y + 8.,
                        message.w,
                        (message.bottom() - y - 8.).max(0.),
                    ),
                    l.t(
                        "Do not delete the live database’s sidecar files.",
                        "Не удаляйте служебные файлы работающей базы.",
                        "请勿删除正在使用的数据库的附属文件。",
                    ),
                    12.,
                    SECONDARY,
                );
            }
        }
        State::Ready(tables) if tables.is_empty() => {
            ui(
                t,
                f,
                Rect::new(message.x, message.y, message.w, 27.),
                l.t(
                    "No ordinary user tables in this snapshot.",
                    "В снимке нет обычных пользовательских таблиц.",
                    "此快照没有普通用户表。",
                ),
                SECONDARY,
            );
        }
        State::Ready(tables) => {
            tables_list(f, t, m, v, i, dt, g, tables);
            if let Some(table) = tables.get(v.selection.table) {
                columns_list(f, t, m, v, i, dt, g, table);
            }
        }
    }
    f.scene.clip(p);
    ui(
        t,
        f,
        Rect::new(p.x + 15., p.bottom() - 26., p.w - 30., 23.),
        l.t(
            "↑↓ navigate · Tab changes list · Esc closes",
            "↑↓ выбор · Tab меняет список · Esc закрывает",
            "↑↓ 导航 · Tab 切换列表 · Esc 关闭",
        ),
        MUTED,
    );
    f.scene.full_clip();
}

#[allow(clippy::too_many_arguments)]
fn tables_list(
    f: &mut Frame,
    t: &mut Text,
    m: &Model,
    v: &Viewer,
    i: &mut Interact,
    dt: f32,
    g: Geometry,
    tables: &[db_schema::Table],
) {
    let a = g.tables;
    if a.h < HEAD + 12. {
        return;
    }
    let l = m.lang;
    f.scene.clip(a);
    let active = v.selection.list == List::Tables;
    f.scene
        .border(a, 6., 1., if active { AMBER } else { BORDER }, CHROME);
    bold(
        t,
        f,
        Rect::new(a.x + 9., a.y, a.w - 18., HEAD),
        &format!("{} · {}", l.t("Tables", "Таблицы", "表"), tables.len()),
        TEXT,
    );
    f.scene.box_(
        Rect::new(a.x + 1., a.y + HEAD - 1., a.w - 2., 1.),
        0.,
        BORDER,
    );
    let n = g.rows(List::Tables);
    let first = v.selection.table_start.min(tables.len().saturating_sub(n));
    for (i_row, table) in tables.iter().enumerate().skip(first).take(n) {
        let r = Rect::new(
            a.x + 3.,
            a.y + HEAD + (i_row - first) as f32 * ROW,
            a.w - 6.,
            ROW,
        );
        let focal = i_row == v.selection.table;
        f.scene.clip(a);
        let r = button(
            f,
            m,
            i,
            dt,
            r,
            Cmd::DatabaseTable(i_row),
            if focal { Style::Active } else { Style::Plain },
            false,
        );
        let name = if table.name.is_empty() {
            "\"\"".to_owned()
        } else {
            db_schema::display(&table.name)
        };
        private_line(
            t,
            f,
            r.inset(6., 0.).intersection(a),
            &name,
            if focal { TEXT } else { SECONDARY },
        );
    }
}
#[allow(clippy::too_many_arguments)]
fn columns_list(
    f: &mut Frame,
    t: &mut Text,
    m: &Model,
    v: &Viewer,
    i: &mut Interact,
    dt: f32,
    g: Geometry,
    table: &db_schema::Table,
) {
    let a = g.columns;
    if a.h < HEAD + 12. {
        return;
    }
    let l = m.lang;
    let split = a.x + a.w * 0.53;
    let active = v.selection.list == List::Columns;
    f.scene.clip(a);
    f.scene
        .border(a, 6., 1., if active { AMBER } else { BORDER }, CHROME);
    bold(
        t,
        f,
        Rect::new(a.x + 9., a.y, split - a.x - 15., HEAD),
        &format!(
            "{} · {}",
            l.t("Columns", "Колонки", "列"),
            table.columns.len()
        ),
        TEXT,
    );
    ui(
        t,
        f,
        Rect::new(split + 8., a.y, a.right() - split - 16., HEAD),
        l.t("Declared type", "Объявленный тип", "声明类型"),
        SECONDARY,
    );
    f.scene.box_(
        Rect::new(a.x + 1., a.y + HEAD - 1., a.w - 2., 1.),
        0.,
        BORDER,
    );
    let n = g.rows(List::Columns);
    let first = v
        .selection
        .column_start
        .min(table.columns.len().saturating_sub(n));
    for (idx, c) in table.columns.iter().enumerate().skip(first).take(n) {
        let r = Rect::new(
            a.x + 3.,
            a.y + HEAD + (idx - first) as f32 * ROW,
            a.w - 6.,
            ROW,
        );
        f.scene.clip(a);
        let r = button(
            f,
            m,
            i,
            dt,
            r,
            Cmd::DatabaseColumn(idx),
            if active && idx == v.selection.column {
                Style::Active
            } else {
                Style::Plain
            },
            false,
        );
        let name = if c.name.is_empty() {
            "\"\"".to_owned()
        } else {
            db_schema::display(&c.name)
        };
        private_line(
            t,
            f,
            Rect::new(r.x + 6., r.y, split - r.x - 11., r.h).intersection(a),
            &name,
            TEXT,
        );
        let typ = Rect::new(split + 8., r.y, a.right() - split - 14., r.h).intersection(a);
        if c.declared_type.is_empty() {
            f.scene.clip(a);
            ui(t, f, typ, l.t("Not declared", "Не задан", "未声明"), MUTED);
        } else {
            private_line(t, f, typ, &db_schema::display(&c.declared_type), SECONDARY);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn geometry_remains_inside_modal_in_wide_and_narrow_logical_windows() {
        for (w, h) in [(1180., 740.), (600., 450.), (480., 350.), (330., 245.)] {
            let g = Geometry::new(Rect::new(0., 0., w, h));
            for area in [g.tables, g.columns] {
                assert!(area.x >= g.panel.x && area.y >= g.panel.y);
                assert!(
                    area.right() <= g.panel.right() + 0.001
                        && area.bottom() <= g.panel.bottom() + 0.001
                );
            }
            assert!(!g.tables.intersects(g.columns));
            assert!(g.rows(List::Tables) >= 1 && g.rows(List::Columns) >= 1);
        }
    }
}
