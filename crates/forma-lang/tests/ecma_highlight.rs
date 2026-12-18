use forma_lang::{
    analyze, detect,
    folds::folds,
    highlight::{highlight, Highlight, LexKind as K, MAX_HIGHLIGHT_SPANS},
    Error, Language, MAX_SOURCE_BYTES,
};
use std::{path::Path, sync::atomic::AtomicBool};

mod support;
use support::normalized;
static ACTIVE: AtomicBool = AtomicBool::new(false);
const JS: Language = Language::JavaScript;
const TS: Language = Language::TypeScript;
const JS_BYTES: &[u8] = include_bytes!("fixtures/colors.js");
const TS_BYTES: &[u8] = include_bytes!("fixtures/colors.ts");

fn text_spans<'s>(h: &Highlight, source: &'s str) -> Vec<(K, &'s str)> {
    assert_eq!(h.source_bytes as usize, source.len());
    assert!(source.is_char_boundary(h.complete_until as usize));
    if h.complete {
        assert_eq!(h.complete_until, h.source_bytes);
    } else {
        assert_eq!(h.diagnostics.len(), 1);
    }
    assert!(h.spans.windows(2).all(|s| s[0].end <= s[1].start));
    for issue in &h.diagnostics {
        assert!(source
            .get(issue.start as usize..issue.end as usize)
            .is_some());
        assert!(issue.message.chars().count() <= 160);
        assert!(!issue.message.chars().any(char::is_control));
    }
    h.spans
        .iter()
        .map(|x| {
            assert!(x.start < x.end && x.end <= h.complete_until);
            (x.kind, &source[x.start as usize..x.end as usize])
        })
        .collect()
}
fn scan(lang: Language, src: &str) -> Highlight {
    highlight(lang, src, &ACTIVE).unwrap()
}

