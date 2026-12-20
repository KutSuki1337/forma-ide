use super::*;
use crate::{
    model::Field,
    symbols::{Phase, Picker},
};
/// User-initiated finder for declarations in this buffer, not semantic lookup.
pub(super) fn show(
    f: &mut Frame,
    t: &mut Text,
    m: &Model,
    picker: &Picker,
    field: &Field,
    i: &mut Interact,
    dt: f32,
) {
    let l = m.lang;
    let b = f.layout.bounds;
    let w = (b.w - 20.).clamp(128., 656.);
    let h = (b.h - 20.).clamp(120., 378.);
    let p = Rect::new((b.w - w) / 2., ((b.h - h) * 0.27).max(5.), w, h);
    f.scene.clip(p);
    f.scene.border(p, 9., 1., EDGE, MODAL);
    bold(
        t,
        f,
        Rect::new(p.x + 15., p.y + 5., p.w - 74., 30.),
        l.t("Document symbols", "Объявления в файле", "文档符号"),
        TEXT,
    );
    let close = button(
        f,
        m,
        i,
        dt,
        Rect::new(p.right() - 36., p.y + 5., 27., 25.),
        Cmd::Cancel,
        Style::Plain,
        false,
    );
    ico(f, Icon::Close, close, 13., MUTED);
    let q = Rect::new(p.x + 13., p.y + 41., p.w - 26., 32.);
    f.scene.border(q, 5., 1., AMBER, CHROME);
    icon(
        &mut f.scene,
        Icon::Search,
        Rect::new(q.x + 7., q.y + 7., 16., 16.),
        MUTED,
    );
    let run = t.shape(&field.value, Face::Code, 13., q.h, f.scene.scale);
    let a = run
        .carets
        .get(field.value[..field.anchor].chars().count())
        .copied()
        .unwrap_or(run.width)
        / f.scene.scale;
    let c = run
        .carets
        .get(field.value[..field.cursor].chars().count())
        .copied()
        .unwrap_or(run.width)
        / f.scene.scale;
    let x = q.x + 29. - (c - (q.w - 42.)).max(0.);
    f.scene
        .clip(Rect::new(q.x + 27., q.y + 2., q.w - 32., q.h - 4.));
    if a != c {
        f.scene.box_(
            Rect::new(x + a.min(c), q.y + 4., (a - c).abs(), q.h - 8.),
            0.,
            SELECTION,
        );
    }
    if field.value.is_empty() && m.preedit.is_empty() {
        ui(
            t,
            f,
            Rect::new(x + 3., q.y, q.w - 36., q.h),
            l.t(
                "Filter by name or qualified name",
                "Имя или полный путь объявления",
                "按名称或限定名称筛选",
            ),
            MUTED,
        );
    } else {
        t.draw(&mut f.scene, x, q.y, &run, TEXT, &[]);
    }
    f.caret = Rect::new(x + c, q.y + 6., 1.4, q.h - 12.);
    f.scene.box_(f.caret, 0., CARET);
    if !m.preedit.is_empty() {
        label(
            t,
            &mut f.scene,
            x + c + 2.,
            q.y,
            q.w - 34.,
            q.h,
            &m.preedit,
            Face::Code,
            13.,
            CARET,
        );
    }
    f.scene.clip(p);
    let footer = Rect::new(p.x + 13., p.bottom() - 26., p.w - 26., 20.);
    let area = Rect::new(
        p.x + 6.,
        q.bottom() + 7.,
        p.w - 12.,
        (footer.y - q.bottom() - 11.).max(0.),
    );
    let count = (area.h / 28.).floor().max(1.) as usize;
    f.scene.clip(area);
    let message = match picker.phase {
        Phase::Reading => Some(
            l.t(
                "Analyzing declarations…",
                "Чтение объявлений…",
                "正在分析声明…",
            )
            .to_owned(),
        ),
        Phase::Unavailable => Some(
            l.t(
                "Language worker unavailable or result exceeds limits.",
                "Анализатор недоступен или результат превысил лимит.",
                "语言工作进程不可用或结果超出限制。",
            )
            .to_owned(),
        ),
        Phase::Unsupported => Some(
            l.t(
                "Document symbols are available for Rust and Python files.",
                "Объявления доступны для файлов Rust и Python.",
                "目前支持 Rust 和 Python 文件的文档符号。",
            )
            .to_owned(),
        ),
        Phase::Large => Some(
            l.t(
                "Document exceeds the 1 MiB symbol limit.",
                "Файл превышает лимит анализа 1 МиБ.",
                "文件超过 1 MiB 符号分析限制。",
            )
            .to_owned(),
        ),
        Phase::Stale => Some(
            l.t(
                "Document changed. Close and reopen symbols.",
                "Файл изменился. Откройте список заново.",
                "文档已更改，请重新打开符号列表。",
            )
            .to_owned(),
        ),
        Phase::Ready if picker.matches.is_empty() => {
            Some(if let Some(location) = &picker.diagnostic {
                format!(
                    "{} {}:{}",
                    l.t("Syntax error at", "Синтаксическая ошибка:", "语法错误："),
                    location.line,
                    location.column,
                )
            } else if picker.total() == 0 {
                l.t(
                    "No declarations in this buffer.",
                    "В этом файле нет объявлений.",
                    "当前文件没有声明。",
                )
                .into()
            } else {
                l.t(
                    "No matching declarations.",
                    "Совпадений нет.",
                    "没有匹配的声明。",
                )
                .into()
            })
        }
        _ => None,
    };
    if let Some(msg) = message {
        ui(
            t,
            f,
            Rect::new(area.x + 7., area.y + 4., area.w - 16., 28.),
            &msg,
            SECONDARY,
        );
    } else {
        let start = picker.selected.saturating_sub(count - 1);
        for n in start..(start + count).min(picker.matches.len()) {
            let Some(row) = picker.row(n) else { continue };
            let r = Rect::new(
                area.x + 2.,
                area.y + (n - start) as f32 * 28.,
                area.w - 4.,
                27.,
            );
            let active = n == picker.selected;
            let hover = r.contains(i.pointer.0, i.pointer.1);
            if active || hover {
                f.scene.box_(r, 4., HOVER);
                if active {
                    f.scene.box_(Rect::new(r.x, r.y + 4., 2., 19.), 1., AMBER);
                }
            }
            let (short, ink) = match row.kind.as_str() {
                "function" | "method" | "associated_function" => ("fn", KEYWORD),
                "async_function" | "async_method" => ("async", KEYWORD),
                "class" | "struct" | "enum" | "trait" | "union" => (row.kind.as_str(), TYPE),
                "module" => ("mod", AMBER),
                _ => (row.kind.as_str(), SECONDARY),
            };
            let badge_width = if w > 360. { 73. } else { 46. };
            label(
                t,
                &mut f.scene,
                r.x + 8.,
                r.y,
                badge_width - 9.,
                r.h,
                short,
                Face::Code,
                11.,
                ink,
            );
            let loc = format!("{}:{}", row.line, row.column);
            let lw = if w > 270. {
                t.shape(&loc, Face::Code, 11., r.h, f.scene.scale).width / f.scene.scale + 13.
            } else {
                0.
            };
            ui(
                t,
                f,
                Rect::new(r.x + badge_width, r.y, r.w - badge_width - lw - 4., r.h),
                &row.qualified,
                if active { TEXT } else { SECONDARY },
            );
            if lw > 0. {
                label(
                    t,
                    &mut f.scene,
                    r.right() - lw,
                    r.y,
                    lw - 2.,
                    r.h,
                    &loc,
                    Face::Code,
                    11.,
                    MUTED,
                );
            }
            f.hits.push(Hit {
                rect: r,
                cmd: Cmd::SymbolRow(n),
                enabled: true,
            });
        }
    }
    f.scene.clip(p);
    f.scene
        .box_(Rect::new(p.x + 1., footer.y - 3., p.w - 2., 1.), 0., BORDER);
    let hstr = if picker.phase == Phase::Ready {
        format!("{} / {}", picker.matches.len(), picker.total())
    } else {
        String::new()
    };
    if w > 380. {
        label(
            t,
            &mut f.scene,
            footer.right() - 88.,
            footer.y,
            86.,
            footer.h,
            &hstr,
            Face::Code,
            11.,
            MUTED,
        );
    }
    ui(
        t,
        f,
        Rect::new(
            footer.x,
            footer.y,
            if w > 380. { footer.w - 90. } else { footer.w },
            footer.h,
        ),
        if picker.phase == Phase::Ready && picker.diagnostic.is_some() {
            l.t(
                "Enter  Go to syntax error     Esc  Close",
                "Enter  К ошибке    Esc  Закрыть",
                "Enter 跳到语法错误     Esc 关闭",
            )
        } else {
            l.t(
                "↑ ↓  Select     Enter  Jump     Esc  Close",
                "↑ ↓  Выбор    Enter  Перейти    Esc  Закрыть",
                "↑ ↓ 选择     Enter 跳转     Esc 关闭",
            )
        },
        MUTED,
    );
    f.scene.full_clip();
}
