use forma_lang::{
    python_local_definition, python_next_local_use, DefinitionError, DefinitionRange,
    DefinitionResult, Error, Language, NextUseResult, NoDefinition, MAX_SOURCE_BYTES,
};
use forma_text::Document;
use serde_json::{json, Value};
use std::{
    io::Write,
    process::{Command, Output, Stdio},
    sync::atomic::AtomicBool,
};

static RUN: AtomicBool = AtomicBool::new(false);
const SAMPLE: &str = concat!(
    "# Ж猫🙂 before all byte offsets\n",
    "def unrelated(stem): return stem\n\n",
    "def collect(stem: int, /, *, other=0):\n",
    "    label = 'stem — 猫'\n",
    "    first = stem + other  # stem stays in the comment\n",
    "    pair = (stem, stem)\n",
    "    return first + stem"
);
fn start(source: &str, phrase: &str) -> u32 {
    source.find(phrase).unwrap() as u32
}
fn after(source: &str, prefix: &str) -> u32 {
    start(source, prefix) + prefix.len() as u32
}
fn name(at: u32, spelling: &str) -> DefinitionRange {
    DefinitionRange {
        start: at,
        end: at + spelling.len() as u32,
    }
}
fn result(source: &str, query: u32) -> NextUseResult {
    let reply = python_next_local_use(source, query, &RUN).unwrap();
    assert_eq!(reply.language, Language::Python);
    assert_eq!(reply.schema_version, 1);
    assert_eq!(reply.operation, "next-local-use");
    assert_eq!(reply.coordinate_system, "normalized-utf8-bytes;half-open");
    assert_eq!(reply.source_bytes, source.len() as u32);
    assert_eq!(reply.query_byte, query);
    reply.result
}
fn miss(source: &str, at: u32, reason: NoDefinition) {
    assert_eq!(
        result(source, at),
        NextUseResult::NotFound { reason },
        "{source:?} at {at}"
    );
}

#[test]
fn parameter_then_source_order_and_wrap_skip_decoys_comments_and_strings() {
    // All expected offsets are obtained from independently marked phrases in
    // the fixture, not from either the new query or F12 parser output.
    let definition = name(after(SAMPLE, "def collect("), "stem");
    let loads = [
        name(after(SAMPLE, "first = "), "stem"),
        name(after(SAMPLE, "pair = ("), "stem"),
        name(after(SAMPLE, "(stem, "), "stem"),
        name(after(SAMPLE, "return first + "), "stem"),
    ];
    let scope = DefinitionRange {
        start: start(SAMPLE, "def collect"),
        end: SAMPLE.len() as u32,
    };
    for (origin, target) in [
        (definition, loads[0]),
        (loads[0], loads[1]),
        (loads[1], loads[2]),
        (loads[2], loads[3]),
        (loads[3], loads[0]),
    ] {
        assert_eq!(
            result(SAMPLE, origin.start + 1),
            NextUseResult::Found {
                origin,
                target,
                definition,
                scope
            }
        );
    }
    for at in [
        start(SAMPLE, "stem —"),
        after(SAMPLE, "# "),
        after(SAMPLE, "# stem"),
        after(SAMPLE, "stem: "),
        loads[1].end,
        SAMPLE.len() as u32,
    ] {
        miss(SAMPLE, at, NoDefinition::NotAReference);
    }
    assert!(matches!(
        python_local_definition(SAMPLE, loads[0].start, &RUN).unwrap().result,
        DefinitionResult::Found { definition: verified, .. } if verified == definition
    ));
    assert_eq!(
        python_local_definition(SAMPLE, definition.start, &RUN)
            .unwrap()
            .result,
        DefinitionResult::NotFound {
            reason: NoDefinition::NotAReference
        }
    );
}

#[test]
fn assignment_never_destines_an_unbound_load_or_store_and_sole_load_does_not_repeat() {
    let src = "def f(seed):\n    old = value\n    value = seed; use = value\n    return use";
    let binding = name(after(src, "    old = value\n    "), "value");
    let only_load = name(after(src, "use = "), "value");
    assert_eq!(
        result(src, binding.start),
        NextUseResult::Found {
            origin: binding,
            target: only_load,
            definition: binding,
            scope: DefinitionRange {
                start: 0,
                end: src.len() as u32
            }
        }
    );
    miss(src, after(src, "old = "), NoDefinition::BeforeBinding);
    assert_eq!(result(src, only_load.start + 1), NextUseResult::NoOtherUse);
    let unused = "def f(parameter):\n    unused = 3\n    return 0";
    for at in [start(unused, "parameter"), start(unused, "unused")] {
        assert_eq!(result(unused, at), NextUseResult::NoOtherUse);
    }
    let self_init = "def f():\n    current = current + 1\n    return current";
    miss(
        self_init,
        after(self_init, "current = "),
        NoDefinition::BeforeBinding,
    );
    let sibling = "def decoy(x): return x\ndef f(): return x";
    miss(
        sibling,
        sibling.rfind('x').unwrap() as u32,
        NoDefinition::NoLocalBinding,
    );
}

