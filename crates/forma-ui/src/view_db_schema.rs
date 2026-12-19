//! Carbon snapshot overlay. Catalog identifiers and the optional bounded cells
//! use uncached text runs and have no editor clipboard or export pathways.
use super::*;
use crate::db_schema::{
    self, Action, Focus, List, RelationshipEntry, Relationships, Rows, State, TermKind, Viewer,
};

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
    pub(crate) fn preview_fits(self) -> bool {
        // Unlike the schema's keyboard fallback, preview must fit a full
        // painted table row and at least one complete detail field.
        self.tables.h >= HEAD + ROW && self.columns.h >= HEAD + ROW && self.columns.w >= 240.
    }
    fn footer(self) -> Rect {
        let p = self.panel;
        Rect::new(p.x + 14., p.bottom() - 26., p.w - 28., 23.)
    }
    fn action(self) -> Rect {
        let r = self.footer();
        let w = r.w.min(144.);
        Rect::new(r.right() - w, r.y, w, r.h)
    }
    fn row_buttons(self) -> [Rect; 2] {
        let a = self.columns;
        [
            Rect::new(a.right() - 55., a.y + 3., 22., HEAD - 6.),
            Rect::new(a.right() - 28., a.y + 3., 22., HEAD - 6.),
        ]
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
        if v.showing_rows() {
            l.t(
                "READ-ONLY · ROW PREVIEW",
                "ТОЛЬКО ЧТЕНИЕ · СТРОКИ",
                "只读 · 行预览",
            )
        } else {
            l.t(
                "READ-ONLY SNAPSHOT · SCHEMA ONLY",
                "СНИМОК ТОЛЬКО ДЛЯ ЧТЕНИЯ · СХЕМА",
                "只读快照 · 仅架构",
            )
        },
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
                if v.showing_rows() {
                    row_inspector(f, t, l, v, i, g, table);
                } else if v.showing_relationships() {
                    relationship_inspector(f, t, l, v, g);
                } else {
                    columns_list(f, t, m, v, i, dt, g, table);
                }
            }
        }
    }
    footer(f, t, l, v, i, g);
    f.scene.full_clip();
}

