use forma_lang::{
    python_local_definition, BindingKind, DefinitionError, DefinitionRange, DefinitionResult,
    Error, Language, NoDefinition, MAX_SOURCE_BYTES,
};
use forma_text::Document;
use std::sync::atomic::AtomicBool;

static LIVE: AtomicBool = AtomicBool::new(false);

fn byte(source: &str, needle: &str) -> u32 {
    source.find(needle).unwrap() as u32
}
fn last(source: &str, needle: &str) -> u32 {
    source.rfind(needle).unwrap() as u32
}
fn found(
    source: &str,
    at: u32,
) -> (
    DefinitionRange,
    DefinitionRange,
    DefinitionRange,
    BindingKind,
) {
    let reply = python_local_definition(source, at, &LIVE).unwrap();
    assert_eq!(reply.language, Language::Python);
    assert_eq!(reply.schema_version, 1);
    assert_eq!(reply.source_bytes, source.len() as u32);
    assert_eq!(reply.query_byte, at);
    assert_eq!(reply.coordinate_system, "normalized-utf8-bytes;half-open");
    match reply.result {
        DefinitionResult::Found {
            reference,
            definition,
            scope,
            binding,
        } => (reference, definition, scope, binding),
        _ => panic!("missing binding for {at}: {reply:?}"),
    }
}
fn miss(source: &str, query: u32, reason: NoDefinition) {
    assert_eq!(
        python_local_definition(source, query, &LIVE)
            .unwrap()
            .result,
        DefinitionResult::NotFound { reason },
        "{source:?} at {query}"
    );
}
fn spelling(source: &str, range: DefinitionRange) -> &str {
    &source[range.start as usize..range.end as usize]
}

#[test]
fn exact_parameters_and_plain_assignment_use_only_the_active_function() {
    let source = concat!(
        "# Sample: Ж猫🙂\n",
        "def unrelated(lead): return lead\n\n",
        "def active(lead: str, /, count=3, *parts, suffix='é', **named):\n",
        "    \"\"\"lead occurs in the docstring too\"\"\"\n",
        "    marker = 'Ж猫🙂'; computed = count + 1\n",
        "    return [lead, computed and count, parts, suffix, named]"
    );
    let active = byte(source, "def active");
    for (name, definition, binding) in [
        ("lead", byte(source, "lead: str"), BindingKind::Parameter),
        ("count", byte(source, "count=3"), BindingKind::Parameter),
        (
            "parts",
            byte(source, "parts, suffix"),
            BindingKind::Parameter,
        ),
        ("suffix", byte(source, "suffix='é'"), BindingKind::Parameter),
        ("named", byte(source, "named):"), BindingKind::Parameter),
        (
            "computed",
            byte(source, "computed = count"),
            BindingKind::Assignment,
        ),
    ] {
        let start = last(source, name);
        let (r, d, s, kind) = found(source, start + 1);
        assert_eq!((r.start, spelling(source, r)), (start, name));
        assert_eq!((d.start, spelling(source, d)), (definition, name));
        assert_eq!(s.start, active);
        assert!(s.start < d.start && d.end < r.start && r.end <= s.end);
        assert_eq!(kind, binding);
    }
    let use_in_assignment = byte(source, "count + 1");
    assert_eq!(
        found(source, use_in_assignment).1.start,
        byte(source, "count=3")
    );
    let other_use = byte(source, "return lead") + "return ".len() as u32;
    assert_eq!(found(source, other_use).1.start, byte(source, "lead):"));
}

#[test]
fn no_lookup_in_stores_comments_strings_header_or_beyond_the_exact_name() {
    let source = concat!(
        "def f(named: str):\n",
        "    # named in a comment\n",
        "    x = 'named in a string'\n",
        "    return (\"雪\", named, x)\n"
    );
    for at in [
        byte(source, "named:"),
        byte(source, "named in a comment"),
        byte(source, "named in a string"),
        byte(source, "x ="),
        last(source, "named") + "named".len() as u32,
        source.len() as u32,
    ] {
        miss(source, at, NoDefinition::NotAReference);
    }
    assert_eq!(
        found(source, last(source, "named")).3,
        BindingKind::Parameter
    );
}

#[test]
fn unresolved_global_and_before_binding_never_use_a_textual_match() {
    let cases = [
        (
            "elsewhere = 1\ndef f():\n    return elsewhere\n",
            "elsewhere",
            NoDefinition::NoLocalBinding,
        ),
        (
            "def decoy(item): return item\ndef f():\n    return item\n",
            "item",
            NoDefinition::NoLocalBinding,
        ),
        (
            "def f():\n    x = y\n    y = 1\n    return x\n",
            "y\n",
            NoDefinition::BeforeBinding,
        ),
        (
            "def f():\n    current = current + 1\n    return 0\n",
            "current +",
            NoDefinition::BeforeBinding,
        ),
        (
            "def f(item):\n    snapshot = item\n    item = 32\n    return snapshot\n",
            "item\n",
            NoDefinition::AmbiguousBinding,
        ),
        (
            "def f():\n    x = 1; x = 2; return x",
            "x",
            NoDefinition::AmbiguousBinding,
        ),
    ];
    for (source, use_text, reason) in cases {
        miss(source, last(source, use_text), reason);
    }
    let ok = "def f(): x = 1; return x";
    assert_eq!(found(ok, last(ok, "x")).3, BindingKind::Assignment);
}