#[test]
fn conservative_refusals_apply_from_declaration_and_inside_a_use() {
    let repeated = "def f(item):\n    before = item\n    item = 11\n    return item";
    for at in [
        start(repeated, "item"),
        after(repeated, "before = "),
        start(repeated, "item ="),
        after(repeated, "return "),
    ] {
        miss(repeated, at, NoDefinition::AmbiguousBinding);
    }
    for body in [
        "    if True:\n        item = 3\n",
        "    for item in []: pass\n",
        "    def nested(item): return item\n",
        "    execute(item)\n",
        "    eval('item')\n",
        "    obj.item\n",
        "    note = f'{item}'\n",
        "    import pathlib\n",
        "    global other\n",
        "    item += 1\n",
        "    item, pair = 1, 2\n",
        "    ｉｔｅｍ = 3\n",
    ] {
        let src = format!("def f(item):\n    previous = item\n{body}    return item");
        for at in [start(&src, "item"), after(&src, "previous = ")] {
            miss(&src, at, NoDefinition::UnsupportedScope);
        }
    }
    for src in [
        "async def f(item): return item",
        "@identity\ndef f(item): return item",
        "def f[T](item: T): return item",
    ] {
        miss(src, start(src, "item"), NoDefinition::UnsupportedScope);
    }
    let damaged = "def f(item): return item\ndef missing(";
    miss(damaged, start(damaged, "item"), NoDefinition::ParseError);
}

#[test]
fn utf16_endings_and_budget_refusals_use_only_the_normalized_snapshot() {
    let raw_source = SAMPLE.replacen('\n', "\r\n", 1).replace("猫'\n", "猫'\r");
    for le in [false, true] {
        let mut bytes = if le { vec![255, 254] } else { vec![254, 255] };
        for unit in raw_source.encode_utf16() {
            bytes.extend(if le {
                unit.to_le_bytes()
            } else {
                unit.to_be_bytes()
            });
        }
        let doc = Document::from_bytes(&bytes).unwrap();
        let normal = doc.text();
        let at = after(SAMPLE, "def collect(");
        assert_eq!(normal, SAMPLE);
        assert_eq!(result(&normal, at), result(SAMPLE, at));
        assert_eq!(doc.to_bytes().unwrap(), bytes);
    }
    assert_eq!(
        python_next_local_use(&raw_source, 0, &RUN).unwrap_err(),
        DefinitionError::Source(Error::NonNormalized)
    );
    for at in [start(SAMPLE, "猫") + 1, SAMPLE.len() as u32 + 1] {
        assert_eq!(
            python_next_local_use(SAMPLE, at, &RUN).unwrap_err(),
            DefinitionError::InvalidOffset
        );
    }
    assert!(matches!(
        python_next_local_use(&" ".repeat(MAX_SOURCE_BYTES + 1), 0, &RUN),
        Err(DefinitionError::Source(Error::Limit(_)))
    ));
    let wide = format!(
        "def f(item):\n{}    return item\n",
        "    pass\n".repeat(17_000)
    );
    assert_eq!(
        python_next_local_use(&wide, start(&wide, "item"), &RUN).unwrap_err(),
        DefinitionError::Source(Error::Limit("Python local binding AST budget exceeded"))
    );
    assert_eq!(
        python_next_local_use(SAMPLE, 0, &AtomicBool::new(true)).unwrap_err(),
        DefinitionError::Source(Error::Cancelled)
    );
}

fn worker(args: &[&str], source: &str) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_forma-lang"))
        .args(args)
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
fn actual_worker_pipe_uses_a_disjoint_frame_and_refuses_other_languages() {
    let at = after(SAMPLE, "def collect(");
    let offset = at.to_string();
    let target = after(SAMPLE, "first = ");
    let reply = worker(&["next-local-use-stdin", "python", &offset], SAMPLE);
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
            "schema_version": 1, "operation": "next-local-use", "language": "python",
            "coordinate_system": "normalized-utf8-bytes;half-open",
            "source_bytes": SAMPLE.len(), "query_byte": at,
            "result": {
                "status":"found",
                "origin":{"start":at,"end":at+4},
                "target":{"start":target,"end":target+4},
                "definition":{"start":at,"end":at+4},
                "scope":{"start":start(SAMPLE,"def collect"),"end":SAMPLE.len()}
            }
        })
    );
    let legacy = worker(&["definition-stdin", "python", &target.to_string()], SAMPLE);
    assert!(legacy.status.success());
    let frame: Value = serde_json::from_slice(&legacy.stdout).unwrap();
    assert_eq!(frame["result"]["definition"]["start"], at);
    assert!(frame.get("operation").is_none());
    for (lang, pos) in [("rust", "0"), ("python", "-1"), ("python", "9999999999")] {
        let refuse = worker(&["next-local-use-stdin", lang, pos], "");
        assert!(!refuse.status.success() && refuse.stdout.is_empty());
    }
}
