//! Terminal focus is a separate input scope, not an editor field or a shell
//! command interpreter. Escape and Ctrl+C/D/etc are sent to the child;
//! documented application shortcuts are handled before all PTY input.
use super::*;
use crate::terminal_panel::{self, Geometry, Plan};
use forma_tools::terminal::{Key as TermKey, TerminalSize};
use winit::keyboard::{KeyCode, PhysicalKey};

#[derive(Default)]
pub(super) struct Composition {
    current: Option<bool>, // Some(terminal) while an IME composition is active.
    cancelled: bool,
}
impl Composition {
    pub fn invalidate(&mut self) {
        self.cancelled |= self.current.take().is_some();
    }
    fn preedit(&mut self, terminal: bool, text: &str) {
        // Winit sends an empty preedit immediately before Commit. Keep the
        // previous receiver until Commit, Disabled, or a new nonempty text.
        if !text.is_empty() {
            self.current = Some(terminal);
            self.cancelled = false;
        }
    }
    fn commit(&mut self, terminal: bool) -> bool {
        let owner = self.current.take();
        !std::mem::take(&mut self.cancelled) && owner.is_none_or(|a| a == terminal)
    }
}
impl Shell {
    pub(super) fn terminal_focus(&mut self, capture: bool) {
        let capture = capture && self.terminal.open;
        if capture != self.terminal.capture {
            self.term_ime.invalidate();
            self.m.preedit.clear();
            self.terminal.preedit.clear();
            self.interaction.focus = None;
            self.terminal.capture = capture;
            self.drag = false;
            self.scroll_drag = false;
            self.block_drag = false;
            self.extra_drag = None;
            self.find_drag = false;
        }
    }
    pub(super) fn show_terminal(&mut self) {
        self.tasks.open = false;
        self.terminal.open = true;
        self.interaction.focus = None;
        self.interaction.pressed = None;
        self.frame = None;
    }
    pub(super) fn hide_terminal(&mut self) {
        self.terminal_focus(false);
        self.terminal.hide();
        self.interaction.focus = None;
        self.interaction.pressed = None;
        self.frame = None;
    }
    pub(super) fn term_field(&mut self, kind: Prompt, field: Field) {
        let Some(p) = terminal_panel::path(&field.value) else {
            self.m.err(self.m.lang.t(
                "Enter an absolute local path",
                "Введите абсолютный локальный путь",
                "请输入本地绝对路径",
            ));
            self.m.overlay = Some(Overlay::Prompt(kind, field));
            return;
        };
        self.m.notice = None;
        match kind {
            Prompt::TerminalProgram => {
                self.terminal.program = Some(p);
                self.prompt(Prompt::TerminalDirectory);
            }
            Prompt::TerminalDirectory => {
                if let Some(program) = self.terminal.program.take() {
                    self.terminal.review = Some(Plan { program, cwd: p });
                    self.m.overlay = Some(Overlay::TerminalReview);
                    self.interaction.focus = Some(Cmd::Cancel);
                }
            }
            _ => {}
        }
    }
    pub(super) fn terminal_start(&mut self) {
        if !matches!(self.m.overlay, Some(Overlay::TerminalReview)) {
            return;
        }
        if let Some(plan) = self.terminal.review.take() {
            let geometry = Geometry::new(self.layout().tasks);
            let scale = self.scale();
            let size = self.t.as_mut().map_or_else(TerminalSize::default, |t| {
                let a = t
                    .shape(
                        "0",
                        crate::text::Face::Code,
                        terminal_panel::FONT,
                        terminal_panel::ROW,
                        scale,
                    )
                    .width
                    / scale;
                geometry.device(a)
            });
            self.m.overlay = None;
            self.interaction.focus = None;
            let started = self.terminal.start(plan, size, Instant::now());
            self.terminal_focus(started);
            self.frame = None;
        }
    }
    pub(super) fn terminal_scroll(&mut self, delta: i64) {
        let rows = Geometry::new(self.layout().tasks).rows();
        self.terminal.scroll(
            rows,
            delta.saturating_mul(rows.saturating_sub(1).max(1) as i64),
        );
    }
    pub(super) fn in_terminal(&self) -> bool {
        self.terminal.open && self.terminal.capture && self.m.overlay.is_none()
    }
    pub(super) fn preedit(&mut self, s: String) {
        let terminal = self.in_terminal();
        self.term_ime.preedit(terminal, &s);
        self.clear_preedit();
        if terminal {
            if s.len() <= forma_tools::terminal::MAX_INPUT_BYTES && !s.chars().any(char::is_control)
            {
                self.terminal.preedit = s;
            }
        } else if !matches!(self.m.overlay, Some(Overlay::TerminalClosing)) {
            self.m.preedit = s;
        }
    }
    pub(super) fn clear_preedit(&mut self) {
        self.m.preedit.clear();
        self.terminal.preedit.clear();
    }
    pub(super) fn commit_ime(&mut self, s: &str) {
        let terminal = self.in_terminal();
        self.clear_preedit();
        if self.term_ime.commit(terminal) {
            if terminal {
                self.terminal.text(s);
            } else if !matches!(self.m.overlay, Some(Overlay::TerminalClosing)) {
                self.input(s);
                let l = self.layout();
                self.m.reveal(l);
            }
        }
    }
    pub(super) fn terminal_key(&mut self, e: &KeyEvent, el: &ActiveEventLoop) -> bool {
        if self.m.overlay.is_some() {
            return false;
        }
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
            && e.physical_key == PhysicalKey::Code(KeyCode::KeyJ)
        {
            if !e.repeat {
                self.command(Cmd::TerminalPanel, el);
            }
            return true;
        }
        if k == Key::Named(NamedKey::F9)
            && !mods
                .intersects(ModifiersState::CONTROL | ModifiersState::SUPER | ModifiersState::ALT)
        {
            if !e.repeat {
                if mods.shift_key() {
                    self.command(Cmd::TerminalStop, el);
                } else if self.terminal.busy() {
                    self.show_terminal();
                    self.terminal_focus(true);
                } else {
                    self.command(Cmd::TerminalPrepare, el);
                }
            }
            return true;
        }
        if !self.in_terminal() {
            return false;
        }
        if k == Key::Named(NamedKey::F6) {
            self.terminal_focus(false);
        } else if mods.control_key()
            && !mods.alt_key()
            && !mods.super_key()
            && k == Key::Named(NamedKey::Tab)
        {
            self.command(
                if mods.shift_key() {
                    Cmd::PreviousTab
                } else {
                    Cmd::NextTab
                },
                el,
            );
        } else if cfg!(target_os = "macos")
            && primary
            && !mods.alt_key()
            && !mods.shift_key()
            && matches!(k, Key::Character(c) if c.eq_ignore_ascii_case("q"))
        {
            self.command(Cmd::Close, el);
        } else if mods == ModifiersState::SHIFT
            && matches!(k, Key::Named(NamedKey::PageUp | NamedKey::PageDown))
        {
            self.terminal_scroll(if k == Key::Named(NamedKey::PageUp) {
                1
            } else {
                -1
            });
        } else if self.terminal.preedit.is_empty() {
            if let Some(key) = child_key(k, mods) {
                self.terminal.press(key);
            } else if !mods.super_key() && (!mods.control_key() || mods.alt_key()) {
                if let Some(s) = e
                    .text
                    .as_deref()
                    .filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
                {
                    self.terminal.text(s);
                }
            }
        }
        // Consume *every* key in this scope, even after child exit. A late
        // keypress must never fall through and type into the active document.
        true
    }
}

