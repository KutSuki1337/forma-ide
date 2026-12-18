//! Compact byte dialogs. Reviewed paths are displayed without modifying the
//! chosen name and are not entered into the shared text shaping cache.
use super::{bold, button, label, ui, Face, Frame, Interact, Rect, Style, Text};
use crate::{
    bytes::{self, Dialog, ReviewGeometry, Work},
    model::{Cmd, Field, Lang, Model},
    text::RequiredText,
    theme::*,
};
use unicode_segmentation::UnicodeSegmentation;

#[allow(clippy::too_many_arguments)]
fn control(
    f: &mut Frame,
    t: &mut Text,
    m: &Model,
    i: &mut Interact,
    dt: f32,
    r: Rect,
    c: Cmd,
    caption: &str,
) {
    let b = button(
        f,
        m,
        i,
        dt,
        r,
        c,
        if c == Cmd::ByteApprove {
            Style::Active
        } else {
            Style::Button
        },
        false,
    );
    ui(
        t,
        f,
        Rect::new(b.x + 7., b.y, b.w - 14., b.h),
        caption,
        TEXT,
    );
}

fn panel(f: &mut Frame, height: f32) -> Rect {
    let l = f.layout;
    let width = bytes::review_width(l);
    let r = Rect::new(
        (l.bounds.w - width) / 2.,
        ((l.bounds.h - height) / 2.).clamp(4., 110.),
        width,
        height,
    );
    f.scene.border(r, 10., 1., EDGE, MODAL);
    r
}

fn fully_visible(f: &Frame, r: Rect) -> bool {
    r.x >= 0. && r.y >= 0. && r.right() <= f.layout.bounds.w && r.bottom() <= f.layout.bounds.h
}

fn wrap(text: &str, width: f32) -> Vec<String> {
    let cols = ((width - 30.) / 8.).max(12.) as usize;
    let mut result = Vec::new();
    let mut line = String::new();
    for word in text.split_whitespace() {
        let n = line.chars().count();
        let k = word.chars().count();
        if n > 0 && n + k >= cols {
            result.push(std::mem::take(&mut line));
        }
        if !line.is_empty() {
            line.push(' ');
        }
        for c in word.chars() {
            if line.chars().count() == cols {
                result.push(std::mem::take(&mut line));
            }
            line.push(c);
        }
    }
    if !line.is_empty() {
        result.push(line);
    }
    result
}

/// Keep the entire receipt text. Widths are those of the shaped runs that
/// will actually be drawn, not character counts or average widths.
fn fit_receipt_lines(
    mut text: &str,
    width: f32,
    mut measure: impl FnMut(&str) -> f32,
) -> Option<Vec<&str>> {
    // All outcomes are short in-product strings, not unbounded input.
    if text.is_empty()
        || text.len() > 1024
        || text.chars().any(char::is_control)
        || !width.is_finite()
        || width <= 0.
    {
        return None;
    }
    let mut lines = Vec::new();
    while !text.is_empty() {
        let mut accepted = 0;
        let mut word_end = 0;
        for (start, cluster) in text.grapheme_indices(true) {
            let end = start + cluster.len();
            let measured = measure(&text[..end]);
            if !measured.is_finite() || measured > width {
                break;
            }
            accepted = end;
            if cluster.chars().all(char::is_whitespace) {
                word_end = end;
            }
        }
        let end = if accepted < text.len() && word_end > 0 {
            word_end
        } else {
            accepted
        };
        if end == 0 {
            return None;
        }
        let (line, rest) = text.split_at(end);
        lines.push(line);
        text = rest;
    }
    Some(lines)
}

fn required_label(
    f: &mut Frame,
    t: &mut Text,
    r: Rect,
    text: &str,
    face: Face,
    size: f32,
    ink: Ink,
) -> Result<(), RequiredText> {
    let run = t.shape_once(text, face, size, r.h, f.scene.scale);
    // Title and button labels already sit inside padded controls. Leave
    // room in that padding for font ink bearings and physical rounding.
    let ink_bounds = r.inset(-2., -2.);
    t.draw_required(&mut f.scene, r.x, r.y, ink_bounds, text, &run, ink)
}

