//! C/C++ token spelling rules that do not require a grammar or symbol table.
use super::{Dialect, Error, Lex, Line, Probe, Scanner, K};
use regex_syntax::{
    hir::{Class, ClassUnicode, HirKind},
    Parser,
};
use std::sync::OnceLock;

pub(super) struct Identifiers {
    first: ClassUnicode,
    more: ClassUnicode,
}
impl Identifiers {
    pub(super) fn get() -> Result<&'static Self, Error> {
        static TABLES: OnceLock<Option<Identifiers>> = OnceLock::new();
        TABLES
            .get_or_init(|| {
                // Fixed Unicode 16 property lookups. Source text is never a
                // regex pattern. C/C++ XID is not ECMAScript's ID property.
                fn class(pattern: &str) -> Option<ClassUnicode> {
                    match Parser::new().parse(pattern).ok()?.into_kind() {
                        HirKind::Class(Class::Unicode(class)) => Some(class),
                        _ => None,
                    }
                }
                Some(Identifiers {
                    first: class(r"\p{XID_Start}")?,
                    more: class(r"\p{XID_Continue}")?,
                })
            })
            .as_ref()
            .ok_or(Error::WorkerUnavailable)
    }
    fn contains(ch: char, class: &ClassUnicode) -> bool {
        let ranges = class.ranges();
        let i = ranges.partition_point(|r| r.end() < ch);
        ranges.get(i).is_some_and(|r| r.start() <= ch)
    }
    pub(super) fn first(&self, ch: char) -> bool {
        if ch.is_ascii() {
            nondigit(ch)
        } else {
            Self::contains(ch, &self.first)
        }
    }
    fn more(&self, ch: char) -> bool {
        if ch.is_ascii() {
            nondigit(ch) || ch.is_ascii_digit()
        } else {
            Self::contains(ch, &self.more)
        }
    }
}

fn nondigit(ch: char) -> bool {
    ch == '_' || ch.is_ascii_alphabetic()
}

impl Scanner<'_, '_> {
    pub(super) fn word(&mut self, start: usize, line: Line) -> Lex<()> {
        self.identifier(start)?;
        let text = &self.view.text[start..self.at];
        let kind = if line == Line::Directive {
            match text {
                "include" | "include_next" => {
                    self.line = Line::Header;
                    K::Keyword
                }
                "embed" if self.dialect == Dialect::C => {
                    self.line = Line::Header;
                    K::Keyword
                }
                "embed" => {
                    self.line = Line::OpaqueDirective;
                    K::Identifier
                }
                "if" | "elif" => {
                    self.line = Line::Conditional;
                    K::Keyword
                }
                "pragma" => {
                    self.line = Line::OpaqueDirective;
                    K::Keyword
                }
                "define" | "undef" | "ifdef" | "ifndef" | "else" | "elifdef" | "elifndef"
                | "endif" | "error" | "warning" | "line" => K::Keyword,
                _ => K::Identifier,
            }
        } else {
            if line == Line::Conditional {
                if matches!(text, "__has_include" | "__has_include_next")
                    || (text == "__has_embed" && self.dialect == Dialect::C)
                {
                    self.probe = Probe::Paren;
                }
            } else if self.dialect == Dialect::Cpp {
                if line == Line::Start && text == "export" {
                    self.line = Line::Export;
                }
                if matches!(line, Line::Start | Line::Export) && text == "import" {
                    self.line = Line::Import;
                }
            }
            word_kind(text, self.dialect)
        };
        self.emit(start, kind)
    }

    fn identifier(&mut self, token_start: usize) -> Lex<()> {
        // Classify source spellings, not declarations, keywords manufactured
        // by macro expansion, or NFC equivalence of otherwise valid names.
        let first = if self.is("\\") {
            self.ucn(token_start)?
        } else {
            self.eat()?
                .ok_or_else(|| self.partial(token_start, "missing C-family identifier"))?
        };
        if !self.ids.first(first) {
            return Err(self.partial(token_start, "invalid C-family identifier start"));
        }
        while let Some(c) = self.peek() {
            if c == '\\' {
                let c = self.ucn(token_start)?;
                if !self.ids.more(c) {
                    return Err(
                        self.partial(token_start, "invalid escaped C-family identifier character")
                    );
                }
            } else if self.ids.more(c) {
                self.eat()?;
            } else {
                break;
            }
        }
        Ok(())
    }

    fn ucn(&mut self, token_start: usize) -> Lex<char> {
        const BAD: &str = "invalid, incomplete or unsupported universal character name";
        let n = if self.is("\\u") {
            4
        } else if self.is("\\U") {
            8
        } else {
            return Err(self.partial(token_start, BAD));
        };
        self.skip(2)?;
        let mut value = 0u32;
        if n == 4 && self.dialect == Dialect::Cpp && self.is("{") {
            self.skip(1)?;
            let digits = self.at;
            while let Some(d) = self.peek().and_then(|c| c.to_digit(16)) {
                self.skip(1)?;
                value = value * 16 + d;
                if value > 0x10ffff {
                    return Err(self.partial(token_start, BAD));
                }
            }
            if self.at == digits || !self.is("}") {
                return Err(self.partial(token_start, BAD));
            }
            self.skip(1)?;
        } else {
            for _ in 0..n {
                let Some(d) = self.peek().and_then(|c| c.to_digit(16)) else {
                    return Err(self.partial(token_start, BAD));
                };
                self.skip(1)?;
                value = value * 16 + d;
            }
        }
        if value < 0xa0 {
            return Err(self.partial(token_start, BAD));
        }
        char::from_u32(value).ok_or_else(|| self.partial(token_start, BAD))
    }

