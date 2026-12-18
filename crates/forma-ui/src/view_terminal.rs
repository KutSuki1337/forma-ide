use super::*;
use crate::terminal_panel::{Geometry, Panel, FONT, ROW};

#[allow(clippy::too_many_arguments)]
fn action(
    f: &mut Frame,
    t: &mut Text,
    m: &Model,
    i: &mut Interact,
    dt: f32,
    r: Rect,
    cmd: Cmd,
    text: &str,
    icon_name: Icon,
    active: bool,
) {
    let color = if cmd == Cmd::TerminalStop {
        ERROR
    } else if active {
        AMBER
    } else {
        SECONDARY
    };
    let b = button(
        f,
        m,
        i,
        dt,
        r,
        cmd,
        if active { Style::Active } else { Style::Plain },
        m.overlay.is_some(),
    );
    if r.w < 42. {
        ico(f, icon_name, b, 15., color);
    } else {
        icon(
            &mut f.scene,
            icon_name,
            Rect::new(b.x + 5., b.y + (b.h - 16.) / 2., 16., 16.),
            color,
        );
        ui(t, f, Rect::new(b.x + 23., b.y, b.w - 24., b.h), text, color);
    }
}

pub(super) fn pane(
    f: &mut Frame,
    t: &mut Text,
    m: &Model,
    i: &mut Interact,
    dt: f32,
    panel: &Panel,
) {
    let p = f.layout.tasks;
    if p.w < 1. || p.h < 1. {
        return;
    }
    let active = panel.capture && m.overlay.is_none();
    let l = m.lang;
    let g = Geometry::new(p);
    let scale = f.scene.scale;
    let advance = t.shape("0", Face::Code, FONT, ROW, scale).width / scale;
    f.terminal_size = Some(g.device(advance));
    f.scene.clip(p);
    f.scene.box_(p, 0., PANEL);
    f.scene.box_(
        Rect::new(p.x, p.y, p.w, 1.),
        0.,
        if active { AMBER } else { BORDER },
    );
    let wide = p.w >= 500.;
    let roomy = p.w >= 322.;
    let mut x = p.x + 5.;
    if p.w >= 178. {
        icon(
            &mut f.scene,
            Icon::Terminal,
            Rect::new(x + 4., p.y + 7., 17., 17.),
            if active { AMBER } else { SECONDARY },
        );
        x += 25.;
    }
    if roomy {
        bold(
            t,
            f,
            Rect::new(x, p.y + 1., 108., 28.),
            l.t("Terminal", "Терминал", "终端"),
            TEXT,
        );
        x += 108.;
    }
    let hide = Rect::new(p.right() - 31., p.y + 2., 27., 26.);
    if hide.x >= x {
        action(
            f,
            t,
            m,
            i,
            dt,
            hide,
            Cmd::TerminalPanel,
            "",
            Icon::Close,
            false,
        );
    }
    let w = if roomy { 91. } else { 28. };
    if x + w + 4. <= hide.x {
        let when = if panel.busy() {
            (!panel.stopping()).then_some((
                Cmd::TerminalStop,
                l.t("Stop", "Стоп", "停止"),
                Icon::Stop,
            ))
        } else {
            Some((
                Cmd::TerminalPrepare,
                l.t("Start…", "Запуск…", "启动…"),
                Icon::Play,
            ))
        };
        if let Some((cmd, name, glyph)) = when {
            action(
                f,
                t,
                m,
                i,
                dt,
                Rect::new(x, p.y + 2., w, 26.),
                cmd,
                name,
                glyph,
                false,
            );
            x += w + 4.;
        }
    }
    let fw = if wide { 127. } else { 28. };
    if (panel.busy() || active) && x + fw + 4. <= hide.x {
        action(
            f,
            t,
            m,
            i,
            dt,
            Rect::new(x, p.y + 2., fw, 26.),
            Cmd::TerminalCapture,
            if active {
                l.t("Editor · F6", "Редактор · F6", "编辑器 · F6")
            } else {
                l.t("Input · F9", "Ввод · F9", "输入 · F9")
            },
            Icon::Keyboard,
            active,
        );
    }
    let status = panel.status(l);
    let c = if panel.failed() {
        ERROR
    } else if panel.busy() {
        AMBER
    } else {
        SECONDARY
    };
    let notice = panel.output_notice(l);
    let notices_w = if notice.is_some() && p.w > 385. {
        (p.w / 2.).min(220.)
    } else {
        0.
    };
    let page_w = if panel.rows().len() > g.rows() && p.w >= 215. {
        58.
    } else {
        0.
    };
    f.scene
        .box_(Rect::new(p.x, g.status.y, p.w, 1.), 0., BORDER);
    f.scene
        .box_(Rect::new(p.x + 11., g.status.y + 8., 6., 6.), 3., c);
    ui(
        t,
        f,
        Rect::new(
            p.x + 24.,
            g.status.y,
            p.w - notices_w - page_w - 25.,
            g.status.h,
        ),
        &status,
        c,
    );
    if let Some(note) = notice.filter(|_| notices_w > 0.) {
        ui(
            t,
            f,
            Rect::new(
                p.right() - page_w - notices_w,
                g.status.y,
                notices_w - 9.,
                g.status.h,
            ),
            note,
            MUTED,
        );
    }
    if page_w > 0. {
        for (i_row, (cmd, glyph)) in [(Cmd::TerminalUp, "↑"), (Cmd::TerminalDown, "↓")]
            .into_iter()
            .enumerate()
        {
            let b = button(
                f,
                m,
                i,
                dt,
                Rect::new(
                    p.right() - 56. + i_row as f32 * 25.,
                    g.status.y + 1.,
                    23.,
                    20.,
                ),
                cmd,
                Style::Plain,
                m.overlay.is_some(),
            );
            ui(t, f, b.inset(6., 0.), glyph, SECONDARY);
        }
    }
    f.scene.clip(g.output);
    if panel.rows().is_empty() {
        ui(
            t,
            f,
            g.output
                .inset(4., 0.)
                .intersection(Rect::new(g.output.x, g.output.y, g.output.w, ROW)),
            if panel.accepting() {
                l.t(
                    "Waiting for printable output…",
                    "Ожидается печатный вывод…",
                    "正在等待可显示的输出…",
                )
            } else {
                l.t(
                    "Local PTY · starts only on request",
                    "Локальный PTY · только ручной запуск",
                    "本地 PTY · 仅手动启动",
                )
            },
            MUTED,
        );
    } else {
        for (i_row, index) in panel.range(g.rows()).enumerate() {
            let row = &panel.rows()[index];
            let y = g.output.y + i_row as f32 * ROW;
            let x = g.output.x + 5.;
            let run = t.shape_once(row, Face::Code, FONT, ROW, scale);
            let clipped = run.width / scale + 8. > g.output.w;
            let clip = if clipped {
                Rect::new(g.output.x, g.output.y, g.output.w - 12., g.output.h)
            } else {
                g.output
            };
            f.scene.clip(clip);
            t.draw(&mut f.scene, x, y, &run, CODE, &[]);
            if clipped {
                f.scene.clip(g.output);
                label(
                    t,
                    &mut f.scene,
                    g.output.right() - 11.,
                    y,
                    11.,
                    ROW,
                    "…",
                    Face::Code,
                    10.,
                    MUTED,
                );
            }
        }
    }
    f.scene.clip(p);
    if g.footer.h >= 17. {
        f.scene.box_(
            Rect::new(p.x, g.footer.y, p.w, 1.),
            0.,
            if active { AMBER } else { BORDER },
        );
        let r = g.footer.inset(10., 0.);
        if active {
            f.caret = Rect::new(r.x, r.y + 4., 1.5, 14.);
        }
        if active && !panel.preedit.is_empty() {
            let run = t.shape_once(&panel.preedit, Face::Code, FONT, r.h, scale);
            f.scene.clip(r);
            t.draw(&mut f.scene, r.x, r.y, &run, CARET, &[]);
        } else {
            let (msg, color) = if let Some(problem) = panel.input_notice(l).filter(|_| active) {
                (problem, ERROR)
            } else if active {
                (
                    l.t(
                        "Terminal input · F6 editor · Shift+F9 stop",
                        "Ввод в терминал · F6 редактор · Shift+F9 стоп",
                        "终端输入 · F6 返回编辑器 · Shift+F9 停止",
                    ),
                    AMBER,
                )
            } else if panel.busy() {
                (
                    l.t(
                        "Window session · Hide keeps it running",
                        "Сеанс окна · скрытие не останавливает",
                        "窗口会话 · 隐藏不会停止",
                    ),
                    SECONDARY,
                )
            } else {
                (
                    l.t(
                        "Printable transcript only · no screen emulation",
                        "Только печатный вывод · без эмуляции экрана",
                        "仅可打印输出 · 不模拟屏幕",
                    ),
                    MUTED,
                )
            };
            ui(t, f, r, msg, color);
        }
    } else if active {
        f.caret = Rect::new(g.output.x, g.output.y, 1.5, 13.);
    }
    f.scene.full_clip();
}

