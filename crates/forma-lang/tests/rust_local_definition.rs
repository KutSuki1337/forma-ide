use forma_lang::{
    rust_local_definition, BindingKind, DefinitionError, DefinitionRange, DefinitionResult, Error,
    Language, NoDefinition, MAX_SOURCE_BYTES,
};
use forma_text::Document;
use serde_json::{json, Value};
use std::{
    io::Write,
    process::{Command, Output, Stdio},
    sync::atomic::AtomicBool,
};

static RUN: AtomicBool = AtomicBool::new(false);
const SOURCE: &str = concat!(
    "// Before spans: Ж猫🙂\n",
    "fn decoy(mut input: i32) -> i32 { input }\n",
    "pub fn active(mut input: i32, plain: i32) -> i32 {\n",
    "    let _mark = \"input, total; ö\";\n",
    "    // input total\n",
    "    let mut total: i32 = (input + plain) * 2;\n",
    "    return total;\n",
    "}\n"
);

fn byte(source: &str, phrase: &str) -> u32 {
    source.find(phrase).unwrap() as u32
}
fn after(source: &str, prefix: &str) -> u32 {
    byte(source, prefix) + prefix.len() as u32
}
fn last(source: &str, phrase: &str) -> u32 {
    source.rfind(phrase).unwrap() as u32
}
fn range(start: u32, name: &str) -> DefinitionRange {
    DefinitionRange {
        start,
        end: start + name.len() as u32,
    }
}
fn found(
    source: &str,
    query: u32,
    reference: DefinitionRange,
    definition: DefinitionRange,
    scope: DefinitionRange,
    binding: BindingKind,
) {
    let reply = rust_local_definition(source, query, &RUN).unwrap();
    assert_eq!(reply.schema_version, 1);
    assert_eq!(reply.language, Language::Rust);
    assert_eq!(reply.coordinate_system, "normalized-utf8-bytes;half-open");
    assert_eq!(reply.source_bytes, source.len() as u32);
    assert_eq!(reply.query_byte, query);
    assert_eq!(
        reply.result,
        DefinitionResult::Found {
            reference,
            definition,
            scope,
            binding
        }
    );
}
fn absent(source: &str, query: u32, reason: NoDefinition) {
    assert_eq!(
        rust_local_definition(source, query, &RUN).unwrap().result,
        DefinitionResult::NotFound { reason },
        "{source:?} at {query}"
    );
}

#[test]
fn targets_exact_uses_not_same_spelled_declarations_comments_or_other_functions() {
    let input = range(after(SOURCE, "= ("), "input");
    let parameter = range(after(SOURCE, "active(mut "), "input");
    let local_use = range(after(SOURCE, "return "), "total");
    let local_def = range(after(SOURCE, "let mut "), "total");
    let scope = DefinitionRange {
        start: byte(SOURCE, "fn active"),
        end: SOURCE.len() as u32 - 1,
    };
    found(
        SOURCE,
        input.start + 2,
        input,
        parameter,
        scope,
        BindingKind::Parameter,
    );
    found(
        SOURCE,
        local_use.start,
        local_use,
        local_def,
        scope,
        BindingKind::Assignment,
    );
    for at in [
        parameter.start,
        local_def.start,
        after(SOURCE, "// "),
        byte(SOURCE, "input, total;"),
        local_use.end,
        SOURCE.len() as u32,
    ] {
        absent(SOURCE, at, NoDefinition::NotAReference);
    }
    absent(
        SOURCE,
        after(SOURCE, "input + "),
        NoDefinition::NoLocalBinding,
    );
    let sibling = "fn first(mut item: i32) -> i32 { item }\nfn second() -> i32 { item }";
    absent(sibling, last(sibling, "item"), NoDefinition::NoLocalBinding);
}

