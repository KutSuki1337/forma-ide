//! Bounded C23/C++23 preprocessing-token color. This does not execute
//! preprocessing, open a header, expand a macro, or parse a translation unit.
//! All emitted positions are in the original normalized editor UTF-8 bytes.
use super::{Error, LexKind as K, Output};
use crate::active;
use std::ops::Range;
mod splice;
mod tokens;
use splice::{horizontal, Spliced, CHECK_BYTES};
use tokens::Identifiers;

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum Dialect {
    C,
    Cpp,
}
impl Dialect {
    fn code(self) -> &'static str {
        match self {
            Self::C => "C-LEX",
            Self::Cpp => "CPP-LEX",
        }
    }
}

const AMBIGUOUS_SPLICE: &str =
    "backslash with trailing whitespace is not a C23 splice; extension not inferred";

struct Partial {
    bound: usize,
    issue: Range<usize>,
    why: &'static str,
}
enum Halt {
    Fatal(Error),
    Partial(Partial),
}
impl From<Error> for Halt {
    fn from(error: Error) -> Self {
        Self::Fatal(error)
    }
}
type Lex<T> = Result<T, Halt>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Line {
    Start,
    Directive,
    Header,
    Conditional,
    OpaqueDirective,
    Export,
    Import,
    Body,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Probe {
    None,
    Paren,
    Header,
}

struct Scanner<'out, 's> {
    out: &'out mut Output<'s>,
    view: Spliced<'s>,
    dialect: Dialect,
    ids: &'static Identifiers,
    at: usize,
    check: usize,
    line: Line,
    probe: Probe,
}

pub(super) fn scan(out: &mut Output<'_>, dialect: Dialect) -> Result<(), Error> {
    let mut scanner = Scanner {
        view: Spliced::new(out.source, dialect, out.cancel)?,
        ids: Identifiers::get()?,
        out,
        dialect,
        at: 0,
        check: CHECK_BYTES,
        line: Line::Start,
        probe: Probe::None,
    };
    match scanner.run() {
        Ok(()) => Ok(()),
        Err(Halt::Fatal(error)) => Err(error),
        Err(Halt::Partial(p)) => {
            if !scanner.view.original.is_char_boundary(p.bound)
                || scanner
                    .out
                    .state
                    .spans
                    .last()
                    .is_some_and(|last| last.end as usize > p.bound)
            {
                return Err(Error::InvalidSpan);
            }
            scanner.out.state.complete = false;
            scanner.out.state.complete_until = p.bound as u32;
            scanner.out.issue(p.issue, dialect.code(), p.why)
        }
    }
}

impl Scanner<'_, '_> {
    fn rest(&self) -> &str {
        &self.view.text[self.at..]
    }
    fn peek(&self) -> Option<char> {
        self.rest().chars().next()
    }
    fn is(&self, prefix: &str) -> bool {
        self.rest().starts_with(prefix)
    }
    fn skip(&mut self, n: usize) -> Lex<()> {
        self.at += n;
        debug_assert!(self.view.text.is_char_boundary(self.at));
        if self.at >= self.check {
            active(self.out.cancel)?;
            self.check = self.at + CHECK_BYTES;
        }
        Ok(())
    }
    fn eat(&mut self) -> Lex<Option<char>> {
        let c = self.peek();
        if let Some(ch) = c {
            self.skip(ch.len_utf8())?;
        }
        Ok(c)
    }
    fn emit(&mut self, start: usize, kind: K) -> Lex<()> {
        if self.at == self.view.text.len()
            && self.view.uncertain.is_some()
            && !matches!(kind, K::Comment | K::DocComment)
        {
            // The extension might join this token across the barrier (e.g.
            // `co` and `nst`). Do not color an arbitrary half as a name.
            // An already recognized comment prefix stays comment either way.
            return Err(self.partial(start, AMBIGUOUS_SPLICE));
        }
        self.out.token()?;
        self.out.span(self.view.span(start..self.at), kind)?;
        Ok(())
    }
    fn partial(&self, start: usize, why: &'static str) -> Halt {
        let bound = self.view.byte(start);
        if let Some(range) = &self.view.uncertain {
            if self.at == self.view.text.len() {
                return Halt::Partial(Partial {
                    bound,
                    issue: range.clone(),
                    why: AMBIGUOUS_SPLICE,
                });
            }
        }
        let to = if start < self.at {
            self.at
        } else {
            start + self.peek().map_or(0, char::len_utf8)
        };
        Halt::Partial(Partial {
            bound,
            issue: self.view.span(start..to),
            why,
        })
    }

    fn run(&mut self) -> Lex<()> {
        while let Some(ch) = self.peek() {
            let start = self.at;
            if ch == '\n' {
                self.skip(1)?;
                self.line = Line::Start;
                self.probe = Probe::None;
                continue;
            }
            if ch.is_ascii() && horizontal(ch as u8) {
                self.skip(1)?;
                continue;
            }
            if self.is("//") || self.is("/*") {
                self.comment(start)?;
                continue;
            }
            if self.line == Line::Start
                && (self.is("#") && !self.is("##") || self.is("%:") && !self.is("%:%:"))
            {
                self.skip(if ch == '#' { 1 } else { 2 })?;
                self.emit(start, K::Operator)?;
                self.line = Line::Directive;
                continue;
            }
            let line = self.line;
            let probe = std::mem::replace(&mut self.probe, Probe::None);
            let header_start = matches!(ch, '<' | '"');
            if header_start && matches!(line, Line::Import | Line::OpaqueDirective) {
                return Err(self.partial(
                    start,
                    "header-unit or an unsupported directive header requires parser context",
                ));
            }
            // A real newline ends these contexts. Other tokens keep a
            // conditional/pragma context but satisfy one-token expectations.
            self.line = if matches!(line, Line::Conditional | Line::OpaqueDirective) {
                line
            } else {
                Line::Body
            };
            if header_start && (line == Line::Header || probe == Probe::Header) {
                self.header(start, ch)?;
            } else if let Some((opening, raw, quote)) = self.literal_opening() {
                if raw {
                    self.raw(start, opening)?;
                } else {
                    self.quoted(start, opening, quote)?;
                }
            } else if ch.is_ascii_digit()
                || (ch == '.'
                    && self
                        .rest()
                        .as_bytes()
                        .get(1)
                        .is_some_and(u8::is_ascii_digit))
            {
                self.pp_number(start)?;
            } else if self.ids.first(ch) || ch == '\\' {
                self.word(start, line)?;
            } else {
                self.punctuator(start, ch)?;
                if probe == Probe::Paren && ch == '(' {
                    self.probe = Probe::Header;
                }
            }
        }
        if let Some(issue) = &self.view.uncertain {
            return Err(Halt::Partial(Partial {
                bound: issue.start,
                issue: issue.clone(),
                why: AMBIGUOUS_SPLICE,
            }));
        }
        Ok(())
    }

    fn comment(&mut self, start: usize) -> Lex<()> {
        let line = self.is("//");
        let doc = self.is("///")
            || self.is("//!")
            || self.is("/*!")
            || (self.is("/**") && !self.is("/**/"));
        let kind = if doc { K::DocComment } else { K::Comment };
        self.skip(2)?;
        if line {
            while self.peek().is_some_and(|c| c != '\n') {
                self.eat()?;
            }
            return self.emit(start, kind);
        }
        // In directive tracking a whole block comment is one whitespace
        // item, even if its displayed span occupies multiple physical rows.
        while self.peek().is_some() {
            if self.is("*/") {
                self.skip(2)?;
                return self.emit(start, kind);
            }
            self.eat()?;
        }
        Err(self.partial(start, "unterminated C-family block comment"))
    }

    fn header(&mut self, start: usize, open: char) -> Lex<()> {
        let close = if open == '<' { '>' } else { '"' };
        self.skip(1)?;
        let body = self.at;
        while let Some(c) = self.peek() {
            if c == '\n' {
                break;
            }
            if c == close {
                if self.at == body {
                    return Err(self.partial(start, "empty C-family header name"));
                }
                self.skip(1)?;
                return self.emit(start, K::String);
            }
            // Header names are their own token, not interpreted as quoted
            // escapes or comments (and never used as file paths here).
            self.eat()?;
        }
        Err(self.partial(start, "unterminated C-family header name"))
    }

    fn literal_opening(&self) -> Option<(usize, bool, char)> {
        // Opening length includes the quote. Prefixes use the already
        // spliced spelling; only contents between raw quotes are reverted.
        if self.dialect == Dialect::Cpp {
            for raw in ["u8R\"", "uR\"", "UR\"", "LR\"", "R\""] {
                if self.is(raw) {
                    return Some((raw.len(), true, '"'));
                }
            }
        }
        for prefix in ["u8", "u", "U", "L", ""] {
            if let Some(quote @ (b'"' | b'\'')) = self
                .rest()
                .strip_prefix(prefix)
                .and_then(|s| s.as_bytes().first().copied())
            {
                return Some((prefix.len() + 1, false, char::from(quote)));
            }
        }
        None
    }

    fn quoted(&mut self, start: usize, opening: usize, quote: char) -> Lex<()> {
        self.skip(opening)?;
        let body = self.at;
        while let Some(c) = self.peek() {
            if c == '\n' {
                break;
            }
            if c == quote {
                if quote == '\'' && self.at == body {
                    return Err(self.partial(start, "empty C-family character literal"));
                }
                self.skip(1)?;
                self.literal_suffix(start)?;
                return self.emit(
                    start,
                    if quote == '\'' {
                        K::Character
                    } else {
                        K::String
                    },
                );
            }
            self.eat()?;
            if c == '\\' {
                // No value evaluation. An actual LF was either legally
                // spliced already or ends an unterminated quoted token.
                if self.peek() == Some('\n') {
                    break;
                }
                self.eat()?;
            }
        }
        Err(self.partial(start, "unterminated C-family quoted literal"))
    }

    fn raw(&mut self, start: usize, opening: usize) -> Lex<()> {
        let quote = self.view.byte(start + opening - 1);
        let bytes = self.view.original.as_bytes();
        let d_start = quote + 1;
        let mut d_end = d_start;
        // C++23 basic character set, minus the forbidden d-chars. In
        // particular the C++26 additions @, $ and grave are not d-chars here.
        while let Some(&b) = bytes.get(d_end) {
            if b == b'(' {
                break;
            }
            if !matches!(b, b'!'..=b'~')
                || matches!(b, b')' | b'\\' | b'@' | b'$' | b'`')
                || d_end - d_start == 16
            {
                return Err(self.partial(start, "invalid C++ raw string delimiter"));
            }
            d_end += 1;
        }
        if bytes.get(d_end) != Some(&b'(') {
            return Err(self.partial(start, "incomplete C++ raw string opener"));
        }
        let delimiter = &bytes[d_start..d_end];
        let mut end = None;
        // Find the actual final quote in the original bytes. Splicing the
        // body could manufacture a false )delimiter\" from two raw lines.
        for (i, &b) in bytes.iter().enumerate().skip(d_end + 1) {
            if i.is_multiple_of(CHECK_BYTES) {
                active(self.out.cancel)?;
            }
            if b == b')'
                && bytes[i + 1..]
                    .strip_prefix(delimiter)
                    .is_some_and(|tail| tail.starts_with(b"\""))
            {
                end = Some(i + delimiter.len() + 2);
                break;
            }
        }
        let Some(end) = end else {
            return Err(Halt::Partial(Partial {
                bound: self.view.byte(start),
                issue: self.view.byte(start)..self.view.original.len(),
                why: "unterminated C++ raw string",
            }));
        };
        self.skip(self.view.resume_at(end) - self.at)?;
        self.literal_suffix(start)?;
        self.emit(start, K::String)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        highlight::{Highlight, HIGHLIGHT_SCHEMA_VERSION},
        Language,
    };
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn cancel_during_one_long_raw_literal() {
        let text = format!("R\"tag({})tag\"", ")not-the-delimiter ".repeat(8192));
        let cancel = AtomicBool::new(false);
        let view = Spliced::new(&text, Dialect::Cpp, &cancel).unwrap();
        let mut out = Output {
            source: &text,
            cancel: &cancel,
            scanned: 0,
            state: Highlight {
                schema_version: HIGHLIGHT_SCHEMA_VERSION,
                language: Language::Cpp,
                coordinate_system: "normalized-utf8-bytes;half-open",
                source_bytes: text.len() as u32,
                complete: true,
                complete_until: 0,
                spans: vec![],
                diagnostics: vec![],
            },
        };
        let mut scanner = Scanner {
            out: &mut out,
            view,
            ids: Identifiers::get().unwrap(),
            dialect: Dialect::Cpp,
            at: 0,
            check: CHECK_BYTES,
            line: Line::Start,
            probe: Probe::None,
        };
        cancel.store(true, Ordering::Relaxed);
        assert!(matches!(
            scanner.raw(0, 2),
            Err(Halt::Fatal(Error::Cancelled))
        ));
        assert!(out.state.spans.is_empty());
    }
}
