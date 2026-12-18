use super::*;
use crate::{
    model::Field,
    replace::{Note, Panel, Phase},
};

fn description(v: &str) -> String {
    let mut it = v.chars();
    let mut s:String=it.by_ref().take(78).map(|c| if c.is_control()||matches!(c,'\u{061c}'|'\u{200e}'|'\u{200f}'|'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}'){'�'}else{c}).collect();
    if it.next().is_some() {
        s.push('…');
    }
    s
}
fn action(f: &mut Frame, t: &mut Text, p: &Panel, i: &Interact, m: &Model, rect: Rect, cmd: Cmd) {
    let primary = matches!(cmd, Cmd::ReplaceOne | Cmd::ReplaceConfirm);
    let on = p.can(cmd);
    let selected = p.focus == cmd;
    let hovered = on && rect.contains(i.pointer.0, i.pointer.1);
    f.scene.border(
        rect,
        4.,
        if selected { 1.5 } else { 1. },
        if selected { AMBER } else { EDGE },
        if hovered || selected { HOVER } else { RAISED },
    );
    let text = cmd.label(m.lang);
    let ink = if !on {
        MUTED
    } else if primary {
        AMBER
    } else {
        TEXT
    };
    let txt = t.shape(text, Face::Medium, 12., rect.h, f.scene.scale);
    let offset = ((rect.w - txt.width / f.scene.scale) / 2.).max(4.);
    label(
        t,
        &mut f.scene,
        rect.x + offset,
        rect.y,
        (rect.w - offset - 3.).max(0.),
        rect.h,
        text,
        Face::Medium,
        12.,
        ink,
    );
    f.hits.push(Hit {
        rect,
        cmd,
        enabled: on,
    });
}
fn field(f: &mut Frame, t: &mut Text, p: &Panel, m: &Model, rect: Rect, cmd: Cmd, v: &Field) {
    let current = p.focus == cmd && p.can(cmd);
    f.scene.border(
        rect,
        4.,
        if current { 1.45 } else { 1. },
        if current { AMBER } else { EDGE },
        CHROME,
    );
    let label_w = (if cmd == Cmd::ReplaceNeedle {
        55_f32
    } else {
        97.
    })
    .min(rect.w * 0.38);
    label(
        t,
        &mut f.scene,
        rect.x + 8.,
        rect.y,
        label_w - 10.,
        rect.h,
        cmd.label(m.lang),
        Face::Medium,
        11.,
        MUTED,
    );
    let content = Rect::new(
        rect.x + label_w,
        rect.y + 1.,
        (rect.w - label_w - 4.).max(1.),
        rect.h - 2.,
    );
    f.scene.clip(content);
    let run = t.shape(&v.value, Face::Code, 13., content.h, f.scene.scale);
    let p0 = run
        .carets
        .get(v.value[..v.anchor].chars().count())
        .copied()
        .unwrap_or(run.width)
        / f.scene.scale;
    let c = run
        .carets
        .get(v.value[..v.cursor].chars().count())
        .copied()
        .unwrap_or(run.width)
        / f.scene.scale;
    let x = content.x + 2. - (c - content.w + 8.).max(0.);
    if current && c != p0 {
        f.scene.box_(
            Rect::new(
                x + c.min(p0),
                content.y + 3.,
                (c - p0).abs(),
                content.h - 6.,
            ),
            0.,
            SELECTION,
        );
    }
    if v.value.is_empty() && !current {
        ui(
            t,
            f,
            content,
            if cmd == Cmd::ReplaceNeedle {
                m.lang.t("Literal text", "Точный текст", "字面文本")
            } else {
                m.lang.t(
                    "Empty deletes matches",
                    "Пусто: удалить совпадения",
                    "留空以删除匹配项",
                )
            },
            MUTED,
        );
    } else {
        t.draw(&mut f.scene, x, content.y, &run, TEXT, &[]);
    }
    if current {
        f.caret = Rect::new(x + c, content.y + 4., 1.4, content.h - 8.);
        f.scene.box_(f.caret, 0., CARET);
        if !m.preedit.is_empty() {
            label(
                t,
                &mut f.scene,
                x + c + 3.,
                content.y,
                content.w - 6.,
                content.h,
                &m.preedit,
                Face::Code,
                13.,
                CARET,
            );
        }
    }
    f.scene.full_clip();
    f.hits.push(Hit {
        rect,
        cmd,
        enabled: p.can(cmd),
    });
}
pub(super) fn pane(f: &mut Frame, t: &mut Text, m: &Model, p: &Panel, i: &Interact) {
    let b = f.layout.bounds;
    let mut r = f.layout.tasks;
    if r.w < 260. || r.h < 165. {
        r = Rect::new(
            4.,
            (b.bottom() - 185.).max(2.),
            (b.w - 8.).max(1.),
            (b.h - 5.).clamp(50., 180.),
        );
    }
    f.scene.clip(r);
    f.scene.border(r, 0., 1., EDGE, MODAL);
    let margin = 10_f32.min(r.w * 0.06);
    let left = r.x + margin;
    let width = (r.w - margin * 2.).max(4.);
    let title = m
        .lang
        .t("Find and replace", "Найти и заменить", "查找和替换");
    bold(
        t,
        f,
        Rect::new(left, r.y + 4., width - 45., 24.),
        title,
        TEXT,
    );
    if width > 530. {
        label(
            t,
            &mut f.scene,
            left + 205.,
            r.y + 4.,
            width - 263.,
            24.,
            m.lang.t(
                "Current file  ·  Literal, case-sensitive",
                "Текущий файл  ·  Точное совпадение, с учётом регистра",
                "当前文件  ·  区分大小写的字面查找",
            ),
            Face::Ui,
            11.,
            MUTED,
        );
    }
    let close = Rect::new(r.right() - 34., r.y + 4., 24., 22.);
    f.scene.border(
        close,
        4.,
        1.,
        if p.focus == Cmd::Cancel { AMBER } else { EDGE },
        RAISED,
    );
    ico(f, Icon::Close, close, 13., MUTED);
    f.hits.push(Hit {
        rect: close,
        cmd: if p.review {
            Cmd::ReplaceBack
        } else {
            Cmd::Cancel
        },
        enabled: true,
    });
    if p.review {
        let prompt = match m.lang {
            crate::model::Lang::En if p.count == 1 => "Replace 1 match?".into(),
            crate::model::Lang::En => format!("Replace all {} matches?", p.count),
            crate::model::Lang::Ru => format!("Заменить все совпадения ({})?", p.count),
            crate::model::Lang::Zh => format!("替换全部 {} 个匹配项？", p.count),
        };
        bold(t, f, Rect::new(left, r.y + 32., width, 25.), &prompt, AMBER);
        let source = format!(
            "{}: {}",
            Cmd::ReplaceNeedle.label(m.lang),
            description(&p.needle.value)
        );
        let target = if p.replacement.value.is_empty() {
            m.lang
                .t("(empty: delete)", "(пусто: удалить)", "（空：删除）")
                .to_owned()
        } else {
            description(&p.replacement.value)
        };
        let target = format!("{}: {target}", Cmd::ReplaceText.label(m.lang));
        ui(t, f, Rect::new(left, r.y + 60., width, 21.), &source, TEXT);
        ui(t, f, Rect::new(left, r.y + 83., width, 21.), &target, TEXT);
        ui(
            t,
            f,
            Rect::new(left, r.y + 109., width, 21.),
            m.lang.t(
                "Unsaved buffer only. One Undo restores all matches.",
                "Только в буфере. Одно действие «Отменить» восстановит все совпадения.",
                "只更改未保存的缓冲区。一次撤销可还原所有匹配项。",
            ),
            SECONDARY,
        );
        let bw = ((width - 7.) / 2.).min(142.);
        action(
            f,
            t,
            p,
            i,
            m,
            Rect::new(left, r.y + 138., bw, 26.),
            Cmd::ReplaceBack,
        );
        action(
            f,
            t,
            p,
            i,
            m,
            Rect::new(left + bw + 7., r.y + 138., bw, 26.),
            Cmd::ReplaceConfirm,
        );
        f.scene.full_clip();
        return;
    }
    let narrow = width < 530.;
    let row = r.y + 34.;
    let h = 27.;
    let (a, d) = if narrow {
        (
            Rect::new(left, row, width, h),
            Rect::new(left, row + h + 5., width, h),
        )
    } else {
        let w = (width - 8.) / 2.;
        (
            Rect::new(left, row, w, h),
            Rect::new(left + w + 8., row, w, h),
        )
    };
    field(f, t, p, m, a, Cmd::ReplaceNeedle, &p.needle);
    field(f, t, p, m, d, Cmd::ReplaceText, &p.replacement);
    f.scene.clip(r);
    let ay = d.bottom() + 8.;
    let cols = [
        Cmd::ReplacePrev,
        Cmd::ReplaceNext,
        Cmd::ReplaceOne,
        Cmd::ReplaceAll,
    ];
    let gap = 4.;
    let bw = ((width - gap * 3.) / 4.).clamp(10., 125.);
    for (n, c) in cols.into_iter().enumerate() {
        action(
            f,
            t,
            p,
            i,
            m,
            Rect::new(left + (bw + gap) * n as f32, ay, bw, 26.),
            c,
        );
    }
    let main = match p.phase {
        Phase::Empty => m
            .lang
            .t(
                "Enter text to search this file.",
                "Введите текст для поиска в файле.",
                "输入要在此文件中查找的文本。",
            )
            .to_owned(),
        Phase::Searching => m.lang.t("Searching…", "Поиск…", "正在查找…").into(),
        Phase::Preparing => m
            .lang
            .t(
                "Preparing changes…  Esc cancels",
                "Подготовка замен…  Esc отменит",
                "正在准备更改… Esc 取消",
            )
            .into(),
        Phase::Failed => m
            .lang
            .t(
                "Search or result limit reached. Nothing was changed.",
                "Превышен лимит поиска или результата. Изменений нет.",
                "查找或结果达到上限。未进行更改。",
            )
            .into(),
        Phase::Ready => match m.lang {
            crate::model::Lang::En if p.count == 1 => "1 match in this file".into(),
            crate::model::Lang::En => format!("{} matches in this file", p.count),
            crate::model::Lang::Ru => format!("Совпадений в файле: {}", p.count),
            crate::model::Lang::Zh => format!("当前文件的匹配项：{}", p.count),
        },
        Phase::Closed => String::new(),
    };
    let msg = match p.note {
        Note::Replaced(n) => format!(
            "{} {n}  ·  {main}",
            m.lang.t("Replaced:", "Заменено:", "已替换：")
        ),
        Note::Identical => format!(
            "{}  ·  {main}",
            m.lang.t(
                "Identical replacement; no change",
                "Замена идентична, изменений нет",
                "替换内容相同；未更改"
            )
        ),
        Note::Stale => m
            .lang
            .t(
                "Buffer changed. Check the current match.",
                "Буфер изменился. Проверьте текущее совпадение.",
                "缓冲区已更改。请检查当前匹配项。",
            )
            .into(),
        Note::Discarded => format!("{}  ·  {main}", m.lang.t("Cancelled", "Отменено", "已取消")),
        Note::InputLimit => m
            .lang
            .t(
                "Use one line of at most 16 KiB per field.",
                "Каждое поле: одна строка до 16 КиБ.",
                "每个输入框限一行，最多 16 KiB。",
            )
            .into(),
        Note::None => main,
    };
    ui(
        t,
        f,
        Rect::new(left, ay + 31., width, 21.),
        &msg,
        if p.phase == Phase::Failed {
            ERROR
        } else {
            SECONDARY
        },
    );
    if r.bottom() > ay + 76. {
        label(
            t,
            &mut f.scene,
            left,
            ay + 54.,
            width,
            20.,
            m.lang.t(
                "F3 / Shift+F3  Navigate     Tab  Next control     Esc  Close",
                "F3 / Shift+F3  Поиск     Tab  Следующий элемент     Esc  Закрыть",
                "F3 / Shift+F3 导航     Tab 下一控件     Esc 关闭",
            ),
            Face::Ui,
            11.,
            MUTED,
        );
    }
    f.scene.full_clip();
}
