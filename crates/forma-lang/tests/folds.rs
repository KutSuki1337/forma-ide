use forma_lang::{
    folds::{folds, FoldKind as K, FoldRange, Folding, MAX_FOLD_RANGES},
    Error, Language, MAX_SOURCE_BYTES,
};
use std::sync::atomic::AtomicBool;

mod support;
use support::normalized;

const RUST: &[u8] = include_bytes!("fixtures/folds.rs");
const PYTHON: &[u8] = include_bytes!("fixtures/folds.py");
static RUN: AtomicBool = AtomicBool::new(false);

fn text<'a>(s: &'a str, r: &FoldRange) -> &'a str {
    &s[r.start_byte as usize..r.end_byte as usize]
}
fn cover<'a>(f: &'a Folding, s: &str, kind: K, start: &str) -> &'a FoldRange {
    f.ranges
        .iter()
        .find(|r| r.kind == kind && text(s, r).starts_with(start))
        .unwrap_or_else(|| panic!("missing {kind:?} {start}: {f:?}"))
}
fn invariant(s: &str, f: &Folding) {
    assert_eq!(f.schema_version, 1);
    assert_eq!(f.source_bytes as usize, s.len());
    assert!(s.is_char_boundary(f.complete_until as usize));
    assert_eq!(f.complete, f.diagnostics.is_empty());
    assert!(f
        .ranges
        .windows(2)
        .all(|p| p[0].start_byte < p[1].start_byte
            || p[0].start_byte == p[1].start_byte && p[0].end_byte >= p[1].end_byte));
    for (i, r) in f.ranges.iter().enumerate() {
        assert!(r.start_byte < r.end_byte && r.end_byte <= f.complete_until);
        let chunk = text(s, r);
        let first = 1 + s[..r.start_byte as usize]
            .bytes()
            .filter(|b| *b == b'\n')
            .count();
        let last = first
            + chunk.as_bytes()[..chunk.len() - 1]
                .iter()
                .filter(|b| **b == b'\n')
                .count();
        assert_eq!((r.start_line as usize, r.end_line as usize), (first, last));
        assert!(r.start_line < r.end_line);
        for nested in f.ranges[i + 1..]
            .iter()
            .take_while(|n| n.start_byte < r.end_byte)
        {
            assert!(
                nested.end_byte <= r.end_byte,
                "crossing {r:?} and {nested:?}"
            );
        }
    }
    for d in &f.diagnostics {
        assert!(s.get(d.start_byte as usize..d.end_byte as usize).is_some());
    }
}

#[test]
fn rust_multiline_blocks_groups_doc_comments_nested_comments_and_strings_are_real_tokens() {
    let source = normalized(RUST);
    let r = folds(Language::Rust, &source, &RUN).unwrap();
    invariant(&source, &r);
    assert!(r.complete);
    assert_eq!(r.ranges.len(), 8, "{r:?}");
    let doc_line = cover(&r, &source, K::DocComment, "//! Подсказка");
    let doc_block = cover(&r, &source, K::DocComment, "/*! Внешний");
    let module = cover(&r, &source, K::Block, "{\n    fn цвет()");
    let function = cover(&r, &source, K::Block, "{\n        // first ordinary line");
    let line_comments = cover(&r, &source, K::Comment, "// first ordinary line");
    let array = cover(&r, &source, K::Group, "[\n            42");
    let raw = cover(&r, &source, K::String, "br###\"example");
    let branch = cover(&r, &source, K::Block, "{\n            drop(raw);");
    assert_eq!((doc_line.start_line, doc_line.end_line), (2, 3));
    assert!(text(&source, doc_block).contains("/* вложенный"));
    assert!(text(&source, line_comments).ends_with("second ordinary line )"));
    for inner in [line_comments, array, raw, branch] {
        assert!(module.start_byte < function.start_byte);
        assert!(
            function.start_byte < inner.start_byte
                && inner.end_byte < function.end_byte
                && function.end_byte < module.end_byte
        );
    }
    assert!(text(&source, raw).contains("fn imaginary()"));
    assert!(!r.ranges.iter().any(|g| g.start_byte >= raw.start_byte
        && g.end_byte <= raw.end_byte
        && g.kind != K::String));
}