    pub(super) fn literal_suffix(&mut self, start: usize) -> Lex<()> {
        if self.dialect == Dialect::Cpp
            && self.peek().is_some_and(|c| c == '\\' || self.ids.first(c))
        {
            // User-defined suffix is part of the spelled token. This does
            // not look up a literal operator or distinguish cooked/raw UDLs.
            self.identifier(start)?;
        }
        Ok(())
    }

    pub(super) fn pp_number(&mut self, start: usize) -> Lex<()> {
        // Called only for a digit or dot followed by a digit. Maximal munch
        // at the pp-token level, not validation of a numeric value/suffix.
        self.eat()?;
        while let Some(ch) = self.peek() {
            let after = self.rest()[ch.len_utf8()..].chars().next();
            if (matches!(ch, 'e' | 'E' | 'p' | 'P') && matches!(after, Some('+' | '-')))
                || (ch == '\'' && after.is_some_and(|c| c.is_ascii_digit() || nondigit(c)))
            {
                self.skip(2)?;
            } else if ch == '\\' {
                let c = self.ucn(start)?;
                if !self.ids.more(c) {
                    return Err(
                        self.partial(start, "invalid escaped preprocessing-number continuation")
                    );
                }
            } else if ch == '.' || self.ids.more(ch) {
                self.eat()?;
            } else {
                break;
            }
        }
        self.emit(start, K::Number)
    }

    pub(super) fn punctuator(&mut self, start: usize, ch: char) -> Lex<()> {
        const LONG: &[&str] = &[
            "%:%:", "...", "<<=", ">>=", "##", "::", "->", "++", "--", "<<", ">>", "<=", ">=",
            "==", "!=", "&&", "||", "*=", "/=", "%=", "+=", "-=", "&=", "^=", "|=", "<:", ":>",
            "<%", "%>", "%:",
        ];
        if self.dialect == Dialect::Cpp {
            if let Some(op) = ["<=>", "->*", ".*"].into_iter().find(|op| self.is(op)) {
                self.skip(op.len())?;
                return self.emit(start, K::Operator);
            }
            // C++ maximal-munch digraph exception: e.g. vector<::name>.
            if self.is("<::") && !matches!(self.rest().as_bytes().get(3), Some(b':' | b'>')) {
                self.skip(1)?;
                return self.emit(start, K::Operator);
            }
        }
        if let Some(op) = LONG.iter().copied().find(|op| self.is(op)) {
            self.skip(op.len())?;
            let kind = if matches!(op, "<:" | ":>" | "<%" | "%>" | "...") {
                K::Punctuation
            } else {
                K::Operator
            };
            return self.emit(start, kind);
        }
        let kind = match ch {
            '[' | ']' | '{' | '}' | '(' | ')' | ';' | ',' | ':' | '.' => K::Punctuation,
            '+' | '-' | '*' | '/' | '%' | '&' | '|' | '^' | '~' | '!' | '=' | '<' | '>' | '?'
            | '#' => K::Operator,
            _ => {
                return Err(self.partial(
                    start,
                    "unrecognized or unsupported C-family preprocessing character",
                ))
            }
        };
        self.eat()?;
        self.emit(start, kind)
    }
}

fn word_kind(text: &str, dialect: Dialect) -> K {
    match text {
        "false" | "true" | "nullptr" => K::Literal,
        "alignas" | "alignof" | "auto" | "bool" | "break" | "case" | "char" | "const"
        | "constexpr" | "continue" | "default" | "do" | "double" | "else" | "enum" | "extern"
        | "float" | "for" | "goto" | "if" | "inline" | "int" | "long" | "register" | "return"
        | "short" | "signed" | "sizeof" | "static" | "static_assert" | "struct" | "switch"
        | "thread_local" | "typedef" | "union" | "unsigned" | "void" | "volatile" | "while" => {
            K::Keyword
        }
        "restrict" | "typeof" | "typeof_unqual" | "_Alignas" | "_Alignof" | "_Atomic"
        | "_BitInt" | "_Bool" | "_Complex" | "_Decimal32" | "_Decimal64" | "_Decimal128"
        | "_Generic" | "_Imaginary" | "_Noreturn" | "_Static_assert" | "_Thread_local"
            if dialect == Dialect::C =>
        {
            K::Keyword
        }
        "and" | "and_eq" | "bitand" | "bitor" | "compl" | "not" | "not_eq" | "or" | "or_eq"
        | "xor" | "xor_eq"
            if dialect == Dialect::Cpp =>
        {
            K::Operator
        }
        "asm" | "catch" | "char8_t" | "char16_t" | "char32_t" | "class" | "concept"
        | "const_cast" | "consteval" | "constinit" | "co_await" | "co_return" | "co_yield"
        | "decltype" | "delete" | "dynamic_cast" | "explicit" | "export" | "friend" | "mutable"
        | "namespace" | "new" | "noexcept" | "operator" | "private" | "protected" | "public"
        | "reinterpret_cast" | "requires" | "static_cast" | "template" | "this" | "throw"
        | "try" | "typeid" | "typename" | "using" | "virtual" | "wchar_t"
            if dialect == Dialect::Cpp =>
        {
            K::Keyword
        }
        // Contextual C++ names such as import/module/final/override stay
        // ordinary identifiers when lexical structure cannot decide them.
        _ => K::Identifier,
    }
}