fn footer(f: &mut Frame, t: &mut Text, l: Lang, v: &Viewer, i: &Interact, g: Geometry) {
    f.scene.clip(g.panel);
    let mut r = g.footer();
    let usable = g.preview_fits();
    let compact = g.panel.w < 550.;
    let footer_action = v.action(usable);
    if let Some(action) = footer_action {
        let (cmd, caption) = match action {
            Action::Preview => (
                Cmd::DatabasePreview,
                l.t("Preview rows", "Показать строки", "预览行"),
            ),
            Action::InspectRelationships => unreachable!("not the primary footer action"),
            Action::Back => (
                Cmd::DatabaseBackToSchema,
                l.t("Back to schema", "К схеме", "返回架构"),
            ),
        };
        let a = g.action();
        control(f, i, a, cmd, true, v.focus(usable) == Focus::Action);
        ui(t, f, a.inset(9., 0.), caption, TEXT);
        r.w = (a.x - r.x - 8.).max(0.);
    }
    if v.relationship_action(usable) {
        let width = r.w.min(158.);
        let a = Rect::new(r.right() - width, r.y, width, r.h);
        control(
            f,
            i,
            a,
            Cmd::DatabaseRelationships,
            true,
            v.focus(usable) == Focus::Relationships,
        );
        let caption = if width >= 137. {
            l.t("Indexes & keys", "Индексы и связи", "索引与外键")
        } else {
            l.t("Relations", "Связи", "索引与外键")
        };
        ui(t, f, a.inset(9., 0.), caption, TEXT);
        r.w = (a.x - r.x - 8.).max(0.);
    }
    let help = if matches!(footer_action, Some(Action::Preview)) || v.relationship_action(usable) {
        if compact {
            l.t("Reopens snapshot", "Читает снимок снова", "重新读取快照")
        } else {
            l.t(
                "Reads the same path again · Tab moves focus",
                "Снова читает по тому же пути · Tab меняет фокус",
                "重新读取同一路径 · Tab 切换焦点",
            )
        }
    } else if v.showing_rows() && !usable {
        l.t("Enlarge to see rows", "Увеличьте окно", "放大窗口查看行")
    } else if let Rows::Ready(sample) = &v.rows {
        if sample.truncated {
            if compact {
                l.t(
                    "First 16 · more",
                    "Первые 16 · есть ещё",
                    "前 16 行 · 还有更多",
                )
            } else {
                l.t(
                    "First 16 rows · More rows not loaded",
                    "Первые 16 строк · Остальные не загружены",
                    "仅前 16 行 · 未加载其余行",
                )
            }
        } else {
            l.t(
                "← → rows · ↑ ↓ fields",
                "← → строки · ↑ ↓ поля",
                "← → 行 · ↑ ↓ 字段",
            )
        }
    } else if v.showing_relationships() {
        if usable {
            l.t(
                "Metadata only · ↑ ↓ navigate",
                "Только схема · ↑ ↓ выбор",
                "仅元数据 · ↑ ↓ 导航",
            )
        } else {
            l.t(
                "Enlarge to see relationships",
                "Увеличьте окно для просмотра связей",
                "放大窗口查看关系",
            )
        }
    } else if v.showing_rows() {
        l.t("Esc closes", "Esc закрывает", "Esc 关闭")
    } else if v.can_sample_selection() && !usable {
        l.t(
            "Enlarge to preview rows",
            "Увеличьте окно для просмотра строк",
            "放大窗口以预览行",
        )
    } else if !v.tables().is_empty() {
        l.t(
            "Preview unavailable for this table or its catalog size",
            "Просмотр недоступен для этой таблицы или размера её схемы",
            "此表或其架构大小不支持行预览",
        )
    } else {
        l.t(
            "↑↓ navigate · Tab changes list · Esc closes",
            "↑↓ выбор · Tab меняет список · Esc закрывает",
            "↑↓ 导航 · Tab 切换列表 · Esc 关闭",
        )
    };
    ui(t, f, r, help, MUTED);
}
fn control(f: &mut Frame, i: &Interact, r: Rect, cmd: Cmd, enabled: bool, focus: bool) {
    let hover = enabled && r.contains(i.pointer.0, i.pointer.1);
    if enabled {
        f.hits.push(Hit {
            rect: r,
            cmd,
            enabled,
        });
    }
    let fill = if hover && i.pressed == Some(cmd) {
        PRESS
    } else if hover {
        HOVER
    } else if enabled {
        RAISED
    } else {
        CHROME
    };
    let focus = enabled && focus;
    f.scene.border(
        r,
        5.,
        if focus { 2. } else { 1. },
        if focus { AMBER } else { BORDER },
        fill,
    );
}
fn pane(f: &mut Frame, r: Rect, focus: bool) {
    f.scene.clip(r);
    f.scene.border(
        r,
        6.,
        if focus { 2. } else { 1. },
        if focus { AMBER } else { BORDER },
        CHROME,
    );
}
fn relationship_inspector(f: &mut Frame, t: &mut Text, l: Lang, v: &Viewer, g: Geometry) {
    let a = g.columns;
    let fits = g.preview_fits();
    pane(f, a, v.focus(fits) == Focus::Detail);
    if !fits {
        return;
    }
    ui(
        t,
        f,
        Rect::new(a.x + 10., a.y, a.w - 20., HEAD),
        l.t(
            "Indexes & foreign keys",
            "Индексы и внешние ключи",
            "索引与外键",
        ),
        TEXT,
    );
    let report = match &v.relationships {
        Relationships::Off => return,
        Relationships::Loading => {
            ui(
                t,
                f,
                Rect::new(a.x + 10., a.y + HEAD, a.w - 20., ROW),
                l.t("Reading relationships…", "Чтение связей…", "正在读取关系…"),
                SECONDARY,
            );
            return;
        }
        Relationships::Refused(failure) => {
            report_line(
                t,
                f,
                Rect::new(a.x + 10., a.y + HEAD, a.w - 20., a.h - HEAD),
                failure.relationship_text(l),
                13.,
                ERROR,
            );
            return;
        }
        Relationships::Ready(report) => report,
    };
    for (offset, line) in report
        .lines()
        .skip(v.relationship_start)
        .take(g.rows(List::Columns))
        .enumerate()
    {
        let y = a.y + HEAD + offset as f32 * ROW;
        let position = v.relationship_start + offset;
        f.scene.clip(a);
        if position == v.relationship_entry {
            f.scene
                .box_(Rect::new(a.x + 3., y, a.w - 6., ROW), 3., RAISED);
        }
        let (left, right, section) = relationship_line(l, line);
        let x = a.x + 10.;
        let split = a.x + a.w * 0.53;
        if section {
            ui(t, f, Rect::new(x, y, a.w - 20., ROW), &left, SECONDARY);
        } else {
            private_line(t, f, Rect::new(x, y, split - x - 5., ROW), &left, TEXT);
            private_line(
                t,
                f,
                Rect::new(split, y, a.right() - split - 10., ROW),
                &right,
                SECONDARY,
            );
        }
    }
}

