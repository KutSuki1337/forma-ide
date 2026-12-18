//! A bounded lexical colorizer for ordinary ECMAScript and TypeScript text.
//! No AST, semantic roles, parser recovery, JSX, or evaluation. Where a
//! different grammar goal could change literal boundaries, keep only the
//! verified prefix instead of coloring ambiguous text as if it were code.
use super::{Error, LexKind as K, Output};
use crate::MAX_DEPTH;
use std::ops::Range;
mod chars;
mod tokens;
use chars::{line, space, Cursor, Id};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Dialect {
    JavaScript,
    TypeScript,
}
impl Dialect {
    fn code(self) -> &'static str {
        match self {
            Self::JavaScript => "JS-LEX",
            Self::TypeScript => "TS-LEX",
        }
    }
}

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Goal {
    Operand,
    Value,
    Ambiguous,
    Property,
    Control,
    For,
    ForAwait,
    Jump,
    JumpLabel,
}
#[derive(Clone, Copy)]
enum Frame {
    Paren { control: bool },
    Square,
    Brace,
    Interpolation { open: usize },
}

struct Scanner<'out, 's> {
    out: &'out mut Output<'s>,
    cursor: Cursor<'s>,
    dialect: Dialect,
    id: &'static Id,
    frames: Vec<Frame>,
    goal: Goal,
    fresh_line: bool,
    // Initialized just after a template's opening backtick or the `}` of a
    // substitution. None means ordinary code, possibly within ${...}.
    template: Option<usize>,
}

pub(super) fn scan(out: &mut Output<'_>, dialect: Dialect) -> Result<(), Error> {
    let cursor = Cursor::new(out.source, out.cancel);
    let mut s = Scanner {
        out,
        cursor,
        dialect,
        id: Id::get()?,
        frames: Vec::new(),
        goal: Goal::Operand,
        fresh_line: true,
        template: None,
    };
    match s.run() {
        Ok(()) => Ok(()),
        Err(Halt::Fatal(e)) => Err(e),
        Err(Halt::Partial(p)) => {
            if !s.cursor.s.is_char_boundary(p.bound)
                || s.out
                    .state
                    .spans
                    .last()
                    .is_some_and(|last| last.end as usize > p.bound)
            {
                return Err(Error::InvalidSpan);
            }
            s.out.state.complete = false;
            s.out.state.complete_until = p.bound as u32;
            s.out.issue(p.issue, dialect.code(), p.why)
        }
    }
}

impl Scanner<'_, '_> {
    fn stop(&self, start: usize, why: &'static str) -> Halt {
        let end = if self.cursor.at > start {
            self.cursor.at
        } else {
            start + self.cursor.peek().map_or(0, char::len_utf8)
        };
        Halt::Partial(Partial {
            bound: start,
            issue: start..end,
            why,
        })
    }

    fn token(&mut self, start: usize, kind: K) -> Lex<()> {
        self.out.token()?;
        self.out.span(start..self.cursor.at, kind)?;
        Ok(())
    }
    fn push(&mut self, frame: Frame) -> Lex<()> {
        if self.frames.len() == MAX_DEPTH {
            return Err(
                Error::Limit("превышена глубина вложения JavaScript/TypeScript подсветки").into(),
            );
        }
        self.frames.push(frame);
        Ok(())
    }

    fn run(&mut self) -> Lex<()> {
        while self.template.is_some() || self.cursor.peek().is_some() {
            if let Some(start) = self.template.take() {
                self.read_template(start)?;
                continue;
            }
            let start = self.cursor.at;
            let Some(ch) = self.cursor.peek() else {
                break;
            };
            if space(ch) || line(ch) {
                self.cursor.eat()?;
                self.fresh_line |= line(ch);
                continue;
            }
            if self.cursor.is("//") || (start == 0 && self.cursor.is("#!")) {
                self.line_comment(start)?;
                continue;
            }
            if self.cursor.is("/*") {
                self.block_comment(start)?;
                continue;
            }
            if self.cursor.is("<!--") || (self.fresh_line && self.cursor.is("-->")) {
                return Err(self.stop(start, "legacy HTML-like source requires a script parser"));
            }
            if self.fresh_line && matches!(self.goal, Goal::Jump | Goal::JumpLabel) {
                self.goal = Goal::Operand;
            }
            let after_line_break = self.fresh_line;
            self.fresh_line = false;
            if matches!(ch, '\'' | '"') {
                self.read_string(start, ch)?;
                self.goal = Goal::Value;
            } else if ch == '`' {
                self.cursor.skip(1)?;
                self.template = Some(start);
            } else if ch.is_ascii_digit()
                || (ch == '.'
                    && self
                        .cursor
                        .rest()
                        .as_bytes()
                        .get(1)
                        .is_some_and(u8::is_ascii_digit))
            {
                self.number(start)?;
                self.goal = Goal::Value;
            } else if self.id.first(ch) || matches!(ch, '\\' | '#') {
                self.word(start, ch == '#')?;
            } else {
                self.punctuator(start, ch, after_line_break)?;
            }
        }
        if let Some(open) = self.frames.iter().find_map(|f| {
            if let Frame::Interpolation { open } = *f {
                Some(open)
            } else {
                None
            }
        }) {
            return Err(Halt::Partial(Partial {
                bound: self.cursor.at,
                issue: open..open + 2,
                why: "unterminated template substitution",
            }));
        }
        Ok(())
    }

