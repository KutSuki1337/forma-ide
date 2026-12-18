//! Strict process-boundary validation and projection of normalized UTF-8
//! ranges onto the bounded visible row fragment passed to the glyph shaper.
//! This module does not load language parsers or start any process.
use serde::Deserialize;
use std::{fmt, ops::Range, path::Path};

pub const MAX_INPUT_BYTES: usize = 1024 * 1024;
pub const MAX_REPLY_BYTES: usize = 4 * 1024 * 1024;
const MAX_SPANS: usize = 36_000;
const COORDINATES: &str = "normalized-utf8-bytes;half-open";

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Language {
    Rust,
    Python,
    JavaScript,
    TypeScript,
    C,
    Cpp,
}
impl Language {
    pub fn arg(self) -> &'static str {
        match self {
            Self::Rust => "rust",
            Self::Python => "python",
            Self::JavaScript => "javascript",
            Self::TypeScript => "typescript",
            Self::C => "c",
            Self::Cpp => "cpp",
        }
    }

    pub fn supports_structure(self) -> bool {
        matches!(self, Self::Rust | Self::Python)
    }

    pub fn for_structure_path(path: &Path) -> Option<Self> {
        Self::for_path(path).filter(|language| language.supports_structure())
    }

    /// Detect only language modes that the lexical worker implements.
    /// Match its C-family policy: `.C`, `.h`, and `.H` are ambiguous.
    pub fn for_path(path: &Path) -> Option<Self> {
        let ext = path.extension()?.to_str()?;
        if ext.eq_ignore_ascii_case("rs") {
            Some(Self::Rust)
        } else if ["py", "pyi", "pyw"]
            .iter()
            .any(|supported| ext.eq_ignore_ascii_case(supported))
        {
            Some(Self::Python)
        } else if ["js", "mjs", "cjs"]
            .iter()
            .any(|supported| ext.eq_ignore_ascii_case(supported))
        {
            Some(Self::JavaScript)
        } else if ["ts", "mts", "cts"]
            .iter()
            .any(|supported| ext.eq_ignore_ascii_case(supported))
        {
            Some(Self::TypeScript)
        } else if ext == "c" {
            Some(Self::C)
        } else if ["cc", "cpp", "cxx", "hh", "hpp", "hxx"]
            .iter()
            .any(|supported| ext.eq_ignore_ascii_case(supported))
        {
            Some(Self::Cpp)
        } else {
            None
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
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

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Span {
    start: u32,
    end: u32,
    kind: Kind,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Issue<'a> {
    start: u32,
    end: u32,
    code: &'a str,
    message: String,
}
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Reply<'a> {
    schema_version: u8,
    language: Language,
    coordinate_system: &'a str,
    source_bytes: u32,
    complete: bool,
    complete_until: u32,
    spans: Vec<Span>,
    #[serde(borrow)]
    diagnostics: Vec<Issue<'a>>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProtocolError {
    Source,
    Budget,
    Json,
    Version,
    Language,
    Coordinates,
    Extent,
    Range,
    Order,
    Diagnostic,
}
impl fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Source => "expected a normalized UTF-8 snapshot",
            Self::Budget => "language worker exceeded a protocol budget",
            Self::Json => "invalid language worker reply",
            Self::Version => "unsupported language worker protocol version",
            Self::Language => "language worker replied with a different language",
            Self::Coordinates => "unrecognized language worker coordinate system",
            Self::Extent => "language worker reply has inconsistent snapshot bounds",
            Self::Range => "language worker token is outside a valid UTF-8 range",
            Self::Order => "language worker ranges overlap or are out of order",
            Self::Diagnostic => "invalid language worker diagnostic",
        })
    }
}
impl std::error::Error for ProtocolError {}

