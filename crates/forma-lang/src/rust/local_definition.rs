//! An explicitly requested source-local Rust binding, not Rust name/type resolution.
use super::parse_tokens;
use crate::{
    active, check_analysis_source, parse_on_bounded_stack, BindingKind, DefinitionError,
    DefinitionRange, DefinitionReply, DefinitionResult, Error, Language, NoDefinition,
};
use proc_macro2::{Span, TokenStream};
use ra_ap_rustc_lexer::{strip_shebang, tokenize, FrontmatterAllowed, TokenKind as Token};
use std::{collections::BTreeMap, sync::atomic::AtomicBool};
use syn::{BinOp, Expr, FnArg, Ident, Item, ItemFn, Pat, ReturnType, Stmt, Type, UnOp};

const MAX_LEX_TOKENS: usize = 16_384;
const MAX_GROUP_DEPTH: usize = 64;
const MAX_SEGMENT_TOKENS: usize = 384;
const MAX_VISITS: usize = 16_384;
const MAX_WALK_DEPTH: usize = 96;

fn missing(reason: NoDefinition) -> DefinitionResult {
    DefinitionResult::NotFound { reason }
}

/// Recognize an exact UTF-8 use of one explicit ASCII `mut` parameter or
/// initialized direct `let mut` in a simple top-level function. This does
/// not infer plain patterns, nested scopes, editions, or project semantics.
/// The source is not executed and must be a complete normalized snapshot.
pub fn rust_local_definition(
    source: &str,
    query_byte: u32,
    cancel: &AtomicBool,
) -> Result<DefinitionReply, DefinitionError> {
    active(cancel)?;
    check_analysis_source(source)?;
    if !source.is_char_boundary(query_byte as usize) {
        return Err(DefinitionError::InvalidOffset);
    }
    Ok(parse_on_bounded_stack(|| {
        let result = if strip_shebang(source).is_some() {
            missing(NoDefinition::UnsupportedScope)
        } else if let Some(reason) = lexical_preflight(source, cancel)? {
            missing(reason)
        } else if let Ok(tokens) = source.parse::<TokenStream>() {
            match parse_tokens(tokens, cancel)? {
                Ok(file) => resolve(source, query_byte, &file, cancel)?,
                Err(_) => missing(NoDefinition::ParseError),
            }
        } else {
            missing(NoDefinition::ParseError)
        };
        active(cancel)?;
        Ok(DefinitionReply {
            schema_version: 1,
            language: Language::Rust,
            coordinate_system: "normalized-utf8-bytes;half-open",
            source_bytes: source.len() as u32,
            query_byte,
            result,
        })
    })?)
}

