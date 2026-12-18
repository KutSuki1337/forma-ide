//! A modal editor of a bounded copy, isolated from editor, terminal and disk
//! actions. An explicit export publishes only an unsaved *new* editor tab.
use super::*;
use crate::form_design::{self, ExportNote, Geometry, Panel};

impl Shell {
    pub(super) fn in_form(&self) -> bool {
        matches!(self.m.overlay, Some(Overlay::FormDesigner))
    }

    pub(super) fn form_start(&mut self) {
        if self.m.overlay.is_some() || !self.m.can(Cmd::DesignForm) {
            return;
        }
        let len = self.m.doc.len_bytes();
        let panel = if len > form_design::MAX_BYTES as u64 {
            Err(form_design::Error::Size)
        } else {
            self.m
                .doc
                .slice(0..len)
                .map_err(|_| form_design::Error::Wire)
                .and_then(|text| Panel::parse(&text))
        };
        let l = self.m.lang;
        let panel = match panel {
            Ok(panel) => panel,
            Err(e) => {
                self.m.err(match e {
                    form_design::Error::Size => l.t(
                        "Forma form JSON exceeds 32 KiB",
                        "JSON формы Forma превышает 32 КиБ",
                        "Forma 表单 JSON 超过 32 KiB",
                    ),
                    form_design::Error::Version => l.t(
                        "Only native Forma Form v1 and v2 are supported",
                        "Поддерживаются только родные формы Forma v1 и v2",
                        "仅支持原生 Forma 表单 v1 和 v2",
                    ),
                    form_design::Error::Bounds => l.t(
                        "Invalid form size, component bounds, IDs or captions",
                        "Недопустимый размер формы, границы, ID или подписи",
                        "表单大小、组件边界、ID 或文本不合法",
                    ),
                    form_design::Error::Wire => l.t(
                        "Invalid Forma JSON: check fields, duplicate keys and component kinds",
                        "Недопустимый JSON Forma: проверьте поля, дубли ключей и типы",
                        "Forma JSON 不合法：请检查字段、重复键及组件类型",
                    ),
                });
                self.notify();
                return;
            }
        };
        self.terminal_focus(false);
        self.term_ime.invalidate();
        self.clear_preedit();
        self.drag = false;
        self.scroll_drag = false;
        self.extra_drag = None;
        self.block_drag = false;
        self.find_drag = false;
        self.m.overlay = Some(Overlay::FormDesigner);
        self.form = Some(panel);
        self.interaction.focus = None;
        self.interaction.pressed = None;
        self.frame = None;
    }

    fn form_dismiss(&mut self) {
        self.form = None;
        self.m.overlay = None;
        self.term_ime.invalidate();
        self.clear_preedit();
        self.interaction.focus = None;
        self.interaction.pressed = None;
        self.frame = None;
    }

    pub(super) fn form_ungrab(&mut self) {
        if let Some(p) = &mut self.form {
            p.cancel_drag();
            self.interaction.pressed = None;
            self.frame = None;
        }
    }

    pub(super) fn form_request_close(&mut self, exit: bool, el: &ActiveEventLoop) {
        if let Some(p) = &mut self.form {
            p.cancel_drag();
            if p.dirty() {
                p.confirm = Some(exit);
                self.interaction.focus = Some(Cmd::FormBack);
                self.interaction.pressed = None;
                self.frame = None;
                self.notify();
                return;
            }
        }
        self.form_dismiss();
        if exit {
            self.start_next(Next::Exit, el, false);
        }
        self.notify();
    }

    fn form_export(&mut self) {
        let Some(p) = &mut self.form else { return };
        p.cancel_drag();
        let Ok(json) = p.export() else {
            self.m.err(self.m.lang.t(
                "Could not export a valid form copy",
                "Не удалось экспортировать корректную копию формы",
                "无法导出有效的表单副本",
            ));
            return;
        };
        let mut next = Model::new();
        next.insert(&json);
        // Force a new tab even if the original would otherwise be reusable.
        if self.tabs.add(&mut self.m, next, false) {
            self.form_dismiss();
            self.switched();
        } else {
            // No destructive fallback: keep the complete moved copy on screen.
            p.export_note = Some(ExportNote::TabLimit);
        }
    }

    fn form_create_html(&mut self) {
        let Some(p) = &mut self.form else { return };
        if !p.supports_html() || p.confirm.is_some() || p.dragging() {
            return;
        }
        let Ok(html) = p.export_html() else {
            p.export_note = Some(ExportNote::HtmlFailed);
            return;
        };
        let mut next = Model::new();
        next.insert(&html);
        if !next.doc.is_dirty() || next.doc.len_bytes() != html.len() as u64 {
            p.export_note = Some(ExportNote::HtmlFailed);
            return;
        }
        // Unlike JSON export, creating a one-way snapshot must not dismiss
        // the designer and lose its still-editable copy or history.
        p.export_note = Some(if self.tabs.add_parked(&self.m, next) {
            ExportNote::HtmlCreated
        } else {
            ExportNote::TabLimit
        });
    }

