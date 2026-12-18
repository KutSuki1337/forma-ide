//! Common lexical tokens. Values are not evaluated. All ranges refer to the
//! source spelling, including escapes, base prefixes and digit separators.
use super::{Dialect, Goal, Lex, Scanner, K};

struct Digits {
    count: usize,
    separated: bool,
    non_octal: bool,
}

impl Scanner<'_, '_> {
    pub(super) fn word(&mut self, start: usize, private: bool) -> Lex<()> {
        if private {
            self.cursor.skip(1)?;
        }
        let escaped_first = self.cursor.is("\\");
        let first = if escaped_first {
            self.identifier_escape(start)?
        } else if let Some(first) = self.cursor.eat()? {
            first
        } else {
            return Err(self.stop(start, "expected an identifier after #"));
        };
        if !self.id.first(first) {
            return Err(self.stop(start, "invalid ECMAScript identifier start"));
        }
        let mut escaped = escaped_first;
        while let Some(ch) = self.cursor.peek() {
            if ch == '\\' {
                escaped = true;
                let c = self.identifier_escape(start)?;
                if !self.id.more(c) {
                    return Err(self.stop(start, "invalid ECMAScript identifier escape"));
                }
            } else if self.id.more(ch) {
                self.cursor.eat()?;
            } else {
                break;
            }
        }
        let text = &self.cursor.s[start..self.cursor.at];
        let (kind, goal) = match self.goal {
            Goal::Property => (K::Identifier, Goal::Value),
            Goal::Jump => (K::Identifier, Goal::JumpLabel),
            Goal::For if text == "await" => (K::Keyword, Goal::ForAwait),
            _ if escaped || private => (K::Identifier, Goal::Value),
            _ => word(text, self.dialect),
        };
        self.goal = goal;
        self.token(start, kind)
    }

    fn identifier_escape(&mut self, start: usize) -> Lex<char> {
        const BAD: &str = "invalid or incomplete Unicode escape in ECMAScript identifier";
        if !self.cursor.is("\\u") {
            return Err(self.stop(start, BAD));
        }
        self.cursor.skip(2)?;
        let mut value = 0u32;
        if self.cursor.is("{") {
            self.cursor.skip(1)?;
            let digits = self.cursor.at;
            while let Some(d) = self.cursor.peek().and_then(|c| c.to_digit(16)) {
                value = value * 16 + d;
                self.cursor.skip(1)?;
                if value > 0x10ffff {
                    return Err(self.stop(start, BAD));
                }
            }
            if self.cursor.at == digits || !self.cursor.is("}") {
                return Err(self.stop(start, BAD));
            }
            self.cursor.skip(1)?;
        } else {
            for _ in 0..4 {
                let Some(d) = self.cursor.peek().and_then(|c| c.to_digit(16)) else {
                    return Err(self.stop(start, BAD));
                };
                value = value * 16 + d;
                self.cursor.skip(1)?;
            }
        }
        char::from_u32(value).ok_or_else(|| self.stop(start, BAD))
    }

