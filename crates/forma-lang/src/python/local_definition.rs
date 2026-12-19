//! Single-snapshot, deliberately conservative Python local binding navigation.
//! Declaration lists and written names cannot establish reference identity.
pub(crate) mod next_use;

use super::{parse, Parsed};
use crate::{active, check_analysis_source, parse_on_bounded_stack, Error, Language, MAX_DEPTH};
use rustpython_parser::{
    ast::{self, Expr, ExprContext, Ranged, Stmt},
    text_size::TextRange,
};
use serde::Serialize;
use std::{
    collections::{btree_map::Entry, BTreeMap},
    fmt,
    sync::atomic::AtomicBool,
};

const MAX_VISITS: usize = 16_384;
const COORDS: &str = "normalized-utf8-bytes;half-open";

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct DefinitionRange {
    pub start: u32,
    pub end: u32,
}
impl DefinitionRange {
    fn has(self, byte: u32) -> bool {
        self.start <= byte && byte < self.end
    }
    fn contains(self, inner: Self) -> bool {
        self.start <= inner.start && inner.end <= self.end
    }
    fn checked(source: &str, range: TextRange) -> Result<Self, Error> {
        let start = u32::from(range.start());
        let end = u32::from(range.end());
        if start >= end || source.get(start as usize..end as usize).is_none() {
            return Err(Error::InvalidSpan);
        }
        Ok(Self { start, end })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BindingKind {
    Parameter,
    Assignment,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NoDefinition {
    NotAReference,
    NoLocalBinding,
    AmbiguousBinding,
    BeforeBinding,
    UnsupportedScope,
    ParseError,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum DefinitionResult {
    Found {
        reference: DefinitionRange,
        definition: DefinitionRange,
        scope: DefinitionRange,
        binding: BindingKind,
    },
    NotFound {
        reason: NoDefinition,
    },
}
fn missing(reason: NoDefinition) -> DefinitionResult {
    DefinitionResult::NotFound { reason }
}

/// Exactly one answer from one immutable snapshot. The caller must still
/// match its active tab, revision and caret before using a successful answer.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct DefinitionReply {
    pub schema_version: u8,
    pub language: Language,
    pub coordinate_system: &'static str,
    pub source_bytes: u32,
    pub query_byte: u32,
    pub result: DefinitionResult,
}

#[derive(Debug, Eq, PartialEq)]
pub enum DefinitionError {
    Source(Error),
    InvalidOffset,
}
impl From<Error> for DefinitionError {
    fn from(error: Error) -> Self {
        Self::Source(error)
    }
}
impl fmt::Display for DefinitionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Source(error) => fmt::Display::fmt(error, f),
            Self::InvalidOffset => f.write_str("expected a UTF-8 byte boundary in the snapshot"),
        }
    }
}
impl std::error::Error for DefinitionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Source(error) => Some(error),
            Self::InvalidOffset => None,
        }
    }
}

/// Resolve an exact name load to a parameter or a single earlier plain
/// assignment in one undecorated top-level `def`. Only ASCII identifiers in
/// the scope's body/binders are supported; other source text remains UTF-8.
/// No name guesses across whitespace, scopes or files, and no execution.
pub fn python_local_definition(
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
        let result = match parse(source, cancel)? {
            Parsed::Syntax { .. } => missing(NoDefinition::ParseError),
            Parsed::Module { body, .. } => resolve(source, query_byte, &body, cancel)?,
        };
        active(cancel)?;
        Ok(DefinitionReply {
            schema_version: 1,
            language: Language::Python,
            coordinate_system: COORDS,
            source_bytes: source.len() as u32,
            query_byte,
            result,
        })
    })?)
}

fn resolve(
    source: &str,
    query: u32,
    module: &[Stmt],
    cancel: &AtomicBool,
) -> Result<DefinitionResult, Error> {
    Ok(match scan(source, query, module, cancel, false)? {
        Scan::Walk(walk) => walk.definition(),
        Scan::Refused(reason) => missing(reason),
    })
}

enum Scan<'a> {
    Walk(Walk<'a>),
    Refused(NoDefinition),
}

