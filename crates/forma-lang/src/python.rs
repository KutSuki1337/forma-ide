use crate::{active, Error, Indexer, Kind, MAX_DEPTH, MAX_TOKENS};
use rustpython_parser::{
    ast::{self, Expr, Stmt},
    lexer, parse_tokens,
    text_size::TextRange,
    Mode, Tok,
};
use std::{ops::Range, sync::atomic::AtomicBool};

pub(crate) mod local_definition;

fn bytes(r: TextRange) -> Range<usize> {
    usize::from(r.start())..usize::from(r.end())
}
fn diagnostic(out: &mut Indexer<'_>, message: &str, offset: usize) -> Result<(), Error> {
    let p = offset.min(out.source.len());
    let tail = out.source.get(p..).ok_or(Error::InvalidSpan)?;
    let end = p + tail.chars().next().map(char::len_utf8).unwrap_or(0);
    out.diagnose("PY-SYNTAX", message, p..end)
}

struct Header {
    start: usize,
    name: Range<usize>,
}

enum Parsed {
    Module {
        body: Vec<Stmt>,
        headers: Vec<Header>,
    },
    Syntax {
        message: String,
        offset: usize,
    },
}

fn parse(source: &str, cancel: &AtomicBool) -> Result<Parsed, Error> {
    let mut tokens = vec![];
    let mut headers = vec![];
    let mut pending = None;
    let (mut indents, mut brackets) = (0usize, 0usize);
    let mut segment = 0usize;
    for (count, one) in lexer::lex(source, Mode::Module).enumerate() {
        if count >= MAX_TOKENS {
            return Err(Error::Limit("слишком много токенов Python"));
        }
        if count.is_multiple_of(256) {
            active(cancel)?;
        }
        let (tok, range) = match one {
            Ok(v) => v,
            Err(e) => {
                tokens.push(Err(e));
                break;
            }
        };
        // A shared full lexer also exposes trivia for highlighting. Ignore it
        // here just as the grammar does, but charge it to the input budget.
        if matches!(tok, Tok::Comment(_) | Tok::NonLogicalNewline) {
            continue;
        }
        segment += 1;
        if segment > 384 {
            return Err(Error::Limit("слишком сложное выражение Python"));
        }
        if matches!(tok, Tok::Newline | Tok::Semi | Tok::Comma) {
            segment = 0;
        }
        if matches!(&tok,Tok::String{value,kind:rustpython_parser::StringKind::FString|rustpython_parser::StringKind::RawFString,..} if value.len()>8192)
        {
            return Err(Error::Limit("слишком сложный f-литерал Python"));
        }
        match &tok {
            Tok::Def | Tok::Class => pending = Some(usize::from(range.start())),
            Tok::Name { .. } => {
                if let Some(start) = pending.take() {
                    headers.push(Header {
                        start,
                        name: bytes(range),
                    });
                }
            }
            _ => pending = None,
        }
        match tok {
            Tok::Indent => indents += 1,
            Tok::Dedent => indents = indents.saturating_sub(1),
            Tok::Lpar | Tok::Lsqb | Tok::Lbrace => brackets += 1,
            Tok::Rpar | Tok::Rsqb | Tok::Rbrace => brackets = brackets.saturating_sub(1),
            _ => {}
        }
        if indents + brackets > MAX_DEPTH {
            return Err(Error::Limit("превышена глубина вложения Python"));
        }
        tokens.push(Ok((tok, range)));
    }
    active(cancel)?;
    match parse_tokens(tokens, Mode::Module, "<buffer>") {
        Ok(ast::Mod::Module(m)) => Ok(Parsed::Module {
            body: m.body,
            headers,
        }),
        Ok(_) => Err(Error::InvalidSpan),
        Err(e) => Ok(Parsed::Syntax {
            message: e.error.to_string(),
            offset: usize::from(e.offset),
        }),
    }
}

