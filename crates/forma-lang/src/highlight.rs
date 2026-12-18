//! Lexical color categories, not semantic tokens. A span belongs to exactly
//! one normalized source snapshot; it must not be reused after a revision change.
use super::{active, Error, Language, MAX_SOURCE_BYTES, MAX_TOKENS};
use serde::Serialize;
use std::{ops::Range, sync::atomic::AtomicBool};
mod c_family;
mod ecma;
mod python;
mod rust;

pub const MAX_HIGHLIGHT_SPANS: usize = 36_000;
pub const HIGHLIGHT_SCHEMA_VERSION: u8 = 1;
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LexKind {
    Keyword,
    Identifier,
    Number,
    String,
    Character,
    Literal,
    Comment,
    DocComment,
    Lifetime,
    Operator,
    Punctuation,
    Invalid,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct LexSpan {
    pub start: u32,
    pub end: u32,
    pub kind: LexKind,
}
#[derive(Debug, Serialize)]
pub struct LexIssue {
    pub start: u32,
    pub end: u32,
    pub code: &'static str,
    pub message: String,
}
#[derive(Debug, Serialize)]
pub struct Highlight {
    pub schema_version: u8,
    pub language: Language,
    pub coordinate_system: &'static str,
    pub source_bytes: u32,
    /// False when the lexer could not proceed. Rust can report malformed
    /// literals while still scanning to EOF, so consult diagnostics separately.
    pub complete: bool,
    pub complete_until: u32,
    pub spans: Vec<LexSpan>,
    pub diagnostics: Vec<LexIssue>,
}
impl Highlight {
    /// Include a token that started above the viewport (e.g. a triple-quoted literal).
    pub fn intersecting(&self, window: Range<u32>) -> &[LexSpan] {
        if window.start >= window.end {
            return &self.spans[0..0];
        }
        let a = self.spans.partition_point(|s| s.end <= window.start);
        let b = self.spans.partition_point(|s| s.start < window.end);
        &self.spans[a..b]
    }
}
struct Output<'a> {
    source: &'a str,
    cancel: &'a AtomicBool,
    scanned: usize,
    state: Highlight,
}
impl Output<'_> {
    fn token(&mut self) -> Result<(), Error> {
        self.scanned += 1;
        if self.scanned > MAX_TOKENS {
            return Err(Error::Limit("слишком много лексем для подсветки"));
        }
        if self.scanned.is_multiple_of(128) {
            active(self.cancel)?;
        }
        Ok(())
    }
    fn span(&mut self, range: Range<usize>, kind: LexKind) -> Result<(), Error> {
        if self.source.get(range.clone()).is_none()
            || range.start >= range.end
            || self
                .state
                .spans
                .last()
                .is_some_and(|s| s.end > range.start as u32)
        {
            return Err(Error::InvalidSpan);
        }
        if self.state.spans.len() >= MAX_HIGHLIGHT_SPANS {
            return Err(Error::Limit("превышен лимит диапазонов подсветки"));
        }
        self.state.spans.push(LexSpan {
            start: range.start as u32,
            end: range.end as u32,
            kind,
        });
        Ok(())
    }
    fn issue(
        &mut self,
        range: Range<usize>,
        code: &'static str,
        message: &str,
    ) -> Result<(), Error> {
        if self.source.get(range.clone()).is_none() {
            return Err(Error::InvalidSpan);
        }
        if self.state.diagnostics.len() >= 16 {
            return Err(Error::Limit("превышен лимит лексических диагностик"));
        }
        self.state.diagnostics.push(LexIssue {
            start: range.start as u32,
            end: range.end as u32,
            code,
            message: message
                .chars()
                .filter(|c| !c.is_control())
                .take(160)
                .collect(),
        });
        Ok(())
    }
}
/// Color the entire snapshot so multiline lexical context is preserved. No
/// semantic roles, macro expansion, execution, or AST is required. Whitespace
/// is omitted; callers draw plain text for any uncovered interval.
pub fn highlight(
    language: Language,
    source: &str,
    cancel: &AtomicBool,
) -> Result<Highlight, Error> {
    active(cancel)?;
    if source.len() > MAX_SOURCE_BYTES {
        return Err(Error::Limit("буфер подсветки превышает 1 МиБ"));
    }
    if source.starts_with('\u{feff}') || source.contains('\r') {
        return Err(Error::NonNormalized);
    }
    let mut out = Output {
        source,
        cancel,
        scanned: 0,
        state: Highlight {
            schema_version: HIGHLIGHT_SCHEMA_VERSION,
            language,
            coordinate_system: "normalized-utf8-bytes;half-open",
            source_bytes: source.len() as u32,
            complete: true,
            complete_until: 0,
            spans: vec![],
            diagnostics: vec![],
        },
    };
    match language {
        Language::Rust => rust::scan(&mut out)?,
        Language::Python => python::scan(&mut out)?,
        Language::JavaScript => ecma::scan(&mut out, ecma::Dialect::JavaScript)?,
        Language::TypeScript => ecma::scan(&mut out, ecma::Dialect::TypeScript)?,
        Language::C => c_family::scan(&mut out, c_family::Dialect::C)?,
        Language::Cpp => c_family::scan(&mut out, c_family::Dialect::Cpp)?,
    };
    if out.state.complete {
        out.state.complete_until = out.state.source_bytes;
    }
    active(cancel)?;
    Ok(out.state)
}