fn relationship_line(l: Lang, line: RelationshipEntry<'_>) -> (String, String, bool) {
    // Quote each identifier independently, escape controls first, then shape
    // without adding the inspected names to the shared text cache.
    let name = |s: &str| format!("\"{}\"", db_schema::display(s).replace('"', "\"\""));
    let section = |label: &str, count| (format!("{label} · {count}"), String::new(), true);
    use RelationshipEntry::*;
    let (left, right) = match line {
        Indexes(n) => return section(l.t("Indexes", "Индексы", "索引"), n),
        ForeignKeys(n) => {
            return section(l.t("Outgoing foreign keys", "Внешние ключи", "出站外键"), n)
        }
        Index(i) => {
            let mut labels = i.origin.label().to_owned();
            if i.unique && !matches!(i.origin.label(), "UNIQUE" | "PRIMARY KEY") {
                labels.push_str(" · UNIQUE");
            }
            if i.partial {
                labels.push_str(l.t(" · Partial", " · Частичный", " · 部分"));
            }
            (name(&i.name), labels)
        }
        Term(term) => {
            let value = match term.kind {
                TermKind::Column => name(term.name.as_deref().unwrap_or_default()),
                TermKind::Rowid => String::from("ROWID"),
                TermKind::Expression => l
                    .t("Expression (hidden)", "Выражение скрыто", "表达式已隐藏")
                    .to_owned(),
            };
            let kind = if term.key {
                if term.descending {
                    "DESC"
                } else {
                    "ASC"
                }
            } else {
                l.t("Auxiliary", "Служебное", "辅助")
            };
            let detail = term.collation.as_deref().map_or_else(
                || kind.to_owned(),
                |collation| format!("{kind} · {}", name(collation)),
            );
            (format!("  {}. {value}", term.position + 1), detail)
        }
        ForeignKey(k) => (format!("→ {}", name(&k.references_table)), String::new()),
        Update(a) => (String::from("  ON UPDATE"), a.label().to_owned()),
        Delete(a) => (String::from("  ON DELETE"), a.label().to_owned()),
        KeyColumn(c) => {
            let target = c.to.as_deref().map_or_else(
                || {
                    l.t("Target primary key", "Первичный ключ цели", "目标主键")
                        .to_owned()
                },
                name,
            );
            (
                format!("  {}. {}", c.position + 1, name(&c.from)),
                format!("→ {target}"),
            )
        }
    };
    (left, right, false)
}