#[test]
fn javascript_tokens_use_real_utf8_ranges_including_nested_templates() {
    let source = normalized(JS_BYTES);
    let result = scan(JS, &source);
    assert!(result.complete, "{:?}", result.diagnostics);
    let out = text_spans(&result, &source);
    for token in [
        (K::Comment, "#!/usr/bin/env node"),
        (
            K::DocComment,
            "/** 文档 with `fake ${token}` and /* text, not nesting */",
        ),
        (K::Keyword, "const"),
        (K::Identifier, "café"),
        (K::Identifier, r"\u{1D49C}"),
        (K::Identifier, "ͺname"), // ID_Start but not Rust's XID_Start.
        (K::Identifier, r"川\u200c"),
        (K::Identifier, "$_ok"),
        (K::Identifier, "#field"),
        (K::Number, "0xCA_FEn"),
        (K::Number, "0B1010_0101n"),
        (K::Number, "0o7_7n"),
        (K::Number, "1_000n"),
        (K::Number, ".5e+2"),
        (K::Number, "1.25e-2"),
        (K::Number, "42."),
        (K::Number, "2e1_2"),
        (K::String, r#""\"quoted\" // text and /* no comment */""#),
        (K::String, "'continued \\\nnext'"),
        (K::String, "`α \\${kept} \\`escaped\\`\n"),
        (K::String, "`内"),
        (K::String, r"`tagged \unicode is not a scanner error`"),
        (K::Punctuation, "${"),
        (K::Identifier, "render"),
        (K::Literal, "/[}/]/u"),
        (K::Literal, r"/[\]/}]+/u"),
        (K::Literal, "/yes+/i"),
        (K::Literal, "/no/y"),
        (K::Literal, "true"),
        (K::Operator, "/"),
        (K::Operator, "?."),
        (K::Operator, "??"),
        (K::Operator, "?"),
        (K::Number, ".3"),
        (K::Identifier, "if"), // property access is not a control header.
    ] {
        assert!(out.contains(&token), "missing lexical span {token:?}");
    }
    assert!(!out
        .iter()
        .any(|(_, s)| ["fake", "kept", "escaped", "quoted"].contains(s)));
    let middle = source.find("escaped").unwrap() as u32;
    assert_eq!(result.intersecting(middle..middle + 4)[0].kind, K::String);
    assert!(result.diagnostics.is_empty());
}

#[test]
fn typescript_specific_keyword_color_is_lexical_only() {
    let source = normalized(TS_BYTES);
    let w = scan(TS, &source);
    let spans = text_spans(&w, &source);
    assert!(w.complete, "{:?}", w.diagnostics);
    for token in [
        (K::Keyword, "interface"),
        (K::Keyword, "readonly"),
        (K::Keyword, "type"),
        (K::Keyword, "infer"),
        (K::Keyword, "never"),
        (K::Keyword, "satisfies"),
        (K::Keyword, "bigint"),
        (K::Keyword, "number"),
        (K::Keyword, "private"),
        (K::Keyword, "as"),
        (K::Identifier, "набор"),
        (K::Number, "0b0011_0011n"),
        (K::Number, "12.34e-5"),
        (K::String, "\"猫🙂\""),
        (K::Operator, "/"),
    ] {
        assert!(spans.contains(&token), "{token:?}");
    }
    let same_word = "type";
    let vanilla = scan(JS, same_word);
    assert_eq!(
        text_spans(&vanilla, same_word),
        vec![(K::Identifier, "type")]
    );
    for lang in [JS, TS] {
        assert!(!lang.supports_structure());
        assert_eq!(
            analyze(lang, &source, &ACTIVE).unwrap_err(),
            Error::UnsupportedStructure
        );
        assert_eq!(
            folds(lang, &source, &ACTIVE).unwrap_err(),
            Error::UnsupportedStructure
        );
    }
}

#[test]
fn slash_and_angle_brackets_are_never_guessed_at_uncertain_boundaries() {
    for (lang, source, needle) in [
        (JS, "const obj = {} / 2;", "/ 2"),
        (
            JS,
            "const first = 1; await /lost/.test(incomplete);",
            "/lost",
        ),
        (JS, "if (condition) {}\n/[\\]/]/.test(notColored)", "/["),
        (JS, "const name = `before ${ { x: 1 } /a/ } after`;", "/a"),
        (
            JS,
            "let first = 'yes'; const el = <Box>fake text</Box>;",
            "<Box",
        ),
        (JS, "const view = <>fake</>;", "<>"),
        (TS, "const result = <Item>name;", "<Item"),
        (TS, "const x = foo<Bar> /2;", "/2"),
        (JS, "let real = 1; <!-- no claimed tokens", "<!--"),
        (JS, "const real = 1;\n--> no claimed tokens", "-->"),
    ] {
        let h = scan(lang, source);
        text_spans(&h, source);
        assert!(!h.complete, "{source}");
        assert_eq!(
            h.complete_until as usize,
            source.find(needle).unwrap(),
            "{source}"
        );
        assert_eq!(
            h.diagnostics[0].code,
            if lang == JS { "JS-LEX" } else { "TS-LEX" }
        );
    }
    let src = "x /= 3; if(x) /=/.test(y); 8 / 2; let ok = 3 < 5;";
    let h = scan(JS, src);
    let tokens = text_spans(&h, src);
    assert!(h.complete);
    assert!(tokens.contains(&(K::Operator, "/=")));
    assert!(tokens.contains(&(K::Literal, "/=/")));
    assert!(tokens.contains(&(K::Operator, "/")));
    assert!(tokens.contains(&(K::Operator, "<")));
    let src = "loop: while (ok) { break loop\u{2028}/ok/.test(never); }";
    let h = scan(JS, src);
    assert!(h.complete);
    assert!(text_spans(&h, src).contains(&(K::Literal, "/ok/")));
}

#[test]
fn incomplete_tokens_keep_only_verified_prefix_not_advanced_suffix() {
    for source in [
        "const good = 1; 'a\nconst lost = 3;",
        "const good = 1; /* unterminated docs \"",
        "const good = 1; /[broken/\nconst lost = 3;",
        "const good = 1; `unfinished \\` escape",
        "const good = 1; `x${y} tail",
        "const good = 1; `x${{ unmatched ) chars }`",
        "const good = 1; let x = 1__2;",
        "const good = 1; let x = 0o8;",
        "const good = 1; let x = 0x;",
        "const good = 1; let x = 0_4;",
        "const good = 1; let x = 1e+;",
        "const good = 1; let x = 1.2n;",
        "const good = 1; let x = 00n;",
        "const good = 1; let x = 1foo;",
        r"const good = 1; let \u{110000} = 2;",
        r"const good = 1; let x\u{1f642} = 2;",
        r"const good = 1; let \u0030 = 2;",
        r"const good = 1; let \uD800 = 2;",
    ] {
        let h = scan(JS, source);
        assert!(!h.complete, "{source}");
        assert!(h.complete_until < h.source_bytes, "{source}");
        let v = text_spans(&h, source);
        assert!(v.contains(&(K::Identifier, "good")));
        assert!(!v.contains(&(K::Identifier, "lost")));
    }
    let source = "`text ${café";
    let h = scan(TS, source);
    assert!(!h.complete);
    assert_eq!(h.complete_until as usize, source.len());
    assert!(text_spans(&h, source).contains(&(K::Identifier, "café")));
    let source = "`text ${1}";
    let h = scan(TS, source);
    text_spans(&h, source);
    assert!(!h.complete);
    assert_eq!(h.complete_until as usize, source.len());
}

#[test]
fn numeric_punctuation_and_unicode_line_break_boundaries() {
    let src = "1..toString(); .0 0n 0x1n 0O11 0b0 0xA_F 4.e+1 5.2_5 1e2_3 077 08.1 08e1;";
    let h = scan(JS, src);
    assert!(h.complete, "{:?}", h.diagnostics);
    let hits = text_spans(&h, src)
        .into_iter()
        .filter_map(|(k, text)| (k == K::Number).then_some(text))
        .collect::<Vec<_>>();
    assert_eq!(
        hits,
        [
            "1.", ".0", "0n", "0x1n", "0O11", "0b0", "0xA_F", "4.e+1", "5.2_5", "1e2_3", "077",
            "08.1", "08e1"
        ]
    );
    let src = "let\u{a0}文\u{200d} = 1; // 🙂\u{2028}let x = '猫\u{2028}🙂\u{2029}z'\u{feff};";
    let h = scan(JS, src);
    let hits = text_spans(&h, src);
    assert!(h.complete);
    assert!(hits.contains(&(K::Identifier, "文\u{200d}")));
    assert!(hits.contains(&(K::Comment, "// 🙂")));
    assert!(hits.contains(&(K::String, "'猫\u{2028}🙂\u{2029}z'")));
    let src = "const escape = 1;\u{1b}[31m rest";
    let h = scan(JS, src);
    assert!(!h.complete);
    assert_eq!(h.complete_until as usize, src.find('\u{1b}').unwrap());
    text_spans(&h, src);
    let src = "let\u{85}value = 1;";
    let h = scan(JS, src);
    assert_eq!(h.complete_until, 3);
    assert!(!h.complete);
    text_spans(&h, src);
}

#[test]
fn registry_dispatch_caps_and_cancel_are_explicit() {
    for (lang, files) in [
        (JS, ["one.JS", "x.mjs", "x.cjs"]),
        (TS, ["one.Ts", "module.mts", "types.d.cts"]),
    ] {
        for f in files {
            assert_eq!(detect(Path::new(f), ""), Some(lang));
        }
    }
    for f in ["view.jsx", "view.tsx", "config.json", "name.js.txt"] {
        assert_eq!(detect(Path::new(f), ""), None);
    }
    for lang in [JS, TS] {
        for s in ["a\rb", "\u{feff}a"] {
            assert_eq!(
                highlight(lang, s, &ACTIVE).unwrap_err(),
                Error::NonNormalized
            );
        }
        assert_eq!(
            highlight(lang, "const x = 1", &AtomicBool::new(true)).unwrap_err(),
            Error::Cancelled
        );
        assert!(matches!(
            highlight(lang, &"x".repeat(MAX_SOURCE_BYTES + 1), &ACTIVE),
            Err(Error::Limit(_))
        ));
        assert!(matches!(
            highlight(lang, &";".repeat(MAX_HIGHLIGHT_SPANS + 1), &ACTIVE),
            Err(Error::Limit(_))
        ));
        assert!(matches!(
            highlight(lang, &"`x${".repeat(130), &ACTIVE),
            Err(Error::Limit(_))
        ));
        let long = format!("/*{}*/", "x".repeat(MAX_SOURCE_BYTES - 4));
        let r = scan(lang, &long);
        assert!(r.complete);
        assert_eq!(text_spans(&r, &long), vec![(K::Comment, long.as_str())]);
    }
}

#[test]
fn every_unicode_scalar_prefix_and_small_malformed_fuzz_are_wire_safe() {
    for (lang, bytes) in [(JS, JS_BYTES), (TS, TS_BYTES)] {
        let source = normalized(bytes);
        for end in source
            .char_indices()
            .map(|(i, _)| i)
            .chain(std::iter::once(source.len()))
        {
            let prefix = &source[..end];
            let h = scan(lang, prefix);
            text_spans(&h, prefix);
        }
    }
    let pool = [
        "🚀", "ï", "α", "猫", "\u{2028}", "\\u{124", "\"", "'", "\\", "`", "${", "}", "[", "]",
        "(", "//", "/*", "*/", "...", ".5", "1e-", "\n", "/", "@@", "0", "&&", "__n", "0o9", "X",
        " ",
    ];
    let mut random = 0x457a29c82ffb1d3bu64;
    for l in 0..2048 {
        let mut src = String::new();
        for _ in 0..l % 55 {
            random ^= random << 13;
            random ^= random >> 7;
            random ^= random << 17;
            src.push_str(pool[(random % pool.len() as u64) as usize]);
        }
        let language = if l % 2 == 0 { JS } else { TS };
        let h = scan(language, &src);
        text_spans(&h, &src);
    }
}
