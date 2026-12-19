//! The same bounded native scene renders the copy in Design and Preview.
//! There are controls for the designer, not for executing form events.
use super::{label, Cmd, Face, Frame, Hit, Interact, Lang, Rect, Text};
use crate::{
    form_design::{Direction, ExportNote, Geometry, Kind, NestedTarget, Node, Panel},
    theme::*,
};

fn outline(f: &mut Frame, r: Rect, ink: Ink) {
    for (x, y, w, h) in [
        (r.x, r.y, r.w, 1.),
        (r.x, r.bottom() - 1., r.w, 1.),
        (r.x, r.y, 1., r.h),
        (r.right() - 1., r.y, 1., r.h),
    ] {
        f.scene.box_(Rect::new(x, y, w, h), 0., ink);
    }
}

#[allow(clippy::too_many_arguments)]
fn control(
    f: &mut Frame,
    t: &mut Text,
    i: &Interact,
    r: Rect,
    c: Cmd,
    name: &str,
    enabled: bool,
    active: bool,
) {
    let hover = enabled && r.contains(i.pointer.0, i.pointer.1);
    let focus = enabled && i.focus == Some(c);
    let pressed = hover && i.pressed == Some(c);
    f.scene.border(
        r,
        5.,
        if focus { 2. } else { 1. },
        if focus { AMBER } else { BORDER },
        if pressed {
            PRESS
        } else if hover {
            HOVER
        } else if active {
            BORDER
        } else {
            RAISED
        },
    );
    // Mode selection is a persistent interior mark, not a second focus ring.
    // It survives hover/press, does not rely on color, and changes no hit box.
    let mark = (r.w - 10.).clamp(0., 18.);
    if active && mark >= 4. && r.h >= 10. {
        f.scene.box_(
            Rect::new(r.x + (r.w - mark) * 0.5, r.bottom() - 5., mark, 2.),
            1.,
            SECONDARY,
        );
    }
    label(
        t,
        &mut f.scene,
        r.x + 7.,
        r.y,
        r.w - 13.,
        r.h,
        name,
        Face::Ui,
        12.,
        if enabled { TEXT } else { MUTED },
    );
    f.hits.push(Hit {
        rect: r,
        cmd: c,
        enabled,
    });
}

fn leaf(f: &mut Frame, t: &mut Text, g: Geometry, n: &Node, r: Rect) {
    f.scene.clip(r.intersection(g.board));
    if n.kind == Kind::Button {
        f.scene.box_(r, 4. * g.fit(), AMBER);
    }
    let pad = 7. * g.fit();
    label(
        t,
        &mut f.scene,
        r.x + pad,
        r.y,
        r.w - 2. * pad,
        r.h,
        &n.text,
        Face::Ui,
        (14. * g.fit()).max(6.),
        if n.kind == Kind::Button { BACK } else { TEXT },
    );
    f.scene.clip(g.board);
}