fn scan<'a>(
    source: &'a str,
    query: u32,
    module: &'a [Stmt],
    cancel: &'a AtomicBool,
    collect_uses: bool,
) -> Result<Scan<'a>, Error> {
    for statement in module {
        active(cancel)?;
        let scope = DefinitionRange::checked(source, statement.range())?;
        if !scope.has(query) {
            continue;
        }
        let Stmt::FunctionDef(function) = statement else {
            return Ok(Scan::Refused(NoDefinition::UnsupportedScope));
        };
        if !function.decorator_list.is_empty() || !function.type_params.is_empty() {
            return Ok(Scan::Refused(NoDefinition::UnsupportedScope));
        }
        let first = function.body.first().ok_or(Error::InvalidSpan)?;
        let first = DefinitionRange::checked(source, first.range())?;
        if !scope.contains(first) {
            return Err(Error::InvalidSpan);
        }
        if query < first.start && !collect_uses {
            return Ok(Scan::Refused(NoDefinition::NotAReference));
        }
        let scan = Walk {
            source,
            scope,
            query,
            cancel,
            visits: 0,
            bindings: BTreeMap::new(),
            reference: None,
            uses: collect_uses.then(Uses::default),
        };
        return match scan.function(function, first.start) {
            Ok(walk) => Ok(Scan::Walk(walk)),
            Err(Stop::Unsupported) => Ok(Scan::Refused(NoDefinition::UnsupportedScope)),
            Err(Stop::Error(error)) => Err(error),
        };
    }
    Ok(Scan::Refused(NoDefinition::NotAReference))
}

struct Binding {
    identifier: DefinitionRange,
    available: u32,
    kind: BindingKind,
    repeated: bool,
}
type LocatedName<'a> = (&'a str, DefinitionRange);

#[derive(Default)]
struct Uses<'a> {
    origin_binding: Option<LocatedName<'a>>,
    // The existing visited-node cap bounds this to one record per name load.
    loads: Vec<LocatedName<'a>>,
}

struct Walk<'a> {
    source: &'a str,
    scope: DefinitionRange,
    query: u32,
    cancel: &'a AtomicBool,
    visits: usize,
    bindings: BTreeMap<&'a str, Binding>,
    reference: Option<LocatedName<'a>>,
    uses: Option<Uses<'a>>,
}
enum Stop {
    Unsupported,
    Error(Error),
}
impl From<Error> for Stop {
    fn from(error: Error) -> Self {
        Self::Error(error)
    }
}

impl<'a> Walk<'a> {
    fn visit(&mut self, depth: usize) -> Result<(), Stop> {
        if self.visits >= MAX_VISITS || depth > MAX_DEPTH {
            return Err(Error::Limit("Python local binding AST budget exceeded").into());
        }
        self.visits += 1;
        if self.visits.is_multiple_of(128) {
            active(self.cancel)?;
        }
        Ok(())
    }

