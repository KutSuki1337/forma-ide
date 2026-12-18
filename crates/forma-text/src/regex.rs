//! Read-only regular-expression Find for a bounded, ordinary editor snapshot.
//! The dialect is Rust's Unicode regex syntax, not PCRE. All offsets are
//! half-open normalized UTF-8 bytes, not source-file bytes or glyph positions.
use crate::{Document, Revision};
use regex_automata::nfa::thompson::{WhichCaptures, NFA};
use regex_syntax::{ast, hir};
use std::{
    fmt,
    ops::{ControlFlow, Range},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Weak,
    },
};

mod runner;

pub const MAX_REGEX_PATTERN_BYTES: usize = 4 * 1024;
pub const MAX_REGEX_SNAPSHOT_BYTES: u64 = 4 * 1024 * 1024;
pub const MAX_REGEX_MATCHES: usize = 16_384;
const MAX_NESTING: u32 = 64;
const MAX_PROGRAM_BYTES: usize = 512 * 1024;
const MAX_STATES: usize = 8_192;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RegexOptions {
    /// Enable simple Unicode case folding. A scoped inline flag may override it.
    pub case_insensitive: bool,
    /// Make `^` and `$` line anchors, rather than whole-buffer anchors.
    pub multi_line: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum RegexSyntaxIssue {
    Invalid,
    LookAround,
    Backreference,
    InvalidUtf8,
    NestingLimit,
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum RegexError {
    EmptyPattern,
    PatternTooLarge {
        bytes: usize,
    },
    /// Span is in the user's pattern, never in the document. An EOF span may
    /// be empty. Neither the pattern nor source text is kept in diagnostics.
    Syntax {
        issue: RegexSyntaxIssue,
        pattern_bytes: Range<usize>,
    },
    ProgramTooLarge,
    DocumentTooLarge {
        bytes: u64,
    },
    InvalidMatchLimit {
        limit: usize,
    },
    /// No (possibly misleading) partial search result is returned.
    WorkLimit,
    Cancelled,
    Engine,
}

impl fmt::Display for RegexError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyPattern => f.write_str("введите регулярное выражение"),
            Self::PatternTooLarge { .. } => {
                write!(f, "регулярное выражение превышает {MAX_REGEX_PATTERN_BYTES} байт")
            }
            Self::Syntax { issue, pattern_bytes } => {
                let message = match issue {
                    RegexSyntaxIssue::Invalid => "неверный синтаксис регулярного выражения",
                    RegexSyntaxIssue::LookAround => "проверки (?=…), (?!…), (?<=…) и (?<!…) не поддерживаются",
                    RegexSyntaxIssue::Backreference => "обратные ссылки на группы не поддерживаются",
                    RegexSyntaxIssue::InvalidUtf8 => "выражение может совпасть с частью символа UTF-8",
                    RegexSyntaxIssue::NestingLimit => "слишком высокая вложенность регулярного выражения",
                };
                write!(f, "{message} (байты {}..{})", pattern_bytes.start, pattern_bytes.end)
            }
            Self::ProgramTooLarge => f.write_str("слишком сложное регулярное выражение; уменьшите количество альтернатив или повторов"),
            Self::DocumentTooLarge { .. } => write!(f, "поиск по регулярному выражению доступен для текста до {MAX_REGEX_SNAPSHOT_BYTES} байт; используйте обычный поиск"),
            Self::InvalidMatchLimit { .. } => write!(f, "лимит результатов должен быть от 1 до {MAX_REGEX_MATCHES}"),
            Self::WorkLimit => f.write_str("поиск превысил лимит работы; упростите регулярное выражение"),
            Self::Cancelled => f.write_str("поиск отменён"),
            Self::Engine => f.write_str("не удалось обработать регулярное выражение"),
        }
    }
}
impl std::error::Error for RegexError {}

fn active(cancel: &AtomicBool) -> Result<(), RegexError> {
    if cancel.load(Ordering::Relaxed) {
        Err(RegexError::Cancelled)
    } else {
        Ok(())
    }
}

fn ast_diagnostic(source: &str, error: &ast::Error) -> RegexError {
    use ast::ErrorKind;
    let span = error.span();
    let mut pattern_bytes = span.start.offset..span.end.offset;
    let issue = match error.kind() {
        ErrorKind::UnsupportedLookAround => RegexSyntaxIssue::LookAround,
        ErrorKind::UnsupportedBackreference => RegexSyntaxIssue::Backreference,
        ErrorKind::NestLimitExceeded(_) => RegexSyntaxIssue::NestingLimit,
        ErrorKind::EscapeUnrecognized
            if matches!(source.get(pattern_bytes.clone()), Some("\\k" | "\\g"))
                && source
                    .as_bytes()
                    .get(pattern_bytes.end)
                    .is_some_and(|b| matches!(b, b'<' | b'{' | b'\'') || b.is_ascii_digit()) =>
        {
            RegexSyntaxIssue::Backreference
        }
        ErrorKind::FlagUnrecognized
            if pattern_bytes
                .start
                .checked_sub(2)
                .is_some_and(|start| source.as_bytes()[start..].starts_with(b"(?P=")) =>
        {
            pattern_bytes.start -= 2;
            pattern_bytes.end = pattern_bytes.start + 4;
            RegexSyntaxIssue::Backreference
        }
        _ => RegexSyntaxIssue::Invalid,
    };
    RegexError::Syntax {
        issue,
        pattern_bytes,
    }
}