fn lexical_preflight(source: &str, cancel: &AtomicBool) -> Result<Option<NoDefinition>, Error> {
    // Limit delimiters before proc_macro2 builds groups. Count flat chains
    // including nested delimiters; nested separators cannot reset this
    // counter. The full parser still has its own token preflight.
    #[derive(PartialEq, Eq)]
    enum ItemHead {
        Start,
        AfterPub,
        AfterFn,
    }
    let mut head = ItemHead::Start;
    let mut groups = [Token::Eof; MAX_GROUP_DEPTH];
    let (mut depth, mut segment, mut end) = (0usize, 0usize, 0usize);
    for (i, token) in tokenize(source, FrontmatterAllowed::No).enumerate() {
        if i >= MAX_LEX_TOKENS {
            return Err(Error::Limit("Rust local binding token budget exceeded"));
        }
        if i.is_multiple_of(128) {
            active(cancel)?;
        }
        let start = end;
        end += token.len as usize;
        let written = source.get(start..end).ok_or(Error::InvalidSpan)?;
        let closing = match token.kind {
            Token::Whitespace
            | Token::LineComment { .. }
            | Token::BlockComment {
                terminated: true, ..
            } => continue,
            Token::BlockComment {
                terminated: false, ..
            }
            | Token::InvalidIdent
            | Token::Unknown => {
                return Ok(Some(NoDefinition::ParseError));
            }
            Token::OpenParen => Some(Token::CloseParen),
            Token::OpenBracket => Some(Token::CloseBracket),
            Token::OpenBrace => Some(Token::CloseBrace),
            _ => None,
        };
        // Each top-level brace that resets our budget must belong to an
        // ordinary function body. Otherwise a flat item initializer made
        // of a long series of block expressions can defeat the segment cap.
        if depth == 0 {
            head = match head {
                ItemHead::Start if written == "pub" => ItemHead::AfterPub,
                ItemHead::Start | ItemHead::AfterPub if written == "fn" => ItemHead::AfterFn,
                ItemHead::Start | ItemHead::AfterPub => {
                    return Ok(Some(NoDefinition::UnsupportedScope));
                }
                ItemHead::AfterFn if matches!(token.kind, Token::Lt | Token::Eq | Token::Semi) => {
                    return Ok(Some(NoDefinition::UnsupportedScope));
                }
                ItemHead::AfterFn => ItemHead::AfterFn,
            };
        }
        segment += 1;
        if segment > MAX_SEGMENT_TOKENS {
            return Err(Error::Limit("Rust local binding statement budget exceeded"));
        }
        if let Some(closing) = closing {
            let Some(top) = groups.get_mut(depth) else {
                return Err(Error::Limit("Rust local binding delimiter budget exceeded"));
            };
            *top = closing;
            depth += 1;
        } else if matches!(
            token.kind,
            Token::CloseParen | Token::CloseBracket | Token::CloseBrace
        ) {
            if depth == 0 || groups[depth - 1] != token.kind {
                return Ok(Some(NoDefinition::ParseError));
            }
            depth -= 1;
        }
        // Only a whole top-level item or an immediate body statement can end
        // a segment. A chain of nested blocks still consumes one budget.
        if depth == 0 && token.kind == Token::CloseBrace {
            head = ItemHead::Start;
            segment = 0;
        } else if depth == 1 && groups[0] == Token::CloseBrace && token.kind == Token::Semi {
            segment = 0;
        }
    }
    if end != source.len() {
        return Err(Error::InvalidSpan);
    }
    active(cancel)?;
    Ok((depth != 0 || head != ItemHead::Start).then_some(NoDefinition::ParseError))
}

enum Stop {
    Unsupported,
    Failed(Error),
}
impl From<Error> for Stop {
    fn from(error: Error) -> Self {
        Self::Failed(error)
    }
}
type Check<T> = Result<T, Stop>;

fn span(source: &str, indexed: Span) -> Result<DefinitionRange, Error> {
    let bytes = indexed.byte_range();
    if bytes.is_empty() || source.get(bytes.clone()).is_none() {
        return Err(Error::InvalidSpan);
    }
    Ok(DefinitionRange {
        start: bytes.start as u32,
        end: bytes.end as u32,
    })
}

fn text(source: &str, r: DefinitionRange) -> &str {
    // Only ranges already verified by span() reach this helper.
    &source[r.start as usize..r.end as usize]
}

fn literal_span(source: &str, indexed: Span, expect: &str) -> Result<DefinitionRange, Error> {
    let range = span(source, indexed)?;
    if text(source, range) != expect {
        return Err(Error::InvalidSpan);
    }
    Ok(range)
}

#[derive(Clone, Copy)]
struct Name<'s> {
    text: &'s str,
    range: DefinitionRange,
}
fn ident<'s>(source: &'s str, node: &Ident) -> Check<Name<'s>> {
    let range = span(source, node.span())?;
    let spelling = text(source, range);
    let mut bytes = spelling.bytes();
    if !bytes
        .next()
        .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        || !bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
        || matches!(spelling, "_" | "self" | "Self" | "super" | "crate" | "gen")
    {
        return Err(Stop::Unsupported);
    }
    Ok(Name {
        text: spelling,
        range,
    })
}