#[derive(Debug)]
pub struct Lexical {
    complete: bool,
    source_bytes: u32,
    recognized_until: u32,
    spans: Vec<Span>,
}
impl Lexical {
    /// Validate against the same immutable snapshot the worker received,
    /// off the event thread. A response valid for the snapshot still must not
    /// be applied if the tab, document generation, or language has changed.
    pub fn parse_json(
        language: Language,
        normalized: &str,
        bytes: &[u8],
    ) -> Result<Self, ProtocolError> {
        if normalized.len() > MAX_INPUT_BYTES || bytes.len() > MAX_REPLY_BYTES {
            return Err(ProtocolError::Budget);
        }
        if normalized.starts_with('\u{feff}') || normalized.contains('\r') {
            return Err(ProtocolError::Source);
        }
        let reply: Reply<'_> = serde_json::from_slice(bytes).map_err(|_| ProtocolError::Json)?;
        if reply.schema_version != 1 {
            return Err(ProtocolError::Version);
        }
        if reply.language != language {
            return Err(ProtocolError::Language);
        }
        if reply.coordinate_system != COORDINATES {
            return Err(ProtocolError::Coordinates);
        }
        if reply.source_bytes as usize != normalized.len()
            || !normalized.is_char_boundary(reply.complete_until as usize)
            || (reply.complete && reply.complete_until != reply.source_bytes)
            || (!reply.complete && reply.diagnostics.is_empty())
        {
            return Err(ProtocolError::Extent);
        }
        if reply.spans.len() > MAX_SPANS || reply.diagnostics.len() > 16 {
            return Err(ProtocolError::Budget);
        }
        let mut end = 0;
        for span in &reply.spans {
            if span.start < end {
                return Err(ProtocolError::Order);
            }
            if span.start >= span.end
                || span.end > reply.complete_until
                || !normalized.is_char_boundary(span.start as usize)
                || !normalized.is_char_boundary(span.end as usize)
            {
                return Err(ProtocolError::Range);
            }
            end = span.end;
        }
        let required_code = match language {
            Language::Rust => "RS-LEX",
            Language::Python => "PY-LEX",
            Language::JavaScript => "JS-LEX",
            Language::TypeScript => "TS-LEX",
            Language::C => "C-LEX",
            Language::Cpp => "CPP-LEX",
        };
        for issue in &reply.diagnostics {
            if issue.start > issue.end
                || !normalized.is_char_boundary(issue.start as usize)
                || !normalized.is_char_boundary(issue.end as usize)
                || issue.code != required_code
                || issue.message.chars().count() > 160
                || issue.message.chars().any(|c| c.is_control())
            {
                return Err(ProtocolError::Diagnostic);
            }
        }
        Ok(Self {
            complete: reply.complete,
            source_bytes: reply.source_bytes,
            recognized_until: reply.complete_until,
            spans: reply.spans,
        })
    }

    pub fn complete(&self) -> bool {
        self.complete
    }

