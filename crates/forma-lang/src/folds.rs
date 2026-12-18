//! Offline lexical folding. Opening and closing delimiters must match real
//! lexer tokens; Python suites require a compound header and actual indentation
//! tokens. Literal contents never become code. This is not semantic analysis.
use crate::{active, Error, Language, MAX_DEPTH, MAX_SOURCE_BYTES, MAX_TOKENS};
use serde::Serialize;
use std::{cmp::Reverse, ops::Range, sync::atomic::AtomicBool};
mod python;
mod rust;

pub const MAX_FOLD_RANGES: usize = 8192;
pub const FOLD_SCHEMA_VERSION: u8 = 1;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FoldKind {
    Block,
    Group,
    Comment,
    DocComment,
    String,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct FoldRange {
    pub kind: FoldKind,
    pub start_byte: u32,
    pub end_byte: u32,
    pub start_line: u32,
    pub end_line: u32,
}
#[derive(Debug, Serialize)]
pub struct FoldIssue {
    pub start_byte: u32,
    pub end_byte: u32,
    pub code: &'static str,
}
#[derive(Debug, Serialize)]
pub struct Folding {
    pub schema_version: u8,
    pub language: Language,
    pub coordinate_system: &'static str,
    pub source_bytes: u32,
    /// Whether structural scanning finished without a bad token, invalid
    /// nesting, or missing closer. Not a declaration of syntactic validity.
    pub complete: bool,
    /// Every range ends at or before this verified byte boundary. A prefix can
    /// reach EOF even when an unmatched opener prevents an outer fold.
    pub complete_until: u32,
    /// Sorted by start ascending and end descending. Ranges do not cross.
    pub ranges: Vec<FoldRange>,
    pub diagnostics: Vec<FoldIssue>,
}

struct CommentRun {
    start: usize,
    end: usize,
    last_row: usize,
    indent: Range<usize>,
    kind: FoldKind,
}

struct Builder<'a> {
    source: &'a str,
    cancel: &'a AtomicBool,
    rows: Vec<usize>,
    count: usize,
    comment_run: Option<CommentRun>,
    ranges: Vec<FoldRange>,
    issue: Option<(usize, FoldIssue)>,
}
impl<'a> Builder<'a> {
    fn new(source: &'a str, cancel: &'a AtomicBool) -> Self {
        let mut rows = vec![0];
        rows.extend(
            source
                .bytes()
                .enumerate()
                .filter_map(|(i, b)| (b == b'\n').then_some(i + 1)),
        );
        Self {
            source,
            cancel,
            rows,
            count: 0,
            comment_run: None,
            ranges: vec![],
            issue: None,
        }
    }

    fn token(&mut self) -> Result<(), Error> {
        self.count += 1;
        if self.count > MAX_TOKENS {
            return Err(Error::Limit("слишком много токенов для сворачивания"));
        }
        if self.count.is_multiple_of(256) {
            active(self.cancel)?;
        }
        Ok(())
    }

    fn row(&self, byte: usize) -> usize {
        self.rows.partition_point(|start| *start <= byte) - 1
    }

    fn prefix(&self, byte: usize) -> Range<usize> {
        self.rows[self.row(byte)]..byte
    }

    fn add(&mut self, r: Range<usize>, kind: FoldKind) -> Result<(), Error> {
        if self.source.get(r.clone()).is_none() {
            return Err(Error::InvalidSpan);
        }
        if r.is_empty() {
            return Ok(());
        }
        let row = self.row(r.start);
        let last = self.row(r.end - 1);
        if last == row {
            return Ok(());
        }
        if self.ranges.len() == MAX_FOLD_RANGES {
            return Err(Error::Limit("превышен лимит диапазонов сворачивания"));
        }
        self.ranges.push(FoldRange {
            start_byte: r.start as u32,
            end_byte: r.end as u32,
            start_line: row as u32 + 1,
            end_line: last as u32 + 1,
            kind,
        });
        Ok(())
    }

    fn flush_comments(&mut self) -> Result<(), Error> {
        if let Some(run) = self.comment_run.take() {
            self.add(run.start..run.end, run.kind)?;
        }
        Ok(())
    }