#[test]
fn unsupported_scope_nodes_and_unicode_aliases_never_return_guesses() {
    for source in [
        "async def f(x):\n    return x",
        "@decorate\ndef f(x):\n    return x",
        "def f[T](x: T):\n    return x",
        "class A:\n    def f(self, x):\n        return x",
        "if True:\n    def f(x):\n        return x",
        "def f(x):\n    def nested(x):\n        return x\n    return x",
        "def f(x):\n    keep = x\n    if True:\n        x = 9\n    return x",
        "def f(x):\n    for _ in (): pass\n    return x",
        "def f(x):\n    global other\n    return x",
        "def f(x):\n    import math\n    return x",
        "def f(x):\n    x += 2\n    return x",
        "def f(x):\n    x, y = 1, 2\n    return x",
        "def f(x):\n    y = z = 2\n    return x",
        "def f(x):\n    obj.x = 2\n    return x",
        "def f(x):\n    x: int = 2\n    return x",
        "def f(x):\n    del x\n    return x",
        "def f(x):\n    keep = x\n    exec('x=123')\n    return x",
        "def f(x):\n    keep = x\n    inspect(keep)\n    return x",
        "def f(x):\n    obj.x\n    return x",
        "def f(x):\n    [x for x in x]\n    return x",
        "def f(x):\n    lambda x: x\n    return x",
        "def f(x):\n    (x := 2)\n    return x",
        "def f(x):\n    f'{x}'\n    return x",
        "def f(ｘ):\n    return x",
        "def f(x):\n    ｘ = 3\n    return x",
        "def f(x):\n    é\n    return x",
        "def f(x):\n    __debug__ = 1\n    return x",
    ] {
        miss(
            source,
            last(source, "return x") + 7,
            NoDefinition::UnsupportedScope,
        );
    }
    let invalid_signature = "def duplicate(x, x):\n    return x";
    miss(
        invalid_signature,
        last(invalid_signature, "x"),
        NoDefinition::ParseError,
    );
    // Refuse the caret that was provable before an unsupported later node.
    let later = "def f(x):\n    kept = x\n    globals()\n    return kept";
    miss(
        later,
        byte(later, "= x") + 2,
        NoDefinition::UnsupportedScope,
    );
}

#[test]
fn independently_supplied_same_length_snapshots_produce_their_own_result() {
    let first = "def f(old, new):\n    return old";
    let second = "def f(old, new):\n    return new";
    let at = last(first, "old");
    assert_eq!((first.len(), at), (second.len(), last(second, "new")));
    let original = found(first, at);
    let revised = found(second, at);
    assert_eq!(spelling(first, original.1), "old");
    assert_eq!(spelling(second, revised.1), "new");
    assert_ne!(original.1, revised.1);
    assert_eq!(original, found(first, at));
}

#[test]
fn unicode_byte_boundaries_match_in_mixed_eol_utf16_without_touching_raw_bytes() {
    let physical =
        "# café\r\ndef f(thing):\r    label = '猫🙂'; total = thing + 1\n    return total";
    let normal = physical.replace("\r\n", "\n").replace('\r', "\n");
    for le in [false, true] {
        let mut raw = if le { vec![255, 254] } else { vec![254, 255] };
        for unit in physical.encode_utf16() {
            raw.extend(if le {
                unit.to_le_bytes()
            } else {
                unit.to_be_bytes()
            });
        }
        let doc = Document::from_bytes(&raw).unwrap();
        assert_eq!(doc.text(), normal);
        let at = last(&normal, "thing");
        let (r, d, _, _) = found(&doc.text(), at);
        assert_eq!((r.start, d.start), (at, byte(&normal, "thing")));
        assert_eq!(spelling(&normal, r), "thing");
        assert_eq!(doc.to_bytes().unwrap(), raw);
    }
    assert_eq!(
        python_local_definition(&normal, byte(&normal, "猫") + 1, &LIVE).unwrap_err(),
        DefinitionError::InvalidOffset
    );
    assert_eq!(
        python_local_definition(&normal, normal.len() as u32 + 1, &LIVE).unwrap_err(),
        DefinitionError::InvalidOffset
    );
}

#[test]
fn no_partial_binding_on_parser_error_budget_overload_or_cancellation() {
    let invalid = "def f(x):\n    return x\ndef invalid(: pass";
    miss(
        invalid,
        byte(invalid, "return x") + 7,
        NoDefinition::ParseError,
    );

    for source in ["\u{feff}def f(): pass", "def f():\r\n    pass"] {
        assert_eq!(
            python_local_definition(source, 0, &LIVE).unwrap_err(),
            DefinitionError::Source(Error::NonNormalized)
        );
    }
    let large = " ".repeat(MAX_SOURCE_BYTES + 1);
    assert!(matches!(
        python_local_definition(&large, 0, &LIVE),
        Err(DefinitionError::Source(Error::Limit(_)))
    ));
    let wide = format!(
        "def f(x):\n    early = x\n{}    return x\n",
        "    pass\n".repeat(17_000)
    );
    let at = byte(&wide, "= x") + 2;
    assert!(matches!(
        python_local_definition(&wide, at, &LIVE),
        Err(DefinitionError::Source(Error::Limit(message)))
            if message == "Python local binding AST budget exceeded"
    ));
    assert_eq!(
        python_local_definition(&wide, at, &AtomicBool::new(true)).unwrap_err(),
        DefinitionError::Source(Error::Cancelled)
    );
}