    /// Convert absolute, normalized editor bytes to half-open UTF-8 byte
    /// ranges in the already-shaped visible text fragment. The shaper reports
    /// its cluster positions in these same local bytes, not scalar columns.
    /// No complete document, offscreen row, or full long line is materialized.
    pub fn line_spans(
        &self,
        visible_bytes: Range<u64>,
        visible_text: &str,
    ) -> Vec<(usize, usize, Kind)> {
        if visible_bytes.start >= visible_bytes.end
            || visible_bytes.end > u64::from(self.source_bytes)
            || visible_bytes.end - visible_bytes.start != visible_text.len() as u64
        {
            return Vec::new();
        }
        let from = visible_bytes.start as u32;
        let to = (visible_bytes.end as u32).min(self.recognized_until);
        if from >= to {
            return Vec::new();
        }
        let first = self.spans.partition_point(|s| s.end <= from);
        self.spans[first..]
            .iter()
            .take_while(|s| s.start < to)
            .filter_map(|s| {
                let a = (s.start.max(from) - from) as usize;
                let b = (s.end.min(to) - from) as usize;
                // This boundary check is cheap and protects the renderer if
                // the supplied text is not the exact requested row fragment.
                visible_text.get(a..b).map(|_| (a, b, s.kind))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use forma_text::Document;
    use serde_json::{json, Value};

    fn encode(reply: &Value) -> Vec<u8> {
        serde_json::to_vec(reply).unwrap()
    }
    fn payload(lang: Language, src: &str, spans: &[Value]) -> Value {
        json!({
            "schema_version": 1, "language": lang.arg(),
            "coordinate_system": COORDINATES, "source_bytes": src.len(),
            "complete": true, "complete_until": src.len(), "spans": spans, "diagnostics": []
        })
    }
    fn token(start: usize, end: usize, kind: &str) -> Value {
        json!({"start": start, "end": end, "kind": kind})
    }
    fn occurrence(src: &str, needle: &str, kind: &str) -> Value {
        let start = src.find(needle).unwrap();
        token(start, start + needle.len(), kind)
    }
    fn view(
        lex: &Lexical,
        doc: &Document,
        row: u64,
        first_column: u64,
        columns: usize,
    ) -> Vec<(String, Kind)> {
        let start = doc.offset_at(row, first_column).unwrap();
        let fragment = doc.line_slice(row, first_column, columns).unwrap();
        lex.line_spans(start..start + fragment.len() as u64, &fragment)
            .into_iter()
            .map(|(a, b, k)| (fragment[a..b].to_owned(), k))
            .collect()
    }
    fn utf16(text: &str, le: bool) -> Vec<u8> {
        let mut bytes = if le { vec![255, 254] } else { vec![254, 255] };
        for unit in text.encode_utf16() {
            bytes.extend(if le {
                unit.to_le_bytes()
            } else {
                unit.to_be_bytes()
            });
        }
        bytes
    }

    #[test]
    fn clipped_multiline_projection_uses_normalized_bytes_not_disk_bytes_or_columns() {
        let logical = "fn 开() {\n  /*文\n  🌀e\u{301}尾*/ let q = 42;\n}\n";
        let disk = "fn 开() {\r\n  /*文\r  🌀e\u{301}尾*/ let q = 42;\n}\r\n";
        for le in [false, true] {
            let raw = utf16(disk, le);
            let doc = Document::from_bytes(&raw).unwrap();
            assert_eq!(doc.text(), logical);
            let value = payload(
                Language::Rust,
                logical,
                &[
                    occurrence(logical, "fn", "keyword"),
                    occurrence(logical, "开", "identifier"),
                    occurrence(logical, "/*文\n  🌀e\u{301}尾*/", "comment"),
                    occurrence(logical, "let", "keyword"),
                    occurrence(logical, "42", "number"),
                ],
            );
            let lex = Lexical::parse_json(Language::Rust, logical, &encode(&value)).unwrap();
            assert!(lex.complete());
            assert_eq!(
                view(&lex, &doc, 1, 0, 100),
                [("/*文".to_owned(), Kind::Comment)]
            );
            assert_eq!(
                view(&lex, &doc, 2, 2, 4),
                [("🌀e\u{301}尾".to_owned(), Kind::Comment)]
            );
            assert_eq!(
                view(&lex, &doc, 2, 9, 10),
                [
                    ("let".to_owned(), Kind::Keyword),
                    ("42".to_owned(), Kind::Number)
                ]
            );
            assert!(view(&lex, &doc, 2, u64::MAX, 10).is_empty());
            assert!(view(&lex, &doc, 4, 0, 10).is_empty());
            assert_eq!(doc.to_bytes().unwrap(), raw);
        }
    }

    #[test]
    fn viewport_gaps_complete_and_partial_prefix_have_unambiguous_base_color() {
        let src = "# 文\n变量 = r\"\"\"一\n二三\"\"\"\n未结束 = \"\"\"好";
        let doc = Document::from_bytes(src.as_bytes()).unwrap();
        let mut value = payload(
            Language::Python,
            src,
            &[
                occurrence(src, "# 文", "comment"),
                occurrence(src, "变量", "identifier"),
                occurrence(src, "r\"\"\"一\n二三\"\"\"", "string"),
            ],
        );
        let until = src.find("未结束").unwrap();
        value["complete"] = json!(false);
        value["complete_until"] = json!(until);
        value["diagnostics"] = json!([{
            "code": "PY-LEX", "message": "unexpected EOF while parsing",
            "start": src.len(), "end": src.len()
        }]);
        let lex = Lexical::parse_json(Language::Python, src, &encode(&value)).unwrap();
        assert!(!lex.complete());
        assert_eq!(
            view(&lex, &doc, 2, 1, 3),
            [("三\"\"".to_owned(), Kind::String)]
        );
        assert!(view(&lex, &doc, 3, 0, 80).is_empty());
        assert!(view(&lex, &doc, 1, 2, 3).is_empty());
        assert!(lex.line_spans(0..u64::MAX, "").is_empty());
        assert!(lex.line_spans(0..1, "界").is_empty());
        value["spans"]
            .as_array_mut()
            .unwrap()
            .push(token(until, until + "未".len(), "keyword"));
        assert_eq!(
            Lexical::parse_json(Language::Python, src, &encode(&value)).unwrap_err(),
            ProtocolError::Range
        );
    }

    #[test]
    fn rejects_wrong_snapshot_metadata_and_crossing_or_unsorted_ranges() {
        let src = "甲 x\ncafé\n";
        let ok = payload(
            Language::Rust,
            src,
            &[
                occurrence(src, "甲", "identifier"),
                occurrence(src, "x", "identifier"),
                occurrence(src, "café", "identifier"),
            ],
        );
        let bad = |key: &str, x: Value, err: ProtocolError| {
            let mut r = ok.clone();
            r[key] = x;
            assert_eq!(
                Lexical::parse_json(Language::Rust, src, &encode(&r)).unwrap_err(),
                err,
                "failed to reject {key}"
            );
        };
        bad("schema_version", json!(2), ProtocolError::Version);
        bad("language", json!("python"), ProtocolError::Language);
        bad(
            "coordinate_system",
            json!("utf16"),
            ProtocolError::Coordinates,
        );
        bad("source_bytes", json!(src.len() + 1), ProtocolError::Extent);
        bad("complete_until", json!(1), ProtocolError::Extent);
        bad("complete_until", json!(3), ProtocolError::Extent);
        bad("complete", json!(false), ProtocolError::Extent);
        bad(
            "spans",
            json!([token(1, 3, "keyword")]),
            ProtocolError::Range,
        );
        bad(
            "spans",
            json!([token(2, 3, "string")]),
            ProtocolError::Range,
        );
        bad(
            "spans",
            json!([token(3, 3, "number")]),
            ProtocolError::Range,
        );
        bad(
            "spans",
            json!([token(0, 4, "keyword"), token(3, 5, "comment")]),
            ProtocolError::Order,
        );
        bad(
            "spans",
            json!([token(4, 5, "number"), token(0, 3, "comment")]),
            ProtocolError::Order,
        );
        bad(
            "spans",
            json!([token(0, 3, "future_color")]),
            ProtocolError::Json,
        );
        bad(
            "diagnostics",
            json!([{"code":"PY-LEX","message":"wrong","start":0,"end":3}]),
            ProtocolError::Diagnostic,
        );
        assert_eq!(
            Lexical::parse_json(Language::Rust, src, b"\xff").unwrap_err(),
            ProtocolError::Json
        );
        assert_eq!(
            Lexical::parse_json(Language::Rust, "\u{feff}x", b"{}").unwrap_err(),
            ProtocolError::Source
        );
        assert_eq!(
            Lexical::parse_json(Language::Rust, src, &vec![b' '; MAX_REPLY_BYTES + 1]).unwrap_err(),
            ProtocolError::Budget
        );
    }

    #[test]
    fn visits_only_the_visible_slice_in_a_large_but_bounded_buffer() {
        let src = format!("{} let café = 32;", ";".repeat(MAX_SPANS - 3));
        let mut items = (0..MAX_SPANS - 3)
            .map(|i| token(i, i + 1, "punctuation"))
            .collect::<Vec<_>>();
        items.push(occurrence(&src, "let", "keyword"));
        items.push(occurrence(&src, "café", "identifier"));
        items.push(occurrence(&src, "32", "number"));
        let doc = Document::from_bytes(src.as_bytes()).unwrap();
        let wire = encode(&payload(Language::Rust, &src, &items));
        assert!(wire.len() <= MAX_REPLY_BYTES);
        let lex = Lexical::parse_json(Language::Rust, &src, &wire).unwrap();
        let col = MAX_SPANS as u64 + 2;
        assert_eq!(
            view(&lex, &doc, 0, col, 4),
            [("café".to_owned(), Kind::Identifier)]
        );
        items.push(token(src.len() - 1, src.len(), "punctuation"));
        let over = encode(&payload(Language::Rust, &src, &items));
        assert_eq!(
            Lexical::parse_json(Language::Rust, &src, &over).unwrap_err(),
            ProtocolError::Budget
        );
        let over = " ".repeat(MAX_INPUT_BYTES + 1);
        assert_eq!(
            Lexical::parse_json(Language::Rust, &over, b"{}").unwrap_err(),
            ProtocolError::Budget
        );
    }

    #[test]
    fn only_known_extensions_are_elected_for_native_highlighting() {
        for name in ["name.rs", "name.Rs"] {
            assert_eq!(Language::for_path(Path::new(name)), Some(Language::Rust));
        }
        for name in ["script.py", "script.PYI", "script.pyw"] {
            assert_eq!(Language::for_path(Path::new(name)), Some(Language::Python));
        }
        assert_eq!(Language::for_path(Path::new("name.rs.txt")), None);
        assert_eq!(Language::for_path(Path::new("extensionless")), None);
    }

    #[test]
    fn ecma_extensions_elect_colors_but_never_structure() {
        for (language, files) in [
            (Language::JavaScript, ["code.JS", "code.mjs", "code.cjs"]),
            (Language::TypeScript, ["code.ts", "code.MTS", "types.d.cts"]),
        ] {
            for name in files {
                let path = Path::new(name);
                assert_eq!(Language::for_path(path), Some(language));
                assert_eq!(Language::for_structure_path(path), None);
            }
        }
        for name in [
            "view.jsx",
            "view.tsx",
            "source.txt",
            "hidden.js.txt",
            "module",
        ] {
            assert_eq!(Language::for_path(Path::new(name)), None);
        }
        assert_eq!(
            Language::for_structure_path(Path::new("a.py")),
            Some(Language::Python)
        );
        assert_eq!(
            Language::for_structure_path(Path::new("a.rs")),
            Some(Language::Rust)
        );
    }

    #[test]
    fn c_family_suffixes_match_the_worker_and_never_elect_structure() {
        for (name, language) in [
            ("colored.c", Language::C),
            ("source.cC", Language::Cpp),
            ("source.cpp", Language::Cpp),
            ("source.CXX", Language::Cpp),
            ("header.hh", Language::Cpp),
            ("header.Hpp", Language::Cpp),
            ("header.HXX", Language::Cpp),
        ] {
            let path = Path::new(name);
            assert_eq!(Language::for_path(path), Some(language), "{name}");
            assert_eq!(Language::for_structure_path(path), None, "{name}");
        }
        for name in [
            "ambiguous.C",
            "header.h",
            "header.H",
            "body.inl",
            "module.cppm",
            "source.cc.in",
            "extensionless",
        ] {
            assert_eq!(Language::for_path(Path::new(name)), None, "{name}");
        }
    }

    #[test]
    fn c_family_partial_utf16_ranges_project_splices_and_reject_wrong_frames() {
        for (language, code, le, disk, keyword, string) in [
            (
                Language::C,
                "C-LEX",
                true,
                "// 文\r\nco\\\rnst char *s = u8\"α\\\n猫e\u{301}尾\";\r\n/* unfinished\rint never = 9;",
                "co\\\nnst",
                "u8\"α\\\n猫e\u{301}尾\"",
            ),
            (
                Language::Cpp,
                "CPP-LEX",
                false,
                "// 文\r\nconst auto s = R\"T(α )\\\rT\" still raw\n猫e\u{301}尾)T\";\r/* unfinished\r\nint never = 9;",
                "const",
                "R\"T(α )\\\nT\" still raw\n猫e\u{301}尾)T\"",
            ),
        ] {
            let raw = utf16(disk, le);
            let doc = Document::from_bytes(&raw).unwrap();
            let source = disk.replace("\r\n", "\n").replace('\r', "\n");
            assert_eq!(doc.text(), source);
            let prefix_end = source.find("/* unfinished").unwrap();
            let spans = [
                occurrence(&source, "// 文", "comment"),
                occurrence(&source, keyword, "keyword"),
                occurrence(&source, string, "string"),
            ];
            let prefix = &source[..prefix_end];
            assert!(Lexical::parse_json(language, prefix, &encode(&payload(language, prefix, &spans)))
                .unwrap()
                .complete());

            let mut wire = payload(language, &source, &spans);
            wire["complete"] = json!(false);
            wire["complete_until"] = json!(prefix_end);
            wire["diagnostics"] = json!([{
                "start": prefix_end,
                "end": source.len(),
                "code": code,
                "message": "unterminated block comment"
            }]);
            let lex = Lexical::parse_json(language, &source, &encode(&wire)).unwrap();
            assert!(!lex.complete());
            assert_eq!(
                view(&lex, &doc, 3, 1, 3),
                [("e\u{301}尾".to_owned(), Kind::String)]
            );
            assert!(view(&lex, &doc, 4, 0, 40).is_empty());
            assert!(view(&lex, &doc, 5, 0, 40).is_empty());
            if language == Language::C {
                assert_eq!(
                    view(&lex, &doc, 1, 0, 40),
                    [("co\\".to_owned(), Kind::Keyword)]
                );
                assert_eq!(
                    view(&lex, &doc, 2, 0, 3),
                    [("nst".to_owned(), Kind::Keyword)]
                );
            } else {
                assert_eq!(
                    view(&lex, &doc, 2, 0, 40),
                    [("T\" still raw".to_owned(), Kind::String)]
                );
            }

            let other = if language == Language::C {
                Language::Cpp
            } else {
                Language::C
            };
            assert_eq!(
                Lexical::parse_json(other, &source, &encode(&wire)).unwrap_err(),
                ProtocolError::Language
            );
            let old = std::mem::replace(&mut wire["diagnostics"][0]["code"], json!("JS-LEX"));
            assert_eq!(
                Lexical::parse_json(language, &source, &encode(&wire)).unwrap_err(),
                ProtocolError::Diagnostic
            );
            wire["diagnostics"][0]["code"] = old;
            wire["spans"].as_array_mut().unwrap().push(occurrence(
                &source,
                "never",
                "identifier",
            ));
            assert_eq!(
                Lexical::parse_json(language, &source, &encode(&wire)).unwrap_err(),
                ProtocolError::Range
            );
            assert_eq!(doc.to_bytes().unwrap(), raw);
        }
    }

    #[test]
    fn ecma_partial_frames_project_utf16_normalized_bytes_and_deny_wrong_codes() {
        let disk = "// русский\r\nconst x = `α\r猫🙂e\u{301}尾 ${值";
        let plain = disk.replace("\r\n", "\n").replace('\r', "\n");
        let tokens = [
            occurrence(&plain, "// русский", "comment"),
            occurrence(&plain, "const", "keyword"),
            occurrence(&plain, "`α\n猫🙂e\u{301}尾 ", "string"),
            occurrence(&plain, "${", "punctuation"),
            occurrence(&plain, "值", "identifier"),
        ];
        let from = plain.find("${").unwrap();
        for (language, code, le) in [
            (Language::JavaScript, "JS-LEX", true),
            (Language::TypeScript, "TS-LEX", false),
        ] {
            let doc = Document::from_bytes(&utf16(disk, le)).unwrap();
            assert_eq!(doc.text(), plain);
            let mut answer = payload(language, &plain, &tokens);
            answer["complete"] = json!(false);
            answer["diagnostics"] = json!([{"start":from,"end":from+2,
                "code":code,"message":"unterminated template substitution"}]);
            let result = Lexical::parse_json(language, &plain, &encode(&answer)).unwrap();
            assert!(!result.complete(), "partial can reach EOF");
            assert_eq!(
                view(&result, &doc, 2, 1, 4),
                vec![("🙂e\u{301}尾".into(), Kind::String)]
            );
            let wrong_language = if le {
                Language::TypeScript
            } else {
                Language::JavaScript
            };
            assert_eq!(
                Lexical::parse_json(wrong_language, &plain, &encode(&answer)).unwrap_err(),
                ProtocolError::Language
            );
            answer["diagnostics"][0]["code"] = json!("PY-LEX");
            assert_eq!(
                Lexical::parse_json(language, &plain, &encode(&answer)).unwrap_err(),
                ProtocolError::Diagnostic
            );
        }
    }
}
