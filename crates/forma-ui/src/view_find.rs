use super::*;
use crate::{model::Field, regex_find::Finder};
#[allow(clippy::too_many_arguments)]
fn chip(
    f: &mut Frame,
    t: &mut Text,
    m: &Model,
    i: &mut Interact,
    dt: f32,
    r: Rect,
    c: Cmd,
    on: bool,
) {
    let r = button(
        f,
        m,
        i,
        dt,
        r,
        c,
        if on { Style::Active } else { Style::Plain },
        false,
    );
    let s = c.label(m.lang);
    let run = t.shape(s, Face::Medium, 12., r.h, f.scene.scale);
    let x = (r.w - run.width / f.scene.scale).max(0.) * 0.5;
    label(
        t,
        &mut f.scene,
        r.x + x.max(4.),
        r.y,
        (r.w - x - 3.).max(0.),
        r.h,
        s,
        Face::Medium,
        12.,
        if on { AMBER_HOVER } else { TEXT },
    );
}
#[allow(clippy::too_many_arguments)]
pub(super) fn show(
    f: &mut Frame,
    t: &mut Text,
    m: &Model,
    rx: Option<&Finder>,
    field: &Field,
    i: &mut Interact,
    dt: f32,
    left: f32,
    top: f32,
    w: f32,
) {
    let rx = rx.filter(|r| r.on());
    let on = rx.is_some();
    let l = m.lang;
    let (state, is_error) = rx.map(|r| r.message(l)).unwrap_or_else(|| {
        (
            l.t(
                "Literal match · no regular expressions",
                "Обычный текст, без регулярных выражений",
                "字面量匹配，不解释正则语法",
            )
            .to_owned(),
            false,
        )
    });
    let scale = f.scene.scale;
    let rows = wrap_label(&state, |s| {
        t.shape(s, Face::Ui, 13., 22., scale).width / scale <= (w - 34.).max(40.)
    });
    let extra = (rows.len().saturating_sub(1) as f32) * 17.;
    let height = 198. + extra;
    let top = top.min((f.layout.bounds.h - height - 5.).max(2.));
    let popup = Rect::new(left, top, w, height);
    f.scene.border(popup, 10., 1., EDGE, MODAL);
    let heading = if on {
        l.t(
            "Regex Find · current file",
            "Regex · текущий файл",
            "正则查找 · 当前文件",
        )
    } else {
        l.t(
            "Find in current file",
            "Поиск в текущем файле",
            "在当前文件中查找",
        )
    };
    bold(
        t,
        f,
        Rect::new(left + 16., top + 7., (w - 192.).max(20.), 30.),
        heading,
        TEXT,
    );
    let right = popup.right() - 14.;
    let chip_w = ((w - 52.) * 0.25).clamp(43., 80.);
    chip(
        f,
        t,
        m,
        i,
        dt,
        Rect::new(right - chip_w * 2. - 4., top + 10., chip_w, 24.),
        Cmd::FindLiteral,
        !on,
    );
    chip(
        f,
        t,
        m,
        i,
        dt,
        Rect::new(right - chip_w, top + 10., chip_w, 24.),
        Cmd::FindRegex,
        on,
    );
    let field_r = Rect::new(left + 16., top + 47., w - 32., 35.);
    f.scene.border(field_r, 5., 1., AMBER, CHROME);
    let h = field_r.h;
    let run = t.shape(&field.value, Face::Code, 13., h, f.scene.scale);
    let scale = f.scene.scale;
    let px = |byte: usize| {
        field
            .value
            .get(..byte)
            .and_then(|s| run.carets.get(s.chars().count()))
            .copied()
            .unwrap_or(run.width)
            / scale
    };
    let cx = px(field.cursor);
    let ax = px(field.anchor);
    let x = field_r.x + 8. - (cx - (field_r.w - 21.)).max(0.);
    f.find_field = Some((field_r, x, run.clone()));
    f.scene.clip(field_r.inset(3., 1.));
    if cx != ax {
        f.scene.box_(
            Rect::new(x + cx.min(ax), field_r.y + 5., (cx - ax).abs(), h - 10.),
            0.,
            SELECTION,
        );
    }
    if field.value.is_empty() && m.preedit.is_empty() {
        let hint = if on {
            l.t(
                "Pattern · e.g. (?m)^fn",
                "Выражение, например (?m)^fn",
                "表达式，例如 (?m)^fn",
            )
        } else {
            l.t("Text to find", "Искомый текст", "查找内容")
        };
        label(
            t,
            &mut f.scene,
            x,
            field_r.y,
            field_r.w - 14.,
            h,
            hint,
            Face::Ui,
            13.,
            MUTED,
        );
    } else {
        t.draw(&mut f.scene, x, field_r.y, &run, TEXT, &[]);
    }
    if let Some(span) = rx
        .and_then(Finder::error_span)
        .filter(|r| field.value.get(r.clone()).is_some())
    {
        let a = px(span.start);
        let b = px(span.end);
        f.scene.box_(
            Rect::new(
                x + a.min(b),
                field_r.bottom() - 5.,
                (a - b).abs().max(4.),
                2.,
            ),
            0.,
            ERROR,
        );
    }
    f.caret = Rect::new(x + cx, field_r.y + 5., 1.5, h - 10.);
    f.scene.box_(f.caret, 0., CARET);
    if !m.preedit.is_empty() {
        label(
            t,
            &mut f.scene,
            x + cx + 2.,
            field_r.y,
            (field_r.w - 16.).max(0.),
            h,
            &m.preedit,
            Face::Code,
            13.,
            CARET,
        );
    }
    f.scene.full_clip();
    for (row, line) in rows.iter().enumerate() {
        label(
            t,
            &mut f.scene,
            left + 16.,
            top + 87. + row as f32 * 17.,
            w - 32.,
            24.,
            line,
            Face::Ui,
            13.,
            if is_error { ERROR } else { TEXT },
        );
    }
    let details = if rx.and_then(Finder::error_span).is_some() {
        l.t(
            "Find only  ·  Alt+E: select pattern error  ·  Esc: close",
            "Только поиск · Alt+E: выделить ошибку · Esc: закрыть",
            "仅查找 · Alt+E：选中表达式错误 · Esc：关闭",
        )
    } else if w < 360. && on {
        l.t(
            "Find only · Alt+R: literal · Esc",
            "Только поиск · Alt+R: текст · Esc",
            "仅查找 · Alt+R：字面量 · Esc",
        )
    } else if on {
        l.t(
            "Find only  ·  Alt+R: literal  ·  Enter / Shift+Enter: next / previous",
            "Только поиск · Alt+R: текст · Enter / Shift+Enter: вперёд / назад",
            "仅查找 · Alt+R：字面量 · Enter / Shift+Enter：下一个/上一个",
        )
    } else {
        l.t(
            "Alt+R: regex  ·  Enter: find  ·  Esc: close",
            "Alt+R: Regex · Enter: найти · Esc: закрыть",
            "Alt+R：正则 · Enter：查找 · Esc：关闭",
        )
    };
    label(
        t,
        &mut f.scene,
        left + 16.,
        top + 116. + extra,
        w - 32.,
        23.,
        details,
        Face::Ui,
        11.,
        MUTED,
    );
    let bw = ((w - 54.) / 3.).clamp(37., 107.);
    let y = top + 151. + extra;
    chip(
        f,
        t,
        m,
        i,
        dt,
        Rect::new(left + 16., y, bw, 30.),
        Cmd::Cancel,
        false,
    );
    if on {
        chip(
            f,
            t,
            m,
            i,
            dt,
            Rect::new(right - 2. * bw - 5., y, bw, 30.),
            Cmd::RegexPrevious,
            false,
        );
    }
    chip(
        f,
        t,
        m,
        i,
        dt,
        Rect::new(right - bw, y, bw, 30.),
        if on { Cmd::RegexNext } else { Cmd::Submit },
        true,
    );
}

fn wrap_label(mut s: &str, mut fits: impl FnMut(&str) -> bool) -> Vec<&str> {
    let mut out = Vec::new();
    while !s.is_empty() {
        if fits(s) {
            out.push(s);
            break;
        }
        let ends = s
            .char_indices()
            .map(|(i, c)| i + c.len_utf8())
            .collect::<Vec<_>>();
        let count = ends.partition_point(|end| fits(&s[..*end]));
        let safe = ends[count.max(1) - 1];
        let split = s[..safe]
            .rfind(char::is_whitespace)
            .filter(|v| *v > 0)
            .unwrap_or(safe);
        out.push(s[..split].trim_end());
        s = s[split..].trim_start();
    }
    out
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn narrow_diagnostics_wrap_without_losing_non_ascii_characters() {
        for value in [
            "Look-around is not supported.",
            "Выражение слишком сложное. Упростите его.",
            "请切换为字面量再替换。",
        ] {
            let parts = wrap_label(value, |s| s.chars().count() <= 11);
            assert!(parts.iter().all(|s| s.chars().count() <= 11));
            let joined = parts.concat().replace(' ', "");
            assert_eq!(joined, value.replace(' ', ""));
        }
    }
}