fn resolve(
    source: &str,
    query: u32,
    file: &syn::File,
    cancel: &AtomicBool,
) -> Result<DefinitionResult, Error> {
    // Attributes/imports/items could affect resolution; do not infer them.
    for item in &file.items {
        active(cancel)?;
        if !matches!(item, Item::Fn(f) if f.attrs.is_empty()) {
            return Ok(missing(NoDefinition::UnsupportedScope));
        }
    }
    if !file.attrs.is_empty() {
        return Ok(missing(NoDefinition::UnsupportedScope));
    }
    for item in &file.items {
        active(cancel)?;
        let Item::Fn(fun) = item else { continue };
        let start = literal_span(source, fun.sig.fn_token.span, "fn")?;
        let open = literal_span(source, fun.block.brace_token.span.open(), "{")?;
        let close = literal_span(source, fun.block.brace_token.span.close(), "}")?;
        if start.end > open.start || open.end > close.start {
            return Err(Error::InvalidSpan);
        }
        if query < start.start || query >= close.end {
            continue;
        }
        if query < open.end || query >= close.start {
            return Ok(missing(NoDefinition::NotAReference));
        }
        let walk = Walk {
            source,
            cancel,
            query,
            visits: 0,
            body_start: open.end,
            scope: DefinitionRange {
                start: start.start,
                end: close.end,
            },
            bindings: BTreeMap::new(),
            reference: None,
        };
        return match walk.function(fun) {
            Ok(answer) => Ok(answer),
            Err(Stop::Unsupported) => Ok(missing(NoDefinition::UnsupportedScope)),
            Err(Stop::Failed(error)) => Err(error),
        };
    }
    Ok(missing(NoDefinition::NotAReference))
}

struct Binding {
    range: DefinitionRange,
    available: u32,
    kind: BindingKind,
    explicit: bool,
    repeated: bool,
}

struct Walk<'s> {
    source: &'s str,
    cancel: &'s AtomicBool,
    query: u32,
    visits: usize,
    body_start: u32,
    scope: DefinitionRange,
    bindings: BTreeMap<&'s str, Binding>,
    reference: Option<Name<'s>>,
}
impl<'s> Walk<'s> {
    fn step(&mut self, depth: usize) -> Check<()> {
        self.visits += 1;
        if self.visits > MAX_VISITS || depth > MAX_WALK_DEPTH {
            return Err(Error::Limit("Rust local binding AST budget exceeded").into());
        }
        if self.visits.is_multiple_of(128) {
            active(self.cancel)?;
        }
        Ok(())
    }

    fn simple_type(&self, ty: &Type) -> Check<()> {
        match ty {
            Type::Path(v) if v.qself.is_none() => {
                ident(self.source, v.path.get_ident().ok_or(Stop::Unsupported)?)?;
                Ok(())
            }
            Type::Tuple(v) if v.elems.is_empty() => Ok(()),
            _ => Err(Stop::Unsupported),
        }
    }

    fn binder(&mut self, pat: &Pat, available: u32, kind: BindingKind) -> Check<()> {
        self.step(0)?;
        let Pat::Ident(v) = pat else {
            return Err(Stop::Unsupported);
        };
        if !v.attrs.is_empty() || v.by_ref.is_some() || v.subpat.is_some() {
            return Err(Stop::Unsupported);
        }
        let name = ident(self.source, &v.ident)?;
        if name.range.start < self.scope.start || name.range.end > available {
            return Err(Error::InvalidSpan.into());
        }
        let explicit = if let Some(mark) = &v.mutability {
            let mark = literal_span(self.source, mark.span, "mut")?;
            let gap = self
                .source
                .get(mark.end as usize..name.range.start as usize)
                .ok_or(Error::InvalidSpan)?;
            // Admit the visibly explicit lowercase/underscore form only.
            // In particular, do not claim constructor-like uppercase names.
            if gap.is_empty()
                || !gap.bytes().all(|b| matches!(b, b' ' | b'\t' | b'\n'))
                || !matches!(name.text.as_bytes()[0], b'a'..=b'z' | b'_')
            {
                return Err(Stop::Unsupported);
            }
            true
        } else {
            // A plain pattern is not proof of a binding (it can denote a
            // constant). Track only its spelling as a possible competitor.
            false
        };
        self.bindings
            .entry(name.text)
            .and_modify(|old| old.repeated = true)
            .or_insert(Binding {
                range: name.range,
                available,
                kind,
                explicit,
                repeated: false,
            });
        Ok(())
    }

