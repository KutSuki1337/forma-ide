use forma_lang::{analyze, detect, Error, Kind, Language, Lookup, MAX_SOURCE_BYTES};
use std::path::Path;
use std::sync::atomic::AtomicBool;

mod support;
use support::normalized;

const RUST: &[u8] = include_bytes!("fixtures/outline.rs");
const PY: &[u8] = include_bytes!("fixtures/outline.py");
static RUN: AtomicBool = AtomicBool::new(false);
fn symbol<'a>(a: &'a forma_lang::Analysis, q: &str) -> &'a forma_lang::Symbol {
    match a.lookup(q) {
        Lookup::Found { symbol } => symbol,
        other => panic!("expected {q}: {other:?}"),
    }
}
fn assert_spans(src: &str, analysis: &forma_lang::Analysis) {
    assert!(
        analysis.diagnostics.is_empty(),
        "{:?}",
        analysis.diagnostics
    );
    assert!(!analysis.symbols.is_empty());
    for x in &analysis.symbols {
        let r = x.name_range;
        let id = &src[r.start.byte as usize..r.end.byte as usize];
        assert_eq!(
            id.strip_prefix("r#").unwrap_or(id),
            x.name,
            "{}",
            x.qualified
        );
        let before = &src[..r.start.byte as usize];
        assert_eq!(
            r.start.line as usize,
            before.bytes().filter(|b| *b == b'\n').count() + 1
        );
        assert_eq!(
            r.start.column as usize,
            before.rsplit('\n').next().unwrap().chars().count() + 1
        );
        assert!(
            x.declaration_range.start.byte <= r.start.byte
                && r.end.byte <= x.declaration_range.end.byte
        );
        assert_eq!(
            analysis.symbol_at(r.start.byte).unwrap().qualified,
            x.qualified
        );
    }
}
#[test]
fn rust_ast_ignores_literals_comments_macro_expansions_and_maps_declarations() {
    let source = normalized(RUST);
    let a = analyze(Language::Rust, &source, &RUN).unwrap();
    assert_spans(&source, &a);
    for (name, kind) in [
        ("дом", Kind::Module),
        ("дом::Окно", Kind::Struct),
        ("дом::Окно::ширина", Kind::Field),
        ("дом::Событие::Новый::код", Kind::Field),
        ("дом::Событие::Стоп", Kind::Variant),
        ("дом::Вид", Kind::Trait),
        ("дом::Вид::вид", Kind::Method),
        ("дом::<Окно as Вид>::вид", Kind::Method),
        ("дом::Окно::новое", Kind::AssociatedFunction),
        ("дом::Окно::жди", Kind::AsyncMethod),
        ("дом::Окно::рисуй::вложенная", Kind::Function),
        ("дом::Размер", Kind::Type),
        ("дом::Окно::МАКС", Kind::Const),
        ("дом::ВЫСОТА", Kind::Static),
        ("дом::рисунок", Kind::Macro),
        ("дом::type", Kind::Function),
    ] {
        assert_eq!(symbol(&a, name).kind, kind);
    }
    assert!(matches!(a.lookup("рисуй"),Lookup::Ambiguous{candidates} if candidates.len()==2));
    assert!(matches!(a.lookup("выдумка"), Lookup::NotFound));
    assert!(matches!(a.lookup("скрытая"), Lookup::NotFound));
}
#[test]
fn python_ast_ignores_noncode_distinguishes_methods_and_traverses_suites() {
    let source = normalized(PY);
    let a = analyze(Language::Python, &source, &RUN).unwrap();
    assert_spans(&source, &a);
    for (name, kind) in [
        ("Окно", Kind::Class),
        ("Окно.ширина", Kind::Field),
        ("Окно.рисуй", Kind::AsyncMethod),
        ("Окно.рисуй.поколение", Kind::Function),
        ("цвет", Kind::Variable),
        ("Запас", Kind::Class),
    ] {
        assert_eq!(symbol(&a, name).kind, kind);
    }
    assert!(matches!(a.lookup("рисуй"),Lookup::Ambiguous{candidates} if candidates.len()==2));
    for n in [
        "phantom",
        "Fake",
        "нет",
        "шаг",
        "a_module_that_must_never_be_loaded",
    ] {
        assert!(matches!(a.lookup(n), Lookup::NotFound));
    }
}
#[test]
fn shebang_raw_identifiers_unicode_strict_extension_and_scalar_columns() {
    let src = "#!/usr/bin/env run-ß\n#![allow(dead_code)]\n/*语*/ fn r#match() {}";
    let a = analyze(Language::Rust, src, &RUN).unwrap();
    assert_spans(src, &a);
    let s = symbol(&a, "match");
    assert_eq!(
        (s.name_range.start.line, s.name_range.start.column),
        (3, 10)
    );
    assert_eq!(
        detect(Path::new("program"), "#!/usr/bin/env -S python3.12 -I"),
        Some(Language::Python)
    );
    assert_eq!(detect(Path::new("example.PYI"), ""), Some(Language::Python));
    assert_eq!(detect(Path::new("script.sh"), "#!/usr/bin/python3"), None);
    assert_eq!(detect(Path::new("script"), "#!/usr/bin/notpython3"), None);
    assert_eq!(detect(Path::new("script"), "# python"), None);
}
#[test]
fn genuine_syntax_error_has_location_and_does_not_invent_symbols() {
    for (lang, s, code) in [
        (
            Language::Python,
            "прежнее = 1\nclass Broken(:\n",
            "PY-SYNTAX",
        ),
        (
            Language::Rust,
            "fn прежнее() {}\nfn second(,) {}",
            "RS-SYNTAX",
        ),
    ] {
        let a = analyze(lang, s, &RUN).unwrap();
        assert!(a.symbols.is_empty());
        let d = &a.diagnostics[0];
        assert_eq!(d.code, code);
        assert_eq!(d.range.start.line, 2);
        assert!(d.range.start.column > 1);
        assert!(!d.message.is_empty());
        assert_eq!(d.severity, "error");
    }
}
#[test]
fn limits_and_cancellation_are_distinct_from_syntax_errors() {
    assert_eq!(
        analyze(Language::Python, "pass", &AtomicBool::new(true)).unwrap_err(),
        Error::Cancelled
    );
    assert_eq!(
        analyze(Language::Python, "\u{feff}pass", &RUN).unwrap_err(),
        Error::NonNormalized
    );
    assert_eq!(
        analyze(Language::Rust, "\r\n", &RUN).unwrap_err(),
        Error::NonNormalized
    );
    assert!(matches!(
        analyze(Language::Rust, &" ".repeat(MAX_SOURCE_BYTES + 1), &RUN),
        Err(Error::Limit(_))
    ));
    assert!(matches!(
        analyze(
            Language::Python,
            &format!("{}0{}", "(".repeat(200), ")".repeat(200)),
            &RUN
        ),
        Err(Error::Limit(_))
    ));
    assert!(matches!(
        analyze(
            Language::Rust,
            &format!("fn f(){{let _={}0{};}}", "(".repeat(200), ")".repeat(200)),
            &RUN
        ),
        Err(Error::Limit(_))
    ));
}