fn child_key(k: Key<&str>, mods: ModifiersState) -> Option<TermKey> {
    if mods == ModifiersState::CONTROL {
        let Key::Character(c) = k else { return None };
        return (c.len() == 1 && c.as_bytes()[0].is_ascii_alphabetic())
            .then(|| TermKey::Ctrl(c.as_bytes()[0] as char));
    }
    if mods.intersects(ModifiersState::CONTROL | ModifiersState::SUPER | ModifiersState::ALT) {
        return None;
    }
    let Key::Named(k) = k else { return None };
    Some(match k {
        NamedKey::Enter => TermKey::Enter,
        NamedKey::Tab if !mods.shift_key() => TermKey::Tab,
        NamedKey::Backspace => TermKey::Backspace,
        NamedKey::Escape => TermKey::Esc,
        NamedKey::ArrowUp => TermKey::Up,
        NamedKey::ArrowDown => TermKey::Down,
        NamedKey::ArrowLeft => TermKey::Left,
        NamedKey::ArrowRight => TermKey::Right,
        NamedKey::Home => TermKey::Home,
        NamedKey::End => TermKey::End,
        NamedKey::Delete => TermKey::Delete,
        NamedKey::Insert => TermKey::Insert,
        NamedKey::PageUp => TermKey::PageUp,
        NamedKey::PageDown => TermKey::PageDown,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn keyboard_modifiers_cannot_turn_editor_shortcuts_into_terminal_text() {
        assert_eq!(
            child_key(Key::Character("c"), ModifiersState::CONTROL),
            Some(TermKey::Ctrl('c'))
        );
        assert_eq!(
            child_key(Key::Character("d"), ModifiersState::CONTROL),
            Some(TermKey::Ctrl('d'))
        );
        assert_eq!(
            child_key(
                Key::Character("d"),
                ModifiersState::CONTROL | ModifiersState::SHIFT
            ),
            None
        );
        assert_eq!(child_key(Key::Character("v"), ModifiersState::SUPER), None);
        assert_eq!(
            child_key(Key::Named(NamedKey::Escape), ModifiersState::empty()),
            Some(TermKey::Esc)
        );
        assert_eq!(
            child_key(Key::Named(NamedKey::Backspace), ModifiersState::ALT),
            None
        );
    }
    #[test]
    fn terminal_composition_cannot_commit_into_the_editor_after_a_switch() {
        let mut c = Composition::default();
        c.preedit(true, "字");
        c.invalidate();
        c.preedit(false, "");
        assert!(!c.commit(false));
        c.preedit(false, "字");
        c.preedit(false, "");
        assert!(c.commit(false));
        c.preedit(false, "λ");
        assert!(!c.commit(true));
    }
}