pub(super) fn analyze(out: &mut Indexer<'_>) -> Result<(), Error> {
    match parse(out.source, out.cancel)? {
        Parsed::Module { body, headers } => walk(out, &headers, "", Owner::Module, &body, 0),
        Parsed::Syntax { message, offset } => diagnostic(out, &message, offset),
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Owner {
    Module,
    Class,
    Function,
}
fn declare(
    out: &mut Indexer<'_>,
    headers: &[Header],
    scope: &str,
    name: &str,
    k: Kind,
    r: TextRange,
) -> Result<String, Error> {
    let all = bytes(r);
    let at = headers.partition_point(|h| h.start < all.start);
    let h = headers
        .get(at)
        .filter(|h| h.name.end <= all.end)
        .ok_or(Error::InvalidSpan)?;
    out.add(scope, name, k, h.name.clone(), all)
}
fn variable(
    out: &mut Indexer<'_>,
    scope: &str,
    kind: Kind,
    target: &Expr,
    r: TextRange,
) -> Result<(), Error> {
    if let Expr::Name(n) = target {
        out.add(scope, n.id.as_str(), kind, bytes(n.range), bytes(r))?;
    }
    Ok(())
}
fn walk(
    out: &mut Indexer<'_>,
    headers: &[Header],
    scope: &str,
    owner: Owner,
    suite: &[Stmt],
    depth: usize,
) -> Result<(), Error> {
    if depth > MAX_DEPTH {
        return Err(Error::Limit("превышена глубина вложения Python"));
    }
    for s in suite {
        active(out.cancel)?;
        let variable_kind = if owner == Owner::Class {
            Kind::Field
        } else {
            Kind::Variable
        };
        macro_rules! same {
            ($suite:expr) => {
                walk(out, headers, scope, owner, $suite, depth + 1)?
            };
        }
        macro_rules! loop_body {
            ($v:expr) => {{
                same!(&$v.body);
                same!(&$v.orelse);
            }};
        }
        macro_rules! except_body {
            ($v:expr) => {{
                same!(&$v.body);
                for h in &$v.handlers {
                    let ast::ExceptHandler::ExceptHandler(handler) = h;
                    same!(&handler.body);
                }
                same!(&$v.orelse);
                same!(&$v.finalbody);
            }};
        }
        match s {
            Stmt::ClassDef(v) => {
                let nested = declare(out, headers, scope, v.name.as_str(), Kind::Class, v.range)?;
                walk(out, headers, &nested, Owner::Class, &v.body, depth + 1)?;
            }
            Stmt::FunctionDef(v) => {
                let k = if owner == Owner::Class {
                    Kind::Method
                } else {
                    Kind::Function
                };
                let nested = declare(out, headers, scope, v.name.as_str(), k, v.range)?;
                walk(out, headers, &nested, Owner::Function, &v.body, depth + 1)?;
            }
            Stmt::AsyncFunctionDef(v) => {
                let k = if owner == Owner::Class {
                    Kind::AsyncMethod
                } else {
                    Kind::AsyncFunction
                };
                let nested = declare(out, headers, scope, v.name.as_str(), k, v.range)?;
                walk(out, headers, &nested, Owner::Function, &v.body, depth + 1)?;
            }
            Stmt::TypeAlias(v) => {
                variable(out, scope, Kind::Type, &v.name, v.range)?;
            }
            Stmt::Assign(v) if owner != Owner::Function => {
                for t in &v.targets {
                    variable(out, scope, variable_kind, t, v.range)?;
                }
            }
            Stmt::AnnAssign(v) if owner != Owner::Function => {
                variable(out, scope, variable_kind, &v.target, v.range)?;
            }
            Stmt::If(v) => loop_body!(v),
            Stmt::While(v) => loop_body!(v),
            Stmt::For(v) => loop_body!(v),
            Stmt::AsyncFor(v) => loop_body!(v),
            Stmt::With(v) => same!(&v.body),
            Stmt::AsyncWith(v) => same!(&v.body),
            Stmt::Try(v) => except_body!(v),
            Stmt::TryStar(v) => except_body!(v),
            Stmt::Match(v) => {
                for c in &v.cases {
                    same!(&c.body);
                }
            }
            _ => {}
        }
    }
    Ok(())
}