#[test]
fn no_initializer_or_ambiguous_shadowing_jump_in_either_direction() {
    let src = "fn f() -> i32 { let mut sample = sample + 1; sample }";
    absent(src, after(src, "sample = "), NoDefinition::BeforeBinding);
    let src = "fn f() -> i32 { let keep = sample; let mut sample = 2; keep }";
    absent(src, after(src, "keep = "), NoDefinition::BeforeBinding);
    let src = "fn f(mut sample: i32) -> i32 { let keep = sample; let mut sample = 3; sample }";
    for at in [after(src, "keep = "), last(src, "sample")] {
        absent(src, at, NoDefinition::AmbiguousBinding);
    }
    let src = "fn f(mut sample: i32) -> i32 { let sample = 4; sample }";
    absent(src, last(src, "sample"), NoDefinition::AmbiguousBinding);
    let src = "fn f(mut first: i32, mut other: i32) -> i32 { first }";
    let edited = src.replace("{ first", "{ other");
    assert_eq!(src.len(), edited.len());
    let at = last(src, "first");
    let scope = DefinitionRange {
        start: 0,
        end: src.len() as u32,
    };
    found(
        src,
        at,
        range(at, "first"),
        range(after(src, "f(mut "), "first"),
        scope,
        BindingKind::Parameter,
    );
    found(
        &edited,
        at,
        range(at, "other"),
        range(after(&edited, ", mut "), "other"),
        scope,
        BindingKind::Parameter,
    );
}

#[test]
fn unsupported_aliases_attributes_patterns_and_scopes_fail_closed() {
    for source in [
        "fn f(mut item: i32) -> i32 { crate::item }",
        "fn f(mut item: i32) -> i32 { r#item }",
        "fn f(mut r#item: i32) -> i32 { item }",
        "fn f(mut café: i32) -> i32 { item }",
        "fn f(mut Item: i32) -> i32 { Item }",
        "fn f(mut /* gap */ item: i32) -> i32 { item }",
        "fn f(mut item: i32) -> i32 { object.item }",
        "fn f(mut item: i32) -> i32 { item.method() }",
        "fn f(mut item: i32) -> i32 { macro_name!(item) }",
        "fn f(mut item: i32) -> i32 { if true { item } else { item } }",
        "fn f(mut item: i32) -> i32 { let tail = item; noop!(); tail }",
        "fn f(mut item: i32) -> i32 { let x = || item; item }",
        "fn f(mut item: i32) -> i32 { fn nested() {} item }",
        "fn f(mut item: i32) -> i32 { let (mut another,) = (item,); item }",
        "fn f(mut item: i32) -> i32 { let mut another @ _ = item; item }",
        "fn f(mut item: i32) -> i32 { let mut local; item }",
        "fn f(mut item: i32) -> i32 { let Ok(other) = item else { return 0; }; item }",
        "fn f(mut item: i32) -> i32 { item += 2; item }",
        "fn f(mut item: i32) -> i32 { item = 2; item }",
        "fn f(mut item: i32) -> i32 { #[allow(unused)] let v = item; item }",
        "#[cfg(feature = \"foo\")] fn f(mut item: i32) -> i32 { item }",
        "#![no_std]\nfn f(mut item: i32) -> i32 { item }",
        "//! Docs\nfn f(mut item: i32) -> i32 { item }",
        "mod other; fn f(mut item: i32) -> i32 { item }",
        "const ITEM: i32 = 1; fn f(mut item: i32) -> i32 { item }",
        "impl T { fn f(mut item: i32) -> i32 { item } }",
        "async fn f(mut item: i32) -> i32 { item }",
        "fn f<T>(mut item: T) -> T { item }",
        "fn f(mut item: &i32) -> i32 { item }",
    ] {
        let at = source
            .rfind("item")
            .or_else(|| source.rfind("Item"))
            .unwrap() as u32;
        absent(source, at, NoDefinition::UnsupportedScope);
    }
    let later = "fn f(mut item: i32) -> i32 { let before = item; unsupported!(); before }";
    absent(
        later,
        after(later, "before = "),
        NoDefinition::UnsupportedScope,
    );
    let valid_then_invalid = "fn f(mut item: i32) -> i32 { item }\nfn broken(";
    absent(
        valid_then_invalid,
        last(valid_then_invalid, "item"),
        NoDefinition::ParseError,
    );
    let src = "fn f(mut item: i32) -> i32 { item + }";
    absent(src, last(src, "item"), NoDefinition::ParseError);
}