fn row_inspector(
    f: &mut Frame,
    t: &mut Text,
    l: Lang,
    v: &Viewer,
    i: &Interact,
    g: Geometry,
    table: &db_schema::Table,
) {
    let a = g.columns;
    let fits = g.preview_fits();
    if a.h < HEAD + 12. {
        return;
    }
    pane(f, a, v.focus(fits) == Focus::Detail);
    let msg = Rect::new(a.x + 10., a.y + 5., a.w - 20., a.h - 10.);
    if !fits {
        report_line(
            t,
            f,
            msg,
            l.t(
                "Enlarge to see row preview.",
                "Увеличьте окно для просмотра строк.",
                "放大窗口以查看行预览。",
            ),
            13.,
            SECONDARY,
        );
        return;
    }
    let sample = match &v.rows {
        Rows::Off => return,
        Rows::Loading => {
            report_line(
                t,
                f,
                msg,
                l.t(
                    "Reading rows from the selected snapshot…",
                    "Чтение строк из выбранного снимка…",
                    "正在从所选快照中读取行…",
                ),
                13.,
                SECONDARY,
            );
            return;
        }
        Rows::Refused(failure) => {
            report_line(t, f, msg, failure.sample_text(l), 13., ERROR);
            return;
        }
        Rows::Ready(sample) => sample,
    };
    let p = &v.position;
    let Some(row) = sample.rows.get(p.row) else {
        report_line(
            t,
            f,
            msg,
            l.t(
                "No rows in this table.",
                "В таблице нет строк.",
                "此表中没有行。",
            ),
            13.,
            SECONDARY,
        );
        return;
    };
    let total = sample.rows.len();
    let caption = format!(
        "{} {} / {}{}",
        l.t("Row", "Строка", "行"),
        p.row + 1,
        total,
        if sample.truncated { "+" } else { "" },
    );
    let [back, next] = g.row_buttons();
    private_line(
        t,
        f,
        Rect::new(a.x + 10., a.y, back.x - a.x - 17., HEAD),
        &caption,
        TEXT,
    );
    f.scene.clip(a);
    control(f, i, back, Cmd::DatabasePreviousRow, p.row > 0, false);
    ico(
        f,
        Icon::LeftChevron,
        back,
        13.,
        if p.row > 0 { SECONDARY } else { MUTED },
    );
    control(f, i, next, Cmd::DatabaseNextRow, p.row + 1 < total, false);
    ico(
        f,
        Icon::Chevron,
        next,
        13.,
        if p.row + 1 < total { SECONDARY } else { MUTED },
    );
    f.scene.box_(
        Rect::new(a.x + 2., a.y + HEAD - 1., a.w - 4., 1.),
        0.,
        BORDER,
    );

    let split = a.x + a.w * 0.35;
    for (n, cell) in row
        .iter()
        .enumerate()
        .skip(p.first_field)
        .take(g.rows(List::Columns))
    {
        let r = Rect::new(
            a.x + 3.,
            a.y + HEAD + (n - p.first_field) as f32 * ROW,
            a.w - 6.,
            ROW,
        );
        f.scene.clip(a);
        if n == p.field {
            f.scene.box_(r, 3., CURRENT);
            f.scene
                .box_(Rect::new(r.x + 1., r.y + 6., 2., ROW - 12.), 1., MUTED);
        }
        let name = &table.columns[n].name;
        let name = if name.is_empty() {
            "\"\"".to_owned()
        } else {
            db_schema::display(name)
        };
        private_line(
            t,
            f,
            Rect::new(r.x + 7., r.y, split - r.x - 13., ROW).intersection(a),
            &name,
            TEXT,
        );
        private_line(
            t,
            f,
            Rect::new(split + 8., r.y, a.right() - split - 16., ROW).intersection(a),
            &cell.display(l),
            SECONDARY,
        );
    }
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
    pane(f, a, v.focus(g.preview_fits()) == Focus::Tables);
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
    pane(f, a, v.focus(g.preview_fits()) == Focus::Detail);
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
            if idx == v.selection.column {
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

    #[test]
    fn preview_actions_fit_a_real_row_and_never_overlap_the_catalog() {
        for (w, h) in [(1180., 740.), (600., 450.), (480., 350.), (330., 245.)] {
            let g = Geometry::new(Rect::new(0., 0., w, h));
            assert!(g.preview_fits(), "{w} x {h}");
            let a = g.action();
            assert_eq!(a.intersection(g.panel), a);
            for area in [g.tables, g.columns] {
                assert!(!a.intersects(area));
            }
            let [prev, next] = g.row_buttons();
            assert!(!prev.intersects(next));
            assert_eq!(prev.intersection(g.columns), prev);
            assert_eq!(next.intersection(g.columns), next);
        }
        let tiny = Geometry::new(Rect::new(0., 0., 280., 200.));
        assert!(!tiny.preview_fits());
        assert_eq!(tiny.action().intersection(tiny.panel), tiny.action());
    }
}
