//! Validate all coordinates against the same immutable normalized snapshot
//! sent to the trusted worker. This code belongs on the worker-request thread.
use crate::lexical::{Language, MAX_INPUT_BYTES, MAX_REPLY_BYTES};
use serde::Deserialize;
use std::{fmt, ops::Range, sync::Arc};

const COORDINATES: &str = "normalized-utf8-bytes;half-open;one-based-inclusive-lines";
const MAX_RANGES: usize = 8192;
// 128 lexical groups/suites plus a literal/comment inside the innermost one.
const MAX_DEPTH: usize = 129;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Block,
    Group,
    Comment,
    DocComment,
    String,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FoldRange {
    pub kind: Kind,
    /// Half-open UTF-8 bytes in the original normalized, immutable snapshot.
    pub bytes: Range<u32>,
    /// Zero-based and inclusive; the header remains visible when collapsed.
    pub header: u32,
    pub last: u32,
    /// Structural nesting in bytes, independent of coincident lines.
    pub parent: Option<usize>,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WireRange {
    kind: Kind,
    start_byte: u32,
    end_byte: u32,
    start_line: u32,
    end_line: u32,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Issue<'a> {
    start_byte: u32,
    end_byte: u32,
    code: &'a str,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Frame<'a> {
    schema_version: u8,
    language: Language,
    coordinate_system: &'a str,
    source_bytes: u32,
    complete: bool,
    complete_until: u32,
    ranges: Vec<WireRange>,
    #[serde(borrow)]
    diagnostics: Vec<Issue<'a>>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WireError {
    Budget,
    Source,
    Json,
    Protocol,
    Extent,
    Range,
    Order,
    Diagnostic,
}
impl fmt::Display for WireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Budget => "fold worker exceeded the snapshot or reply budget",
            Self::Source => "expected a normalized UTF-8 snapshot",
            Self::Json => "invalid fold worker reply",
            Self::Protocol => "unsupported fold worker protocol or language",
            Self::Extent => "fold worker reply has inconsistent snapshot bounds",
            Self::Range => "fold bytes do not match UTF-8 boundaries and source lines",
            Self::Order => "fold ranges cross, repeat or are out of order",
            Self::Diagnostic => "invalid fold worker diagnostic",
        })
    }
}
impl std::error::Error for WireError {}

#[derive(Clone, Debug)]
pub struct FoldMap {
    pub(super) language: Language,
    pub(super) bytes: u32,
    pub(super) rows: u32,
    pub(super) complete: bool,
    pub(super) ranges: Arc<[FoldRange]>,
}
impl FoldMap {
    pub fn parse_json(language: Language, snapshot: &str, data: &[u8]) -> Result<Self, WireError> {
        if !language.supports_structure() {
            return Err(WireError::Protocol);
        }
        if snapshot.len() > MAX_INPUT_BYTES || data.len() > MAX_REPLY_BYTES {
            return Err(WireError::Budget);
        }
        if snapshot.starts_with('\u{feff}') || snapshot.contains('\r') {
            return Err(WireError::Source);
        }
        let wire: Frame<'_> = serde_json::from_slice(data).map_err(|_| WireError::Json)?;
        if wire.schema_version != 1
            || wire.language != language
            || wire.coordinate_system != COORDINATES
        {
            return Err(WireError::Protocol);
        }
        if wire.source_bytes as usize != snapshot.len()
            || !snapshot.is_char_boundary(wire.complete_until as usize)
            || (wire.complete && wire.complete_until != wire.source_bytes)
        {
            return Err(WireError::Extent);
        }
        if wire.ranges.len() > MAX_RANGES {
            return Err(WireError::Budget);
        }
        match wire.diagnostics.as_slice() {
            [] if wire.complete => {}
            [d] if !wire.complete => {
                if d.start_byte > d.end_byte
                    || !snapshot.is_char_boundary(d.start_byte as usize)
                    || !snapshot.is_char_boundary(d.end_byte as usize)
                    || !known_issue(language, d.code)
                {
                    return Err(WireError::Diagnostic);
                }
            }
            _ => return Err(WireError::Diagnostic),
        }
        let mut lines = vec![0u32];
        lines.extend(
            snapshot
                .bytes()
                .enumerate()
                .filter_map(|(i, b)| (b == b'\n').then_some(i as u32 + 1)),
        );
        let line = |byte: u32| lines.partition_point(|start| *start <= byte) as u32;
        let mut ranges: Vec<FoldRange> = Vec::with_capacity(wire.ranges.len());
        let mut open: Vec<usize> = Vec::new();
        for r in wire.ranges {
            if r.start_byte >= r.end_byte
                || r.end_byte > wire.complete_until
                || !snapshot.is_char_boundary(r.start_byte as usize)
                || !snapshot.is_char_boundary(r.end_byte as usize)
                || r.start_line >= r.end_line
                || line(r.start_byte) != r.start_line
                || line(r.end_byte - 1) != r.end_line
            {
                return Err(WireError::Range);
            }
            if ranges.last().is_some_and(|p| {
                r.start_byte < p.bytes.start
                    || (r.start_byte == p.bytes.start && r.end_byte >= p.bytes.end)
            }) {
                return Err(WireError::Order);
            }
            while open
                .last()
                .is_some_and(|&i| ranges[i].bytes.end <= r.start_byte)
            {
                open.pop();
            }
            if open
                .last()
                .is_some_and(|&i| r.end_byte > ranges[i].bytes.end)
            {
                return Err(WireError::Order);
            }
            if open.len() == MAX_DEPTH {
                return Err(WireError::Budget);
            }
            let parent = open.last().copied();
            open.push(ranges.len());
            ranges.push(FoldRange {
                kind: r.kind,
                bytes: r.start_byte..r.end_byte,
                header: r.start_line - 1,
                last: r.end_line - 1,
                parent,
            });
        }
        Ok(Self {
            language,
            bytes: wire.source_bytes,
            rows: lines.len() as u32,
            complete: wire.complete,
            ranges: ranges.into(),
        })
    }

    pub fn ranges(&self) -> &[FoldRange] {
        &self.ranges
    }
    pub fn complete(&self) -> bool {
        self.complete
    }
}

fn known_issue(lang: Language, s: &str) -> bool {
    match lang {
        Language::Rust => matches!(
            s,
            "RS-FOLD-DELIMITER"
                | "RS-FOLD-UNCLOSED-COMMENT"
                | "RS-FOLD-LITERAL"
                | "RS-FOLD-TOKEN"
                | "RS-FOLD-UNCLOSED-DELIMITER"
        ),
        Language::Python => matches!(
            s,
            "PY-FOLD-LEXICAL"
                | "PY-FOLD-UNEXPECTED-INDENT"
                | "PY-FOLD-MISSING-SUITE"
                | "PY-FOLD-DELIMITER"
                | "PY-FOLD-UNCLOSED-DELIMITER"
                | "PY-FOLD-UNCLOSED-SUITE"
        ),
        Language::JavaScript | Language::TypeScript | Language::C | Language::Cpp => false,
    }
}