    fn identifier(
        &self,
        id: &str,
        syntax: TextRange,
        is_parameter: bool,
    ) -> Result<DefinitionRange, Stop> {
        // The pinned lexer retains spelling while Python binding normally
        // NFKC-normalizes it (e.g. K and K). Refuse that case instead of
        // silently conflating or treating the aliases as different locals.
        let mut bytes = id.bytes();
        if !bytes
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
            || !bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            return Err(Stop::Unsupported);
        }
        let full = DefinitionRange::checked(self.source, syntax)?;
        let exact = if is_parameter {
            // The grammar starts Arg at its name and may also span the
            // annotation. Defaults are not part of this identifier.
            let end = full
                .start
                .checked_add(id.len() as u32)
                .ok_or(Error::InvalidSpan)?;
            DefinitionRange {
                start: full.start,
                end,
            }
        } else {
            full
        };
        if !full.contains(exact)
            || !self.scope.contains(exact)
            || self.source.get(exact.start as usize..exact.end as usize) != Some(id)
        {
            return Err(Error::InvalidSpan.into());
        }
        Ok(exact)
    }

    fn bind(
        &mut self,
        id: &'a str,
        identifier: DefinitionRange,
        kind: BindingKind,
        available: u32,
    ) -> Result<(), Stop> {
        self.visit(0)?;
        if id == "__debug__" {
            return Err(Stop::Unsupported);
        }
        if identifier.end > available || available > self.scope.end {
            return Err(Error::InvalidSpan.into());
        }
        if let Some(uses) = &mut self.uses {
            if identifier.has(self.query) && uses.origin_binding.replace((id, identifier)).is_some()
            {
                return Err(Error::InvalidSpan.into());
            }
        }
        match self.bindings.entry(id) {
            Entry::Vacant(slot) => {
                slot.insert(Binding {
                    identifier,
                    available,
                    kind,
                    repeated: false,
                });
            }
            Entry::Occupied(mut slot) => {
                // Duplicate parameters are not a valid signature. Repeated
                // writes to one local do not give it a unique target.
                if kind == BindingKind::Parameter {
                    return Err(Stop::Unsupported);
                }
                slot.get_mut().repeated = true;
            }
        }
        Ok(())
    }

    fn function(
        mut self,
        function: &'a ast::StmtFunctionDef,
        body_start: u32,
    ) -> Result<Self, Stop> {
        let args = &function.args;
        for param in args
            .posonlyargs
            .iter()
            .chain(&args.args)
            .chain(&args.kwonlyargs)
            .map(|arg| &arg.def)
            .chain(args.vararg.as_deref())
            .chain(args.kwarg.as_deref())
        {
            let name = param.arg.as_str();
            let id = self.identifier(name, param.range, true)?;
            self.bind(name, id, BindingKind::Parameter, body_start)?;
        }
        // Do not return an early hit: later syntax can change a whole
        // function's lexical namespace, or introduce a second binding site.
        for statement in &function.body {
            self.visit(0)?;
            match statement {
                Stmt::Assign(assign) => {
                    let [Expr::Name(target)] = assign.targets.as_slice() else {
                        return Err(Stop::Unsupported);
                    };
                    if target.ctx != ExprContext::Store {
                        return Err(Stop::Unsupported);
                    }
                    self.expr(&assign.value, 1)?;
                    let name = target.id.as_str();
                    let identifier = self.identifier(name, target.range, false)?;
                    let extent = DefinitionRange::checked(self.source, assign.range)?;
                    if !self.scope.contains(extent) || !extent.contains(identifier) {
                        return Err(Error::InvalidSpan.into());
                    }
                    self.bind(name, identifier, BindingKind::Assignment, extent.end)?;
                }
                Stmt::Expr(node) => self.expr(&node.value, 1)?,
                Stmt::Return(node) => {
                    if let Some(value) = &node.value {
                        self.expr(value, 1)?;
                    }
                }
                Stmt::Pass(_) => (),
                _ => return Err(Stop::Unsupported),
            }
        }
        active(self.cancel)?;
        Ok(self)
    }

    fn unique_binding(&self, id: &str) -> Result<&Binding, NoDefinition> {
        let target = self.bindings.get(id).ok_or(NoDefinition::NoLocalBinding)?;
        if target.repeated {
            return Err(NoDefinition::AmbiguousBinding);
        }
        Ok(target)
    }

    fn definition(&self) -> DefinitionResult {
        let Some((id, reference)) = self.reference else {
            return missing(NoDefinition::NotAReference);
        };
        let target = match self.unique_binding(id) {
            Ok(target) => target,
            Err(reason) => return missing(reason),
        };
        if target.available > reference.start {
            return missing(NoDefinition::BeforeBinding);
        }
        DefinitionResult::Found {
            reference,
            definition: target.identifier,
            scope: self.scope,
            binding: target.kind,
        }
    }

    fn expr(&mut self, expr: &'a Expr, depth: usize) -> Result<(), Stop> {
        self.visit(depth)?;
        let down = depth + 1;
        // Only these explicit nonbinding forms are traversed. Unrecognized
        // AST nodes, implicit scopes, f-strings, attribute paths and calls
        // (including locals()/eval()/exec()) have no fallback.
        match expr {
            Expr::Name(name) if name.ctx == ExprContext::Load => {
                let id = name.id.as_str();
                let range = self.identifier(id, name.range, false)?;
                if range.has(self.query) && self.reference.replace((id, range)).is_some() {
                    return Err(Error::InvalidSpan.into());
                }
                if let Some(uses) = &mut self.uses {
                    uses.loads.push((id, range));
                }
            }
            Expr::Constant(_) => (),
            Expr::UnaryOp(node) => self.expr(&node.operand, down)?,
            Expr::BinOp(node) => {
                self.expr(&node.left, down)?;
                self.expr(&node.right, down)?;
            }
            Expr::BoolOp(node) => self.expressions(&node.values, down)?,
            Expr::Compare(node) => {
                self.expr(&node.left, down)?;
                self.expressions(&node.comparators, down)?;
            }
            Expr::Tuple(node) if node.ctx == ExprContext::Load => {
                self.expressions(&node.elts, down)?;
            }
            Expr::List(node) if node.ctx == ExprContext::Load => {
                self.expressions(&node.elts, down)?;
            }
            _ => return Err(Stop::Unsupported),
        }
        Ok(())
    }

    fn expressions(&mut self, expressions: &'a [Expr], depth: usize) -> Result<(), Stop> {
        for expr in expressions {
            self.expr(expr, depth)?;
        }
        Ok(())
    }
}