fn incomplete_hint(l: Lang, reason: RequiredText) -> &'static str {
    match reason {
        RequiredText::DoesNotFit => l.t(
            "Enlarge the window to read the full text.",
            "Увеличьте окно, чтобы увидеть весь текст.",
            "请放大窗口以阅读完整文本。",
        ),
        RequiredText::GlyphUnavailable => l.t(
            "The full text could not be displayed.",
            "Не удалось показать весь текст.",
            "无法显示完整文本。",
        ),
        RequiredText::AtlasRetry => l.t(
            "Refreshing the text…",
            "Текст обновляется…",
            "正在刷新文本…",
        ),
    }
}

fn draw_field(f: &mut Frame, t: &mut Text, m: &Model, r: Rect, field: &Field, hint: &str) {
    f.scene.border(r, 5., 1., EDGE, BACK);
    f.scene.clip(r.inset(4., 2.));
    let run = t.shape_once(&field.value, Face::Code, 13., r.h, f.scene.scale);
    let ci = field.value[..field.cursor].chars().count();
    let ai = field.value[..field.anchor].chars().count();
    let scale = f.scene.scale;
    let cx = run.carets.get(ci).copied().unwrap_or(run.width) / scale;
    let ax = run.carets.get(ai).copied().unwrap_or(run.width) / scale;
    let x = r.x + 9. - (cx - r.w + 22.).max(0.);
    if ci != ai {
        f.scene.box_(
            Rect::new(x + cx.min(ax), r.y + 5., (cx - ax).abs(), r.h - 10.),
            0.,
            SELECTION,
        );
    }
    if field.value.is_empty() && m.preedit.is_empty() {
        ui(t, f, Rect::new(x, r.y, r.w - 18., r.h), hint, MUTED);
    } else {
        t.draw(&mut f.scene, x, r.y, &run, TEXT, &[]);
    }
    f.caret = Rect::new(x + cx, r.y + 6., 1.5, r.h - 12.);
    f.scene.box_(f.caret, 0., CARET);
    if !m.preedit.is_empty() {
        let composition = t.shape_once(&m.preedit, Face::Code, 13., r.h, scale);
        t.draw(&mut f.scene, x + cx + 2., r.y, &composition, CARET, &[]);
    }
    f.scene.full_clip();
}

fn text_rows(f: &mut Frame, t: &mut Text, r: Rect, lines: &[String], ink: Ink) {
    for (n, line) in lines.iter().enumerate() {
        label(
            t,
            &mut f.scene,
            r.x,
            r.y + n as f32 * 16.,
            r.w,
            16.,
            line,
            Face::Ui,
            12.,
            ink,
        );
    }
}