#[allow(clippy::too_many_arguments)]
pub(super) fn review(
    f: &mut Frame,
    t: &mut Text,
    m: &Model,
    i: &mut Interact,
    dt: f32,
    panel: &Panel,
    box_: Rect,
) {
    let Some(plan) = &panel.review else { return };
    let p = box_;
    let l = m.lang;
    let scale = f.scene.scale;
    f.scene.clip(p);
    f.scene.border(p, 9., 1., EDGE, MODAL);
    bold(
        t,
        f,
        Rect::new(p.x + 14., p.y + 6., p.w - 28., 24.),
        Cmd::TerminalApprove.label(l),
        TEXT,
    );
    for (n, (value, label_text)) in [
        (&plan.program, l.t("Executable", "Программа", "可执行文件")),
        (&plan.cwd, l.t("Directory", "Рабочая папка", "工作目录")),
    ]
    .into_iter()
    .enumerate()
    {
        let y = p.y + 31. + n as f32 * 21.;
        let left = if p.w >= 420. { 109. } else { p.w * 0.32 };
        ui(
            t,
            f,
            Rect::new(p.x + 14., y, left - 12., 20.),
            label_text,
            SECONDARY,
        );
        let value = value.to_string_lossy();
        let r = Rect::new(p.x + left + 14., y, p.w - left - 28., 20.);
        f.scene.clip(r);
        let run = t.shape_once(&value, Face::Code, 12., r.h, scale);
        if run.width / scale > r.w {
            let el = t.shape("…", Face::Code, 12., r.h, scale);
            f.scene.clip(Rect::new(r.x + 12., r.y, r.w - 12., r.h));
            t.draw(
                &mut f.scene,
                r.right() - run.width / scale,
                r.y,
                &run,
                TEXT,
                &[],
            );
            f.scene.clip(Rect::new(r.x, r.y, 12., r.h));
            t.draw(&mut f.scene, r.x, r.y, &el, MUTED, &[]);
        } else {
            t.draw(&mut f.scene, r.x, r.y, &run, TEXT, &[]);
        }
        f.scene.clip(p);
    }
    ui(
        t,
        f,
        Rect::new(p.x + 14., p.y + 76., p.w - 28., 19.),
        l.t(
            "Program can access files, use the network and keep its own history.",
            "Программа может читать файлы, использовать сеть и вести историю.",
            "程序可以访问文件、使用网络并保存自己的历史。",
        ),
        AMBER,
    );
    ui(
        t,
        f,
        Rect::new(p.x + 14., p.y + 95., p.w - 28., 19.),
        l.t(
            "Forma doesn't save a transcript. Don't enter secrets.",
            "Forma не сохраняет вывод. Не вводите секреты.",
            "Forma 不保存输出记录。请勿输入机密。",
        ),
        SECONDARY,
    );
    let half = ((p.w - 39.) / 2.).clamp(64., 149.);
    for (n, cmd) in [Cmd::Cancel, Cmd::TerminalApprove].into_iter().enumerate() {
        let r = button(
            f,
            m,
            i,
            dt,
            Rect::new(
                p.right() - 15. - (2 - n) as f32 * half - (1 - n) as f32 * 8.,
                (p.bottom() - 35.).max(p.y + 116.),
                half,
                27.,
            ),
            cmd,
            Style::Button,
            false,
        );
        ui(
            t,
            f,
            r.inset(9., 0.),
            if cmd == Cmd::TerminalApprove {
                l.t("Start", "Запустить", "启动")
            } else {
                Cmd::Cancel.label(l)
            },
            if cmd == Cmd::TerminalApprove {
                AMBER
            } else {
                TEXT
            },
        );
    }
    f.scene.full_clip();
}

pub(super) fn closing(f: &mut Frame, t: &mut Text, m: &Model, i: &mut Interact, dt: f32, p: Rect) {
    let l = m.lang;
    f.scene.clip(p);
    f.scene.border(p, 9., 1., EDGE, MODAL);
    bold(
        t,
        f,
        Rect::new(p.x + 14., p.y + 8., p.w - 28., 26.),
        l.t(
            "Stopping terminal before closing…",
            "Остановка терминала перед закрытием…",
            "正在停止终端后关闭…",
        ),
        AMBER,
    );
    ui(
        t,
        f,
        Rect::new(p.x + 14., p.y + 37., p.w - 28., 24.),
        l.t(
            "Esc keeps the window open; the stop continues.",
            "Esc оставит окно открытым, остановка продолжится.",
            "按 Esc 保留窗口，停止操作仍会继续。",
        ),
        SECONDARY,
    );
    let cancel = button(
        f,
        m,
        i,
        dt,
        Rect::new(p.right() - 154., p.y + 70., 139., 27.),
        Cmd::Cancel,
        Style::Button,
        false,
    );
    ui(t, f, cancel.inset(9., 0.), Cmd::Cancel.label(l), TEXT);
    f.scene.full_clip();
}
