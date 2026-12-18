//! Carbon design tokens. RGB bytes are display-encoded sRGB (not linear).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Ink(pub u8, pub u8, pub u8, pub u8);
impl Ink {
    pub const fn rgb(v: u32) -> Self {
        Self((v >> 16) as u8, (v >> 8) as u8, v as u8, 255)
    }
    pub const fn bytes(self) -> [u8; 4] {
        [self.0, self.1, self.2, self.3]
    }
}
macro_rules! palette { ($($key:ident = $value:expr),+ $(,)?) => { $(pub const $key: Ink = Ink::rgb($value);)+ }; }
palette! {
    BACK=0x191A1C, CHROME=0x1E1F22, TOOLBAR=0x222326, PANEL=0x202124,
    EDITOR=0x1B1C1E, STATUS=0x1C1D1F, RAISED=0x292A2E, MODAL=0x252629,
    BORDER=0x343539, EDGE=0x45464B, HOVER=0x2B2C30, PRESS=0x29282A,
    TEXT=0xE8E8EA, SECONDARY=0xB9BBC1, MUTED=0x989BA3, AMBER=0xF5B942,
    AMBER_HOVER=0xFFCA61, CODE=0xE6E6E6, CARET=0xFFD175, SELECTION=0x38475B,
    CURRENT=0x292A2D, GUIDE=0x35373C, LINENO=0x858991, KEYWORD=0xCBA6F7,
    TYPE=0x83C5E8, LITERAL=0xF5C568, STRING=0xEBCB8B, NUMBER=0xD8A7FF,
    COMMENT=0x8B939F, ERROR=0xFF8989, SUCCESS=0x82D596, RUST=0xF2A67B,
}
pub const HIGHLIGHT: Ink = Ink(245, 185, 66, 23);
pub const UI_SIZE: f32 = 13.;
pub const CODE_SIZE: f32 = 15.;
pub const LINE: f32 = 23.;
pub const TOP: f32 = 42.;
pub const TAB: f32 = 36.;
pub const STATUS_H: f32 = 25.;
pub const RAIL_W: f32 = 48.;
pub const TREE_ROW: f32 = 28.;
#[cfg(test)]
mod tests {
    use super::*;
    fn luminance(c: Ink) -> f32 {
        let f = |v: u8| {
            let s = v as f32 / 255.;
            if s <= 0.04045 {
                s / 12.92
            } else {
                ((s + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * f(c.0) + 0.7152 * f(c.1) + 0.0722 * f(c.2)
    }
    #[test]
    fn readable_text_contrast() {
        for (fg, bg) in [
            (TEXT, EDITOR),
            (SECONDARY, PANEL),
            (MUTED, TOOLBAR),
            (LINENO, EDITOR),
            (AMBER, CURRENT),
            (COMMENT, EDITOR),
        ] {
            assert!(
                (luminance(fg) + 0.05) / (luminance(bg) + 0.05) >= 4.5,
                "{fg:?} on {bg:?}"
            );
        }
    }
}
