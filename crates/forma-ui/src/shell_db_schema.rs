//! Separate modal input scope for read-only schema data. Navigation cannot
//! leak database names into the document, clipboard, or another tab.
use super::*;
use crate::{
    db_schema::{Action, Focus, List},
    view::schema_view::Geometry,
};
use winit::keyboard::{KeyCode, PhysicalKey};

impl Shell {
    pub(super) fn db_viewing(&self) -> bool {
        matches!(self.m.overlay, Some(Overlay::DatabaseSchema))
    }
    pub(super) fn db_overlay(&self) -> bool {
        matches!(
            self.m.overlay,
            Some(Overlay::DatabaseSchema | Overlay::Prompt(Prompt::DatabaseFile, _))
        )
    }
    pub(super) fn db_geometry(&self) -> Geometry {
        Geometry::new(self.layout().bounds)
    }
    pub(super) fn db_close(&mut self) {
        self.db_viewer.close();
        if self.db_overlay() {
            self.m.overlay = None;
            self.term_ime.invalidate();
            self.m.preedit.clear();
            self.interaction.focus = None;
            self.interaction.pressed = None;
            // Remove stale schema hit boxes before the next physical event.
            self.frame = None;
        }
    }
    pub(super) fn db_prompt(&mut self) {
        self.db_close();
        self.terminal_focus(false);
        self.term_ime.invalidate();
        self.rx.close();
        self.replace.close();
        self.picker.close();
        self.drag = false;
        self.scroll_drag = false;
        self.extra_drag = None;
        self.block_drag = false;
        self.find_drag = false;
        self.m.notice = None;
        self.prompt(Prompt::DatabaseFile);
        self.frame = None;
    }
    pub(super) fn db_submit(&mut self, field: Field) {
        let Some(path) = crate::terminal_panel::path(&field.value) else {
            self.m.err(self.m.lang.t(
                "Select an absolute local path for the snapshot",
                "Укажите абсолютный локальный путь к снимку",
                "请输入快照的本地绝对路径",
            ));
            self.m.overlay = Some(Overlay::Prompt(Prompt::DatabaseFile, field));
            return;
        };
        self.term_ime.invalidate();
        self.db_viewer.open(self.tabs.active(), path);
        self.m.notice = None;
        self.m.overlay = Some(Overlay::DatabaseSchema);
        self.frame = None;
    }
    pub(super) fn db_key(&mut self, e: &KeyEvent, el: &ActiveEventLoop) -> bool {
        let viewing = self.db_viewing();
        let choosing = matches!(
            self.m.overlay,
            Some(Overlay::Prompt(Prompt::DatabaseFile, _))
        );
        let mods = self.mods;
        let k = e.logical_key.as_ref();
        let primary = if cfg!(target_os = "macos") {
            mods.super_key() && !mods.control_key()
        } else {
            mods.control_key() && !mods.super_key()
        };
        if primary
            && mods.shift_key()
            && !mods.alt_key()
            && e.physical_key == PhysicalKey::Code(KeyCode::KeyD)
            && (self.m.overlay.is_none() || viewing)
        {
            if !e.repeat {
                self.command(Cmd::DatabaseOpen, el);
            }
            return true;
        }
        if (viewing || choosing)
            && mods.control_key()
            && !mods.super_key()
            && !mods.alt_key()
            && k == Key::Named(NamedKey::Tab)
        {
            if !e.repeat {
                self.db_close();
                self.command(
                    if mods.shift_key() {
                        Cmd::PreviousTab
                    } else {
                        Cmd::NextTab
                    },
                    el,
                );
            }
            return true;
        }
        if (viewing || choosing)
            && primary
            && !mods.shift_key()
            && !mods.alt_key()
            && matches!(k, Key::Character(c) if c.eq_ignore_ascii_case("w"))
        {
            self.db_close();
            self.notify();
            return true;
        }
        if !viewing {
            return false;
        }
        let g = self.db_geometry();
        let usable = g.preview_fits();
        let focus = self.db_viewer.focus(usable);
        if k == Key::Named(NamedKey::Escape) {
            self.command(Cmd::Cancel, el);
            return true;
        }
        // Never dispatch clipboard, writing or editing shortcuts to the
        // buffer behind this modal (including a keyboard activation chord).
        if mods.control_key() || mods.super_key() || mods.alt_key() {
            return true;
        }
        match k {
            Key::Named(NamedKey::Tab) if !e.repeat => {
                self.db_viewer.cycle_focus(mods.shift_key(), usable);
            }
            Key::Named(NamedKey::F6) if !e.repeat && mods.is_empty() => {
                self.db_viewer.focus_list(if focus == Focus::Detail {
                    List::Tables
                } else {
                    List::Columns
                });
            }
            Key::Named(NamedKey::Enter | NamedKey::Space)
                if matches!(focus, Focus::Action | Focus::Relationships) =>
            {
                if let Some(action) =
                    self.db_viewer
                        .keyboard_action(usable, e.repeat, !mods.is_empty())
                {
                    self.db_activate(action, g);
                }
            }
            Key::Named(NamedKey::ArrowRight | NamedKey::Enter) if focus == Focus::Tables => {
                self.db_viewer.focus_list(List::Columns);
            }
            Key::Named(NamedKey::ArrowLeft)
                if focus == Focus::Detail && !self.db_viewer.showing_detail() =>
            {
                self.db_viewer.focus_list(List::Tables);
            }
            Key::Named(key) => {
                let Some(list) = focus.list() else {
                    return true;
                };
                let visible = g.rows(list);
                if list == List::Columns && self.db_viewer.showing_rows() {
                    if usable {
                        match key {
                            NamedKey::ArrowLeft => self.db_viewer.step_row(-1),
                            NamedKey::ArrowRight => self.db_viewer.step_row(1),
                            _ => {
                                if let Some(delta) = delta(key, visible) {
                                    self.db_viewer.step_field(delta, visible);
                                } else {
                                    return true;
                                }
                            }
                        }
                    }
                } else if list == List::Columns && self.db_viewer.showing_relationships() {
                    if usable {
                        if let Some(delta) = delta(key, visible) {
                            self.db_viewer.step_relationship(delta, visible);
                        }
                    }
                } else if let Some(delta) = delta(key, visible) {
                    self.db_viewer.step(list, delta, visible);
                } else {
                    return true;
                }
            }
            _ => return true,
        }
        // A navigation/action delivered between a mouse press and release
        // cannot activate the old hit box for another view or selection.
        self.interaction.pressed = None;
        self.frame = None;
        true
    }
    fn db_activate(&mut self, action: Action, g: Geometry) {
        if self
            .db_viewer
            .activate(self.tabs.active(), g.preview_fits(), action)
        {
            self.interaction.pressed = None;
            self.frame = None;
        }
    }
    pub(super) fn db_click(&mut self, cmd: Cmd) {
        if !self.db_viewing() {
            return;
        }
        let g = self.db_geometry();
        match cmd {
            Cmd::DatabaseTable(index) => {
                self.db_viewer.select_table(index, g.rows(List::Tables));
                self.db_viewer.focus_list(List::Tables);
            }
            Cmd::DatabaseColumn(index) if !self.db_viewer.showing_detail() => {
                self.db_viewer.select_column(index, g.rows(List::Columns));
                self.db_viewer.focus_list(List::Columns);
            }
            Cmd::DatabasePreview => self.db_activate(Action::Preview, g),
            Cmd::DatabaseRelationships => self.db_activate(Action::InspectRelationships, g),
            Cmd::DatabaseBackToSchema => self.db_activate(Action::Back, g),
            Cmd::DatabasePreviousRow | Cmd::DatabaseNextRow
                if g.preview_fits() && self.db_viewer.row_count() > 0 =>
            {
                let delta = if cmd == Cmd::DatabasePreviousRow {
                    -1
                } else {
                    1
                };
                self.db_viewer.step_row(delta);
                self.db_viewer.focus_list(List::Columns);
            }
            _ => return,
        }
        self.frame = None;
    }
    pub(super) fn db_scroll(&mut self, delta: MouseScrollDelta) {
        let g = self.db_geometry();
        let p = self.interaction.pointer;
        let list = if g.tables.contains(p.0, p.1) {
            List::Tables
        } else if g.columns.contains(p.0, p.1) {
            List::Columns
        } else {
            return;
        };
        let rows = match delta {
            MouseScrollDelta::LineDelta(_, y) => y * 3.,
            MouseScrollDelta::PixelDelta(p) => p.y as f32 / (26. * self.scale()),
        };
        let delta = (-rows.round()) as i64;
        if delta != 0 {
            if list == List::Columns && self.db_viewer.showing_rows() {
                if g.preview_fits() {
                    self.db_viewer.step_field(delta, g.rows(list));
                }
            } else if list == List::Columns && self.db_viewer.showing_relationships() {
                if g.preview_fits() {
                    self.db_viewer.step_relationship(delta, g.rows(list));
                }
            } else {
                self.db_viewer.step(list, delta, g.rows(list));
            }
            self.interaction.pressed = None;
            self.frame = None;
        }
    }
}

fn delta(key: NamedKey, visible: usize) -> Option<i64> {
    Some(match key {
        NamedKey::ArrowUp => -1,
        NamedKey::ArrowDown => 1,
        NamedKey::PageUp => -(visible as i64),
        NamedKey::PageDown => visible as i64,
        NamedKey::Home => -4096,
        NamedKey::End => 4096,
        _ => return None,
    })
}