    fn line_comment(&mut self, start: usize) -> Lex<()> {
        self.cursor.skip(2)?;
        while self.cursor.peek().is_some_and(|ch| !line(ch)) {
            self.cursor.eat()?;
        }
        self.token(start, K::Comment)
    }
    fn block_comment(&mut self, start: usize) -> Lex<()> {
        let is_doc = self.cursor.is("/**") && !self.cursor.is("/**/");
        self.cursor.skip(2)?;
        while let Some(ch) = self.cursor.peek() {
            if self.cursor.is("*/") {
                self.cursor.skip(2)?;
                return self.token(start, if is_doc { K::DocComment } else { K::Comment });
            }
            self.fresh_line |= line(ch);
            self.cursor.eat()?;
        }
        Err(self.stop(start, "unterminated ECMAScript block comment"))
    }

    fn read_string(&mut self, start: usize, quote: char) -> Lex<()> {
        self.cursor.skip(1)?;
        while let Some(ch) = self.cursor.eat()? {
            match ch {
                c if c == quote => return self.token(start, K::String),
                // Raw LS/PS are allowed in quoted strings (JSON superset).
                '\n' | '\r' => {
                    return Err(self.stop(start, "unterminated ECMAScript string before line break"))
                }
                '\\' => {
                    self.cursor.eat()?;
                }
                _ => {}
            }
        }
        Err(self.stop(start, "unterminated ECMAScript string"))
    }

    fn read_template(&mut self, start: usize) -> Lex<()> {
        while let Some(ch) = self.cursor.peek() {
            let at = self.cursor.at;
            if ch == '`' {
                self.cursor.skip(1)?;
                self.token(start, K::String)?;
                self.goal = Goal::Value;
                self.fresh_line = false;
                return Ok(());
            }
            if self.cursor.is("${") {
                if at > start {
                    self.token(start, K::String)?;
                }
                self.push(Frame::Interpolation { open: at })?;
                self.cursor.skip(2)?;
                self.token(at, K::Punctuation)?;
                self.goal = Goal::Operand;
                self.fresh_line = false;
                return Ok(());
            }
            self.cursor.eat()?;
            // Checking escape values is a parser's job; tagged template
            // literals may even legally contain invalid cooked escapes.
            if ch == '\\' {
                self.cursor.eat()?;
            }
        }
        Err(self.stop(start, "unterminated ECMAScript template string"))
    }

    fn slash(&mut self, start: usize) -> Lex<()> {
        match self.goal {
            Goal::Value => {
                self.cursor.skip(if self.cursor.is("/=") { 2 } else { 1 })?;
                self.token(start, K::Operator)?;
                self.goal = Goal::Operand;
                Ok(())
            }
            Goal::Operand => {
                self.regexp(start)?;
                self.goal = Goal::Value;
                Ok(())
            }
            _ => Err(self.stop(start, "ambiguous slash: cannot choose division or a regular-expression literal without a parser")),
        }
    }
    fn regexp(&mut self, start: usize) -> Lex<()> {
        self.cursor.skip(1)?;
        let mut class = false;
        while let Some(ch) = self.cursor.eat()? {
            match ch {
                c if line(c) => break,
                '\\' => match self.cursor.eat()? {
                    Some(c) if !line(c) => {}
                    _ => break,
                },
                '[' if !class => class = true,
                ']' if class => class = false,
                '/' if !class => {
                    while self.cursor.peek().is_some_and(|ch| self.id.more(ch)) {
                        self.cursor.eat()?;
                    }
                    if self.cursor.is("\\") {
                        return Err(
                            self.stop(start, "escaped regular-expression flags need a parser")
                        );
                    }
                    // A regexp is a literal at this lexical goal, not a string
                    // value or compiled pattern. Reuse the wire literal color.
                    return self.token(start, K::Literal);
                }
                _ => {}
            }
        }
        Err(self.stop(start, "unterminated ECMAScript regular-expression literal"))
    }