pub(super) fn draw(f: &mut Frame, t: &mut Text, m: &Model, i: &mut Interact, dt: f32, d: &Dialog) {
    let l = m.lang;
    match d {
        Dialog::Edit { .. } | Dialog::Folder(_) | Dialog::Name { .. } => {
            let (title, hint, field, help, caption, has_back) = match d {
                Dialog::Edit {
                    address,
                    old,
                    field,
                } => (
                    format!("{} · 0x{address:X} [{old:02X}]", Cmd::ByteEdit.label(l)),
                    l.t("Two hex digits", "Две цифры HEX", "两位十六进制数字"),
                    field,
                    l.t(
                        "One byte in memory. Original file stays unchanged.",
                        "Один байт в памяти. Исходный файл не изменится.",
                        "只在内存中更改一个字节。原文件保持不变。",
                    ),
                    l.t("Apply byte", "Применить", "应用字节"),
                    false,
                ),
                Dialog::Folder(field) => (
                    l.t(
                        "Choose a private folder",
                        "Выберите закрытую папку",
                        "选择私有文件夹",
                    )
                    .into(),
                    l.t(
                        "Existing absolute folder path",
                        "Абсолютный путь к папке",
                        "现有文件夹的绝对路径",
                    ),
                    field,
                    l.t(
                        "Use a folder only you can access (0700), without symlinks.",
                        "Папка только для владельца (0700), без символических ссылок.",
                        "请选择仅所有者可访问 (0700)、没有符号链接的文件夹。",
                    ),
                    l.t("Continue", "Продолжить", "继续"),
                    false,
                ),
                Dialog::Name { field, .. } => (
                    l.t("Name the new copy", "Имя новой копии", "为新副本命名")
                        .into(),
                    l.t("New filename only", "Только имя файла", "仅输入新文件名"),
                    field,
                    l.t(
                        "The name is kept exactly as entered. No existing file is replaced.",
                        "Имя сохраняется как введено. Существующий файл не заменяется.",
                        "按原样保留文件名，不替换现有文件。",
                    ),
                    l.t("Review copy", "Проверить", "查看副本信息"),
                    true,
                ),
                _ => unreachable!(),
            };
            let width = bytes::review_width(f.layout);
            let error = m.notice.as_ref().filter(|n| n.1);
            let lines = wrap(error.map_or(help, |n| n.0.as_str()), width);
            let r = panel(f, 111. + lines.len() as f32 * 16.);
            bold(
                t,
                f,
                Rect::new(r.x + 14., r.y + 5., r.w - 28., 24.),
                &title,
                TEXT,
            );
            draw_field(
                f,
                t,
                m,
                Rect::new(r.x + 14., r.y + 35., r.w - 28., 30.),
                field,
                hint,
            );
            text_rows(
                f,
                t,
                Rect::new(r.x + 15., r.y + 71., r.w - 30., 16.),
                &lines,
                if error.is_some() { ERROR } else { SECONDARY },
            );
            let y = r.bottom() - 33.;
            let w = (r.w - 34.) / if has_back { 3. } else { 2. };
            control(
                f,
                t,
                m,
                i,
                dt,
                Rect::new(r.x + 13., y, w, 26.),
                Cmd::Cancel,
                Cmd::Cancel.label(l),
            );
            if has_back {
                control(
                    f,
                    t,
                    m,
                    i,
                    dt,
                    Rect::new(r.x + 17. + w, y, w, 26.),
                    Cmd::ByteBack,
                    Cmd::ByteBack.label(l),
                );
            }
            control(
                f,
                t,
                m,
                i,
                dt,
                Rect::new(r.right() - 13. - w, y, w, 26.),
                Cmd::Submit,
                caption,
            );
        }
        Dialog::Review { target, review } => {
            let rows = bytes::review_rows(f.layout);
            let lines = bytes::review_lines(f.layout, l, target);
            let last = (lines.len().saturating_sub(1)) / rows;
            let at = review.page();
            let geometry = ReviewGeometry::new(f.layout, f.scene.scale, l);
            let stamp = review.stamp(geometry, last + 1);
            // Never clamp a previous layout's page into the new layout.
            let display = if stamp.is_some() {
                &lines[at * rows..(at * rows + rows).min(lines.len())]
            } else {
                &[]
            };
            let h = display.len().max(1) as f32 * bytes::REVIEW_ROW;
            let r = panel(f, 111. + h);
            bold(
                t,
                f,
                Rect::new(r.x + 14., r.y + 5., r.w - 28., 25.),
                l.t("Confirm new copy", "Подтвердите новую копию", "确认新副本"),
                TEXT,
            );
            let content = Rect::new(r.x + 13., r.y + 33., r.w - 26., h + 4.);
            let runs: Vec<_> = display
                .iter()
                .map(|line| t.shape_once(line, Face::Code, 12., bytes::REVIEW_ROW, f.scene.scale))
                .collect();
            let checkpoint = f.scene.quads.len();
            let drawable = stamp.is_some()
                && fully_visible(f, r)
                && runs
                    .iter()
                    .all(|run| run.width <= (content.w - 6.) * f.scene.scale);
            let result = if drawable {
                f.scene.clip(content);
                let result =
                    display
                        .iter()
                        .zip(&runs)
                        .enumerate()
                        .try_for_each(|(n, (line, run))| {
                            t.draw_required(
                                &mut f.scene,
                                content.x + 3.,
                                content.y + 2. + n as f32 * bytes::REVIEW_ROW,
                                content,
                                line,
                                run,
                                TEXT,
                            )
                        });
                f.scene.full_clip();
                result
            } else {
                Err(RequiredText::DoesNotFit)
            };
            let full = result.is_ok();
            if let Err(reason) = result {
                f.scene.quads.truncate(checkpoint);
                ui(t, f, content, incomplete_hint(l, reason), SECONDARY);
            }
            let y = r.bottom() - 61.;
            if full && last > 0 {
                let page = format!("{}/{}", at + 1, last + 1);
                ui(t, f, Rect::new(r.x + 16., y, 80., 23.), &page, SECONDARY);
                if at > 0 {
                    control(
                        f,
                        t,
                        m,
                        i,
                        dt,
                        Rect::new(r.right() - 136., y, 56., 22.),
                        Cmd::ByteReviewPrev,
                        "< PgUp",
                    );
                }
                if at < last {
                    control(
                        f,
                        t,
                        m,
                        i,
                        dt,
                        Rect::new(r.right() - 76., y, 62., 22.),
                        Cmd::ByteReviewNext,
                        "PgDn >",
                    );
                }
            } else if full {
                let notice = m.notice.as_ref().filter(|n| n.1);
                ui(
                    t,
                    f,
                    Rect::new(r.x + 16., y, r.w - 32., 23.),
                    notice.map_or(
                        l.t(
                            "Create a new file only. Original unchanged.",
                            "Только новый файл. Исходник останется прежним.",
                            "仅创建新文件，原文件保持不变。",
                        ),
                        |n| n.0.as_str(),
                    ),
                    if notice.is_some() { ERROR } else { SECONDARY },
                );
            }
            let y = r.bottom() - 32.;
            let w = (r.w - 38.) / 3.;
            control(
                f,
                t,
                m,
                i,
                dt,
                Rect::new(r.x + 13., y, w, 25.),
                Cmd::Cancel,
                Cmd::Cancel.label(l),
            );
            control(
                f,
                t,
                m,
                i,
                dt,
                Rect::new(r.x + 19. + w, y, w, 25.),
                Cmd::ByteBack,
                Cmd::ByteBack.label(l),
            );
            if full && at == last {
                control(
                    f,
                    t,
                    m,
                    i,
                    dt,
                    Rect::new(r.right() - 13. - w, y, w, 25.),
                    Cmd::ByteApprove,
                    Cmd::ByteApprove.label(l),
                );
            }
            if t.atlas_needs_redraw() {
                // begin() can now replenish the glyph masks on another frame.
                f.animating = true;
            } else if full {
                f.hex_review = stamp;
            }
        }
        Dialog::Working { work, cancelling } => {
            let r = panel(f, 104.);
            let title = if *cancelling {
                l.t(
                    "Cancelling. Waiting for the result…",
                    "Отмена. Ожидается результат…",
                    "正在取消，等待结果…",
                )
            } else if *work == Work::Export {
                l.t(
                    "Creating new copy…",
                    "Создание новой копии…",
                    "正在创建新副本…",
                )
            } else {
                l.t(
                    "Checking byte change…",
                    "Проверка правки байта…",
                    "正在检查字节更改…",
                )
            };
            bold(
                t,
                f,
                Rect::new(r.x + 14., r.y + 7., r.w - 28., 28.),
                title,
                TEXT,
            );
            let note = if *work == Work::Export {
                l.t(
                    "The copy may already have been published.",
                    "Копия уже могла быть создана.",
                    "副本可能已发布。",
                )
            } else {
                l.t(
                    "The original file will not be written.",
                    "Исходный файл не будет изменён.",
                    "不会写入原文件。",
                )
            };
            ui(
                t,
                f,
                Rect::new(r.x + 14., r.y + 35., r.w - 28., 25.),
                note,
                SECONDARY,
            );
            control(
                f,
                t,
                m,
                i,
                dt,
                Rect::new(r.right() - 116., r.bottom() - 34., 103., 27.),
                Cmd::Cancel,
                Cmd::Cancel.label(l),
            );
        }
        Dialog::Outcome {
            id,
            message,
            ascii_message,
            warning,
        } => {
            let (result, shown) = receipt_with_ascii(l, message, ascii_message, |locale, text| {
                paint_receipt(f, t, m, i, dt, locale, text, *warning)
            });
            if let Err(reason) = result {
                let r = panel(f, 58.);
                ui(
                    t,
                    f,
                    Rect::new(r.x + 14., r.y + 7., r.w - 28., 25.),
                    incomplete_hint(shown, reason),
                    SECONDARY,
                );
                if t.atlas_needs_redraw() {
                    f.animating = true;
                }
            } else {
                f.hex_receipt = Some(*id);
            }
        }
    }
}

