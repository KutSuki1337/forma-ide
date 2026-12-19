//! A modal editor of a bounded copy, isolated from editor, terminal and disk
//! actions. An explicit export publishes only an unsaved *new* editor tab.
use super::*;
use crate::form_design::{self, ExportNote, Geometry, HtmlImportError, Panel};
use forma_text::{Document, Encoding};

fn import_html_source(doc: &Document) -> Result<String, HtmlImportError> {
    if doc.len_bytes() > form_design::MAX_HTML_BYTES as u64 {
        return Err(HtmlImportError::Size);
    }
    if doc.encoding() != Encoding::Utf8 || doc.has_bom() {
        return Err(HtmlImportError::Encoding);
    }
    // Snapshot the current physical bytes, never load the source path. UTF-8
    // CRLF pairs at most double the bounded logical size; the parser caps the
    // actual input before proceeding, and never normalizes line endings.
    let physical = doc.to_bytes().map_err(|_| HtmlImportError::Encoding)?;
    form_design::import_generated_html(&physical)
}

impl Shell {
    pub(super) fn in_form(&self) -> bool {
        matches!(self.m.overlay, Some(Overlay::FormDesigner))
    }

    pub(super) fn form_new_starter(&mut self) {
        if self.m.overlay.is_some() || !self.m.can(Cmd::NewFormStarter) {
            return;
        }
        let l = self.m.lang;
        let Ok(next) = Model::new_form_starter() else {
            self.m.err(l.t(
                "Could not create the new Forma form tab",
                "Не удалось создать вкладку новой формы Forma",
                "无法新建 Forma 表单标签页",
            ));
            return;
        };
        // Never reuse a blank original or attach a suggested name as a path.
        if self.tabs.add(&mut self.m, next, false) {
            self.switched();
            self.m.notice = Some((
                l.t(
                    "New v2 form · Open Design Forma form in View · Save as .forma-form.json",
                    "Новая форма v2 · Откройте конструктор в меню «Вид» · Сохраните как .forma-form.json",
                    "新建 v2 表单 · 从视图打开设计器 · 另存为 .forma-form.json",
                )
                .into(),
                false,
            ));
        } else {
            self.tabs_full();
        }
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
                        "Only native Forma Form v1, v2 and v3 are supported",
                        "Поддерживаются только родные формы Forma v1, v2 и v3",
                        "仅支持原生 Forma 表单 v1、v2 和 v3",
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

    pub(super) fn form_import_html(&mut self) {
        if self.m.overlay.is_some() || !self.m.can(Cmd::ImportGeneratedHtml) {
            return;
        }
        let l = self.m.lang;
        let json = match import_html_source(&self.m.doc) {
            Ok(json) => json,
            Err(error) => {
                self.m.err(match error {
                    HtmlImportError::Size => l.t(
                        "Forma HTML import is limited to 16 KiB",
                        "Импорт HTML Forma ограничен 16 КиБ",
                        "Forma HTML 导入上限为 16 KiB",
                    ),
                    HtmlImportError::Encoding => l.t(
                        "Forma HTML import requires UTF-8 without a BOM",
                        "Для импорта HTML Forma нужен UTF-8 без BOM",
                        "Forma HTML 导入需要不带 BOM 的 UTF-8",
                    ),
                    HtmlImportError::Template => l.t(
                        "Not the generated Forma HTML template (v1)",
                        "HTML не соответствует шаблону экспорта Forma (v1)",
                        "HTML 不符合 Forma 生成的模板（v1）",
                    ),
                    HtmlImportError::Layout => l.t(
                        "Invalid form geometry, IDs or captions in Forma HTML",
                        "Неверная геометрия, ID или подписи в HTML Forma",
                        "Forma HTML 中的布局、ID 或文本不合法",
                    ),
                });
                return;
            }
        };
        let mut next = Model::new();
        next.insert(&json);
        if !next.doc.is_dirty() || next.doc.len_bytes() != json.len() as u64 {
            self.m.err(l.t(
                "Could not create the new Forma JSON tab",
                "Не удалось создать вкладку JSON Forma",
                "无法新建 Forma JSON 标签页",
            ));
            return;
        }
        // Never reuse, rebind or edit the HTML source. If full, even tab focus
        // stays put. Saving the new pathless JSON is a separate editor action.
        if self.tabs.add(&mut self.m, next, false) {
            self.switched();
            self.m.notice = Some((
                l.t(
                    "Imported · Save as .forma-form.json to design",
                    "Импортировано · Для конструктора сохраните как .forma-form.json",
                    "已导入 · 另存为 .forma-form.json 后可编辑设计",
                )
                .into(),
                false,
            ));
        } else {
            self.tabs_full();
        }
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
                Cmd::FormFlipInner => p.flip_inner(),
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
