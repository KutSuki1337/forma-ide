//! Separate modal input scope for read-only schema data. Navigation cannot
//! leak database names into the document, clipboard, or another tab.
use super::*;
use crate::{db_schema::List, view::schema_view::Geometry};
use winit::keyboard::{KeyCode, PhysicalKey};

impl Shell {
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
        let viewing = matches!(self.m.overlay, Some(Overlay::DatabaseSchema));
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
        let geometry = self.db_geometry();
        let list = self.db_viewer.selection.list;
        let visible = geometry.rows(list);
        match k {
            Key::Named(NamedKey::Escape) => self.command(Cmd::Cancel, el),
            Key::Named(NamedKey::Tab | NamedKey::F6) if !e.repeat => {
                self.db_viewer.selection.list = if list == List::Columns {
                    List::Tables
                } else {
                    List::Columns
                };
            }
            Key::Named(NamedKey::ArrowRight | NamedKey::Enter) => {
                self.db_viewer.selection.list = List::Columns
            }
            Key::Named(NamedKey::ArrowLeft) => self.db_viewer.selection.list = List::Tables,
            Key::Named(NamedKey::ArrowUp) => self.db_viewer.step(list, -1, visible),
            Key::Named(NamedKey::ArrowDown) => self.db_viewer.step(list, 1, visible),
            Key::Named(NamedKey::PageUp) => self.db_viewer.step(list, -(visible as i64), visible),
            Key::Named(NamedKey::PageDown) => self.db_viewer.step(list, visible as i64, visible),
            Key::Named(NamedKey::Home) => self.db_viewer.step(list, -4096, visible),
            Key::Named(NamedKey::End) => self.db_viewer.step(list, 4096, visible),
            _ => {}
        }
        true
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
        if rows != 0. {
            self.db_viewer
                .step(list, -(rows.round() as i64), g.rows(list));
        }
    }
}
