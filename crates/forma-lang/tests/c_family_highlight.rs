use forma_lang::{
    analyze, detect,
    folds::folds,
    highlight::{highlight, Highlight, LexKind as K, MAX_HIGHLIGHT_SPANS},
    Error, Language, MAX_SOURCE_BYTES,
};
use std::{path::Path, sync::atomic::AtomicBool};

mod support;
use support::normalized;
static GO: AtomicBool = AtomicBool::new(false);
const C: Language = Language::C;
const CPP: Language = Language::Cpp;
const C_SRC: &[u8] = include_bytes!("fixtures/colors.c");
const CPP_SRC: &[u8] = include_bytes!("fixtures/colors.cpp");

fn scan(language: Language, source: &str) -> Highlight {
    highlight(language, source, &GO).unwrap()
}
fn tokens<'a>(h: &Highlight, source: &'a str) -> Vec<(K, &'a str)> {
    assert_eq!(h.source_bytes as usize, source.len());
    assert!(source.is_char_boundary(h.complete_until as usize));
    assert!(h.spans.windows(2).all(|t| t[0].end <= t[1].start));
    if h.complete {
        assert_eq!(h.complete_until, h.source_bytes);
        assert!(h.diagnostics.is_empty());
    } else {
        assert_eq!(h.diagnostics.len(), 1);
        let d = &h.diagnostics[0];
        assert!(source.get(d.start as usize..d.end as usize).is_some());
        assert!(d.message.chars().all(|c| !c.is_control()));
        assert_eq!(d.code, if h.language == C { "C-LEX" } else { "CPP-LEX" });
    }
    h.spans
        .iter()
        .map(|t| {
            assert!(t.start < t.end && t.end <= h.complete_until);
            (t.kind, &source[t.start as usize..t.end as usize])
        })
        .collect()
}

#[test]
fn c23_preprocessing_tokens_have_original_byte_spans_without_expansion() {
    let source = normalized(C_SRC);
    let h = scan(C, &source);
    assert!(h.complete, "{:?}", h.diagnostics);
    let lex = tokens(&h, &source);
    for (kind, text) in [
        (K::DocComment, "/** 文: partial C23 lexical tokens. */"),
        (
            K::Comment,
            "/\\\n/ continued line note 猫 \\\nnext physical row is still a comment",
        ),
        (K::Keyword, "co\\\nnst"),
        (K::Keyword, "_BitInt"),
        (K::Identifier, "café"),
        (K::Identifier, r"咖\u00E9"),
        (K::Number, "0b1101'0001uwb"),
        (K::Number, ".5e-2"),
        (K::Number, "0x1.fp+2"),
        (
            K::String,
            "u8\"\\\"quoted\\\" /* text */ 雪 \\\nsecond row\"",
        ),
        (K::Character, "u8'Z'"),
        (K::Identifier, "R"),
        (K::String, "\"(syntax)\""),
        (K::Operator, "%:"),
        (K::Operator, "%:%:"),
        (K::Keyword, "define"),
        (K::Comment, "/* block\ninside a directive */"),
        (K::Number, "99"),
        (K::Keyword, "in\\\nclude"),
        (K::String, "<private/do_not_open.h>"),
        (K::Keyword, "embed"),
        (K::String, "\"must-not-read.bin\""),
        (K::Keyword, "bool"),
        (K::Literal, "true"),
        (K::Identifier, "and"),
    ] {
        assert!(lex.contains(&(kind, text)), "missing {kind:?}: {text:?}");
    }
    let at = source.find("second row").unwrap() as u32;
    assert_eq!(h.intersecting(at..at + 5).len(), 1);
    assert_eq!(h.intersecting(at..at + 5)[0].kind, K::String);
    let bad_fake = "inside";
    assert!(!lex.contains(&(K::Identifier, bad_fake)));
}

