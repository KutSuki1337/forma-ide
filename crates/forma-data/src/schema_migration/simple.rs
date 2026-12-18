//! Narrow recognizer for a safe declarative subset. Failure never falls back to
//! source SQL. Comparison still uses real PRAGMA metadata and opaque hashes.
use super::snapshot::{safe_name, Column};

#[derive(PartialEq, Eq)]
enum Token {
    Word(String),
    Quoted(String),
    Mark(u8),
}
fn tokens(sql: &str) -> Option<Vec<Token>> {
    let b = sql.as_bytes();
    let mut i = 0;
    let mut out = Vec::new();
    while i < b.len() {
        if out.len() > 4096 {
            return None;
        }
        let c = b[i];
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b.get(i..i + 2) == Some(b"--") {
            i += 2;
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b.get(i..i + 2) == Some(b"/*") {
            i += 2;
            let end = b[i..].windows(2).position(|p| p == b"*/")?;
            i += end + 2;
            continue;
        }
        if matches!(c, b'(' | b')' | b',' | b';') {
            out.push(Token::Mark(c));
            i += 1;
            continue;
        }
        if matches!(c, b'"' | b'`' | b'[') {
            let tail = if c == b'[' { b']' } else { c };
            let mut bytes = Vec::new();
            i += 1;
            loop {
                let v = *b.get(i)?;
                i += 1;
                if v == tail {
                    if c != b'[' && b.get(i) == Some(&tail) {
                        i += 1;
                        bytes.push(v);
                    } else {
                        break;
                    }
                } else {
                    bytes.push(v);
                }
            }
            out.push(Token::Quoted(String::from_utf8(bytes).ok()?));
            continue;
        }
        let j = i;
        while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_' || b[i] >= 128) {
            i += 1;
        }
        if i == j {
            return None;
        }
        out.push(Token::Word(sql[j..i].into()));
    }
    Some(out)
}
fn word(token: Option<&Token>, expected: &str) -> bool {
    matches!(token,Some(Token::Word(w)) if w.eq_ignore_ascii_case(expected))
}
fn identifier(token: Option<&Token>, expected: &str) -> bool {
    matches!(token,Some(Token::Word(w)|Token::Quoted(w)) if w==expected)
}
fn mark(token: Option<&Token>, expected: u8) -> bool {
    matches!(token,Some(Token::Mark(m)) if *m==expected)
}

pub(super) fn matches_table(sql: &str, name: &str, strict: bool, cols: &[Column]) -> bool {
    if !safe_name(name) || cols.is_empty() {
        return false;
    }
    let Some(t) = tokens(sql) else {
        return false;
    };
    let mut t = t.iter().peekable();
    if !word(t.next(), "CREATE")
        || !word(t.next(), "TABLE")
        || !identifier(t.next(), name)
        || !mark(t.next(), b'(')
    {
        return false;
    }
    for (i, c) in cols.iter().enumerate() {
        let Some(dtype) = c.simple_type() else {
            return false;
        };
        if c.kind != 0
            || c.default.is_some()
            || c.pk < 0
            || c.pk > 1
            || (c.pk == 1 && dtype != "INTEGER")
            || !safe_name(&c.name)
            || !identifier(t.next(), &c.name)
            || !word(t.next(), dtype)
        {
            return false;
        }
        let (mut pk, mut not_null) = (false, false);
        loop {
            if word(t.peek().copied(), "PRIMARY") && !pk {
                t.next();
                if !word(t.next(), "KEY") {
                    return false;
                }
                pk = true;
            } else if word(t.peek().copied(), "NOT") && !not_null {
                t.next();
                if !word(t.next(), "NULL") {
                    return false;
                }
                not_null = true;
            } else {
                break;
            }
        }
        // STRICT tables imply NOT NULL on primary keys even if not written.
        if pk != (c.pk == 1) || ((not_null || (strict && pk)) != c.required) {
            return false;
        }
        if !mark(t.next(), if i + 1 == cols.len() { b')' } else { b',' }) {
            return false;
        }
    }
    if strict && !word(t.next(), "STRICT") {
        return false;
    }
    if mark(t.peek().copied(), b';') {
        t.next();
    }
    t.next().is_none()
}