fn receipt_with_ascii(
    locale: Lang,
    localized: &str,
    ascii: &str,
    mut paint: impl FnMut(Lang, &str) -> Result<(), RequiredText>,
) -> (Result<(), RequiredText>, Lang) {
    match paint(locale, localized) {
        Err(RequiredText::GlyphUnavailable)
            if ascii.is_ascii() && (locale != Lang::En || localized != ascii) =>
        {
            (paint(Lang::En, ascii), Lang::En)
        }
        result => (result, locale),
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_receipt(
    f: &mut Frame,
    t: &mut Text,
    m: &Model,
    i: &mut Interact,
    dt: f32,
    l: Lang,
    message: &str,
    warning: bool,
) -> Result<(), RequiredText> {
    const ROW: f32 = 16.;
    const SIZE: f32 = 12.;
    let width = bytes::review_width(f.layout);
    let scale = f.scene.scale;
    // Keep space for ink overhang on either side of the advance.
    let lines = fit_receipt_lines(message, (width - 34.) * scale, |line| {
        t.shape_once(line, Face::Ui, SIZE, ROW, scale).width
    });
    let checkpoint = f.scene.quads.len();
    let hits = f.hits.len();
    let result = (|| {
        let lines = lines.ok_or(RequiredText::DoesNotFit)?;
        let body_height = lines.len() as f32 * ROW;
        let r = panel(f, 79. + body_height);
        if !fully_visible(f, r) {
            return Err(RequiredText::DoesNotFit);
        }
        required_label(
            f,
            t,
            Rect::new(r.x + 14., r.y + 5., r.w - 28., 26.),
            Cmd::ByteExport.label(l),
            Face::Medium,
            UI_SIZE,
            TEXT,
        )?;
        let body = Rect::new(r.x + 12., r.y + 32., r.w - 24., body_height + 4.);
        let ink = if warning { ERROR } else { SECONDARY };
        for (n, line) in lines.into_iter().enumerate() {
            let run = t.shape_once(line, Face::Ui, SIZE, ROW, scale);
            t.draw_required(
                &mut f.scene,
                body.x + 3.,
                body.y + 2. + n as f32 * ROW,
                body,
                line,
                &run,
                ink,
            )?;
        }
        let done = button(
            f,
            m,
            i,
            dt,
            Rect::new(r.right() - 115., r.bottom() - 34., 102., 27.),
            Cmd::ByteDone,
            Style::Button,
            false,
        );
        required_label(
            f,
            t,
            Rect::new(done.x + 7., done.y, done.w - 14., done.h),
            Cmd::ByteDone.label(l),
            Face::Ui,
            UI_SIZE,
            TEXT,
        )
    })();
    if result.is_err() {
        f.scene.quads.truncate(checkpoint);
        f.hits.truncate(hits);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn measured_receipt_wrap_preserves_the_full_text_and_wide_clusters() {
        let text = "副本已发布。检查路径！ e\u{301} 作成されました。";
        let width = |line: &str| {
            line.graphemes(true)
                .map(|g| if g.is_ascii() { 7. } else { 23. })
                .sum::<f32>()
        };
        let lines = fit_receipt_lines(text, 55., width).unwrap();
        assert_eq!(lines.concat(), text);
        assert!(lines.len() > 2);
        assert!(lines.iter().all(|line| width(line) <= 55.));
        assert!(lines.iter().any(|line| line.contains("e\u{301}")));
    }

    #[test]
    fn receipt_hit_and_proof_require_a_fully_drawable_panel() {
        let mut model = Model::new();
        model.lang = crate::model::Lang::En;
        model.overlay = Some(crate::model::Overlay::Hex(Dialog::Outcome {
            id: 19,
            message: "Copy published, but its path and directory sync could not be verified. Do not retry blindly.",
            ascii_message: "Copy published, but its path and directory sync could not be verified. Do not retry blindly.",
            warning: true,
        }));
        let Some(crate::model::Overlay::Hex(dialog)) = model.overlay.as_ref() else {
            unreachable!()
        };
        let frame = |w, h| Frame {
            terminal_size: None,
            editor_capture: false,
            find_field: None,
            cell_step: 0.,
            review_max: 0,
            byte_cells: Vec::new(),
            hex_review: None,
            hex_receipt: None,
            scene: crate::scene::Scene::new(w, h, 1.),
            layout: crate::layout::Layout::new(w as f32, h as f32, false, 1),
            hits: Vec::new(),
            rows: Vec::new(),
            caret: Rect::default(),
            animating: false,
        };
        let mut text = Text::new();
        let mut interaction = Interact::default();
        let mut tiny = frame(170, 82);
        draw(&mut tiny, &mut text, &model, &mut interaction, 0., dialog);
        assert!(tiny.hex_receipt.is_none());
        assert!(!tiny.hits.iter().any(|hit| hit.cmd == Cmd::ByteDone));
        let mut readable = frame(370, 240);
        draw(
            &mut readable,
            &mut text,
            &model,
            &mut interaction,
            0.,
            dialog,
        );
        assert_eq!(readable.hex_receipt, Some(19));
        assert!(readable
            .hits
            .iter()
            .any(|hit| hit.cmd == Cmd::ByteDone && hit.enabled));
    }

    #[test]
    fn only_a_missing_glyph_offers_the_full_ascii_receipt_for_verified_paint() {
        let local = "副本已发布，但无法验证路径。找到副本前请勿重试。";
        let ascii =
            "Copy published, but its path cannot be verified. Do not retry until you locate it.";
        let mut attempts = Vec::new();
        let (result, locale) = receipt_with_ascii(Lang::Zh, local, ascii, |lang, text| {
            attempts.push((lang, text.to_owned()));
            if lang == Lang::Zh {
                Err(RequiredText::GlyphUnavailable)
            } else {
                assert_eq!(text, ascii);
                Ok(())
            }
        });
        assert!(locale == Lang::En && result.is_ok());
        assert_eq!(attempts.len(), 2);

        for reason in [RequiredText::AtlasRetry, RequiredText::DoesNotFit] {
            let mut count = 0;
            let (result, locale) = receipt_with_ascii(Lang::Zh, local, ascii, |_, _| {
                count += 1;
                Err(reason)
            });
            assert!(locale == Lang::Zh && result == Err(reason));
            assert_eq!(count, 1);
        }

        let (result, _) = receipt_with_ascii(Lang::Zh, local, ascii, |lang, _| {
            Err(if lang == Lang::Zh {
                RequiredText::GlyphUnavailable
            } else {
                RequiredText::AtlasRetry
            })
        });
        assert_eq!(result, Err(RequiredText::AtlasRetry));
    }

    #[test]
    fn measured_receipt_refuses_instead_of_truncating_an_unfittable_cluster() {
        assert!(fit_receipt_lines("检查副本", 5., |_| 20.).is_none());
        assert!(fit_receipt_lines("One result", 50., |_| f32::NAN).is_none());
        assert!(fit_receipt_lines("Hidden newline\n", 50., |_| 2.).is_none());
    }
}