#[test]
fn python_signatures_suites_if_else_match_try_and_comment_runs_have_exact_extents() {
    let source = normalized(PYTHON);
    let r = folds(Language::Python, &source, &RUN).unwrap();
    invariant(&source, &r);
    assert!(r.complete, "{r:?}");
    let class = cover(&r, &source, K::Block, ":\n    async def");
    let method = cover(&r, &source, K::Block, ":\n        if шаг:");
    let branch = cover(&r, &source, K::Block, ":\n            data = [");
    let array = cover(&r, &source, K::Group, "[\n                {\"paren\"");
    let tail_comments = cover(&r, &source, K::Comment, "# class-level trailing comment!");
    let string = cover(&r, &source, K::String, "r\"\"\"first # not a comment");
    let doc = cover(&r, &source, K::String, "\"\"\"A docstring, not real code:");
    let class_sig = cover(&r, &source, K::Group, "(\n    object,");
    let method_sig = cover(&r, &source, K::Group, "(\n        self");
    let _ = cover(&r, &source, K::Block, ":\n            return None");
    let _ = cover(&r, &source, K::Block, ":\n    case 0:");
    let case = cover(&r, &source, K::Block, ":\n        pass");
    let _ = cover(&r, &source, K::Block, ":\n    print(\")\")");
    let _ = cover(&r, &source, K::Block, ":\n    print(\"all done\")");
    assert_eq!(
        (class.start_line, method.start_line, branch.start_line),
        (9, 13, 14)
    );
    assert!(class_sig.end_byte <= class.start_byte && method_sig.end_byte <= method.start_byte);
    assert!(class.start_byte < method.start_byte && method.end_byte < class.end_byte);
    assert!(
        branch.start_byte < array.start_byte
            && array.end_byte < string.start_byte
            && string.end_byte <= branch.end_byte
    );
    assert_eq!(tail_comments.end_byte, class.end_byte);
    assert_eq!(case.end_line, 29);
    assert!(!r
        .ranges
        .iter()
        .any(|g| g.start_byte > doc.start_byte && g.end_byte <= doc.end_byte));
    assert!(text(&source, class).ends_with("# same-level trailing comment."));
    assert!(r
        .ranges
        .iter()
        .filter(|f| f.kind == K::Block)
        .all(|f| !text(&source, f).starts_with(": pass")));
    assert!(r
        .ranges
        .iter()
        .all(|f| !text(&source, f).starts_with("#!/")));
}

#[test]
fn malformed_suffix_does_not_invent_ranges_but_keeps_closed_children() {
    let src = "fn kept(){\n    step();\n}\nfn missing(){\n    if on {\n        keep();\n    }";
    let r = folds(Language::Rust, src, &RUN).unwrap();
    invariant(src, &r);
    assert!(!r.complete);
    assert_eq!(r.complete_until as usize, src.len());
    assert_eq!(r.diagnostics[0].code, "RS-FOLD-UNCLOSED-DELIMITER");
    assert_eq!(r.ranges.len(), 2);
    assert!(r.ranges.iter().all(|f| f.start_line != 4));
    let src = "fn kept(){\n    step();\n}\nfn malformed(){ ]\n\nfn not_trusted(){\n    step();\n}";
    let r = folds(Language::Rust, src, &RUN).unwrap();
    invariant(src, &r);
    assert_eq!(r.diagnostics[0].code, "RS-FOLD-DELIMITER");
    assert_eq!(r.complete_until as usize, src.find(']').unwrap());
    assert_eq!(r.ranges.len(), 1);
    let src = "fn kept(){\n    step();\n}\n/* missing\nfn phantom(){\n}";
    let r = folds(Language::Rust, src, &RUN).unwrap();
    invariant(src, &r);
    assert_eq!(r.complete_until as usize, src.find("/*").unwrap());
    assert_eq!(r.diagnostics[0].code, "RS-FOLD-UNCLOSED-COMMENT");
    assert_eq!(r.ranges.len(), 1);

    let src =
        "def kept():\n    return 32\nanchor=0\nbad = r\"\"\"unfinished\ndef phantom():\n    pass";
    let p = folds(Language::Python, src, &RUN).unwrap();
    invariant(src, &p);
    assert_eq!(p.diagnostics[0].code, "PY-FOLD-LEXICAL");
    assert_eq!(p.ranges.len(), 1);
    assert!(text(src, &p.ranges[0]).ends_with("return 32"));
    assert!(p.complete_until as usize <= src.find("r\"\"\"").unwrap());
    for (src, code) in [
        ("if x:\n# comment\n", "PY-FOLD-MISSING-SUITE"),
        ("def f():\npass\n", "PY-FOLD-MISSING-SUITE"),
        ("x=3\n    bad=33\n", "PY-FOLD-UNEXPECTED-INDENT"),
        ("x=[\n    1\n)\n", "PY-FOLD-DELIMITER"),
    ] {
        let p = folds(Language::Python, src, &RUN).unwrap();
        invariant(src, &p);
        assert_eq!(p.diagnostics[0].code, code, "{src}: {p:?}");
        assert!(p.ranges.is_empty());
    }
}