/// A reusable compiled pattern. Supports groups, alternation, classes, Unicode
/// properties and word boundaries, repetition and Rust inline flags. Captured
/// subexpressions are not returned. Look-around and group backreferences are
/// rejected; there is no replacement or PagedDocument regex API.
#[derive(Clone)]
pub struct RegexPattern(NFA);
impl fmt::Debug for RegexPattern {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RegexPattern").finish_non_exhaustive()
    }
}
impl RegexPattern {
    /// Poll cancellation before/after each bounded library compilation stage.
    pub fn compile(
        pattern: &str,
        options: RegexOptions,
        cancel: &AtomicBool,
    ) -> Result<Self, RegexError> {
        active(cancel)?;
        if pattern.is_empty() {
            return Err(RegexError::EmptyPattern);
        }
        if pattern.len() > MAX_REGEX_PATTERN_BYTES {
            return Err(RegexError::PatternTooLarge {
                bytes: pattern.len(),
            });
        }
        let ast = ast::parse::ParserBuilder::new()
            .nest_limit(MAX_NESTING)
            .octal(false)
            .build()
            .parse(pattern);
        active(cancel)?;
        let ast = ast.map_err(|error| ast_diagnostic(pattern, &error))?;
        let hir = hir::translate::TranslatorBuilder::new()
            .utf8(true)
            .case_insensitive(options.case_insensitive)
            .multi_line(options.multi_line)
            .build()
            .translate(pattern, &ast);
        active(cancel)?;
        let hir = hir.map_err(|error| RegexError::Syntax {
            issue: if matches!(error.kind(), hir::ErrorKind::InvalidUtf8) {
                RegexSyntaxIssue::InvalidUtf8
            } else {
                RegexSyntaxIssue::Invalid
            },
            pattern_bytes: error.span().start.offset..error.span().end.offset,
        })?;
        let program = NFA::compiler()
            .configure(
                NFA::config()
                    .utf8(true)
                    .which_captures(WhichCaptures::None)
                    .nfa_size_limit(Some(MAX_PROGRAM_BYTES)),
            )
            .build_from_hir(&hir);
        active(cancel)?;
        let program = program.map_err(|error| {
            if error.size_limit().is_some() {
                RegexError::ProgramTooLarge
            } else {
                RegexError::Engine
            }
        })?;
        if program.memory_usage() > MAX_PROGRAM_BYTES || program.states().len() > MAX_STATES {
            return Err(RegexError::ProgramTooLarge);
        }
        Ok(Self(program))
    }
}

/// Result tied to the exact immutable editor revision without retaining that
/// revision's text. Callers must also gate against stale query and tab IDs.
#[derive(Clone, Debug)]
pub struct RegexMatches {
    revision: Weak<Revision>,
    ranges: Vec<Range<u64>>,
    truncated: bool,
}
impl RegexMatches {
    pub fn ranges(&self) -> &[Range<u64>] {
        &self.ranges
    }
    /// An actual additional match was found after `ranges()`; total unknown.
    pub fn truncated(&self) -> bool {
        self.truncated
    }
    pub fn is_current(&self, document: &Document) -> bool {
        std::ptr::eq(self.revision.as_ptr(), Arc::as_ptr(&document.current))
    }
}

impl Document {
    /// Find a left-to-right, non-overlapping prefix of leftmost-first matches.
    /// Greedy/lazy and alternation follow Rust regex semantics, not longest
    /// match. `.` excludes logical LF unless `s` is set. Zero-width matches
    /// are valid at UTF-8 boundaries, except at the same end as the last
    /// result. No normalization beyond the editor's logical LF; no disk I/O.
    ///
    /// Only buffers up to `MAX_REGEX_SNAPSHOT_BYTES` are copied for this job.
    /// Run off the UI thread, e.g. against a `Document` clone. A work or
    /// cancellation error yields no partial results, and history is untouched.
    pub fn find_regex(
        &self,
        pattern: &RegexPattern,
        limit: usize,
        cancel: &AtomicBool,
    ) -> Result<RegexMatches, RegexError> {
        active(cancel)?;
        if !(1..=MAX_REGEX_MATCHES).contains(&limit) {
            return Err(RegexError::InvalidMatchLimit { limit });
        }
        let bytes = self.len_bytes();
        if bytes > MAX_REGEX_SNAPSHOT_BYTES {
            return Err(RegexError::DocumentTooLarge { bytes });
        }
        let mut text = String::with_capacity(bytes as usize);
        let collected = self
            .current
            .rope
            .visit_bytes(0..bytes, false, &mut |chunk| {
                if let Err(error) = active(cancel) {
                    return ControlFlow::Break(error);
                }
                // We visit whole leaves, each created from a UTF-8 str.
                let Ok(part) = std::str::from_utf8(chunk) else {
                    return ControlFlow::Break(RegexError::Engine);
                };
                text.push_str(part);
                ControlFlow::Continue(())
            });
        if let ControlFlow::Break(error) = collected {
            return Err(error);
        }
        active(cancel)?;
        let (ranges, truncated) =
            runner::find(&pattern.0, &text, limit, || cancel.load(Ordering::Relaxed))?;
        active(cancel)?;
        Ok(RegexMatches {
            revision: Arc::downgrade(&self.current),
            ranges,
            truncated,
        })
    }
}
