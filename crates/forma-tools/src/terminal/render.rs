//! Boundary between untrusted VT output and display text. A transcript is not
//! a screen emulator: cursor moves, alternate screen and styling are ignored.
//! Never forward OSC/DCS, host clipboard mutations or executable escapes.

use vte::{Parser, Perform};

#[derive(Default)]
pub(super) struct Transcript {
    // vte built without std feature uses a fixed-size OSC buffer.
    parser: Parser<1024>,
}

impl Transcript {
    pub(super) fn feed(&mut self, bytes: &[u8]) -> String {
        let mut displayed = Text(String::with_capacity(bytes.len()));
        self.parser.advance(&mut displayed, bytes);
        displayed.0
    }
}

struct Text(String);

impl Perform for Text {
    fn print(&mut self, ch: char) {
        if !ch.is_control()
            && !matches!(ch, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        {
            self.0.push(ch);
        }
    }

    fn execute(&mut self, byte: u8) {
        match byte {
            b'\n' => self.0.push('\n'),
            b'\t' => self.0.push('\t'),
            // Omit carriage return (CRLF becomes LF, no host cursor moves),
            // bells, backspaces and all other control bytes.
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_osc_dcs_and_controls_are_inert_across_reads() {
        let mut view = Transcript::default();
        assert_eq!(view.feed(b"start \x1b[3"), "start ");
        assert_eq!(view.feed(b"1mred\x1b[0m\x1b]52;c;should-no"), "red");
        assert_eq!(view.feed(b"t-reach-host\x07\x1bPqBAD\x1b"), "");
        assert_eq!(view.feed(b"\\tail\x08!\r\n"), "tail!\n");
    }

    #[test]
    fn incrementally_decodes_unicode_and_strips_bidi_controls() {
        let input = "مرحبا λ😀中文\u{202e}!";
        let mut view = Transcript::default();
        let combined: String = input.as_bytes().iter().map(|b| view.feed(&[*b])).collect();
        assert_eq!(combined, "مرحبا λ😀中文!");
    }

    #[test]
    fn oversized_osc_is_bounded_and_not_emitted() {
        let mut view = Transcript::default();
        assert_eq!(view.feed(b"safe\x1b]52;c;"), "safe");
        let block = [b'X'; 4096];
        for _ in 0..64 {
            assert!(view.feed(&block).is_empty());
        }
        assert_eq!(view.feed(b"\x1b\\ok"), "ok");
    }
}