#[test]
fn distinct_code_lines_and_single_line_comments_are_not_folds() {
    let rust="fn f() { let x = 1; } // inline\n// only, then gap\n\n// only\n    // different indentation\n";
    let python="def f(): return '}' # inline\n# single\n\n# single, gap\n    # comment-only indentation, not a suite\n";
    for (l, s) in [(Language::Rust, rust), (Language::Python, python)] {
        let f = folds(l, s, &RUN).unwrap();
        invariant(s, &f);
        assert!(f.complete, "{f:?}");
        assert!(f.ranges.is_empty(), "{f:?}");
    }
}

#[test]
fn every_unicode_scalar_prefix_while_typing_has_valid_fold_intervals() {
    for (language, raw) in [(Language::Rust, RUST), (Language::Python, PYTHON)] {
        let s = normalized(raw);
        for end in s
            .char_indices()
            .map(|(i, _)| i)
            .chain(std::iter::once(s.len()))
        {
            let at = &s[..end];
            let fold =
                folds(language, at, &RUN).unwrap_or_else(|e| panic!("{language:?} at {end}: {e}"));
            invariant(at, &fold);
        }
    }
}

#[test]
fn source_fold_count_nesting_and_cancellation_have_explicit_limits() {
    assert_eq!(
        folds(Language::Rust, "", &AtomicBool::new(true)).unwrap_err(),
        Error::Cancelled
    );
    for s in ["\u{feff}x", "a\r\nb"] {
        assert_eq!(
            folds(Language::Python, s, &RUN).unwrap_err(),
            Error::NonNormalized
        );
    }
    assert!(matches!(
        folds(Language::Rust, &" ".repeat(MAX_SOURCE_BYTES + 1), &RUN),
        Err(Error::Limit(_))
    ));
    assert!(matches!(
        folds(Language::Rust, &"[\n]\n".repeat(MAX_FOLD_RANGES + 1), &RUN),
        Err(Error::Limit(_))
    ));
    for language in [Language::Rust, Language::Python] {
        let s = format!("{}0{}", "[".repeat(200), "]".repeat(200));
        assert!(matches!(folds(language, &s, &RUN), Err(Error::Limit(_))));
    }
}

#[test]
fn rust_code_folds_match_independent_syn_delimiter_ranges_on_valid_fixture() {
    use syn::{
        visit::{self, Visit},
        Block, ExprArray, ItemMod,
    };
    #[derive(Default)]
    struct FromTree(Vec<(K, u32, u32)>);
    impl FromTree {
        fn add(&mut self, kind: K, span: proc_macro2::extra::DelimSpan) {
            let from = span.open().byte_range().start;
            let to = span.close().byte_range().end;
            self.0.push((kind, from as u32, to as u32));
        }
    }
    impl<'ast> Visit<'ast> for FromTree {
        fn visit_block(&mut self, v: &'ast Block) {
            self.add(K::Block, v.brace_token.span);
            visit::visit_block(self, v);
        }
        fn visit_item_mod(&mut self, v: &'ast ItemMod) {
            if let Some((braces, _)) = &v.content {
                self.add(K::Block, braces.span);
            }
            visit::visit_item_mod(self, v);
        }
        fn visit_expr_array(&mut self, v: &'ast ExprArray) {
            self.add(K::Group, v.bracket_token.span);
            visit::visit_expr_array(self, v);
        }
    }
    let raw = normalized(RUST);
    let source = raw.split_once('\n').unwrap().1;
    let ast = syn::parse_file(source).unwrap();
    let mut oracle = FromTree::default();
    oracle.visit_file(&ast);
    oracle
        .0
        .retain(|(_, a, b)| source.as_bytes()[*a as usize..*b as usize].contains(&b'\n'));
    oracle.0.sort_unstable_by_key(|(_, a, b)| (*a, *b));
    let f = folds(Language::Rust, source, &RUN).unwrap();
    assert!(f.complete);
    let real = f
        .ranges
        .iter()
        .filter(|r| matches!(r.kind, K::Block | K::Group))
        .map(|r| (r.kind, r.start_byte, r.end_byte))
        .collect::<Vec<_>>();
    assert_eq!(real, oracle.0);
    assert_eq!(real.len(), 4);
}