    fn punctuator(&mut self, start: usize, ch: char, after_line_break: bool) -> Lex<()> {
        if ch == '/' {
            return self.slash(start);
        }
        let prev = self.goal;
        if ch == '<' && prev != Goal::Value && !self.cursor.is("<<") && !self.cursor.is("<=") {
            return Err(self.stop(
                start,
                if self.dialect == Dialect::TypeScript {
                    "JSX/TSX or angle-bracket expression needs a parser"
                } else {
                    "JSX is not supported by this lexical highlighter"
                },
            ));
        }
        // Longest-match operators. The `?.` token excludes a decimal digit
        // right after its dot, so `a?.3:0` stays a conditional plus number.
        const OPS: &[&str] = &[
            ">>>=", "===", "!==", "**=", "<<=", ">>=", ">>>", "&&=", "||=", "??=", "==", "!=",
            "<=", ">=", "<<", ">>", "=>", "++", "--", "**", "&&", "||", "??", "+=", "-=", "*=",
            "%=", "&=", "|=", "^=", "?.",
        ];
        if let Some(op) = OPS.iter().copied().find(|op| {
            self.cursor.is(op)
                && (*op != "?."
                    || !self
                        .cursor
                        .rest()
                        .as_bytes()
                        .get(2)
                        .is_some_and(u8::is_ascii_digit))
        }) {
            self.cursor.skip(op.len())?;
            self.goal = match op {
                "?." => Goal::Property,
                "++" | "--" if prev == Goal::Value && !after_line_break => Goal::Value,
                "++" | "--" if prev != Goal::Operand => Goal::Ambiguous,
                ">>" | ">>>" if self.dialect == Dialect::TypeScript => Goal::Ambiguous,
                _ => Goal::Operand,
            };
            return self.token(start, K::Operator);
        }
        if self.cursor.is("...") {
            self.cursor.skip(3)?;
            self.goal = Goal::Operand;
            return self.token(start, K::Punctuation);
        }
        let kind = match ch {
            '(' => {
                self.push(Frame::Paren {
                    control: matches!(prev, Goal::Control | Goal::For | Goal::ForAwait),
                })?;
                self.goal = Goal::Operand;
                K::Punctuation
            }
            '[' => {
                self.push(Frame::Square)?;
                self.goal = Goal::Operand;
                K::Punctuation
            }
            '{' => {
                self.push(Frame::Brace)?;
                self.goal = Goal::Operand;
                K::Punctuation
            }
            ')' | ']' | '}' => {
                self.close(start, ch)?;
                K::Punctuation
            }
            '.' => {
                self.goal = Goal::Property;
                K::Punctuation
            }
            ';' | ',' | ':' | '@' => {
                self.goal = Goal::Operand;
                K::Punctuation
            }
            '>' if self.dialect == Dialect::TypeScript => {
                self.goal = Goal::Ambiguous;
                K::Operator
            }
            '!' if prev == Goal::Value && !after_line_break => {
                self.goal = if self.dialect == Dialect::TypeScript {
                    Goal::Value
                } else {
                    Goal::Ambiguous
                };
                K::Operator
            }
            '=' | '>' | '<' | '+' | '-' | '*' | '%' | '&' | '|' | '^' | '~' | '!' | '?' => {
                self.goal = Goal::Operand;
                K::Operator
            }
            _ => return Err(self.stop(start, "unrecognized ECMAScript lexical character")),
        };
        self.cursor.eat()?;
        self.token(start, kind)
    }

    fn close(&mut self, start: usize, ch: char) -> Lex<()> {
        self.goal = match (self.frames.last().copied(), ch) {
            (Some(Frame::Paren { control }), ')') => {
                if control {
                    Goal::Operand
                } else {
                    Goal::Value
                }
            }
            (Some(Frame::Square), ']') => Goal::Value,
            // Without a parser we do not know whether this ended a statement,
            // object literal, block, class, destructure, or arrow body.
            (Some(Frame::Brace), '}') => Goal::Ambiguous,
            (Some(Frame::Interpolation { .. }), '}') => {
                self.template = Some(start + 1);
                Goal::Ambiguous
            }
            (None, _) => return Err(self.stop(start, "unmatched ECMAScript closing delimiter")),
            _ => return Err(self.stop(start, "mismatched ECMAScript closing delimiter")),
        };
        self.frames.pop();
        Ok(())
    }
}
