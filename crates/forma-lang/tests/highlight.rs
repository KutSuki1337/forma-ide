use forma_lang::{
    highlight::{highlight, Highlight, LexKind as K, MAX_HIGHLIGHT_SPANS},
    Error, Language, MAX_SOURCE_BYTES,
};
use std::sync::atomic::AtomicBool;

mod support;
use support::normalized;
static GO: AtomicBool = AtomicBool::new(false);
const R: &[u8] = include_bytes!("fixtures/colors.rs");
const P: &[u8] = include_bytes!("fixtures/colors.py");
fn spans<'a>(a: &Highlight, s: &'a str) -> Vec<(K, &'a str)> {
    assert_eq!(a.source_bytes as usize, s.len());
    assert!(a.spans.windows(2).all(|p| p[0].end <= p[1].start));
    a.spans
        .iter()
        .map(|t| {
            assert!(t.start < t.end);
            (t.kind, &s[t.start as usize..t.end as usize])
        })
        .collect()
}
#[test]
fn rust_lossless_lexer_nested_comments_raw_strings_raw_ids_and_unicode_ranges() {
    let source = normalized(R);
    let a = highlight(Language::Rust, &source, &GO).unwrap();
    assert!(a.complete);
    assert_eq!(a.complete_until as usize, source.len());
    assert!(a.diagnostics.is_empty());
    let values = spans(&a, &source);
    for expected in [
        (K::Comment, "#!/usr/bin/env rust-script"),
        (K::DocComment, "//! 工具 documentation"),
        (K::DocComment, "/** 法 nested /* comment */ ends */"),
        (K::Keyword, "fn"),
        (K::Identifier, "颜色"),
        (K::Lifetime, "'a"),
        (K::Identifier, "r#match"),
        (K::Number, "0xff_u16"),
        (K::Number, "1.25e2"),
        (K::Operator, "+"),
        (K::Character, "'界'"),
        (K::String, "br###\"//not comment\n/*still in string*/\"###"),
        (K::String, "c\"hello\""),
        (K::String, "cr#\"name\"#"),
        (K::Literal, "true"),
        (K::Punctuation, ";"),
        (K::Comment, "// note: fn fake() and \"quote\""),
    ] {
        assert!(values.contains(&expected), "{expected:?}: {values:?}");
    }
    assert!(!values.contains(&(K::Keyword, "match")));
    assert!(!values.contains(&(K::Identifier, "fake")));
    let interior = source.find("still in string").unwrap() as u32;
    let window = a.intersecting(interior..interior + 2);
    assert_eq!(window.len(), 1);
    assert_eq!(window[0].kind, K::String);
    assert!(window[0].start < interior);
    assert!(a.intersecting(a.source_bytes..a.source_bytes).is_empty());
}
#[test]
fn python_full_lexer_comments_fstrings_multiline_and_contextual_keywords() {
    let source = normalized(P);
    let a = highlight(Language::Python, &source, &GO).unwrap();
    assert!(a.complete);
    assert!(a.diagnostics.is_empty());
    let values = spans(&a, &source);
    for expected in [
        (K::Comment, "#!/usr/bin/env python3"),
        (K::Comment, "# 文档 with a fake def and a quote \""),
        (K::Keyword, "def"),
        (K::Identifier, "色"),
        (K::Keyword, "return"),
        (K::String, "r\"\"\"# first\ndef still_text(): pass\"\"\""),
        (K::String, "f\"{{never}} {值}\""),
        (K::Literal, "None"),
        (K::Literal, "True"),
        (K::Number, "2.50e+2"),
        (K::Identifier, "match"),
        (K::Keyword, "match"),
        (K::Keyword, "case"),
    ] {
        assert!(values.contains(&expected), "{expected:?}: {values:?}");
    }
    assert!(!values.contains(&(K::Identifier, "still_text")));
    let p = source.find("still_text").unwrap() as u32;
    assert_eq!(a.intersecting(p..p + 4)[0].kind, K::String);
}
#[test]
fn malformed_lexemes_report_real_errors_without_losing_valid_prefix() {
    let r = "fn 你() { /* stop\n仍未结束";
    let a = highlight(Language::Rust, r, &GO).unwrap();
    assert!(a.complete);
    assert_eq!(
        &r[a.diagnostics[0].start as usize..a.diagnostics[0].end as usize],
        "/* stop\n仍未结束"
    );
    assert_eq!(a.spans.last().unwrap().kind, K::Comment);
    assert_eq!(a.diagnostics[0].code, "RS-LEX");
    let r = "let s=r###\"引号";
    let a = highlight(Language::Rust, r, &GO).unwrap();
    assert_eq!(a.spans.last().unwrap().kind, K::String);
    assert!(!a.diagnostics.is_empty());
    let p = "foo = 1\nmsg = \"\"\"unfinished\nabc";
    let a = highlight(Language::Python, p, &GO).unwrap();
    let values = spans(&a, p);
    assert!(!a.complete);
    assert!(a.complete_until < a.source_bytes);
    assert!(values.contains(&(K::Identifier, "foo")));
    assert!(!values.contains(&(K::Identifier, "abc")));
    assert_eq!(a.diagnostics[0].code, "PY-LEX");
    assert!(a.diagnostics[0].end <= a.source_bytes);
    let p = "def (";
    let a = highlight(Language::Python, p, &GO).unwrap();
    assert!(spans(&a, p).contains(&(K::Keyword, "def")));
}
#[test]
fn bounded_snapshot_span_count_cancel_and_plain_text_gaps() {
    assert_eq!(
        highlight(Language::Rust, "x", &AtomicBool::new(true)).unwrap_err(),
        Error::Cancelled
    );
    for s in ["a\rb", "\u{feff}a"] {
        assert_eq!(
            highlight(Language::Python, s, &GO).unwrap_err(),
            Error::NonNormalized
        );
    }
    assert!(matches!(
        highlight(Language::Rust, &" ".repeat(MAX_SOURCE_BYTES + 1), &GO),
        Err(Error::Limit(_))
    ));
    assert!(matches!(
        highlight(Language::Rust, &";".repeat(MAX_HIGHLIGHT_SPANS + 1), &GO),
        Err(Error::Limit(_))
    ));
    for l in [Language::Rust, Language::Python] {
        let a = highlight(l, " \n\t", &GO).unwrap();
        assert!(a.complete);
        assert!(a.spans.is_empty());
        assert_eq!(a.complete_until, 3);
        let a = highlight(l, "x", &GO).unwrap();
        assert_eq!(spans(&a, "x"), [(K::Identifier, "x")]);
    }
}

#[test]
fn every_unicode_scalar_prefix_while_typing_keeps_valid_lexical_ranges() {
    // The editor asks about incomplete source while a user types: delimiters,
    // escapes, Unicode characters, and keywords may not be finished yet.
    for (language, raw) in [(Language::Rust, R), (Language::Python, P)] {
        let source = normalized(raw);
        for end in source
            .char_indices()
            .map(|(i, _)| i)
            .chain(std::iter::once(source.len()))
        {
            let prefix = &source[..end];
            let h = highlight(language, prefix, &GO)
                .unwrap_or_else(|error| panic!("{language:?} prefix {end}: {error}"));
            spans(&h, prefix);
            assert!(h.complete_until <= h.source_bytes);
            if h.complete {
                assert_eq!(h.complete_until, end as u32);
            }
            for d in h.diagnostics {
                assert!(prefix.get(d.start as usize..d.end as usize).is_some());
            }
        }
    }
}
