#[path = "view_column.rs"]
mod column_view;
#[path = "view_find.rs"]
mod find_view;
#[path = "view_form_design.rs"]
mod form_view;
#[path = "view_hex.rs"]
mod hex_view;
#[path = "view_minimap.rs"]
mod minimap_view;
#[path = "view_project_find.rs"]
pub(crate) mod project_view;
#[path = "view_replace.rs"]
mod replacement_view;
#[path = "view_db_schema.rs"]
pub(crate) mod schema_view;
#[path = "view_sticky.rs"]
mod sticky_view;
#[path = "view_symbols.rs"]
mod symbol_view;
#[path = "view_terminal.rs"]
mod terminal_view;
#[path = "view_tasks.rs"]
mod tool_pane;
use crate::{
    layout::{Layout, Rect},
    model::{Cmd, Lang, Menu, Model, Overlay, Prompt},
    scene::{icon, Icon, Scene},
    text::{Face, Run, Text},
    theme::*,
};
use std::collections::HashMap;
use std::rc::Rc;
use std::time::Instant;

#[derive(Clone, Copy)]
pub struct Hit {
    pub rect: Rect,
    pub cmd: Cmd,
    pub enabled: bool,
}
pub struct Row {
    pub rect: Rect,
    pub x: f32,
    pub row: u64,
    pub col: u64,
    pub run: Rc<Run>,
}
pub struct Frame {
    pub terminal_size: Option<forma_tools::terminal::TerminalSize>,
    pub editor_capture: bool,
    pub find_field: Option<(Rect, f32, Rc<Run>)>,
    pub cell_step: f32,
    pub review_max: usize,
    pub byte_cells: Vec<(Rect, u64)>,
    pub hex_review: Option<crate::bytes::ReviewFrame>,
    pub hex_receipt: Option<u64>,
    pub scene: Scene,
    pub layout: Layout,
    pub hits: Vec<Hit>,
    pub rows: Vec<Row>,
    pub caret: Rect,
    pub animating: bool,
}
impl Frame {
    pub fn hit(&self, p: (f32, f32)) -> Option<Hit> {
        self.hits
            .iter()
            .rev()
            .copied()
            .find(|h| h.rect.contains(p.0, p.1))
    }
    pub fn position(&self, x: f32, y: f32) -> Option<(u64, u64)> {
        if !self.layout.editor.contains(x, y) {
            return None;
        }
        let r = self
            .rows
            .iter()
            .find(|r| r.rect.contains(x, y))
            .or_else(|| self.rows.last())?;
        Some((r.row, r.col + r.run.hit((x - r.x) * self.scene.scale)))
    }
}
#[derive(Default)]
struct Spring {
    amount: f32,
    velocity: f32,
}
/// Only the underline travels between active tabs. Editor content and hit
/// targets change immediately; no timer is requested after 125 milliseconds.
#[derive(Default)]
struct TabUnderline {
    current: Option<(crate::tabs::TabId, Rect, Rect)>,
    motion: Option<(Rect, Instant)>,
}
impl TabUnderline {
    fn position(
        &mut self,
        id: crate::tabs::TabId,
        dest: Rect,
        now: Instant,
        reduced: bool,
    ) -> (Rect, bool) {
        if let Some((old, previous_dest, visible)) = self.current {
            if old != id && !reduced && visible != dest {
                self.motion = Some((visible, now));
            } else if reduced || previous_dest != dest {
                self.motion = None;
            }
        }
        let mut visible = dest;
        if let Some((from, start)) = self.motion {
            let t = (now.saturating_duration_since(start).as_secs_f32() / 0.125).min(1.);
            if t < 1. {
                let a = 1. - (1. - t).powi(3);
                visible.x = from.x + a * (dest.x - from.x);
                visible.w = from.w + a * (dest.w - from.w);
            } else {
                self.motion = None;
            }
        }
        self.current = Some((id, dest, visible));
        (visible, self.motion.is_some())
    }
}
pub struct Interact {
    pub pointer: (f32, f32),
    pub pressed: Option<Cmd>,
    pub focus: Option<Cmd>,
    springs: HashMap<Cmd, Spring>,
    previous: Instant,
    underline: TabUnderline,
}
impl Default for Interact {
    fn default() -> Self {
        Self {
            pointer: (-100., -100.),
            pressed: None,
            focus: None,
            springs: HashMap::new(),
            previous: Instant::now(),
            underline: TabUnderline::default(),
        }
    }
}
#[derive(Clone, Copy)]
enum Style {
    Plain,
    Button,
    Active,
}
#[allow(clippy::too_many_arguments)]
fn button(
    f: &mut Frame,
    m: &Model,
    i: &mut Interact,
    delta: f32,
    r: Rect,
    c: Cmd,
    style: Style,
    block: bool,
) -> Rect {
    let enabled = m.can(c);
    let hover = !block && enabled && r.contains(i.pointer.0, i.pointer.1);
    let pressed = hover && i.pressed == Some(c);
    f.hits.push(Hit {
        rect: r,
        cmd: c,
        enabled,
    });
    let target = if pressed {
        -0.032
    } else if hover {
        0.018
    } else {
        0.
    };
    let sp = i.springs.entry(c).or_default();
    if m.reduced {
        sp.amount = 0.;
        sp.velocity = 0.;
    } else {
        let steps = (delta / 0.008).ceil().max(1.) as usize;
        let dt = delta / steps as f32;
        for _ in 0..steps {
            let force = (target - sp.amount) * 690. - sp.velocity * 39.;
            sp.velocity += force * dt;
            sp.amount += sp.velocity * dt;
        }
        let unsettled = (sp.amount - target).abs() > 0.0004 || sp.velocity.abs() > 0.008;
        if unsettled {
            f.animating = true;
        } else {
            sp.amount = target;
            sp.velocity = 0.;
        }
    }
    let body = r.inset(-r.w * sp.amount / 2., -r.h * sp.amount / 2.);
    if hover && !pressed && !m.reduced {
        f.scene.box_(
            Rect::new(body.x, body.y + 1.5, body.w, body.h),
            5.,
            Ink(0, 0, 0, 50),
        );
    }
    let (fill, edge) = if pressed {
        (PRESS, EDGE)
    } else if hover {
        (HOVER, EDGE)
    } else {
        match style {
            Style::Button => (RAISED, BORDER),
            Style::Active => (HOVER, BORDER),
            Style::Plain => (BACK, BACK),
        }
    };
    if hover || !matches!(style, Style::Plain) {
        f.scene.border(body, 5., 1., edge, fill);
    }
    if !block && i.focus == Some(c) {
        let v = body.inset(1., 1.);
        for (a, b) in [
            ([v.x + 2., v.y], [v.right() - 2., v.y]),
            (
                [v.x + 2., v.bottom() - 1.],
                [v.right() - 2., v.bottom() - 1.],
            ),
            ([v.x, v.y + 2.], [v.x, v.bottom() - 2.]),
            (
                [v.right() - 1., v.y + 2.],
                [v.right() - 1., v.bottom() - 2.],
            ),
        ] {
            f.scene.line(a, b, 1.3, AMBER);
        }
    }
    body
}
#[allow(clippy::too_many_arguments)]
fn label(
    t: &mut Text,
    s: &mut Scene,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    txt: &str,
    face: Face,
    size: f32,
    c: Ink,
) -> f32 {
    if w < 4. || h <= 0. {
        return 0.;
    }
    let run = t.shape(txt, face, size, h, s.scale);
    if run.width <= w * s.scale {
        t.draw(s, x, y, &run, c, &[]);
        return run.width / s.scale;
    }
    let dots = t.shape("…", face, size, h, s.scale);
    if dots.width > w * s.scale {
        return 0.;
    }
    let max = w * s.scale - dots.width;
    let n = run
        .carets
        .iter()
        .skip(1)
        .take_while(|v| **v <= max)
        .count()
        .min(txt.chars().count());
    let mut cut: String = txt.chars().take(n).collect();
    cut.push('…');
    let short = t.shape(&cut, face, size, h, s.scale);
    t.draw(s, x, y, &short, c, &[]);
    short.width / s.scale
}
fn ui(t: &mut Text, f: &mut Frame, r: Rect, v: &str, c: Ink) -> f32 {
    label(t, &mut f.scene, r.x, r.y, r.w, r.h, v, Face::Ui, UI_SIZE, c)
}
fn bold(t: &mut Text, f: &mut Frame, r: Rect, v: &str, c: Ink) -> f32 {
    label(
        t,
        &mut f.scene,
        r.x,
        r.y,
        r.w,
        r.h,
        v,
        Face::Medium,
        UI_SIZE,
        c,
    )
}
fn ico(f: &mut Frame, k: Icon, r: Rect, size: f32, c: Ink) {
    icon(
        &mut f.scene,
        k,
        Rect::new(r.x + (r.w - size) / 2., r.y + (r.h - size) / 2., size, size),
        c,
    );
}
fn file_ink(path: &std::path::Path) -> Ink {
    match path
        .extension()
        .and_then(|v| v.to_str())
        .unwrap_or_default()
    {
        "rs" => RUST,
        "toml" | "yaml" | "yml" => KEYWORD,
        "md" | "txt" => TYPE,
        "json" => STRING,
        _ => SECONDARY,
    }
}
fn file_icon(path: &std::path::Path) -> Icon {
    match path
        .extension()
        .and_then(|v| v.to_str())
        .unwrap_or_default()
    {
        "rs" | "py" | "js" | "ts" | "c" | "cpp" | "h" | "css" | "html" => Icon::Code,
        _ => Icon::File,
    }
}
fn syntax_name(m: &Model, state: crate::highlights::State) -> String {
    use crate::{highlights::State, lexical::Language};
    let Some(lang) = m.doc.path().and_then(Language::for_path) else {
        return m.lang.t("Plain text", "Текст", "纯文本").into();
    };
    let name = match lang {
        Language::Rust => "Rust",
        Language::Python => "Python",
        Language::JavaScript => "JavaScript",
        Language::TypeScript => "TypeScript",
        Language::C => "C23",
        Language::Cpp => "C++23",
    };
    let suffix = match state {
        State::Pending => "…",
        State::Ready => m.lang.t("Lexical", "Лексика", "词法"),
        State::Partial => m.lang.t("Partial", "Частично", "部分"),
        State::Large => m.lang.t("Plain >1 MiB", "Текст >1 МиБ", "纯文本 >1 MiB"),
        State::Unavailable | State::None => m.lang.t("Plain", "Текст", "纯文本"),
    };
    format!("{name} · {suffix}")
}
fn token_color(k: crate::lexical::Kind) -> Ink {
    use crate::lexical::Kind::*;
    match k {
        Keyword => KEYWORD,
        String | Character => STRING,
        Number => NUMBER,
        Comment | DocComment => COMMENT,
        Literal => LITERAL,
        Lifetime => TYPE,
        Invalid => ERROR,
        Identifier | Operator | Punctuation => CODE,
    }
}
fn section(f: &mut Frame, t: &mut Text, x: f32, y: f32, w: f32, name: &str) {
    icon(
        &mut f.scene,
        Icon::Down,
        Rect::new(x, y + 5., 14., 14.),
        MUTED,
    );
    bold(t, f, Rect::new(x + 20., y, w - 22., 24.), name, SECONDARY);
}
fn rect_rule(s: &mut Scene, r: Rect, c: Ink) {
    s.box_(r, 0., c);
}
#[derive(Clone, Copy)]
pub struct Workspace<'a> {
    pub regex: Option<&'a crate::regex_find::Finder>,
    pub replace: Option<&'a crate::replace::Panel>,
    pub picker: Option<&'a crate::symbols::Picker>,
    pub paint: crate::highlights::Paint<'a>,
    pub minimap: crate::minimap::Paint<'a>,
    pub form: Option<&'a crate::form_design::Panel>,
    pub tabs: &'a crate::tabs::Strip,
    pub tasks: &'a crate::tasks::Tasks,
    pub terminal: &'a crate::terminal_panel::Panel,
    pub database: Option<&'a crate::db_schema::Viewer>,
    pub project: Option<&'a crate::project_find::Panel>,
}
pub fn build(
    m: &Model,
    workspace: Workspace<'_>,
    i: &mut Interact,
    t: &mut Text,
    w: u32,
    h: u32,
    scale: f32,
) -> Frame {
    t.begin();
    let tabs = workspace.tabs;
    let tasks = workspace.tasks;
    let l = Layout::new(
        w as f32 / scale,
        h as f32 / scale,
        m.sidebar,
        m.doc.line_count(),
    )
    .with_tasks(
        tasks.open || workspace.terminal.open || matches!(m.overlay, Some(Overlay::Replace)),
    )
    .with_minimap(m.show_minimap());
    let cell_step = (t
        .shape("0", Face::Code, CODE_SIZE * m.zoom, LINE * m.zoom, scale)
        .width
        / scale)
        .max(1.);
    let mut f = Frame {
        terminal_size: None,
        editor_capture: !(workspace.terminal.capture
            || l.minimap.w > 0. && i.focus == Some(Cmd::MinimapFocus)),
        find_field: None,
        cell_step,
        review_max: 0,
        scene: Scene::new(w, h, scale),
        layout: l,
        hits: Vec::new(),
        rows: Vec::new(),
        byte_cells: Vec::new(),
        hex_review: None,
        hex_receipt: None,
        caret: Rect::default(),
        animating: false,
    };
    let now = Instant::now();
    let dt = now
        .duration_since(i.previous)
        .as_secs_f32()
        .clamp(0.001, 0.04);
    i.previous = now;
    let block = m.overlay.is_some();
    let width = l.bounds.w;
    let lang = m.lang;
    f.scene.box_(l.bounds, 0., BACK);
    f.scene.box_(l.toolbar, 0., TOOLBAR);
    f.scene.box_(l.rail, 0., CHROME);
    f.scene.box_(l.sidebar, 0., PANEL);
    f.scene.box_(l.tab, 0., CHROME);
    f.scene.box_(l.crumbs, 0., EDITOR);
    f.scene.box_(l.editor, 0., EDITOR);
    f.scene.box_(l.status, 0., STATUS);
    // Keep platform window decorations. Never paint fake minimize/maximize.
    icon(
        &mut f.scene,
        Icon::Brand,
        Rect::new(13., 8., 25., 25.),
        AMBER,
    );
    label(
        t,
        &mut f.scene,
        46.,
        0.,
        94.,
        l.toolbar.h,
        "Forma IDE",
        Face::Medium,
        15.,
        TEXT,
    );
    let brand_end = 132.;
    if width > 650. {
        rect_rule(&mut f.scene, Rect::new(brand_end, 12., 1., 18.), BORDER);
        let mut x = brand_end + 10.;
        for c in [Cmd::FileMenu, Cmd::EditMenu, Cmd::ViewMenu] {
            let text = c.label(lang);
            let cw = t.shape(text, Face::Ui, 13., 28., scale).width / scale + 18.;
            let r = button(
                &mut f,
                m,
                i,
                dt,
                Rect::new(x, 7., cw, 28.),
                c,
                Style::Plain,
                block,
            );
            ui(
                t,
                &mut f,
                Rect::new(r.x + 9., 7., cw - 12., 28.),
                text,
                SECONDARY,
            );
            x += cw + 2.;
        }
    }
    let right = width - 12.;
    let ps = if width >= 760. {
        168.
    } else if width >= 500. {
        125.
    } else {
        32.
    };
    let show_save = width >= 400.;
    let cmd_end = if show_save { right - 76. } else { right };
    let pr = Rect::new(cmd_end - ps, 7., ps, 28.);
    let pr = button(&mut f, m, i, dt, pr, Cmd::Palette, Style::Button, block);
    icon(
        &mut f.scene,
        Icon::Keyboard,
        Rect::new(pr.x + 8., pr.y + 6., 17., 17.),
        MUTED,
    );
    if ps > 40. {
        ui(
            t,
            &mut f,
            Rect::new(pr.x + 32., pr.y, ps - 72., pr.h),
            Cmd::Palette.label(lang),
            SECONDARY,
        );
        label(
            t,
            &mut f.scene,
            pr.right() - 26.,
            pr.y,
            21.,
            pr.h,
            "F1",
            Face::Code,
            11.,
            MUTED,
        );
    }
    if show_save {
        for (x, c, k) in [
            (right - 63., Cmd::Open, Icon::Folder),
            (right - 30., Cmd::Save, Icon::Save),
        ] {
            let r = button(
                &mut f,
                m,
                i,
                dt,
                Rect::new(x, 7., 30., 28.),
                c,
                Style::Plain,
                block,
            );
            ico(&mut f, k, r, 17., if m.can(c) { SECONDARY } else { MUTED });
        }
    }
    if l.rail.w > 0. {
        for (y, c, k, active) in [
            (l.rail.y + 10., Cmd::Sidebar, Icon::Panel, l.sidebar.w > 0.),
            (l.rail.y + 52., Cmd::Find, Icon::Search, false),
            (
                l.rail.y + 94.,
                Cmd::TerminalPanel,
                Icon::Terminal,
                workspace.terminal.open || workspace.terminal.busy(),
            ),
            (l.rail.bottom() - 45., Cmd::Language, Icon::Globe, false),
        ] {
            if c == Cmd::TerminalPanel && y + 37. >= l.rail.bottom() - 45. {
                continue;
            }
            let r = Rect::new(5., y, 38., 36.);
            if active {
                f.scene.box_(r, 5., HIGHLIGHT);
                f.scene.box_(Rect::new(0., y + 4., 3., 28.), 1., AMBER);
            }
            let r = button(&mut f, m, i, dt, r, c, Style::Plain, block);
            ico(&mut f, k, r, 21., if active { AMBER } else { MUTED });
        }
        rect_rule(
            &mut f.scene,
            Rect::new(l.rail.right() - 1., l.rail.y, 1., l.rail.h),
            BORDER,
        );
    }
    if l.sidebar.w > 0. {
        f.scene.clip(l.sidebar);
        let sx = l.sidebar.x;
        let sw = l.sidebar.w;
        bold(
            t,
            &mut f,
            Rect::new(sx + 16., l.sidebar.y + 1., sw - 40., 38.),
            lang.t("Explorer", "Проводник", "资源管理器"),
            TEXT,
        );
        rect_rule(
            &mut f.scene,
            Rect::new(sx, l.sidebar.y + 39., sw, 1.),
            BORDER,
        );
        let root = m
            .path()
            .and_then(|p| p.parent())
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| lang.t("Workspace", "Рабочая область", "工作区").into());
        let y = l.sidebar.y + 49.;
        section(&mut f, t, sx + 8., y, sw - 14., &root);
        let top = y + 32.;
        let max = ((l.sidebar.bottom() - 52. - top) / TREE_ROW)
            .floor()
            .max(0.) as usize;
        let active_idx = m
            .path()
            .and_then(|p| m.files.iter().position(|v| v == p))
            .unwrap_or(0);
        let start = if max > 0 {
            active_idx.saturating_sub(max - 1)
        } else {
            0
        };
        if m.files.is_empty() {
            ui(
                t,
                &mut f,
                Rect::new(sx + 26., top, sw - 38., 28.),
                lang.t("No folder open", "Папка не открыта", "未打开文件夹"),
                MUTED,
            );
        } else {
            let count = m.files.len().saturating_sub(start).min(max);
            rect_rule(
                &mut f.scene,
                Rect::new(
                    sx + 18.,
                    top + 2.,
                    1.,
                    (count as f32 * TREE_ROW - 4.).max(0.),
                ),
                GUIDE,
            );
            for (row, path) in m.files.iter().skip(start).take(max).enumerate() {
                let active = m.path() == Some(path.as_path());
                let r = Rect::new(
                    sx + 23.,
                    top + row as f32 * TREE_ROW,
                    sw - 30.,
                    TREE_ROW - 1.,
                );
                let cmd = Cmd::OpenFile(start + row);
                if active {
                    f.scene.box_(r, 3., BORDER);
                    f.scene
                        .box_(Rect::new(r.x, r.y + 4., 2., r.h - 8.), 1., AMBER);
                } else if !block && r.contains(i.pointer.0, i.pointer.1) {
                    f.scene.box_(r, 3., HOVER);
                }
                if i.focus == Some(cmd) {
                    f.scene
                        .box_(Rect::new(r.x, r.bottom() - 1., r.w, 1.), 0., AMBER);
                }
                f.hits.push(Hit {
                    rect: r,
                    cmd,
                    enabled: m.can(cmd),
                });
                icon(
                    &mut f.scene,
                    file_icon(path),
                    Rect::new(r.x + 8., r.y + 5., 16., 16.),
                    file_ink(path),
                );
                ui(
                    t,
                    &mut f,
                    Rect::new(r.x + 32., r.y, r.w - 38., r.h),
                    &path.file_name().unwrap_or_default().to_string_lossy(),
                    if active { TEXT } else { SECONDARY },
                );
            }
        }
        if l.sidebar.h >= 180. {
            let r = Rect::new(sx + 11., l.sidebar.bottom() - 39., sw - 23., 27.);
            icon(
                &mut f.scene,
                Icon::Monitor,
                Rect::new(r.x + 3., r.y + 5., 16., 16.),
                MUTED,
            );
            label(
                t,
                &mut f.scene,
                r.x + 27.,
                r.y,
                r.w - 33.,
                r.h,
                lang.t("Local workspace", "Локальная рабочая область", "本地工作区"),
                Face::Ui,
                12.,
                MUTED,
            );
        }
        rect_rule(
            &mut f.scene,
            Rect::new(l.sidebar.right() - 1., l.sidebar.y, 1., l.sidebar.h),
            BORDER,
        );
        f.scene.full_clip();
    }
    let file = m.title();
    let path = m.path().unwrap_or_else(|| std::path::Path::new(""));
    tab_strip(&mut f, t, m, tabs, i, dt);
    if l.crumbs.h > 0. && !sticky_view::draw(&mut f, t, m) {
        f.scene.clip(l.crumbs);
        let mut x = l.crumbs.x + 14.;
        if let Some(parent) = path.parent().and_then(|d| d.file_name()) {
            let used = label(
                t,
                &mut f.scene,
                x,
                l.crumbs.y,
                l.crumbs.w * 0.40,
                l.crumbs.h,
                &parent.to_string_lossy(),
                Face::Ui,
                12.,
                MUTED,
            );
            x += used + 6.;
            icon(
                &mut f.scene,
                Icon::Chevron,
                Rect::new(x, l.crumbs.y + 9., 11., 11.),
                MUTED,
            );
            x += 17.;
        }
        icon(
            &mut f.scene,
            file_icon(path),
            Rect::new(x, l.crumbs.y + 7., 14., 14.),
            file_ink(path),
        );
        x += 20.;
        label(
            t,
            &mut f.scene,
            x,
            l.crumbs.y,
            l.crumbs.right() - x - 8.,
            l.crumbs.h,
            &file,
            Face::Ui,
            12.,
            SECONDARY,
        );
        f.scene.box_(
            Rect::new(l.crumbs.x, l.crumbs.bottom() - 1., l.crumbs.w, 1.),
            0.,
            HOVER,
        );
        f.scene.full_clip();
    }
    if let Some(page) = &m.page {
        byte_view(&mut f, t, m, page, i, dt);
    } else if m.block.is_some() {
        column_view::draw(&mut f, t, m, workspace.paint);
    } else {
        editor(&mut f, t, m, workspace.paint, i);
    }
    if l.minimap.w > 0. {
        minimap_view::draw(&mut f, m, t, i, workspace.minimap);
    }
    rect_rule(
        &mut f.scene,
        Rect::new(0., l.toolbar.bottom() - 1., width, 1.),
        BORDER,
    );
    if !matches!(m.overlay, Some(Overlay::Replace)) {
        if workspace.terminal.open {
            terminal_view::pane(&mut f, t, m, i, dt, workspace.terminal);
        } else if tasks.open {
            tool_pane::pane(&mut f, t, m, tasks, i, dt);
        }
    }
    rect_rule(&mut f.scene, Rect::new(0., l.status.y, width, 1.), BORDER);
    status(&mut f, t, m, workspace.paint.state);
    if let Some(overlay) = &m.overlay {
        // Modal focus scopes replace the click targets behind them.
        f.hits.clear();
        overlay_view(&mut f, t, m, workspace, i, dt, overlay);
    }
    // Tab IDs are never recycled. Drop animation state for departed controls.
    if i.springs.len() > 256 {
        i.springs
            .retain(|cmd, _| f.hits.iter().any(|h| h.cmd == *cmd));
    }
    f
}
fn tab_strip(
    f: &mut Frame,
    t: &mut Text,
    m: &Model,
    tabs: &crate::tabs::Strip,
    inter: &mut Interact,
    dt: f32,
) {
    let bar = f.layout.tab;
    let block = m.overlay.is_some();
    let n = tabs.entries.len();
    let active = tabs
        .entries
        .iter()
        .position(|v| v.id == tabs.active)
        .unwrap_or(0);
    let widths: Vec<_> = tabs
        .entries
        .iter()
        .map(|e| {
            (t.shape(&e.name, Face::Medium, UI_SIZE, TAB, f.scene.scale)
                .width
                / f.scene.scale
                + 78.)
                .clamp(128., 252.)
        })
        .collect();
    let overflow = widths.iter().sum::<f32>() > bar.w;
    let reserve = if overflow && bar.w >= 170. { 54. } else { 0. };
    let usable = (bar.w - reserve).max(0.);
    let mut start = active;
    let mut total = widths[active].min(usable);
    while start > 0 && total + widths[start - 1] <= usable {
        start -= 1;
        total += widths[start];
    }
    let mut x = bar.x;
    let mut underline = None;
    f.scene.clip(bar);
    for (idx, e) in tabs.entries.iter().enumerate().skip(start) {
        let size = widths[idx].min(usable);
        if x + size > bar.x + usable + 0.001 || size < 12. {
            break;
        }
        let tab = Rect::new(x, bar.y, size, bar.h);
        let current = e.id == tabs.active;
        let select = Cmd::SelectTab(e.id);
        if current {
            f.scene.box_(tab, 0., EDITOR);
            underline = Some(Rect::new(x, tab.bottom() - 2., size, 2.));
        } else if !block && tab.contains(inter.pointer.0, inter.pointer.1) {
            f.scene.box_(tab, 0., HOVER);
        }
        if inter.focus == Some(select) {
            f.scene
                .box_(Rect::new(x + 2., tab.y + 1., size - 4., 1.), 0., AMBER);
        }
        f.hits.push(Hit {
            rect: tab,
            cmd: select,
            enabled: m.can(select),
        });
        f.scene
            .box_(Rect::new(tab.right() - 1., tab.y, 1., tab.h), 0., BORDER);
        let path = e
            .path
            .as_deref()
            .unwrap_or_else(|| std::path::Path::new(""));
        icon(
            &mut f.scene,
            file_icon(path),
            Rect::new(x + 11., tab.y + 9., 17., 17.),
            file_ink(path),
        );
        let label_rect = Rect::new(x + 35., tab.y, size - 65., tab.h);
        if current {
            bold(t, f, label_rect, &e.name, TEXT);
        } else {
            ui(t, f, label_rect, &e.name, SECONDARY);
        }
        let close = button(
            f,
            m,
            inter,
            dt,
            Rect::new(tab.right() - 28., tab.y + 6., 23., 23.),
            Cmd::CloseTab(e.id),
            Style::Plain,
            block,
        );
        if e.dirty && !close.contains(inter.pointer.0, inter.pointer.1) {
            f.scene.box_(close.inset(8., 8.), 5., AMBER);
        } else {
            ico(f, Icon::Close, close, 12., MUTED);
        }
        x += size;
    }
    if let Some(dest) = underline {
        let (r, moving) = inter
            .underline
            .position(tabs.active, dest, Instant::now(), m.reduced);
        f.scene.clip(Rect::new(bar.x, bar.y, usable, bar.h));
        f.scene.box_(r, 0., AMBER);
        f.animating |= moving;
        f.scene.clip(bar);
    }
    if reserve > 0. && n > 1 {
        let mut x = bar.right() - reserve;
        for (c, k) in [
            (Cmd::PreviousTab, Icon::LeftChevron),
            (Cmd::NextTab, Icon::Chevron),
        ] {
            let r = button(
                f,
                m,
                inter,
                dt,
                Rect::new(x, bar.y + 5., 25., bar.h - 10.),
                c,
                Style::Plain,
                block,
            );
            ico(f, k, r, 15., SECONDARY);
            x += 26.;
        }
    }
    f.scene.full_clip();
}
fn editor(
    f: &mut Frame,
    t: &mut Text,
    m: &Model,
    paint: crate::highlights::Paint<'_>,
    i: &Interact,
) {
    let l = f.layout;
    let s = f.scene.scale;
    let (row, col) = m.pos();
    let row_h = LINE * m.zoom;
    let fs = CODE_SIZE * m.zoom;
    let selections: Vec<_> = m
        .carets()
        .map(|c| c.range())
        .filter(|r| !r.is_empty())
        .collect();
    let extra_positions: Vec<_> = m
        .extras
        .iter()
        .filter_map(|c| m.doc.position(c.cursor))
        .collect();
    let code_x = l.code_x();
    let max_col = (((l.editor.right() - code_x) / fs).ceil() as usize * 3 + 32).clamp(64, 2048);
    f.scene.clip(l.editor);
    let folds = m.fold_view();
    for n in 0..l.rows(m.zoom) {
        let Some(num) = folds.source_row(m.first_row + n as u64) else {
            break;
        };
        let y = l.editor.y + n as f32 * row_h;
        let rect = Rect::new(l.editor.x, y, l.editor.w, row_h);
        let val = m
            .doc
            .line_slice(num, m.first_col, max_col)
            .unwrap_or_default();
        let run = t.shape(&val, Face::Code, fs, row_h, s);
        if num == row {
            f.scene.box_(rect, 0., CURRENT);
        }
        f.scene.clip(Rect::new(
            code_x - 1.,
            l.editor.y,
            l.editor.right() - code_x - 6.,
            l.editor.h,
        ));
        // Indentation guides do not become fictitious leading characters.
        let spaces = val.chars().take_while(|c| *c == ' ').count();
        for n in (4..spaces).step_by(4) {
            if let Some(px) = run.carets.get(n) {
                let x = code_x + px / s;
                f.scene.box_(Rect::new(x, y, 1., row_h), 0., GUIDE);
            }
        }
        if !selections.is_empty() {
            let line_start = m.doc.offset_at(num, m.first_col).unwrap_or(0);
            let line_end = m.doc.offset_at(num, u64::MAX).unwrap_or(line_start);
            for sel in selections
                .iter()
                .filter(|s| s.start <= line_end && s.end > line_start)
            {
                let c0 = m
                    .doc
                    .position(sel.start.max(line_start))
                    .map_or(0, |p| p.1.saturating_sub(m.first_col));
                let c1 = m
                    .doc
                    .position(sel.end.min(line_end))
                    .map_or(0, |p| p.1.saturating_sub(m.first_col));
                let a = run.carets.get(c0 as usize).copied().unwrap_or(run.width) / s;
                let b = run.carets.get(c1 as usize).copied().unwrap_or(run.width) / s
                    + if sel.end > line_end { fs * 0.48 } else { 0. };
                f.scene.box_(
                    Rect::new(code_x + a.min(b), y, (b - a).abs().max(1.), row_h),
                    0.,
                    SELECTION,
                );
            }
        }
        let spans = paint
            .lexical
            .and_then(|data| {
                m.doc.offset_at(num, m.first_col).map(|from| {
                    data.line_spans(from..from + val.len() as u64, &val)
                        .into_iter()
                        .map(|(a, b, k)| (a, b, token_color(k)))
                        .collect::<Vec<_>>()
                })
            })
            .unwrap_or_default();
        t.draw(&mut f.scene, code_x, y, &run, CODE, &spans);
        if f.editor_capture && m.overlay.is_none() {
            for &(_, column) in extra_positions
                .iter()
                .filter(|(r, c)| *r == num && *c >= m.first_col)
            {
                if let Some(&dx) = run.carets.get((column - m.first_col) as usize) {
                    let x = code_x + dx / s;
                    f.scene
                        .box_(Rect::new(x, y + 2., 1.5, row_h - 4.), 0., CARET);
                    f.scene.box_(Rect::new(x, y + 2., 4., 1.5), 0., CARET);
                }
            }
        }
        if num == row && col >= m.first_col {
            let x = code_x
                + run
                    .carets
                    .get((col - m.first_col) as usize)
                    .copied()
                    .unwrap_or(run.width)
                    / s;
            f.caret = Rect::new(x, y + 2., 1.5, row_h - 4.);
            if f.editor_capture && m.overlay.is_none() {
                f.scene.box_(f.caret, 0., CARET);
            }
            if f.editor_capture && !m.preedit.is_empty() && m.overlay.is_none() {
                let pre = t.shape(&m.preedit, Face::Code, fs, row_h, s);
                let w = pre.width / s;
                f.scene.box_(Rect::new(x + 2., y, w, row_h), 1., RAISED);
                t.draw(&mut f.scene, x + 2., y, &pre, TEXT, &[]);
                f.scene
                    .box_(Rect::new(x + 2., y + row_h - 2., w, 1.), 0., AMBER);
            }
        }
        f.scene.clip(l.editor);
        if let Some(head) = folds.foldable_at(num) {
            let cmd = Cmd::FoldRow(num);
            let area = Rect::new(l.editor.x + 1., y + 1., 17., (row_h - 2.).max(1.));
            if area.contains(i.pointer.0, i.pointer.1) || i.focus == Some(cmd) {
                f.scene.border(area, 3., 1., EDGE, HOVER);
            }
            let cx = area.x + 8.5;
            let cy = area.y + area.h * 0.5;
            let (a, b, c, ink) = if head.collapsed {
                ((cx - 2., cy - 4.), (cx + 2., cy), (cx - 2., cy + 4.), AMBER)
            } else {
                (
                    (cx - 4., cy - 1.5),
                    (cx, cy + 2.5),
                    (cx + 4., cy - 1.5),
                    MUTED,
                )
            };
            f.scene.line(a.into(), b.into(), 1.35, ink);
            f.scene.line(b.into(), c.into(), 1.35, ink);
            f.hits.push(Hit {
                rect: area,
                cmd,
                enabled: true,
            });
            if head.collapsed {
                let badge = format!("… {}", head.range.last - head.range.header);
                let r = t.shape(&badge, Face::Code, 11. * m.zoom, row_h, s);
                let badge = Rect::new(
                    code_x + run.width / s + 9.,
                    y + 3.,
                    r.width / s + 12.,
                    (row_h - 6.).max(8.),
                );
                if badge.right() < l.editor.right() - 8. {
                    f.scene.border(badge, 4., 1., EDGE, RAISED);
                    t.draw(&mut f.scene, badge.x + 6., y, &r, AMBER, &[]);
                    f.hits.push(Hit {
                        rect: badge,
                        cmd,
                        enabled: true,
                    });
                }
            }
        }
        let number = (num + 1).to_string();
        let line = t.shape(&number, Face::Code, (fs - 1.).max(10.), row_h, s);
        t.draw(
            &mut f.scene,
            l.editor.x + l.gutter - 4. - line.width / s,
            y,
            &line,
            if num == row { AMBER } else { LINENO },
            &[],
        );
        f.rows.push(Row {
            rect,
            x: code_x,
            row: num,
            col: m.first_col,
            run,
        });
    }
    let visible = (l.editor.h / row_h).max(1.);
    let total = folds.visible_rows() as f32;
    if total > visible {
        let hh = (l.editor.h * visible / total).clamp(18., l.editor.h.max(18.));
        let y = l.editor.y + (l.editor.h - hh) * m.first_row as f32 / (total - visible).max(1.);
        f.scene
            .box_(Rect::new(l.editor.right() - 7., y, 5., hh), 2.5, EDGE);
    }
    f.scene.full_clip();
    if m.doc.path().is_none()
        && m.doc.len_bytes() == 0
        && !m.busy
        && l.editor.w > 360.
        && l.editor.h > 160.
    {
        let x = code_x + 4.;
        let y = l.editor.y + row_h + 13.;
        ui(
            t,
            f,
            Rect::new(x, y, l.editor.right() - x - 15., 24.),
            m.lang.t(
                "Type to begin, or open a file.",
                "Начните вводить текст или откройте файл.",
                "开始输入，或打开文件。",
            ),
            MUTED,
        );
    }
}
fn byte_view(
    f: &mut Frame,
    t: &mut Text,
    m: &Model,
    p: &crate::bytes::Page,
    i: &mut Interact,
    dt: f32,
) {
    let r = f.layout.editor;
    let g = crate::bytes::Grid::new(f.layout, m.zoom, p.len());
    let l = m.lang;
    f.scene.clip(r);
    let buttons = (r.w * 0.48).clamp(90., 230.);
    let title = l.t("Byte view", "Просмотр байтов", "字节视图");
    bold(
        t,
        f,
        Rect::new(r.x + 14., r.y, r.w - buttons - 20., crate::bytes::HEADER),
        title,
        TEXT,
    );
    let mut x = r.right() - 11.;
    for (c, k) in [
        (Cmd::ByteNext, Icon::Chevron),
        (Cmd::BytePrev, Icon::LeftChevron),
    ] {
        x -= 27.;
        let b = button(
            f,
            m,
            i,
            dt,
            Rect::new(x, r.y + 6., 25., 26.),
            c,
            Style::Button,
            m.overlay.is_some(),
        );
        ico(f, k, b, 15., SECONDARY);
    }
    let goto_w = (buttons - 61.).clamp(28., 144.);
    x -= goto_w + 4.;
    let go = button(
        f,
        m,
        i,
        dt,
        Rect::new(x, r.y + 6., goto_w, 26.),
        Cmd::ByteGoto,
        Style::Button,
        m.overlay.is_some(),
    );
    if go.w < 75. {
        ico(f, Icon::Search, go, 14., SECONDARY);
    } else {
        ui(
            t,
            f,
            Rect::new(go.x + 8., go.y, go.w - 14., go.h),
            Cmd::ByteGoto.label(l),
            SECONDARY,
        );
    }
    let y0 = r.y + crate::bytes::HEADER;
    rect_rule(&mut f.scene, Rect::new(r.x, y0 - 1., r.w, 1.), BORDER);
    let off_x = r.x + 13.;
    let hex_x = r.x + g.address_w + 8.;
    let ascii_x = hex_x + g.step * g.cols as f32 + 14.;
    label(
        t,
        &mut f.scene,
        off_x,
        y0,
        g.address_w - 6.,
        24.,
        l.t("Offset", "Смещение", "偏移"),
        Face::Ui,
        12.,
        MUTED,
    );
    for c in 0..g.cols {
        label(
            t,
            &mut f.scene,
            hex_x + c as f32 * g.step,
            y0,
            g.step - 2.,
            24.,
            &format!("{c:02X}"),
            Face::Code,
            11.,
            MUTED,
        );
    }
    if g.ascii {
        label(
            t,
            &mut f.scene,
            ascii_x,
            y0,
            r.right() - ascii_x - 6.,
            24.,
            "ASCII",
            Face::Ui,
            12.,
            MUTED,
        );
    }
    let start = p.top / g.cols * g.cols;
    let digits = format!("{:X}", p.len().saturating_sub(1)).len().max(8);
    for row in 0..g.rows {
        let at = start.saturating_add(row * g.cols);
        if at >= p.len() {
            break;
        }
        let y = y0 + 24. + row as f32 * g.row_height;
        let selected_row = p.selected >= at && p.selected < at.saturating_add(g.cols);
        if selected_row {
            f.scene
                .box_(Rect::new(r.x, y, r.w, g.row_height), 0., CURRENT);
        }
        label(
            t,
            &mut f.scene,
            off_x,
            y,
            g.address_w - 6.,
            g.row_height,
            &format!("{at:0digits$X}"),
            Face::Code,
            g.glyph,
            if selected_row { AMBER } else { MUTED },
        );
        let mut ascii = String::new();
        for col in 0..g.cols {
            let pos = at.saturating_add(col);
            let Some(b) = p.byte(pos) else { break };
            let px = hex_x + col as f32 * g.step;
            let cell = Rect::new(px - 3., y, g.step - 3., g.row_height);
            if pos == p.selected {
                f.scene.box_(cell, 3., SELECTION);
                f.scene.box_(
                    Rect::new(cell.x, cell.bottom() - 1.5, cell.w, 1.5),
                    0.,
                    AMBER,
                );
            }
            f.byte_cells.push((cell, pos));
            label(
                t,
                &mut f.scene,
                px,
                y,
                g.step - 2.,
                g.row_height,
                &format!("{b:02X}"),
                Face::Code,
                g.glyph,
                if b == 0 { MUTED } else { CODE },
            );
            ascii.push(if b.is_ascii_graphic() || b == b' ' {
                char::from(b)
            } else {
                '·'
            });
        }
        if g.ascii {
            label(
                t,
                &mut f.scene,
                ascii_x,
                y,
                r.right() - ascii_x - 6.,
                g.row_height,
                &ascii,
                Face::Code,
                g.glyph,
                SECONDARY,
            );
        }
    }
    f.scene.full_clip();
}
fn status(f: &mut Frame, t: &mut Text, m: &Model, state: crate::highlights::State) {
    if let Some(p) = &m.page {
        let r = f.layout.status;
        let l = m.lang;
        let address = format!(
            "0x{:X}   /   {} {}",
            p.selected,
            p.len(),
            l.t("bytes", "байт", "字节")
        );
        let width = (t.shape(&address, Face::Code, 12., r.h, f.scene.scale).width / f.scene.scale)
            .min(r.w * 0.68);
        label(
            t,
            &mut f.scene,
            r.right() - 12. - width,
            r.y,
            width + 1.,
            r.h,
            &address,
            Face::Code,
            12.,
            SECONDARY,
        );
        let (msg, ink) = if let Some((v, error)) = &m.notice {
            (v.as_str(), if *error { ERROR } else { SECONDARY })
        } else if m.busy {
            (l.t("Reading…", "Чтение…", "正在读取…"), MUTED)
        } else if p.editable() && p.file.is_dirty() {
            (
                l.t(
                    "Byte edits in memory · original unchanged",
                    "Правки байтов в памяти · исходник не изменён",
                    "字节更改在内存中，原文件未改变",
                ),
                TYPE,
            )
        } else if p.editable() {
            (
                l.t(
                    "Byte view · F2 edits one byte in memory",
                    "Просмотр байтов · F2 меняет один байт в памяти",
                    "字节视图 · F2 在内存中编辑一个字节",
                ),
                TYPE,
            )
        } else {
            (
                l.t(
                    "Read-only byte view",
                    "Просмотр байтов · Только чтение",
                    "只读字节视图",
                ),
                TYPE,
            )
        };
        label(
            t,
            &mut f.scene,
            12.,
            r.y,
            r.w - width - 40.,
            r.h,
            msg,
            Face::Ui,
            12.,
            ink,
        );
        return;
    }
    let r = f.layout.status;
    let (row, col) = m.pos();
    let l = m.lang;
    let pos = match l {
        Lang::En => format!("Ln {}, Col {}", row + 1, col + 1),
        Lang::Ru => format!("Стр. {}, стлб. {}", row + 1, col + 1),
        Lang::Zh => format!("行 {}，列 {}", row + 1, col + 1),
    };
    let pos = if m.block.is_some() {
        column_view::status(m)
    } else if m.extras.is_empty() {
        pos
    } else {
        format!(
            "{} {}   ·   {pos}",
            m.extras.len() + 1,
            l.t("cursors", "курс.", "个光标")
        )
    };
    let enc = format!(
        "{}{}",
        m.doc.encoding(),
        if m.doc.has_bom() { " BOM" } else { "" }
    );
    let eol = m.doc.preferred_eol().to_string();
    let mut x = r.right() - 12.;
    let syntax = syntax_name(m, state);
    for a in [syntax.as_str(), eol.as_str(), enc.as_str(), pos.as_str()] {
        if x < 150. {
            break;
        }
        let q = t.shape(a, Face::Ui, 12., r.h, f.scene.scale);
        let w = q.width / f.scene.scale;
        x -= w;
        t.draw(&mut f.scene, x, r.y, &q, SECONDARY, &[]);
        x -= 24.;
    }
    let (state, color) = if let Some((msg, e)) = m.notice.as_ref() {
        (msg.as_str(), if *e { ERROR } else { SUCCESS })
    } else if m.busy {
        (l.t("Working…", "Выполняется…", "处理中…"), MUTED)
    } else if m.block.is_some() {
        (
            l.t(
                "Drag or Shift+arrows to extend · Esc exits grid",
                "Тяните мышью или Shift+стрелки · Esc: выйти",
                "拖动或按 Shift+方向键扩展 · Esc 退出",
            ),
            AMBER,
        )
    } else if m.doc.is_dirty() {
        (l.t("Modified", "Изменён", "已修改"), AMBER)
    } else if m.doc.path().is_some() {
        (l.t("Saved", "Сохранён", "已保存"), SUCCESS)
    } else {
        (l.t("Ready", "Готово", "就绪"), MUTED)
    };
    f.scene.box_(Rect::new(12., r.y + 10., 5., 5.), 2.5, color);
    label(
        t,
        &mut f.scene,
        24.,
        r.y,
        (x - 25.).max(0.),
        r.h,
        state,
        Face::Ui,
        12.,
        if m.notice.as_ref().is_some_and(|v| v.1) {
            ERROR
        } else {
            SECONDARY
        },
    );
}
fn overlay_view(
    f: &mut Frame,
    t: &mut Text,
    m: &Model,
    workspace: Workspace<'_>,
    i: &mut Interact,
    dt: f32,
    o: &Overlay,
) {
    let tasks = workspace.tasks;
    let tabs = workspace.tabs;
    let l = f.layout;
    let lang = m.lang;
    let w = (l.bounds.w - 24.).clamp(120., 540.);
    let left = (l.bounds.w - w) / 2.;
    let top = (l.bounds.h * 0.16).clamp(34., 110.);
    if !matches!(o, Overlay::Replace) {
        f.scene.box_(l.bounds, 0., Ink(0, 0, 0, 101));
    }
    match o {
        Overlay::Hex(dialog) => hex_view::draw(f, t, m, i, dt, dialog),
        Overlay::FormDesigner => {
            if let Some(form) = workspace.form {
                form_view::draw(f, t, m.lang, form, i);
            }
        }
        Overlay::ProjectPreview => {
            if let Some(project) = workspace.project {
                project_view::show(f, t, m, project, i, dt);
            }
        }
        Overlay::DatabaseSchema => {
            if let Some(viewer) = workspace.database {
                schema_view::show(f, t, m, viewer, i, dt);
            }
        }
        Overlay::Replace => {
            if let Some(p) = workspace.replace {
                replacement_view::pane(f, t, m, p, i);
            }
        }
        Overlay::TaskReview => tool_pane::review(f, t, m, tasks, i, dt),
        Overlay::TerminalReview => terminal_view::review(
            f,
            t,
            m,
            i,
            dt,
            workspace.terminal,
            Rect::new(left, top.min((l.bounds.h - 154.).max(0.)), w, 153.),
        ),
        Overlay::TerminalClosing => terminal_view::closing(
            f,
            t,
            m,
            i,
            dt,
            Rect::new(left, top.min((l.bounds.h - 112.).max(0.)), w, 108.),
        ),
        Overlay::Menu(menu, idx) => {
            let entries = menu.commands();
            let num = (((l.bounds.h - top - 55.) / 29.).floor() as usize).clamp(1, entries.len());
            let start = idx.saturating_sub(num - 1);
            let popup = Rect::new(left, top, w, 44. + num as f32 * 29. + 9.);
            f.scene.border(popup, 8., 1., EDGE, MODAL);
            let title = match menu {
                Menu::All => Cmd::Palette,
                Menu::Edit => Cmd::EditMenu,
                Menu::File => Cmd::FileMenu,
                Menu::View => Cmd::ViewMenu,
            };
            bold(
                t,
                f,
                Rect::new(left + 16., top + 3., w - 96., 35.),
                title.label(lang),
                TEXT,
            );
            label(
                t,
                &mut f.scene,
                popup.right() - 40.,
                top + 5.,
                30.,
                32.,
                "Esc",
                Face::Code,
                11.,
                MUTED,
            );
            f.scene
                .box_(Rect::new(left + 1., top + 39., w - 2., 1.), 0., BORDER);
            for (n, c) in entries.iter().copied().enumerate().skip(start).take(num) {
                let r = Rect::new(
                    left + 6.,
                    top + 44. + (n - start) as f32 * 29.,
                    w - 12.,
                    28.,
                );
                let allow = m.can(c) && tasks.can(c) && workspace.terminal.can(c);
                let highlighted = (*idx == n) || r.contains(i.pointer.0, i.pointer.1);
                if highlighted {
                    f.scene.box_(r, 4., HOVER);
                    if *idx == n {
                        f.scene.box_(Rect::new(r.x, r.y + 5., 2., 18.), 1., AMBER);
                    }
                }
                let kind = match c {
                    Cmd::New | Cmd::ZoomIn => Icon::Plus,
                    Cmd::Open => Icon::Folder,
                    Cmd::Save | Cmd::SaveAs => Icon::Save,
                    Cmd::Undo => Icon::Undo,
                    Cmd::Redo => Icon::Redo,
                    Cmd::Find | Cmd::ProjectFind => Icon::Search,
                    Cmd::Language => Icon::Globe,
                    Cmd::Close => Icon::Close,
                    Cmd::Sidebar => Icon::Panel,
                    Cmd::DatabaseOpen => Icon::Database,
                    Cmd::TerminalPanel | Cmd::TerminalPrepare | Cmd::TerminalStop => Icon::Terminal,
                    _ => Icon::Keyboard,
                };
                icon(
                    &mut f.scene,
                    kind,
                    Rect::new(r.x + 9., r.y + 6., 16., 16.),
                    if *idx == n { AMBER } else { MUTED },
                );
                let key = c.shortcut();
                let kw = t.shape(key, Face::Code, 11., 28., f.scene.scale).width / f.scene.scale;
                ui(
                    t,
                    f,
                    Rect::new(r.x + 34., r.y, r.w - kw - 53., 28.),
                    c.label(lang),
                    if allow { TEXT } else { MUTED },
                );
                label(
                    t,
                    &mut f.scene,
                    r.right() - kw - 10.,
                    r.y,
                    kw + 2.,
                    28.,
                    key,
                    Face::Code,
                    11.,
                    MUTED,
                );
                f.hits.push(Hit {
                    rect: r,
                    cmd: Cmd::MenuRow(n),
                    enabled: allow,
                });
            }
        }
        Overlay::Prompt(Prompt::Find, field) => {
            find_view::show(f, t, m, workspace.regex, field, i, dt, left, top, w)
        }
        Overlay::Prompt(Prompt::Symbols, field) => {
            if let Some(picker) = workspace.picker {
                symbol_view::show(f, t, m, picker, field, i, dt);
            }
        }
        Overlay::Prompt(p, field) => {
            let popup = Rect::new(left, top, w, 145.);
            f.scene.border(popup, 10., 1., EDGE, MODAL);
            let c = match p {
                Prompt::ProjectFolder | Prompt::ProjectLiteral => Cmd::ProjectFind,
                Prompt::DatabaseFile => Cmd::DatabaseOpen,
                Prompt::Symbols => Cmd::Symbols,
                Prompt::Program | Prompt::Arguments | Prompt::WorkingDir => Cmd::RunTask,
                Prompt::TerminalProgram | Prompt::TerminalDirectory => Cmd::TerminalPrepare,
                Prompt::Manifest | Prompt::Cargo => Cmd::TestTask,
                Prompt::Open => Cmd::Open,
                Prompt::SaveAs => Cmd::SaveAs,
                Prompt::Find => Cmd::Find,
                Prompt::ByteOffset => Cmd::ByteGoto,
            };
            bold(
                t,
                f,
                Rect::new(left + 18., top + 7., w - 30., 29.),
                match p {
                    Prompt::Program => lang.t(
                        "Program · absolute executable path",
                        "Программа: абсолютный путь",
                        "程序：可执行文件绝对路径",
                    ),
                    Prompt::ProjectFolder => lang.t(
                        "Project search · absolute folder",
                        "Поиск в проекте: абсолютный путь к папке",
                        "项目查找：绝对目录",
                    ),
                    Prompt::ProjectLiteral => lang.t(
                        "Project search · literal text",
                        "Поиск в проекте: буквальный текст",
                        "项目查找：字面文本",
                    ),
                    Prompt::DatabaseFile => lang.t(
                        "SQLite snapshot · absolute file path",
                        "Снимок SQLite: абсолютный путь к файлу",
                        "SQLite 快照：绝对文件路径",
                    ),
                    Prompt::TerminalProgram => lang.t(
                        "Terminal · executable path",
                        "Терминал: путь к программе",
                        "终端：可执行文件路径",
                    ),
                    Prompt::TerminalDirectory => lang.t(
                        "Terminal · working directory",
                        "Терминал: рабочая папка",
                        "终端：工作目录",
                    ),
                    Prompt::Arguments => lang.t(
                        "Arguments · JSON array, no credentials",
                        "Аргументы: JSON-массив без секретов",
                        "参数：JSON 字符串数组，请勿输入凭据",
                    ),
                    Prompt::WorkingDir => lang.t(
                        "Working directory · absolute path",
                        "Рабочая папка: абсолютный путь",
                        "工作目录：绝对路径",
                    ),
                    Prompt::Manifest => lang.t(
                        "Tests · select a trusted Cargo.toml",
                        "Тесты: укажите доверенный Cargo.toml",
                        "测试：选择可信的 Cargo.toml",
                    ),
                    Prompt::Cargo => lang.t(
                        "Tests · path to trusted cargo executable",
                        "Тесты: путь к программе cargo",
                        "测试：可信 cargo 可执行文件路径",
                    ),
                    _ => c.label(lang),
                },
                TEXT,
            );
            let field_r = Rect::new(left + 16., top + 43., w - 32., 34.);
            f.scene.border(field_r, 6., 1., AMBER, CHROME);
            let h = field_r.h;
            let private = matches!(
                p,
                Prompt::ProjectFolder
                    | Prompt::ProjectLiteral
                    | Prompt::DatabaseFile
                    | Prompt::TerminalProgram
                    | Prompt::TerminalDirectory
            );
            let run = if private {
                Rc::new(t.shape_once(&field.value, Face::Code, 13., h, f.scene.scale))
            } else {
                t.shape(&field.value, Face::Code, 13., h, f.scene.scale)
            };
            let ci = field.value[..field.cursor].chars().count();
            let ai = field.value[..field.anchor].chars().count();
            let cx = run.carets.get(ci).copied().unwrap_or(run.width) / f.scene.scale;
            let ax = run.carets.get(ai).copied().unwrap_or(run.width) / f.scene.scale;
            let off = (cx - (field_r.w - 22.)).max(0.);
            let x = field_r.x + 9. - off;
            f.scene.clip(field_r.inset(4., 2.));
            if ci != ai {
                f.scene.box_(
                    Rect::new(x + cx.min(ax), field_r.y + 5., (cx - ax).abs(), h - 10.),
                    0.,
                    SELECTION,
                );
            }
            if field.value.is_empty() && m.preedit.is_empty() {
                let hint = if *p == Prompt::ProjectFolder {
                    lang.t(
                        "Existing local folder without symlinks",
                        "Существующая локальная папка без ссылок",
                        "不含符号链接的现有本地目录",
                    )
                } else if *p == Prompt::ProjectLiteral {
                    lang.t(
                        "Exact, case-sensitive text",
                        "Точный текст с учётом регистра",
                        "精确匹配，区分大小写",
                    )
                } else if *p == Prompt::DatabaseFile {
                    lang.t(
                        "Existing standalone SQLite file only",
                        "Только существующий автономный файл SQLite",
                        "仅限现有的独立 SQLite 文件",
                    )
                } else if *p == Prompt::Arguments {
                    r#"["one argument", "--flag"]"#
                } else if matches!(
                    p,
                    Prompt::Program
                        | Prompt::WorkingDir
                        | Prompt::Cargo
                        | Prompt::Manifest
                        | Prompt::TerminalProgram
                        | Prompt::TerminalDirectory
                ) {
                    lang.t("Absolute path", "Абсолютный путь", "绝对路径")
                } else if *p == Prompt::ByteOffset {
                    lang.t(
                        "Decimal or 0x hexadecimal offset",
                        "Смещение: десятичное или 0x…",
                        "十进制或 0x 十六进制偏移",
                    )
                } else if *p == Prompt::Find {
                    lang.t("Text to find", "Искомый текст", "查找内容")
                } else {
                    lang.t(
                        "Absolute or relative file path",
                        "Абсолютный или относительный путь",
                        "绝对或相对文件路径",
                    )
                };
                label(
                    t,
                    &mut f.scene,
                    x + 3.,
                    field_r.y,
                    field_r.w - 21.,
                    h,
                    hint,
                    Face::Ui,
                    13.,
                    MUTED,
                );
            } else {
                t.draw(&mut f.scene, x, field_r.y, &run, TEXT, &[]);
            }
            f.caret = Rect::new(x + cx, field_r.y + 6., 1.5, h - 12.);
            f.scene.box_(f.caret, 0., CARET);
            if !m.preedit.is_empty() {
                if private {
                    let run = t.shape_once(&m.preedit, Face::Code, 13., h, f.scene.scale);
                    t.draw(&mut f.scene, x + cx + 2., field_r.y, &run, CARET, &[]);
                } else {
                    label(
                        t,
                        &mut f.scene,
                        x + cx + 2.,
                        field_r.y,
                        field_r.w - 16.,
                        h,
                        &m.preedit,
                        Face::Code,
                        13.,
                        CARET,
                    );
                }
            }
            f.scene.full_clip();
            if matches!(p, Prompt::ProjectFolder | Prompt::ProjectLiteral) {
                let status = if let Some((note, true)) = &m.notice {
                    note
                } else if *p == Prompt::ProjectFolder {
                    lang.t(
                        "Reads local files. Shows only matching paths and positions.",
                        "Читает локальные файлы. Показывает только пути и позиции.",
                        "读取本地文件，仅显示匹配路径和位置。",
                    )
                } else {
                    lang.t(
                        "Single line. Do not enter credentials.",
                        "Одна строка. Не вводите секреты.",
                        "仅限单行，请勿输入凭据。",
                    )
                };
                ui(
                    t,
                    f,
                    Rect::new(left + 17., top + 78., w - 34., 18.),
                    status,
                    if m.notice.as_ref().is_some_and(|(_, err)| *err) {
                        ERROR
                    } else {
                        MUTED
                    },
                );
            }
            if *p == Prompt::DatabaseFile {
                ui(
                    t,
                    f,
                    Rect::new(left + 17., top + 78., w - 34., 18.),
                    if let Some((note, true)) = &m.notice {
                        note
                    } else {
                        lang.t(
                            "Schema only. No rows, no changes.",
                            "Только схема. Без строк и изменений.",
                            "仅架构，不读取数据行，不修改文件。",
                        )
                    },
                    if m.notice.as_ref().is_some_and(|(_, err)| *err) {
                        ERROR
                    } else {
                        MUTED
                    },
                );
            }
            let submit = button(
                f,
                m,
                i,
                dt,
                Rect::new(popup.right() - 112., top + 97., 96., 29.),
                Cmd::Submit,
                Style::Active,
                false,
            );
            bold(
                t,
                f,
                Rect::new(submit.x + 10., submit.y, submit.w - 17., submit.h),
                if *p == Prompt::ProjectLiteral {
                    lang.t("Search", "Найти", "查找")
                } else {
                    Cmd::Submit.label(lang)
                },
                AMBER_HOVER,
            );
            let cancel = button(
                f,
                m,
                i,
                dt,
                Rect::new(popup.right() - 203., top + 97., 84., 29.),
                Cmd::Cancel,
                Style::Plain,
                false,
            );
            ui(
                t,
                f,
                Rect::new(cancel.x + 10., cancel.y, cancel.w - 15., cancel.h),
                Cmd::Cancel.label(lang),
                SECONDARY,
            );
        }
        Overlay::Confirm(next) => {
            let closing_terminal =
                matches!(next, crate::model::Next::Exit) && workspace.terminal.busy();
            let closing_task =
                matches!(next, crate::model::Next::Exit) && (tasks.busy() || closing_terminal);
            let popup = Rect::new(left, top, w, 136.);
            f.scene.border(popup, 12., 1., EDGE, MODAL);
            bold(
                t,
                f,
                Rect::new(left + 16., top + 8., w - 32., 31.),
                if closing_terminal && tasks.busy() {
                    lang.t(
                        "Closing stops terminal and task",
                        "Закрытие остановит терминал и задачу",
                        "关闭将停止终端和任务",
                    )
                } else if closing_terminal {
                    lang.t(
                        "Closing will stop the terminal",
                        "Закрытие остановит терминал",
                        "关闭将停止终端",
                    )
                } else if closing_task {
                    lang.t(
                        "Closing will stop the task",
                        "Закрытие остановит задачу",
                        "关闭将终止任务",
                    )
                } else {
                    lang.t(
                        "Unsaved changes",
                        "Несохранённые изменения",
                        "尚有未保存的更改",
                    )
                },
                TEXT,
            );
            let dirty_names: Vec<_> = tabs
                .entries
                .iter()
                .filter(|v| v.dirty)
                .map(|v| v.name.as_str())
                .collect();
            let multiple = matches!(next, crate::model::Next::Exit) && dirty_names.len() > 1;
            let name = if closing_task && dirty_names.is_empty() {
                lang.t(
                    "The running process will be cancelled.",
                    "Выполняющийся процесс будет остановлен.",
                    "正在运行的进程将被取消。",
                )
                .to_owned()
            } else if matches!(next, crate::model::Next::Exit) {
                format!("{} · {}", dirty_names.len(), dirty_names.join(", "))
            } else if m.page.as_ref().is_some_and(|p| p.file.is_dirty()) {
                lang.t(
                    "Discard in-memory byte edits? Existing files stay unchanged.",
                    "Сбросить правки в памяти? Существующие файлы не изменятся.",
                    "放弃内存中的字节更改？现有文件保持不变。",
                )
                .to_owned()
            } else {
                m.title()
            };
            ui(
                t,
                f,
                Rect::new(left + 16., top + 44., w - 32., 26.),
                &name,
                SECONDARY,
            );
            let keep = button(
                f,
                m,
                i,
                dt,
                Rect::new(left + 16., top + 86., (w - 48.) / 2., 31.),
                Cmd::Cancel,
                Style::Button,
                false,
            );
            ui(
                t,
                f,
                Rect::new(keep.x + 10., keep.y, keep.w - 15., keep.h),
                lang.t("Keep editing", "Продолжить работу", "继续编辑"),
                TEXT,
            );
            let discard = button(
                f,
                m,
                i,
                dt,
                Rect::new(keep.right() + 10., top + 86., (w - 48.) / 2., 31.),
                Cmd::Discard,
                Style::Button,
                false,
            );
            ui(
                t,
                f,
                Rect::new(discard.x + 10., discard.y, discard.w - 15., discard.h),
                if closing_task && dirty_names.is_empty() {
                    lang.t("Stop and close", "Остановить и закрыть", "停止并关闭")
                } else if closing_task {
                    lang.t(
                        "Discard and stop",
                        "Не сохранять и остановить",
                        "放弃并停止",
                    )
                } else if multiple {
                    lang.t("Discard all", "Не сохранять все", "全部放弃")
                } else {
                    Cmd::Discard.label(lang)
                },
                ERROR,
            );
        }
    }
}

#[cfg(test)]
mod tab_motion_tests {
    use super::*;
    use std::time::Duration;
    #[test]
    fn underline_is_interruptible_and_reduced_motion_is_immediate() {
        let mut a = TabUnderline::default();
        let t = Instant::now();
        let l = Rect::new(0., 30., 120., 2.);
        let r = Rect::new(120., 30., 160., 2.);
        assert_eq!(a.position(1, l, t, false), (l, false));
        assert_eq!(a.position(2, r, t, false), (l, true));
        let mid = t + Duration::from_millis(50);
        let (part, moving) = a.position(2, r, mid, false);
        assert!(moving && part.x > l.x && part.x < r.x);
        assert_eq!(a.position(1, l, mid, false), (part, true));
        assert_eq!(
            a.position(1, l, mid + Duration::from_millis(130), false),
            (l, false)
        );
        assert_eq!(
            a.position(2, r, mid + Duration::from_millis(131), true),
            (r, false)
        );
    }
}