#[test]
fn cpp_raw_string_reverts_splicing_and_uses_its_true_delimiter() {
    let source = normalized(CPP_SRC);
    let h = scan(CPP, &source);
    assert!(h.complete, "{:?}", h.diagnostics);
    let lex = tokens(&h, &source);
    for (kind, text) in [
        (K::Keyword, "namespace"),
        (K::Identifier, "κ"),
        (K::Number, "0xCA'FE"),
        (K::String, "\"must-not-open.hpp\""),
        (K::String, "<need/no_lookup.hpp>"),
        (K::String, "\"\"_tag"),
        (
            K::String,
            "u8R\\\n\"TAG(head 猫 )TA\\\nG\" is not the end // this is literal\nactual )TAG\"_tag",
        ),
        (K::String, "L\"wide \\\"quote\\\"\""),
        (K::String, r#"R"(raw \n; // not a comment)""#),
        (K::Character, "U'界'"),
        (K::Number, "0x1.f4p-9"),
        (K::Operator, "and"),
        (K::Operator, "not"),
        (K::Operator, "<=>"),
        (K::Operator, "<"),
        (K::Operator, "::"),
    ] {
        assert!(lex.contains(&(kind, text)), "missing {kind:?}: {text:?}");
    }
    assert!(!lex.contains(&(K::Punctuation, "<:")));
    assert!(!lex.contains(&(K::Identifier, "actual")));
    let cp = source.find("not the end").unwrap() as u32;
    let visible = h.intersecting(cp..cp + 1);
    assert_eq!(visible.len(), 1);
    assert_eq!(visible[0].kind, K::String);
    let limit = "R\"0123456789ABCDEF(ends)0123456789ABCDEF\"";
    let exact = scan(CPP, limit);
    assert_eq!(tokens(&exact, limit), vec![(K::String, limit)]);
    let illegal = "R\"0123456789ABCDEFG(ends)0123456789ABCDEFG\"";
    assert!(!scan(CPP, illegal).complete);
}

#[test]
fn splices_in_every_ordinary_token_are_projected_to_physical_hulls() {
    let text = "#de\\\nfine o 1e\\\n+03\n/\\\n* block 猫 *\\\n/\nconst char *x = \"α\\\nβ\"; // note \\\n next\nint a+\\\n=2;";
    for lang in [C, CPP] {
        let h = scan(lang, text);
        assert!(h.complete);
        let tok = tokens(&h, text);
        for (k, v) in [
            (K::Keyword, "de\\\nfine"),
            (K::Number, "1e\\\n+03"),
            (K::Comment, "/\\\n* block 猫 *\\\n/"),
            (K::String, "\"α\\\nβ\""),
            (K::Comment, "// note \\\n next"),
            (K::Operator, "+\\\n="),
        ] {
            assert!(tok.contains(&(k, v)), "{lang:?} {k:?} {v:?}");
        }
    }
    let text = "// case: extra horizontal whitespace \\ \t\ncontinued\nint token;";
    let h = scan(CPP, text);
    assert!(h.complete);
    assert!(tokens(&h, text).contains(&(
        K::Comment,
        "// case: extra horizontal whitespace \\ \t\ncontinued"
    )));
    let c = scan(C, text);
    assert!(!c.complete);
    assert_eq!(c.complete_until as usize, text.find('\\').unwrap());
    assert_eq!(
        tokens(&c, text),
        vec![(K::Comment, "// case: extra horizontal whitespace ")]
    );
    let candidate = "int previous = 1;\nco\\ \nnst int joined;";
    let cpp = scan(CPP, candidate);
    assert!(cpp.complete);
    assert!(tokens(&cpp, candidate).contains(&(K::Keyword, "co\\ \nnst")));
    let c = scan(C, candidate);
    assert!(!c.complete);
    assert_eq!(c.complete_until as usize, candidate.find("co").unwrap());
    assert!(!tokens(&c, candidate).contains(&(K::Identifier, "co")));
}

#[test]
fn common_tokens_are_distinct_between_c_and_cpp_and_use_maximal_munch() {
    let src = ":: a->*b . * c <=> d and concept _Generic constexpr 0xE+xyz .5 1'2 0x1.fP+4";
    let a = tokens(&scan(C, src), src);
    let b = tokens(&scan(CPP, src), src);
    for v in ["::", "0xE+xyz", ".5", "1'2", "0x1.fP+4"] {
        assert!(a.iter().any(|(_, t)| *t == v));
        assert!(b.iter().any(|(_, t)| *t == v));
    }
    for token in [
        (K::Operator, "->*"),
        (K::Operator, "<=>"),
        (K::Operator, "and"),
        (K::Keyword, "concept"),
        (K::Identifier, "_Generic"),
    ] {
        assert!(b.contains(&token));
    }
    for token in [
        (K::Operator, "->"),
        (K::Operator, "<="),
        (K::Identifier, "and"),
        (K::Identifier, "concept"),
        (K::Keyword, "_Generic"),
    ] {
        assert!(a.contains(&token));
    }
    let src = r"int \u03B1\U00004E2D = 1; int α2 = 2;";
    for lang in [C, CPP] {
        let h = scan(lang, src);
        assert!(h.complete);
        assert!(tokens(&h, src).contains(&(K::Identifier, r"\u03B1\U00004E2D")));
    }
    let extended = r"int \u{3b1} = 1;";
    assert!(scan(CPP, extended).complete);
    assert!(!scan(C, extended).complete);
}

#[test]
fn partial_unknown_and_malformed_contexts_leave_unverified_tail_plain() {
    for (lang, source, needle) in [
        (C, "const good = 1; /* 猫 unfinished\nint never", "/*"),
        (C, "const good = 1; u8\"bad\nint never", "u8\""),
        (C, "const good = 1; '\\", "'"),
        (
            C,
            "const good = 1;\n#include <unterminated\nint never",
            "<unterminated",
        ),
        (
            CPP,
            "const good = 1;\n#pragma vendor <header>\nint never",
            "<header",
        ),
        (
            CPP,
            "const good = 1;\nexport import <unit>;\nint never",
            "<unit",
        ),
        (
            CPP,
            "const good = 1;\n#embed <extension>\nint never",
            "<extension",
        ),
        (
            CPP,
            "const good = 1;\nR\"TAG(nothing )WRONG\"\nint never",
            "R\"",
        ),
        (CPP, "const good = 1;\nR\"A\\\nB(foo)AB\"", "R\""),
        (CPP, "const good = 1;\nR\"猫(x)猫\"", "R\""),
        (C, r"const good = 1; int \uD800 = 0;", r"\uD800"),
        (CPP, r"const good = 1; int \N{NOT_SUPPORTED} = 0;", r"\N"),
    ] {
        let got = scan(lang, source);
        let lexed = tokens(&got, source);
        assert!(!got.complete, "{source}");
        assert_eq!(
            got.complete_until as usize,
            source.find(needle).unwrap(),
            "{source}"
        );
        assert!(lexed.contains(&(K::Identifier, "good")));
        assert!(!lexed.contains(&(K::Identifier, "never")));
    }
}

#[test]
fn no_structural_capability_or_default_header_election() {
    assert_eq!(detect(Path::new("one.c"), ""), Some(C));
    for name in [
        "one.CC",
        "two.cpp",
        "path.cxx",
        "uncertain.hh",
        "prefix.HPP",
        "footer.hxx",
    ] {
        assert_eq!(detect(Path::new(name), ""), Some(CPP));
    }
    for name in [
        "one.C",
        "legacy.h",
        "path.H",
        "body.inl",
        "unknown.cppm",
        "literal.c.txt",
    ] {
        assert_eq!(detect(Path::new(name), "#include <iostream>"), None);
    }
    for (language, arg) in [(C, "c"), (CPP, "cpp")] {
        assert_eq!(Language::from_worker_arg(arg), Some(language));
        assert!(!language.supports_structure());
        assert_eq!(
            analyze(language, "int a;", &GO).unwrap_err(),
            Error::UnsupportedStructure
        );
        assert_eq!(
            folds(language, "int a;", &GO).unwrap_err(),
            Error::UnsupportedStructure
        );
    }
}

#[test]
fn cancellation_limits_and_scalar_prefixes_never_split_a_range() {
    for lang in [C, CPP] {
        assert_eq!(
            highlight(lang, "x", &AtomicBool::new(true)).unwrap_err(),
            Error::Cancelled
        );
        for raw in ["a\rb", "\u{feff}a"] {
            assert_eq!(highlight(lang, raw, &GO).unwrap_err(), Error::NonNormalized);
        }
        assert!(matches!(
            highlight(lang, &" ".repeat(MAX_SOURCE_BYTES + 1), &GO),
            Err(Error::Limit(_))
        ));
        assert!(matches!(
            highlight(lang, &";".repeat(MAX_HIGHLIGHT_SPANS + 1), &GO),
            Err(Error::Limit(_))
        ));
        let long = format!("/*{}*/", ")".repeat(MAX_SOURCE_BYTES - 4));
        let h = scan(lang, &long);
        assert!(h.complete);
        assert_eq!(tokens(&h, &long), vec![(K::Comment, long.as_str())]);
    }
    let exact = format!(
        "R\"abcdefghijklmnop({})abcdefghijklmnop\"",
        ")abcdefghijklmno".repeat(60_000)
    );
    let h = scan(CPP, &exact);
    assert!(h.complete);
    assert_eq!(tokens(&h, &exact), vec![(K::String, exact.as_str())]);
    for (lang, bytes) in [(C, C_SRC), (CPP, CPP_SRC)] {
        let source = normalized(bytes);
        for end in source
            .char_indices()
            .map(|(i, _)| i)
            .chain(std::iter::once(source.len()))
        {
            let prefix = &source[..end];
            tokens(&scan(lang, prefix), prefix);
        }
    }
}