    fn function(mut self, fun: &ItemFn) -> Check<DefinitionResult> {
        let sig = &fun.sig;
        if sig.asyncness.is_some()
            || sig.abi.is_some()
            || sig.constness.is_some()
            || sig.unsafety.is_some()
            || sig.variadic.is_some()
            || !sig.generics.params.is_empty()
            || sig.generics.where_clause.is_some()
            || matches!(fun.vis, syn::Visibility::Restricted(_))
        {
            return Err(Stop::Unsupported);
        }
        ident(self.source, &sig.ident)?;
        if let ReturnType::Type(_, ty) = &sig.output {
            self.simple_type(ty)?;
        }
        for arg in &sig.inputs {
            let FnArg::Typed(a) = arg else {
                return Err(Stop::Unsupported);
            };
            if !a.attrs.is_empty() {
                return Err(Stop::Unsupported);
            }
            self.simple_type(&a.ty)?;
            self.binder(&a.pat, self.body_start, BindingKind::Parameter)?;
        }
        // Do not return an early match: later shadowing or unsupported syntax
        // in this function invalidates the narrow result.
        for statement in &fun.block.stmts {
            self.step(0)?;
            match statement {
                Stmt::Local(local) if local.attrs.is_empty() => {
                    let init = local.init.as_ref().ok_or(Stop::Unsupported)?;
                    if init.diverge.is_some() {
                        return Err(Stop::Unsupported);
                    }
                    self.expression(&init.expr, 0)?;
                    let pat = match &local.pat {
                        Pat::Type(t) if t.attrs.is_empty() => {
                            self.simple_type(&t.ty)?;
                            &*t.pat
                        }
                        pat => pat,
                    };
                    let semi = literal_span(self.source, local.semi_token.span, ";")?;
                    self.binder(pat, semi.end, BindingKind::Assignment)?;
                }
                Stmt::Expr(e, _) => self.expression(e, 0)?,
                _ => return Err(Stop::Unsupported),
            }
        }
        let Some(reference) = self.reference else {
            return Ok(missing(NoDefinition::NotAReference));
        };
        let Some(binding) = self.bindings.get(reference.text) else {
            return Ok(missing(NoDefinition::NoLocalBinding));
        };
        if binding.repeated {
            return Ok(missing(NoDefinition::AmbiguousBinding));
        }
        if !binding.explicit {
            return Ok(missing(NoDefinition::NoLocalBinding));
        }
        if binding.available > reference.range.start {
            return Ok(missing(NoDefinition::BeforeBinding));
        }
        Ok(DefinitionResult::Found {
            reference: reference.range,
            definition: binding.range,
            scope: self.scope,
            binding: binding.kind,
        })
    }

    fn expression(&mut self, expr: &Expr, depth: usize) -> Check<()> {
        self.step(depth)?;
        let next = depth + 1;
        match expr {
            Expr::Path(p) if p.attrs.is_empty() && p.qself.is_none() => {
                let name = ident(self.source, p.path.get_ident().ok_or(Stop::Unsupported)?)?;
                if name.range.start < self.body_start || name.range.end >= self.scope.end {
                    return Err(Error::InvalidSpan.into());
                }
                if name.range.start <= self.query
                    && self.query < name.range.end
                    && self.reference.replace(name).is_some()
                {
                    return Err(Error::InvalidSpan.into());
                }
            }
            Expr::Lit(e) if e.attrs.is_empty() && !matches!(e.lit, syn::Lit::Verbatim(_)) => {}
            Expr::Paren(e) if e.attrs.is_empty() => self.expression(&e.expr, next)?,
            Expr::Unary(e) if e.attrs.is_empty() && matches!(e.op, UnOp::Neg(_) | UnOp::Not(_)) => {
                self.expression(&e.expr, next)?;
            }
            Expr::Binary(e) if e.attrs.is_empty() && ordinary_binop(&e.op) => {
                self.expression(&e.left, next)?;
                self.expression(&e.right, next)?;
            }
            Expr::Call(e) if e.attrs.is_empty() && matches!(e.func.as_ref(), Expr::Path(_)) => {
                self.expression(&e.func, next)?;
                for arg in &e.args {
                    self.expression(arg, next)?;
                }
            }
            Expr::Return(e) if e.attrs.is_empty() => {
                if let Some(value) = &e.expr {
                    self.expression(value, next)?;
                }
            }
            _ => return Err(Stop::Unsupported),
        }
        Ok(())
    }
}

fn ordinary_binop(op: &BinOp) -> bool {
    use BinOp::*;
    matches!(
        op,
        Add(_)
            | Sub(_)
            | Mul(_)
            | Div(_)
            | Rem(_)
            | And(_)
            | Or(_)
            | BitXor(_)
            | BitAnd(_)
            | BitOr(_)
            | Shl(_)
            | Shr(_)
            | Eq(_)
            | Lt(_)
            | Le(_)
            | Ne(_)
            | Ge(_)
            | Gt(_)
    )
}
