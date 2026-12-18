use super::{Builder, Error, FoldKind as K, Groups, MAX_DEPTH};
use rustpython_parser::{lexer, Mode, Tok};
use std::ops::Range;

struct Suite {
    colon: usize,
    indent: Range<usize>,
    last_comment: usize,
}
#[derive(Clone, Copy, Default)]
enum Head {
    #[default]
    Empty,
    Async,
    Suite,
    Other,
}
impl Head {
    fn push(&mut self, tok: &Tok) {
        *self = match *self {
            Self::Empty => match tok {
                Tok::Async => Self::Async,
                Tok::Class
                | Tok::Def
                | Tok::If
                | Tok::Elif
                | Tok::Else
                | Tok::Try
                | Tok::Except
                | Tok::Finally
                | Tok::For
                | Tok::While
                | Tok::With
                | Tok::Match
                | Tok::Case => Self::Suite,
                _ => Self::Other,
            },
            Self::Async => match tok {
                Tok::Def | Tok::For | Tok::With => Self::Suite,
                _ => Self::Other,
            },
            other => other,
        };
    }
}

pub(super) fn scan(out: &mut Builder<'_>) -> Result<(), Error> {
    let source = out.source;
    let mut groups = Groups::default();
    let mut suites: Vec<Suite> = Vec::new();
    let mut verified = 0usize;
    let mut last_code = 0usize;
    let mut head = Head::Empty;
    let mut last_colon = None;
    let mut pending = None;
    for item in lexer::lex(source, Mode::Module) {
        out.token()?;
        let (tok, r) = match item {
            Ok(v) => v,
            Err(e) => {
                let mut at = usize::from(e.location).min(source.len());
                while !source.is_char_boundary(at) {
                    at -= 1;
                }
                let end = at + source[at..].chars().next().map_or(0, char::len_utf8);
                out.issue(verified.min(at), at..end, "PY-FOLD-LEXICAL")?;
                return Ok(());
            }
        };
        let r = usize::from(r.start())..usize::from(r.end());
        if source.get(r.clone()).is_none() {
            if matches!(tok, Tok::EndOfFile | Tok::Newline | Tok::Dedent) {
                continue;
            }
            return Err(Error::InvalidSpan);
        }
        let start = r.start;
        let end = r.end;
        match &tok {
            Tok::Comment(_) => {
                if start != 0 || !source.starts_with("#!") {
                    out.line_comment(r, K::Comment)?;
                }
                let prefix = &source[out.prefix(start)];
                let inline = last_code != 0 && out.row(last_code - 1) == out.row(start);
                let body_prefix = prefix.rsplit('\x0c').next().unwrap_or(prefix);
                let standalone = body_prefix.bytes().all(|b| matches!(b, b' ' | b'\t'));
                for s in &mut suites {
                    if inline || (standalone && body_prefix.starts_with(&source[s.indent.clone()]))
                    {
                        s.last_comment = end;
                    }
                }
            }
            Tok::NonLogicalNewline | Tok::EndOfFile => {}
            Tok::Newline => {
                if matches!(head, Head::Suite) {
                    pending = last_colon;
                }
                head = Head::Empty;
                last_colon = None;
            }
            Tok::Indent => {
                let Some(colon) = pending.take() else {
                    out.issue(start, r, "PY-FOLD-UNEXPECTED-INDENT")?;
                    return Ok(());
                };
                if suites.len() + groups.len() >= MAX_DEPTH {
                    return Err(Error::Limit("превышена глубина вложения сворачивания"));
                }
                suites.push(Suite {
                    colon,
                    indent: r,
                    last_comment: 0,
                });
            }
            Tok::Dedent => {
                if let Some(colon) = pending {
                    out.issue(start, colon..colon + 1, "PY-FOLD-MISSING-SUITE")?;
                    return Ok(());
                }
                let s = suites.pop().ok_or(Error::InvalidSpan)?;
                out.add(s.colon..last_code.max(s.last_comment), K::Block)?;
            }
            _ => {
                if let Some(colon) = pending {
                    out.issue(start, colon..colon + 1, "PY-FOLD-MISSING-SUITE")?;
                    return Ok(());
                }
                head.push(&tok);
                last_colon = matches!(tok, Tok::Colon).then_some(start);
                match &tok {
                    Tok::Lpar | Tok::Lsqb | Tok::Lbrace => {
                        if suites.len() + groups.len() >= MAX_DEPTH {
                            return Err(Error::Limit("превышена глубина вложения сворачивания"));
                        }
                        let expected = match tok {
                            Tok::Lpar => b')',
                            Tok::Lsqb => b']',
                            _ => b'}',
                        };
                        groups.open(expected, start, K::Group)?;
                    }
                    Tok::Rpar | Tok::Rsqb | Tok::Rbrace => {
                        if !groups.close(source.as_bytes()[start], end, out)? {
                            out.issue(start, r, "PY-FOLD-DELIMITER")?;
                            return Ok(());
                        }
                    }
                    Tok::String { .. } => out.add(r, K::String)?,
                    _ => {}
                }
                last_code = end;
            }
        }
        verified = verified.max(end);
    }
    if let Some(colon) = pending {
        out.issue(source.len(), colon..colon + 1, "PY-FOLD-MISSING-SUITE")?;
    } else if let Some(open) = groups.last_opener() {
        out.issue(verified, open..open + 1, "PY-FOLD-UNCLOSED-DELIMITER")?;
    } else if let Some(s) = suites.last() {
        out.issue(verified, s.colon..s.colon + 1, "PY-FOLD-UNCLOSED-SUITE")?;
    }
    Ok(())
}
