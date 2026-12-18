//! ECMAScript Unicode identifier properties and a checked monotone cursor.
use crate::{active, Error};
use regex_syntax::{
    hir::{Class, ClassUnicode, HirKind},
    Parser,
};
use std::sync::{atomic::AtomicBool, OnceLock};

pub(super) fn line(ch: char) -> bool {
    matches!(ch, '\n' | '\r' | '\u{2028}' | '\u{2029}')
}

pub(super) fn space(ch: char) -> bool {
    // ECMAScript WhiteSpace is not Rust/Unicode's is_whitespace: e.g. NEL
    // is not included, and embedded U+FEFF is WhiteSpace.
    matches!(
        ch,
        '\t' | '\u{b}' | '\u{c}' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200a}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}'
    )
}

pub(super) struct Id {
    first: ClassUnicode,
    more: ClassUnicode,
}
impl Id {
    pub(super) fn get() -> Result<&'static Self, Error> {
        static TABLES: OnceLock<Option<Id>> = OnceLock::new();
        TABLES
            .get_or_init(|| {
                // Fixed, trusted property strings only; user source is never
                // passed to a regex parser. The tables are pinned to Unicode 16.
                fn class(pattern: &str) -> Option<ClassUnicode> {
                    match Parser::new().parse(pattern).ok()?.into_kind() {
                        HirKind::Class(Class::Unicode(class)) => Some(class),
                        _ => None,
                    }
                }
                Some(Id {
                    first: class(r"\p{ID_Start}")?,
                    more: class(r"\p{ID_Continue}")?,
                })
            })
            .as_ref()
            .ok_or(Error::WorkerUnavailable)
    }
    fn contains(c: char, class: &ClassUnicode) -> bool {
        let ranges = class.ranges();
        let i = ranges.partition_point(|r| r.end() < c);
        ranges.get(i).is_some_and(|r| r.start() <= c)
    }
    pub(super) fn first(&self, c: char) -> bool {
        if c.is_ascii() {
            c.is_ascii_alphabetic() || matches!(c, '$' | '_')
        } else {
            Self::contains(c, &self.first)
        }
    }
    pub(super) fn more(&self, c: char) -> bool {
        if c.is_ascii() {
            c.is_ascii_alphanumeric() || matches!(c, '$' | '_')
        } else {
            matches!(c, '\u{200c}' | '\u{200d}') || Self::contains(c, &self.more)
        }
    }
}

pub(super) struct Cursor<'a> {
    pub(super) s: &'a str,
    pub(super) at: usize,
    cancel: &'a AtomicBool,
    check: usize,
}
impl<'a> Cursor<'a> {
    pub(super) fn new(s: &'a str, cancel: &'a AtomicBool) -> Self {
        Self {
            s,
            at: 0,
            cancel,
            check: 2048,
        }
    }
    pub(super) fn rest(&self) -> &'a str {
        &self.s[self.at..]
    }
    pub(super) fn peek(&self) -> Option<char> {
        self.rest().chars().next()
    }
    pub(super) fn is(&self, ascii: &str) -> bool {
        self.rest().starts_with(ascii)
    }
    pub(super) fn skip(&mut self, n: usize) -> Result<(), Error> {
        self.at += n;
        debug_assert!(self.s.is_char_boundary(self.at));
        if self.at >= self.check {
            active(self.cancel)?;
            self.check = self.at + 2048;
        }
        Ok(())
    }
    pub(super) fn eat(&mut self) -> Result<Option<char>, Error> {
        let ch = self.peek();
        if let Some(ch) = ch {
            self.skip(ch.len_utf8())?;
        }
        Ok(ch)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;

    #[test]
    fn cancel_at_interior_scalar_of_one_long_token() {
        let text = "猫".repeat(2048);
        let stop = AtomicBool::new(false);
        let mut cursor = Cursor::new(&text, &stop);
        for _ in 0..682 {
            assert_eq!(cursor.eat().unwrap(), Some('猫'));
        }
        assert_eq!(cursor.at, 2046);
        stop.store(true, Ordering::Relaxed);
        assert_eq!(cursor.eat(), Err(Error::Cancelled));
        assert!(cursor.at < text.len());
    }
}