    fn line_comment(&mut self, r: Range<usize>, kind: FoldKind) -> Result<(), Error> {
        let indent = self.prefix(r.start);
        if !self.source[indent.clone()]
            .bytes()
            .all(|b| matches!(b, b' ' | b'\t'))
        {
            return self.flush_comments();
        }
        let row = self.row(r.start);
        if let Some(run) = self.comment_run.as_mut() {
            if run.last_row + 1 == row
                && run.kind == kind
                && self.source[run.indent.clone()] == self.source[indent.clone()]
            {
                run.end = r.end;
                run.last_row = row;
                return Ok(());
            }
        }
        self.flush_comments()?;
        self.comment_run = Some(CommentRun {
            start: r.start,
            end: r.end,
            last_row: row,
            indent,
            kind,
        });
        Ok(())
    }

    fn issue(
        &mut self,
        bound: usize,
        range: Range<usize>,
        code: &'static str,
    ) -> Result<(), Error> {
        if !self.source.is_char_boundary(bound) || self.source.get(range.clone()).is_none() {
            return Err(Error::InvalidSpan);
        }
        self.issue.get_or_insert((
            bound,
            FoldIssue {
                start_byte: range.start as u32,
                end_byte: range.end as u32,
                code,
            },
        ));
        Ok(())
    }

    fn finish(mut self, language: Language) -> Result<Folding, Error> {
        self.flush_comments()?;
        active(self.cancel)?;
        let (bound, issue) = match self.issue {
            Some((bound, issue)) => (bound as u32, Some(issue)),
            None => (self.source.len() as u32, None),
        };
        self.ranges.retain(|r| r.end_byte <= bound);
        self.ranges
            .sort_unstable_by_key(|r| (r.start_byte, Reverse(r.end_byte)));
        // Confirm that projection into nested hidden rows has no crossing
        // source ranges. A scanner inconsistency must not be sent to the UI.
        let mut open = Vec::new();
        for r in &self.ranges {
            while open.last().is_some_and(|end| *end <= r.start_byte) {
                open.pop();
            }
            if open.last().is_some_and(|end| *end < r.end_byte) {
                return Err(Error::InvalidSpan);
            }
            open.push(r.end_byte);
        }
        Ok(Folding {
            schema_version: FOLD_SCHEMA_VERSION,
            language,
            coordinate_system: "normalized-utf8-bytes;half-open;one-based-inclusive-lines",
            source_bytes: self.source.len() as u32,
            complete: issue.is_none(),
            complete_until: bound,
            ranges: self.ranges,
            diagnostics: issue.into_iter().collect(),
        })
    }
}

/// Compute folds in one bounded, already normalized editor snapshot.
/// Multiline ranges report their actual source bytes; clients can retain
/// start_line as a header and hide start_line+1..=end_line on an exact revision.
pub fn folds(language: Language, source: &str, cancel: &AtomicBool) -> Result<Folding, Error> {
    active(cancel)?;
    if !language.supports_structure() {
        return Err(Error::UnsupportedStructure);
    }
    if source.len() > MAX_SOURCE_BYTES {
        return Err(Error::Limit("буфер сворачивания превышает 1 МиБ"));
    }
    if source.starts_with('\u{feff}') || source.contains('\r') {
        return Err(Error::NonNormalized);
    }
    let mut out = Builder::new(source, cancel);
    match language {
        Language::Rust => rust::scan(&mut out)?,
        Language::Python => python::scan(&mut out)?,
        Language::JavaScript | Language::TypeScript | Language::C | Language::Cpp => {
            return Err(Error::UnsupportedStructure);
        }
    }
    out.finish(language)
}

#[derive(Default)]
struct Groups(Vec<(u8, usize, FoldKind)>);
impl Groups {
    fn open(&mut self, expected: u8, at: usize, kind: FoldKind) -> Result<(), Error> {
        if self.0.len() >= MAX_DEPTH {
            return Err(Error::Limit("превышена глубина вложения сворачивания"));
        }
        self.0.push((expected, at, kind));
        Ok(())
    }

    fn close(&mut self, got: u8, end: usize, out: &mut Builder<'_>) -> Result<bool, Error> {
        if let Some(&(expected, from, kind)) = self.0.last() {
            if expected == got {
                self.0.pop();
                out.add(from..end, kind)?;
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn len(&self) -> usize {
        self.0.len()
    }
    fn last_opener(&self) -> Option<usize> {
        self.0.last().map(|(_, start, _)| *start)
    }
}