#[test]
fn anchored_root_name_resolves_but_short_lookup_stays_ambiguous() {
    for (lang, code, root) in [
        (Language::Python, PY, ".рисуй"),
        (Language::Rust, RUST, "::рисуй"),
    ] {
        let a = analyze(lang, &normalized(code), &RUN).unwrap();
        assert_eq!(symbol(&a, root).qualified, "рисуй");
        assert!(matches!(a.lookup("рисуй"), Lookup::Ambiguous { .. }));
    }
    let input = "#! /* ordinary comment */ [not_an_attribute(,)]\nfn f(){}";
    let a = analyze(Language::Rust, input, &RUN).unwrap();
    // syn does not interpret custom attribute contents (no macro expansion).
    assert_eq!(symbol(&a, "f").name_range.start.line, 2);
    assert_eq!(detect(Path::new("x"), "#!/usr/bin/python3..2"), None);
}

#[test]
fn editor_decodes_crlf_fixtures_to_identical_symbol_and_lexical_coordinates() {
    use forma_lang::highlight::highlight;
    for (language, raw) in [(Language::Rust, RUST), (Language::Python, PY)] {
        let lf = normalized(raw);
        let crlf = lf.replace('\n', "\r\n");
        assert!(crlf.contains("\r\n"));
        assert_ne!(lf.as_bytes(), crlf.as_bytes());
        assert_eq!(
            analyze(language, &crlf, &RUN).unwrap_err(),
            Error::NonNormalized
        );
        assert_eq!(
            highlight(language, &crlf, &RUN).unwrap_err(),
            Error::NonNormalized
        );
        let doc = forma_text::Document::from_bytes(crlf.as_bytes()).unwrap();
        assert_eq!(doc.to_bytes().unwrap(), crlf.as_bytes());
        let decoded = doc.text();
        assert_eq!(decoded, lf);
        let syntax = |src| serde_json::to_value(analyze(language, src, &RUN).unwrap()).unwrap();
        let colors = |src| serde_json::to_value(highlight(language, src, &RUN).unwrap()).unwrap();
        assert_eq!(syntax(&lf), syntax(&decoded));
        assert_eq!(colors(&lf), colors(&decoded));
    }
}