    pub(super) fn form_command(&mut self, c: Cmd, el: &ActiveEventLoop) {
        if !self.in_form() {
            return;
        }
        let Some(p) = &mut self.form else { return };
        if let Some(exit) = p.confirm {
            match c {
                Cmd::FormBack => {
                    p.confirm = None;
                    self.interaction.focus = None;
                    self.frame = None;
                }
                Cmd::FormDiscard => {
                    self.form_dismiss();
                    if exit {
                        self.start_next(Next::Exit, el, false);
                    }
                }
                _ => {}
            }
        } else {
            match c {
                Cmd::FormClose => self.form_request_close(false, el),
                Cmd::FormMode => p.toggle_preview(),
                Cmd::FormUndo => p.undo(),
                Cmd::FormRedo => p.redo(),
                Cmd::FormExport => self.form_export(),
                Cmd::FormCreateHtml => self.form_create_html(),
                _ => {}
            }
        }
        self.notify();
    }

    pub(super) fn form_key(&mut self, e: &KeyEvent, el: &ActiveEventLoop) -> bool {
        if !self.in_form() {
            return false;
        }
        let Some(p) = &mut self.form else { return true };
        let k = e.logical_key.as_ref();
        let mods = self.mods;
        let shift = mods.shift_key();
        let primary = if cfg!(target_os = "macos") {
            ModifiersState::SUPER
        } else {
            ModifiersState::CONTROL
        };
        let chord = mods == primary || mods == (primary | ModifiersState::SHIFT);
        if k == Key::Named(NamedKey::Escape) && !e.repeat {
            if p.confirm.is_some() {
                self.form_command(Cmd::FormBack, el);
            } else if !p.cancel_drag() {
                self.form_request_close(false, el);
            }
            self.notify();
        } else if k == Key::Named(NamedKey::Tab)
            && (mods.is_empty() || mods == ModifiersState::SHIFT)
        {
            self.cycle_focus(shift);
        } else if matches!(k, Key::Named(NamedKey::Enter | NamedKey::Space))
            && mods.is_empty()
            && !e.repeat
        {
            if let Some(c) = self.interaction.focus {
                if self
                    .frame
                    .as_ref()
                    .is_some_and(|f| f.hits.iter().any(|h| h.cmd == c && h.enabled))
                {
                    self.form_command(c, el);
                }
            }
        } else if p.confirm.is_none() {
            if chord {
                let c = match k {
                    Key::Character(s) if s.eq_ignore_ascii_case("z") => {
                        Some(if shift { Cmd::FormRedo } else { Cmd::FormUndo })
                    }
                    Key::Character(s) if !shift && s.eq_ignore_ascii_case("y") => {
                        Some(Cmd::FormRedo)
                    }
                    Key::Character(s) if !shift && s.eq_ignore_ascii_case("w") => {
                        Some(Cmd::FormClose)
                    }
                    _ => None,
                };
                if let Some(c) = c.filter(|_| !e.repeat) {
                    self.form_command(c, el);
                }
            } else if mods.is_empty() || mods == ModifiersState::SHIFT {
                let step = if shift { 8 } else { 1 };
                match k {
                    Key::Named(NamedKey::ArrowUp) => p.nudge(0, -step),
                    Key::Named(NamedKey::ArrowDown) => p.nudge(0, step),
                    Key::Named(NamedKey::ArrowLeft) => p.nudge(-step, 0),
                    Key::Named(NamedKey::ArrowRight) => p.nudge(step, 0),
                    Key::Named(NamedKey::PageUp) if !shift => p.cycle_node(true),
                    Key::Named(NamedKey::PageDown) if !shift => p.cycle_node(false),
                    _ => {}
                }
            }
        }
        // Paste, file commands, terminal input and arbitrary typed characters
        // never fall through to the source editor while the copy is open.
        self.notify();
        true
    }

    pub(super) fn form_mouse_move(&mut self, point: (f32, f32)) -> bool {
        if !self.in_form() {
            return false;
        }
        let g = Geometry::new(self.layout().bounds);
        if let Some(p) = &mut self.form {
            if p.dragging() {
                if let Some(local) = g.form_point(point) {
                    p.drag_to(local);
                }
            }
            if let Some(w) = &self.window {
                let target = self
                    .frame
                    .as_ref()
                    .and_then(|f| f.hit(point))
                    .is_some_and(|h| h.enabled);
                w.set_cursor(if p.dragging() {
                    CursorIcon::Grabbing
                } else if target {
                    CursorIcon::Pointer
                } else {
                    CursorIcon::Default
                });
            }
        }
        self.notify();
        true
    }

    pub(super) fn form_pointer(&mut self, state: ElementState, el: &ActiveEventLoop) -> bool {
        if !self.in_form() {
            return false;
        }
        let point = self.interaction.pointer;
        let hit = self.frame.as_ref().and_then(|f| f.hit(point));
        let g = Geometry::new(self.layout().bounds);
        let Some(p) = &mut self.form else { return true };
        if state == ElementState::Pressed {
            self.interaction.focus = None;
            self.interaction.pressed = hit.filter(|h| h.enabled).map(|h| h.cmd);
            if hit.is_none() && self.mods.is_empty() && g.board.contains(point.0, point.1) {
                if let Some(at) = g.form_point(point) {
                    p.begin_drag(at);
                }
            }
        } else if p.dragging() {
            self.interaction.pressed = None;
            p.finish_drag();
        } else if let Some(c) = self.interaction.pressed.take() {
            if hit.is_some_and(|h| h.enabled && h.cmd == c) {
                self.form_command(c, el);
            }
        }
        self.notify();
        true
    }
}