#[test]
fn normalized_utf8_ranges_preserve_original_utf16_and_mixed_endings() {
    let physical = SOURCE.replacen('\n', "\r\n", 1).replace("ö\";\n", "ö\";\r");
    for little_endian in [true, false] {
        let mut bytes = if little_endian {
            vec![255, 254]
        } else {
            vec![254, 255]
        };
        for unit in physical.encode_utf16() {
            bytes.extend(if little_endian {
                unit.to_le_bytes()
            } else {
                unit.to_be_bytes()
            });
        }
        let doc = Document::from_bytes(&bytes).unwrap();
        let normal = doc.text();
        assert_eq!(normal, SOURCE);
        let reference = range(after(SOURCE, "return "), "total");
        found(
            &normal,
            reference.start + 3,
            reference,
            range(after(SOURCE, "let mut "), "total"),
            DefinitionRange {
                start: byte(SOURCE, "fn active"),
                end: SOURCE.len() as u32 - 1,
            },
            BindingKind::Assignment,
        );
        assert_eq!(doc.to_bytes().unwrap(), bytes);
    }
    for at in [byte(SOURCE, "猫") + 1, SOURCE.len() as u32 + 1] {
        assert_eq!(
            rust_local_definition(SOURCE, at, &RUN).unwrap_err(),
            DefinitionError::InvalidOffset
        );
    }
    let bom = format!("\u{feff}{SOURCE}");
    for snapshot in [&physical, &bom] {
        assert_eq!(
            rust_local_definition(snapshot, 0, &RUN).unwrap_err(),
            DefinitionError::Source(Error::NonNormalized)
        );
    }
}

#[test]
fn source_token_delimiter_flat_chain_ast_and_cancel_budgets_are_hard() {
    let oversize = " ".repeat(MAX_SOURCE_BYTES + 1);
    assert!(matches!(
        rust_local_definition(&oversize, 0, &RUN),
        Err(DefinitionError::Source(Error::Limit(_)))
    ));
    let tokens = format!("fn f(mut x: i32) {{ {} x; }}", ";".repeat(16_384));
    let delimiters = format!(
        "fn f(mut x: i32) -> i32 {{ {}x{} }}",
        "(".repeat(64),
        ")".repeat(64)
    );
    let flat = format!("fn f(mut x: i32) -> i32 {{ {}x }}", "1 + ".repeat(200));
    let ast = format!("fn f(mut x: bool) -> bool {{ {}x }}", "! ".repeat(100));
    for (source, message) in [
        (&tokens, "Rust local binding token budget exceeded"),
        (&delimiters, "Rust local binding delimiter budget exceeded"),
        (&flat, "Rust local binding statement budget exceeded"),
        (&ast, "Rust local binding AST budget exceeded"),
    ] {
        assert_eq!(
            rust_local_definition(source, last(source, "x"), &RUN).unwrap_err(),
            DefinitionError::Source(Error::Limit(message))
        );
    }
    assert_eq!(
        rust_local_definition(SOURCE, 0, &AtomicBool::new(true)).unwrap_err(),
        DefinitionError::Source(Error::Cancelled)
    );
}

fn worker(language: &str, query: u32, source: &str) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_forma-lang"))
        .args(["definition-stdin", language, &query.to_string()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(source.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

#[test]
fn actual_worker_pipe_keeps_exact_coordinates_and_the_python_contract() {
    let query = after(SOURCE, "return ") + 1;
    let at = after(SOURCE, "let mut ");
    let reply = worker("rust", query, SOURCE);
    assert!(
        reply.status.success() && reply.stderr.is_empty() && reply.stdout.len() <= 4096,
        "{:?}: {}",
        reply.status,
        String::from_utf8_lossy(&reply.stderr)
    );
    let payload: Value = serde_json::from_slice(&reply.stdout).unwrap();
    assert_eq!(
        payload,
        json!({
            "schema_version": 1, "language": "rust", "coordinate_system": "normalized-utf8-bytes;half-open",
            "source_bytes": SOURCE.len(), "query_byte": query,
            "result": {
                "status":"found", "binding":"assignment",
                "reference":{"start":query-1,"end":query+4},
                "definition":{"start":at,"end":at+5},
                "scope":{"start":byte(SOURCE,"fn active"),"end":SOURCE.len()-1}
            }
        })
    );
    let python = "def f(arg):\n    return arg";
    let out = worker("python", last(python, "arg"), python);
    assert!(out.status.success());
    let got: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(got["language"], "python");
    assert_eq!(got["result"]["status"], "found");
    assert_eq!(got["result"]["definition"]["start"], byte(python, "arg"));
}