pub(super) fn draw(f: &mut Frame, t: &mut Text, lang: Lang, panel: &Panel, i: &Interact) {
    let g = Geometry::new(f.layout.bounds);
    let p = g.panel;
    f.scene.clip(p);
    f.scene.border(p, 9., 1., EDGE, MODAL);
    let title = lang.t(
        "Forma Form Designer",
        "Конструктор формы Forma",
        "Forma 表单设计器",
    );
    label(
        t,
        &mut f.scene,
        p.x + 13.,
        p.y + 8.,
        p.w - 86.,
        26.,
        title,
        Face::Medium,
        15.,
        TEXT,
    );
    if panel.confirm.is_some() {
        label(
            t,
            &mut f.scene,
            p.x + 13.,
            p.y + 48.,
            p.w - 26.,
            24.,
            lang.t(
                "Discard this form copy’s unsaved layout?",
                "Сбросить несохранённую компоновку копии?",
                "放弃此副本未保存的布局？",
            ),
            Face::Ui,
            12.,
            TEXT,
        );
        let w = ((p.w - 33.) * 0.5).min(170.);
        control(
            f,
            t,
            i,
            Rect::new(p.x + 12., p.y + 86., w, 30.),
            Cmd::FormBack,
            Cmd::FormBack.label(lang),
            true,
            false,
        );
        control(
            f,
            t,
            i,
            Rect::new(p.x + 21. + w, p.y + 86., w, 30.),
            Cmd::FormDiscard,
            Cmd::FormDiscard.label(lang),
            true,
            false,
        );
        f.scene.full_clip();
        return;
    }
    let mode = if panel.preview {
        lang.t("Design", "Правка", "设计")
    } else {
        Cmd::FormMode.label(lang)
    };
    let nested_axis = panel.nested_axis();
    let extra_tools = (panel.supports_html() || nested_axis.is_some()).then(|| g.html_tools());
    let tools: &[Rect] = match &extra_tools {
        Some(rects) => rects,
        None => &g.tools,
    };
    let export = if tools[3].w < 82. {
        "JSON"
    } else {
        Cmd::FormExport.label(lang)
    };
    control(
        f,
        t,
        i,
        g.close,
        Cmd::FormClose,
        Cmd::FormClose.label(lang),
        true,
        false,
    );
    for (idx, (cmd, name, enabled, active)) in [
        (Cmd::FormMode, mode, true, panel.preview),
        (
            Cmd::FormUndo,
            Cmd::FormUndo.label(lang),
            panel.can_undo(),
            false,
        ),
        (
            Cmd::FormRedo,
            Cmd::FormRedo.label(lang),
            panel.can_redo(),
            false,
        ),
        (Cmd::FormExport, export, true, false),
    ]
    .into_iter()
    .enumerate()
    {
        control(f, t, i, tools[idx], cmd, name, enabled, active);
    }
    if let Some(&r) = tools.get(4) {
        if let Some(axis) = nested_axis {
            let name = match (axis, r.w < 112.) {
                (Direction::Row, true) => lang.t("Column", "Колонка", "纵排"),
                (Direction::Column, true) => lang.t("Row", "Ряд", "横排"),
                (Direction::Row, false) => {
                    lang.t("Set inner column", "Вложенный: колонка", "内层改为纵排")
                }
                (Direction::Column, false) => {
                    lang.t("Set inner row", "Вложенный: ряд", "内层改为横排")
                }
            };
            control(
                f,
                t,
                i,
                r,
                Cmd::FormFlipInner,
                name,
                panel.can_flip_inner(),
                false,
            );
        } else {
            let cmd = Cmd::FormCreateHtml;
            let name = if r.w < 112. { "HTML" } else { cmd.label(lang) };
            control(f, t, i, r, cmd, name, !panel.dragging(), false);
        }
    }

    f.scene.clip(g.board);
    f.scene.box_(g.board, 0., EDITOR);
    let stack = panel.displayed_stack();
    if !panel.preview {
        let step = 24. * g.fit();
        for n in 1..20 {
            f.scene.box_(
                Rect::new(g.board.x + n as f32 * step, g.board.y, 1., g.board.h),
                0.,
                CHROME,
            );
        }
        for n in 1..14 {
            f.scene.box_(
                Rect::new(g.board.x, g.board.y + n as f32 * step, g.board.w, 1.),
                0.,
                CHROME,
            );
        }
        if let Some(s) = stack {
            let r = g.area((s.x, s.y), s.width, s.height);
            f.scene.box_(r, 0., CHROME);
            outline(
                f,
                r,
                if panel.selection == Some(s.id) {
                    AMBER_HOVER
                } else {
                    EDGE
                },
            );
        }
    }
    if nested_axis.is_some() {
        for item in panel.nested_items() {
            let r = g.area(item.at, item.size.0, item.size.1);
            let selected = panel.selection == Some(item.id);
            if let Some(n) = item.leaf {
                leaf(f, t, g, n, r);
                if !panel.preview && selected {
                    outline(f, r, AMBER_HOVER);
                }
            } else if !panel.preview {
                f.scene.box_(r, 0., CHROME);
                outline(f, r, if selected { AMBER_HOVER } else { EDGE });
            }
        }
    } else {
        for n in panel.nodes() {
            leaf(f, t, g, n, g.component(panel.displayed(n), n));
        }
        if !panel.preview {
            if let Some(selected) = panel.nodes().iter().find(|n| Some(n.id) == panel.selection) {
                outline(
                    f,
                    g.component(panel.displayed(selected), selected),
                    AMBER_HOVER,
                );
            }
        }
    }
    f.scene.clip(p);
    outline(f, g.board, BORDER);
    let foot = if let Some(note) = panel.export_note {
        match note {
            ExportNote::TabLimit => lang.t(
                "Export needs a free editor tab. The form copy is still open.",
                "Для экспорта нужна свободная вкладка. Копия не закрыта.",
                "导出需要空余编辑器标签页。副本仍然打开。",
            ),
            ExportNote::HtmlCreated => lang.t(
                "HTML tab ready · Close the designer to view it",
                "Вкладка HTML готова · Закройте конструктор, чтобы её открыть",
                "HTML 标签页已创建 · 关闭设计器后可查看",
            ),
            ExportNote::HtmlFailed => lang.t(
                "Could not create the HTML tab. The form copy is still open.",
                "Не удалось создать вкладку HTML. Копия формы не закрыта.",
                "无法创建 HTML 标签页。表单副本仍然打开。",
            ),
        }
    } else if panel.preview {
        lang.t(
            "Visual preview only · No actions",
            "Только предпросмотр · Без действий",
            "仅视觉预览 · 不执行操作",
        )
    } else if nested_axis.is_some() {
        match panel.nested_target() {
            Some(NestedTarget::Group(_)) if !panel.nested_flip_fits() => lang.t(
                "Inner axis cannot flip · Not enough space in the root stack",
                "Сменить ось нельзя · В корневом стеке не хватает места",
                "无法切换内层方向 · 根容器空间不足",
            ),
            Some(NestedTarget::Group(Direction::Row)) => lang.t(
                "Inner stack · Axis control reflows it · Left/Right moves it",
                "Вложенный стек · Смена оси перестраивает · Влево/вправо перемещает",
                "内层容器 · 方向按钮重新布局 · 左右键调序",
            ),
            Some(NestedTarget::Group(Direction::Column)) => lang.t(
                "Inner stack · Axis control reflows it · Up/Down moves it",
                "Вложенный стек · Смена оси перестраивает · Вверх/вниз перемещает",
                "内层容器 · 方向按钮重新布局 · 上下键调序",
            ),
            Some(NestedTarget::Leaf(Direction::Row)) => lang.t(
                "Row child · Left/Right reorders within its parent",
                "Элемент ряда · Влево/вправо меняет порядок в родителе",
                "横向子组件 · 左右键在父容器内调序",
            ),
            Some(NestedTarget::Leaf(Direction::Column)) => lang.t(
                "Column child · Up/Down reorders within its parent",
                "Элемент колонки · Вверх/вниз меняет порядок в родителе",
                "纵向子组件 · 上下键在父容器内调序",
            ),
            _ => lang.t(
                "Nested form v3 · Drag root padding · Select inner padding to edit its axis",
                "Вложенная форма v3 · За отступ можно двигать корень или выбрать вложенный стек",
                "嵌套表单 v3 · 拖动根容器留白 · 选择内层留白可切换方向",
            ),
        }
    } else if let Some(s) = stack {
        if panel.selection.is_some_and(|id| id != s.id) {
            match s.direction {
                Direction::Row => lang.t(
                    "Row stack · Left/Right moves this child earlier/later",
                    "Ряд · Влево/вправо меняет порядок элемента",
                    "横向排列 · 左右方向键调整子组件顺序",
                ),
                Direction::Column => lang.t(
                    "Column stack · Up/Down moves this child earlier/later",
                    "Колонка · Вверх/вниз меняет порядок элемента",
                    "纵向排列 · 上下方向键调整子组件顺序",
                ),
            }
        } else {
            lang.t(
                "Stack · Drag its padding, or select a child to reorder",
                "Контейнер · Перетащите за отступ или выберите элемент для перестановки",
                "布局容器 · 拖动留白移动，或选择子组件调整顺序",
            )
        }
    } else {
        lang.t(
            "480 × 320 · Drag or use arrows · JSON opens in a new tab",
            "480 × 320 · Перетаскивание или стрелки · JSON в новой вкладке",
            "480 × 320 · 拖动或使用方向键 · JSON 在新标签页打开",
        )
    };
    label(
        t,
        &mut f.scene,
        p.x + 12.,
        p.bottom() - 24.,
        p.w - 24.,
        18.,
        foot,
        Face::Ui,
        11.,
        SECONDARY,
    );
    f.scene.full_clip();
}