    fn digits(&mut self, start: usize, base: u32, required: bool) -> Lex<Digits> {
        let mut found = Digits {
            count: 0,
            separated: false,
            non_octal: false,
        };
        while let Some(ch) = self.cursor.peek() {
            if ch.is_digit(base) {
                found.count += 1;
                found.non_octal |= matches!(ch, '8' | '9');
                self.cursor.skip(1)?;
            } else if ch == '_' {
                let next_is_digit = self.cursor.rest()[1..]
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_digit(base));
                if found.count == 0 || !next_is_digit {
                    return Err(self.stop(start, "numeric separator must be between digits"));
                }
                found.separated = true;
                self.cursor.skip(1)?;
            } else {
                break;
            }
        }
        if required && found.count == 0 {
            return Err(self.stop(start, "missing digits in ECMAScript number"));
        }
        Ok(found)
    }

    pub(super) fn number(&mut self, start: usize) -> Lex<()> {
        let prefix = self.cursor.rest().as_bytes().get(..2);
        let base = match prefix {
            Some(b"0x" | b"0X") => Some(16),
            Some(b"0o" | b"0O") => Some(8),
            Some(b"0b" | b"0B") => Some(2),
            _ => None,
        };
        let mut bigint = true;
        if let Some(base) = base {
            self.cursor.skip(2)?;
            self.digits(start, base, true)?;
        } else {
            let zero = self.cursor.is("0");
            let mut legacy_octal = false;
            if self.cursor.is(".") {
                self.cursor.skip(1)?;
                self.digits(start, 10, true)?;
                bigint = false;
            } else {
                let integer = self.digits(start, 10, true)?;
                if zero && integer.count > 1 {
                    // Color legacy leading-zero integers without claiming
                    // that the script's strictness or early errors are known.
                    if integer.separated {
                        return Err(self.stop(
                            start,
                            "numeric separators are not allowed after a leading zero",
                        ));
                    }
                    bigint = false;
                    legacy_octal = !integer.non_octal;
                }
                if self.cursor.is(".") && !legacy_octal {
                    self.cursor.skip(1)?;
                    self.digits(start, 10, false)?;
                    bigint = false;
                }
            }
            if matches!(self.cursor.peek(), Some('e' | 'E')) && !legacy_octal {
                self.cursor.skip(1)?;
                if matches!(self.cursor.peek(), Some('+' | '-')) {
                    self.cursor.skip(1)?;
                }
                self.digits(start, 10, true)?;
                bigint = false;
            }
        }
        if self.cursor.is("n") {
            if !bigint {
                return Err(self.stop(
                    start,
                    "BigInt requires an integer without an exponent or a leading zero",
                ));
            }
            self.cursor.skip(1)?;
        }
        if self
            .cursor
            .peek()
            .is_some_and(|ch| ch == '\\' || self.id.first(ch) || ch.is_ascii_digit())
        {
            return Err(self.stop(
                start,
                "invalid digit or identifier immediately after ECMAScript number",
            ));
        }
        self.token(start, K::Number)
    }
}

fn word(text: &str, dialect: Dialect) -> (K, Goal) {
    match text {
        "false" | "true" | "null" => (K::Literal, Goal::Value),
        "this" | "super" => (K::Keyword, Goal::Value),
        "if" | "while" | "switch" | "with" | "catch" => (K::Keyword, Goal::Control),
        "for" => (K::Keyword, Goal::For),
        "break" | "continue" => (K::Keyword, Goal::Jump),
        "case" | "default" | "delete" | "do" | "else" | "extends" | "in" | "instanceof" | "new"
        | "return" | "throw" | "typeof" | "void" => (K::Keyword, Goal::Operand),
        "await" | "yield" | "let" => (K::Keyword, Goal::Ambiguous),
        // These are keyword spellings for color, not a declaration that the
        // surrounding construct or contextual use is grammatically valid.
        "class" | "const" | "debugger" | "enum" | "export" | "finally" | "function" | "import"
        | "try" | "var" => (K::Keyword, Goal::Ambiguous),
        "async" => (K::Keyword, Goal::Value),
        "as" | "satisfies" if dialect == Dialect::TypeScript => (K::Keyword, Goal::Ambiguous),
        "abstract" | "accessor" | "any" | "asserts" | "bigint" | "boolean" | "declare"
        | "infer" | "implements" | "interface" | "is" | "keyof" | "module" | "namespace"
        | "never" | "number" | "object" | "override" | "private" | "protected" | "public"
        | "readonly" | "require" | "static" | "string" | "symbol" | "type" | "unique"
        | "unknown" | "using"
            if dialect == Dialect::TypeScript =>
        {
            (K::Keyword, Goal::Value)
        }
        // `of` can be a for-of separator or just an identifier; `yield` and
        // `await` can also need enclosing grammar/strictness. Do not decide a
        // slash by the spelling of an ambiguous contextual token alone.
        "of" => (K::Identifier, Goal::Ambiguous),
        _ => (K::Identifier, Goal::Value),
    }
}
