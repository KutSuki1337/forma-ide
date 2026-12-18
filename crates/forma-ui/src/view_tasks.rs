use super::*;
use crate::tasks::{Kind, Tasks};
use forma_tools::Stream;
#[allow(clippy::too_many_arguments)]
fn action(
    f: &mut Frame,
    t: &mut Text,
    m: &Model,
    i: &mut Interact,
    dt: f32,
    r: Rect,
    c: Cmd,
    name: &str,
    glyph: Icon,
    block: bool,
) {
    let b = button(f, m, i, dt, r, c, Style::Plain, block);
    if b.w < 39. {
        ico(
            f,
            glyph,
            b,
            16.,
            if c == Cmd::StopTask { ERROR } else { SECONDARY },
        );
    } else {
        icon(
            &mut f.scene,
            glyph,
            Rect::new(b.x + 5., b.y + (b.h - 16.) / 2., 16., 16.),
            if c == Cmd::StopTask { ERROR } else { AMBER },
        );
        ui(
            t,
            f,
            Rect::new(b.x + 25., b.y, (b.w - 26.).max(0.), b.h),
            name,
            SECONDARY,
        );
    }
}
pub(super) fn pane(
    f: &mut Frame,
    t: &mut Text,
    m: &Model,
    tasks: &Tasks,
    i: &mut Interact,
    dt: f32,
) {
    let p = f.layout.tasks;
    if p.h < 1. || p.w < 1. {
        return;
    }
    let lang = m.lang;
    let block = m.overlay.is_some();
    f.scene.clip(p);
    f.scene.box_(p, 0., PANEL);
    f.scene.box_(Rect::new(p.x, p.y, p.w, 1.), 0., BORDER);
    let head = Rect::new(p.x, p.y + 1., p.w, 32f32.min(p.h));
    let wide = p.w > 610.;
    let title = if p.w >= 320. { 112. } else { 0. };
    if title > 0. {
        bold(
            t,
            f,
            Rect::new(head.x + 12., head.y, title - 13., head.h),
            lang.t("Run & Tests", "Запуск и тесты", "运行与测试"),
            TEXT,
        );
    }
    let mut x = head.x + title + 3.;
    let roomy = p.w >= 450.;
    let controls = if tasks.busy() {
        vec![(
            Cmd::StopTask,
            lang.t("Stop", "Стоп", "停止"),
            Icon::Stop,
            77.,
        )]
    } else {
        vec![
            (
                Cmd::RunTask,
                lang.t("Run…", "Запуск…", "运行…"),
                Icon::Play,
                82.,
            ),
            (
                Cmd::TestTask,
                lang.t("Cargo tests…", "Тесты Cargo…", "Cargo 测试…"),
                Icon::Test,
                113.,
            ),
        ]
    };
    for (c, name, k, width) in controls {
        let w = if roomy { width } else { 29. };
        if x + w + 30. > head.right() {
            break;
        }
        action(
            f,
            t,
            m,
            i,
            dt,
            Rect::new(x, head.y + 2., w, 27.),
            c,
            name,
            k,
            block,
        );
        x += w + 2.;
    }
    let mut right = head.right() - 4.;
    for (c, name, k, w) in [
        (
            Cmd::TaskPanel,
            lang.t("Hide", "Скрыть", "隐藏"),
            Icon::Close,
            27.,
        ),
        (
            Cmd::CopyTask,
            lang.t("Copy", "Копировать", "复制"),
            Icon::Copy,
            if wide { 93. } else { 27. },
        ),
        (
            Cmd::ClearTask,
            lang.t("Clear", "Очистить", "清除"),
            Icon::Eraser,
            if wide { 86. } else { 27. },
        ),
    ] {
        if tasks.can(c) && right - w >= x {
            right -= w;
            action(
                f,
                t,
                m,
                i,
                dt,
                Rect::new(right, head.y + 2., w, 27.),
                c,
                name,
                k,
                block,
            );
            right -= 2.;
        }
    }
    let sy = head.bottom();
    f.scene.box_(Rect::new(p.x, sy, p.w, 1.), 0., BORDER);
    let status = tasks.status(lang);
    let ink = if tasks.failed() {
        ERROR
    } else if tasks.busy() {
        AMBER
    } else {
        SECONDARY
    };
    f.scene
        .box_(Rect::new(p.x + 12., sy + 10., 6., 6.), 3., ink);
    bold(
        t,
        f,
        Rect::new(p.x + 26., sy + 1., p.w - 90., 24.),
        &status,
        ink,
    );
    let list = Rect::new(
        p.x + 7.,
        sy + 26.,
        p.w - 14.,
        (p.bottom() - sy - 29.).max(0.),
    );
    if list.h >= 12. {
        f.scene.clip(list);
        if tasks.lines.is_empty() {
            ui(
                t,
                f,
                Rect::new(list.x + 4., list.y, list.w - 10., 23.),
                if tasks.busy() {
                    lang.t(
                        "Waiting for program output…",
                        "Ожидание вывода…",
                        "正在等待程序输出…",
                    )
                } else if !tasks.is_ready() {
                    lang.t(
                        "No printable output was captured.",
                        "Печатный вывод отсутствует.",
                        "没有可显示的输出。",
                    )
                } else {
                    lang.t(
                        "Output stays in this window. Nothing runs when a file opens.",
                        "Вывод хранится только здесь. Открытие файла не запускает код.",
                        "输出仅在此窗口显示。打开文件不会运行代码。",
                    )
                },
                MUTED,
            );
        } else {
            let n = (list.h / 19.).floor().max(1.) as usize;
            if tasks.lines.len() > n {
                let denom = (tasks.lines.len() - n).max(1);
                let thumb = (list.h * n as f32 / tasks.lines.len() as f32).clamp(9., list.h);
                let y = list.y
                    + (list.h - thumb) * (1. - tasks.scroll.min(denom) as f32 / denom as f32);
                f.scene
                    .box_(Rect::new(list.right() - 4., y, 3., thumb), 1.5, EDGE);
                if p.w >= 320. {
                    f.scene.clip(p);
                    for (j, (c, name)) in [(Cmd::TaskUp, "↑"), (Cmd::TaskDown, "↓")]
                        .into_iter()
                        .enumerate()
                    {
                        let rect = button(
                            f,
                            m,
                            i,
                            dt,
                            Rect::new(p.right() - 62. + j as f32 * 27., sy + 1., 24., 22.),
                            c,
                            Style::Plain,
                            block,
                        );
                        ui(t, f, rect.inset(6., 0.), name, SECONDARY);
                    }
                    f.scene.clip(list);
                }
            }
            let end = tasks
                .lines
                .len()
                .saturating_sub(tasks.scroll.min(tasks.lines.len().saturating_sub(n)));
            let start = end.saturating_sub(n);
            for (i, row) in tasks.lines[start..end].iter().enumerate() {
                let y = list.y + i as f32 * 19.;
                let (badge, c) = match row.stream {
                    Stream::Stdout => ("OUT", MUTED),
                    Stream::Stderr => ("ERR", RUST),
                };
                label(
                    t,
                    &mut f.scene,
                    list.x + 4.,
                    y,
                    34.,
                    19.,
                    badge,
                    Face::Code,
                    10.,
                    c,
                );
                label(
                    t,
                    &mut f.scene,
                    list.x + 42.,
                    y,
                    list.w - 47.,
                    19.,
                    &row.text,
                    Face::Code,
                    12.,
                    TEXT,
                );
            }
        }
    }
    f.scene.full_clip();
}
fn wrap_review(t: &mut Text, raw: &str, w: f32, scale: f32, rows: &mut Vec<String>) {
    let stops: Vec<_> = raw
        .char_indices()
        .map(|(i, _)| i)
        .chain(std::iter::once(raw.len()))
        .collect();
    let mut at = 0;
    let last = stops.len().saturating_sub(1);
    while at < last {
        let hi = (at + 160).min(last);
        let mut end = hi;
        let fits = |t: &mut Text, k: usize| {
            t.shape(&raw[stops[at]..stops[k]], Face::Code, 11.5, 16., scale)
                .width
                <= (w - 2.).max(1.) * scale
        };
        if !fits(t, hi) {
            let mut lo = at + 1;
            let mut fail = hi;
            while lo + 1 < fail {
                let mid = lo + (fail - lo) / 2;
                if fits(t, mid) {
                    lo = mid
                } else {
                    fail = mid
                }
            }
            end = lo;
        }
        rows.push(raw[stops[at]..stops[end]].to_owned());
        at = end;
    }
}
#[allow(clippy::too_many_arguments)]
pub(super) fn review(
    f: &mut Frame,
    t: &mut Text,
    m: &Model,
    tasks: &Tasks,
    i: &mut Interact,
    dt: f32,
) {
    let Some(plan) = &tasks.plan else {
        return;
    };
    let l = m.lang;
    let b = f.layout.bounds;
    let w = (b.w - 18.).clamp(128., 656.);
    let h = (b.h - 18.).clamp(118., 312.);
    let p = Rect::new((b.w - w) / 2., (b.h - h).max(0.) / 2., w, h);
    f.scene.clip(p);
    f.scene.border(p, 9., 1., EDGE, MODAL);
    bold(
        t,
        f,
        Rect::new(p.x + 14., p.y + 5., p.w - 65., 28.),
        plan.caption(l),
        TEXT,
    );
    label(
        t,
        &mut f.scene,
        p.right() - 44.,
        p.y + 5.,
        34.,
        28.,
        "Esc",
        Face::Code,
        11.,
        MUTED,
    );
    let title = l.t(
        "Runs with your account, without a sandbox. Only approve trusted code.",
        "Выполнение с вашими правами, без изоляции. Только для доверенного кода.",
        "程序将以您的权限运行，不使用沙盒。请仅允许可信代码。",
    );
    ui(
        t,
        f,
        Rect::new(p.x + 14., p.y + 35., p.w - 25., 21.),
        title,
        AMBER_HOVER,
    );
    let area = Rect::new(p.x + 13., p.y + 61., p.w - 26., (p.h - 109.).max(1.));
    f.scene.border(area, 4., 1., BORDER, CHROME);
    let mut display = Vec::new();
    for raw in [
        format!(
            "{}: {}",
            l.t("Executable", "Программа", "程序"),
            plan.program.to_string_lossy()
        ),
        format!(
            "{}: {}",
            l.t("Working directory", "Рабочая папка", "工作目录"),
            plan.cwd.to_string_lossy()
        ),
        format!("argv: {}", plan.display_args()),
    ]
    .into_iter()
    .chain((plan.kind == Kind::Tests).then(|| {
        l.t(
            "--target-dir: private temporary build directory",
            "--target-dir: временная папка для сборки",
            "--target-dir：临时构建目录",
        )
        .to_owned()
    })) {
        wrap_review(t, &raw, area.w - 16., f.scene.scale, &mut display);
    }
    let count = ((area.h - 8.) / 16.).floor().max(1.) as usize;
    f.review_max = display.len().saturating_sub(count);
    let start = tasks.review.min(f.review_max);
    f.scene.clip(area.inset(2., 2.));
    for (j, row) in display.iter().skip(start).take(count).enumerate() {
        label(
            t,
            &mut f.scene,
            area.x + 7.,
            area.y + 4. + j as f32 * 16.,
            area.w - 14.,
            16.,
            row,
            Face::Code,
            11.5,
            SECONDARY,
        );
    }
    f.scene.clip(p);
    let y = p.bottom() - 37.;
    let bw = (w * 0.25).clamp(56., 131.);
    let a = button(
        f,
        m,
        i,
        dt,
        Rect::new(p.right() - bw * 2. - 21., y, bw, 28.),
        Cmd::Cancel,
        Style::Button,
        false,
    );
    ui(t, f, a.inset(7., 0.), Cmd::Cancel.label(l), TEXT);
    let a = button(
        f,
        m,
        i,
        dt,
        Rect::new(p.right() - bw - 12., y, bw, 28.),
        Cmd::ApproveTask,
        Style::Button,
        false,
    );
    ui(
        t,
        f,
        a.inset(7., 0.),
        Cmd::ApproveTask.label(l),
        AMBER_HOVER,
    );
    if f.review_max > 0 && w > 320. {
        for (idx, (c, name)) in [(Cmd::TaskUp, "↑"), (Cmd::TaskDown, "↓")]
            .into_iter()
            .enumerate()
        {
            let r = button(
                f,
                m,
                i,
                dt,
                Rect::new(p.x + 12. + idx as f32 * 31., y, 27., 28.),
                c,
                Style::Plain,
                false,
            );
            ui(t, f, r.inset(5., 0.), name, SECONDARY);
        }
    }
    f.scene.full_clip();
}
