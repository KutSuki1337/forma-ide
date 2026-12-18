//! Input scope for project previews. A selected hit is never a file action.
use super::*;
use crate::{project_find, view::project_view::Geometry};
use winit::keyboard::{KeyCode, PhysicalKey};

impl Shell {
    pub(super) fn project_overlay(&self) -> bool {
        matches!(
            self.m.overlay,
            Some(
                Overlay::ProjectPreview
                    | Overlay::Prompt(Prompt::ProjectFolder | Prompt::ProjectLiteral, _)
            )
        )
    }
    pub(super) fn project_geometry(&self) -> Geometry {
        Geometry::new(self.layout().bounds)
    }
    pub(super) fn project_close(&mut self) {
        self.project.close();
        if self.project_overlay() {
            self.m.overlay = None;
            self.term_ime.invalidate();
            self.m.preedit.clear();
            self.interaction.focus = None;
            self.interaction.pressed = None;
            self.frame = None;
        }
    }
    pub(super) fn project_prompt(&mut self) {
        self.project_close();
        self.terminal_focus(false);
        self.term_ime.invalidate();
        self.rx.close();
        self.replace.close();
        self.picker.close();
        self.drag = false;
        self.scroll_drag = false;
        self.find_drag = false;
        self.block_drag = false;
        self.extra_drag = None;
        self.m.notice = None;
        self.prompt(Prompt::ProjectFolder);
        self.frame = None;
    }
    pub(super) fn project_submit(&mut self, kind: Prompt, field: Field) {
        let l = self.m.lang;
        match kind {
            Prompt::ProjectFolder => {
                let Some(path) = project_find::directory(&field.value) else {
                    self.m.err(l.t(
                        "Select an absolute folder, not a drive root or parent path.",
                        "Выберите папку по абсолютному пути, не корень диска и не путь через «..».",
                        "请选择绝对目录；不能使用驱动器根目录或上级路径。",
                    ));
                    self.m.overlay = Some(Overlay::Prompt(kind, field));
                    return;
                };
                self.project.directory = Some(path);
                self.m.notice = None;
                self.prompt(Prompt::ProjectLiteral);
            }
            Prompt::ProjectLiteral => {
                if self.project.rejected_input || !project_find::literal(&field.value) {
                    self.m.err(l.t(
                        "Enter 1–1024 bytes of exact text on one line.",
                        "Введите буквальный текст в одну строку: от 1 до 1024 байт.",
                        "请输入 1–1024 字节的单行字面文本。",
                    ));
                    self.m.overlay = Some(Overlay::Prompt(kind, field));
                    return;
                }
                if let Some(path) = self.project.directory.take() {
                    self.term_ime.invalidate();
                    self.project.start(self.tabs.active(), path, field.value);
                    self.m.overlay = Some(Overlay::ProjectPreview);
                    self.m.notice = None;
                    self.frame = None;
                } else {
                    self.project_prompt();
                }
            }
            _ => {}
        }
    }
    pub(super) fn project_key(&mut self, e: &KeyEvent, el: &ActiveEventLoop) -> bool {
        let preview = matches!(self.m.overlay, Some(Overlay::ProjectPreview));
        let prompting = matches!(
            self.m.overlay,
            Some(Overlay::Prompt(
                Prompt::ProjectFolder | Prompt::ProjectLiteral,
                _
            ))
        );
        let query = matches!(
            self.m.overlay,
            Some(Overlay::Prompt(Prompt::ProjectLiteral, _))
        );
        let modifiers = self.mods;
        let k = e.logical_key.as_ref();
        let primary = if cfg!(target_os = "macos") {
            modifiers.super_key() && !modifiers.control_key()
        } else {
            modifiers.control_key() && !modifiers.super_key()
        };
        if primary
            && modifiers.shift_key()
            && !modifiers.alt_key()
            && e.physical_key == PhysicalKey::Code(KeyCode::KeyF)
            && (self.m.overlay.is_none() || preview)
        {
            if !e.repeat {
                self.command(Cmd::ProjectFind, el);
            }
            return true;
        }
        if (prompting || preview)
            && modifiers.control_key()
            && !modifiers.super_key()
            && !modifiers.alt_key()
            && k == Key::Named(NamedKey::Tab)
        {
            if !e.repeat {
                self.project_close();
                self.command(
                    if modifiers.shift_key() {
                        Cmd::PreviousTab
                    } else {
                        Cmd::NextTab
                    },
                    el,
                );
            }
            return true;
        }
        if (prompting || preview)
            && primary
            && !modifiers.alt_key()
            && !modifiers.shift_key()
            && matches!(k, Key::Character(c) if c.eq_ignore_ascii_case("w"))
        {
            self.project_close();
            self.notify();
            return true;
        }
        if query
            && primary
            && matches!(k, Key::Character(c) if c.eq_ignore_ascii_case("c") || c.eq_ignore_ascii_case("x"))
        {
            return true;
        }
        if !preview {
            return false;
        }
        let rows = self.project_geometry().rows();
        match k {
            Key::Named(NamedKey::Escape) => self.command(Cmd::Cancel, el),
            Key::Named(NamedKey::ArrowUp) => self.project.step(-1, rows),
            Key::Named(NamedKey::ArrowDown) => self.project.step(1, rows),
            Key::Named(NamedKey::PageUp) => self.project.step(-(rows as i64), rows),
            Key::Named(NamedKey::PageDown) => self.project.step(rows as i64, rows),
            Key::Named(NamedKey::Home) => self.project.select(0, rows),
            Key::Named(NamedKey::End) => self.project.select(usize::MAX, rows),
            _ => {} // Enter and clipboard commands do not open or export any file.
        }
        true
    }
    pub(super) fn project_scroll(&mut self, delta: MouseScrollDelta) {
        let g = self.project_geometry();
        let p = self.interaction.pointer;
        if !g.list.contains(p.0, p.1) {
            return;
        }
        let delta = match delta {
            MouseScrollDelta::LineDelta(_, y) => y * 3.,
            MouseScrollDelta::PixelDelta(p) => p.y as f32 / (26. * self.scale()),
        };
        self.project.step(-(delta.round() as i64), g.rows());
    }
}
