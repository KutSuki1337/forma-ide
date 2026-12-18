//! Minimap scheduling and input are separate from file I/O and editor edits.
use super::*;
use crate::minimap::{self, Viewport};
use winit::keyboard::{KeyCode, PhysicalKey};

impl Shell {
    pub(super) fn minimap_demand(&self) -> Option<minimap::Key> {
        (self.m.show_minimap() && self.window.is_some() && self.layout().minimap.w > 0.).then(
            || minimap::Key {
                tab: self.tabs.active(),
                generation: self.m.generation,
                fold_projection: self.m.folds.projection_epoch(),
            },
        )
    }

    pub(super) fn sync_minimap(&mut self, now: Instant) {
        self.minimap.observe(now, self.minimap_demand());
        let m = &self.m;
        if self.minimap.launch_due(now, || {
            let folds = m.fold_view();
            let plan = minimap::Plan::new(folds.visible_rows(), |row| folds.source_row(row))?;
            Some((m.doc.line_lengths(), plan))
        }) {
            self.notify();
        }
        if self.interaction.focus == Some(Cmd::MinimapFocus) && !self.minimap_focused() {
            self.interaction.focus = None;
        }
    }

    pub(super) fn toggle_minimap(&mut self) {
        if !self.m.can(Cmd::ToggleMinimap) {
            self.m.err(if self.m.page.is_some() {
                self.m.lang.t(
                    "Minimap is unavailable in paged or hex view",
                    "Миникарта недоступна в постраничном и hex-режиме",
                    "分页和十六进制视图不支持缩略图",
                )
            } else {
                self.m.lang.t(
                    "Minimap requires text up to 2 MiB and 65,536 lines",
                    "Миникарта доступна до 2 МиБ и 65 536 строк",
                    "缩略图仅支持不超过 2 MiB 和 65,536 行的文本",
                )
            });
        } else {
            self.m.minimap = !self.m.minimap;
            let visible = self.m.minimap && self.layout().minimap.w > 0.;
            self.m.notice = Some((
                if visible {
                    self.m.lang.t(
                        "Minimap on · F6 to focus, arrows to scroll, Esc to return",
                        "Миникарта включена · F6: фокус, стрелки: прокрутка, Esc: назад",
                        "已开启缩略图 · F6 聚焦，方向键滚动，Esc 返回",
                    )
                } else if self.m.minimap && self.m.minimap_eligible() {
                    self.m.lang.t(
                        "Minimap on · widen the editor to see it",
                        "Миникарта включена · расширьте редактор",
                        "已开启缩略图 · 加宽编辑器即可显示",
                    )
                } else {
                    self.m
                        .lang
                        .t("Minimap off", "Миникарта выключена", "已关闭缩略图")
                }
                .into(),
                false,
            ));
            // Old editor hit targets extend into a newly opened pane.
            self.frame = None;
        }
        self.sync_minimap(Instant::now());
        self.notify();
    }

    fn minimap_viewport(&self) -> Option<Viewport> {
        let l = self.layout();
        (l.minimap.w > 0.)
            .then(|| Viewport::new(l, self.m.zoom, self.m.visible_rows(), self.m.first_row))
    }

    pub(super) fn minimap_focused(&self) -> bool {
        self.interaction.focus == Some(Cmd::MinimapFocus)
            && self.m.overlay.is_none()
            && self.m.can(Cmd::MinimapFocus)
            && self.minimap_viewport().is_some_and(|v| v.max_top > 0)
    }

    pub(super) fn focus_minimap(&mut self) {
        self.interaction.focus = Some(Cmd::MinimapFocus);
        if !self.minimap_focused() {
            self.interaction.focus = None;
        }
    }

    pub(super) fn minimap_click(&mut self, p: (f32, f32)) -> bool {
        if self.m.overlay.is_some() || !self.layout().minimap.contains(p.0, p.1) {
            return false;
        }
        // Reserve the entire pane even if a modifier is held or no scroll is
        // possible. Never reinterpret its pixels as text/rectangle gestures.
        self.interaction.focus = None;
        self.interaction.pressed = None;
        self.drag = false;
        self.scroll_drag = false;
        self.block_drag = false;
        self.extra_drag = None;
        self.find_drag = false;
        if self.mods.is_empty() && !self.m.busy && self.m.preedit.is_empty() {
            if let Some(v) = self
                .minimap_viewport()
                .filter(|v| v.track.contains(p.0, p.1))
            {
                self.m.first_row = v.click(p.1);
            }
        }
        self.notify();
        true
    }

    pub(super) fn minimap_key(&mut self, e: &KeyEvent) -> bool {
        if self.m.overlay.is_some() {
            return false;
        }
        let primary = if cfg!(target_os = "macos") {
            ModifiersState::SUPER
        } else {
            ModifiersState::CONTROL
        };
        if self.mods == (primary | ModifiersState::SHIFT)
            && e.physical_key == PhysicalKey::Code(KeyCode::KeyM)
        {
            if !e.repeat && self.m.preedit.is_empty() {
                self.toggle_minimap();
            }
            return true;
        }
        if !self.minimap_focused() {
            return false;
        }
        let k = e.logical_key.as_ref();
        // Let normal focus traversal, the command palette and the tab switch
        // out of this scope; text, editing commands and IME do not leak through.
        if k == Key::Named(NamedKey::F6)
            || k == Key::Named(NamedKey::F1)
            || (self.mods.control_key() && k == Key::Named(NamedKey::Tab))
        {
            return false;
        }
        if k == Key::Named(NamedKey::Escape) {
            self.interaction.focus = None;
        } else if self.mods.is_empty() {
            if let Some(v) = self.minimap_viewport() {
                let top = self.m.first_row.min(v.max_top);
                let page = v.visible.saturating_sub(1).max(1);
                self.m.first_row = match k {
                    Key::Named(NamedKey::ArrowUp) => top.saturating_sub(1),
                    Key::Named(NamedKey::ArrowDown) => top.saturating_add(1).min(v.max_top),
                    Key::Named(NamedKey::PageUp) => top.saturating_sub(page),
                    Key::Named(NamedKey::PageDown) => top.saturating_add(page).min(v.max_top),
                    Key::Named(NamedKey::Home) => 0,
                    Key::Named(NamedKey::End) => v.max_top,
                    _ => self.m.first_row,
                };
            }
        }
        self.notify();
        true
    }
}
