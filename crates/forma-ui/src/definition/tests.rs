use super::*;
use serde_json::{json, Value};

const TEXT: &str =
    "def calc(item):\n    marker = 'Ж猫🙂'; computed = item + 1\n    return computed";
fn index(text: &str, name: &str) -> (u32, u32) {
    (
        text.find(name).unwrap() as u32,
        text.rfind(name).unwrap() as u32,
    )
}
fn key(text: &str, cursor: u32, anchor: u32) -> Key {
    Key {
        tab: 1,
        generation: 3,
        bytes: text.len() as u32,
        cursor,
        anchor,
        language: Language::Python,
    }
}
fn raw(frame: &Value) -> Vec<u8> {
    serde_json::to_vec(frame).unwrap()
}
fn snapshot(text: &str, key: Key, name: &str, binding: &str) -> Value {
    let (definition, reference) = index(text, name);
    json!({
        "schema_version": 1, "language": key.language.arg(), "coordinate_system": COORDS,
        "source_bytes": text.len(), "query_byte": key.query(),
        "result": {
            "status":"found", "binding": binding,
            "reference":{"start":reference, "end":reference + name.len() as u32},
            "definition":{"start":definition, "end":definition + name.len() as u32},
            "scope":{"start":0, "end":text.len()}
        }
    })
}
fn assert_jump(text: &str, key: Key, frame: &Value, name: &str) {
    let (target, _) = index(text, name);
    assert_eq!(
        read(key, text, &raw(frame)),
        Some(Outcome::Jump(
            u64::from(target)..u64::from(target) + name.len() as u64
        ))
    );
}

#[test]
fn utf16_mixed_eol_snapshot_validates_exact_caret_and_both_selection_directions() {
    for le in [false, true] {
        let disk = TEXT.replacen('\n', "\r\n", 1).replace("1\n", "1\r");
        let mut bytes = if le { vec![255, 254] } else { vec![254, 255] };
        for unit in disk.encode_utf16() {
            bytes.extend(if le {
                unit.to_le_bytes()
            } else {
                unit.to_be_bytes()
            });
        }
        let doc = Document::from_bytes(&bytes).unwrap();
        let text = doc.text();
        assert_eq!(text, TEXT);
        let (_, start) = index(&text, "item");
        for (cursor, anchor) in [
            (start + 1, start + 1),
            (start, start + 4),
            (start + 4, start),
        ] {
            let k = key(&text, cursor, anchor);
            let f = snapshot(&text, k, "item", "parameter");
            assert_jump(&text, k, &f, "item");
        }
        let selected = key(&text, start + 2, start);
        let f = snapshot(&text, selected, "item", "parameter");
        assert_eq!(
            read(selected, &text, &raw(&f)),
            Some(Outcome::Refused(Reason::NotAReference))
        );
        let (_, at) = index(&text, "computed");
        let k = key(&text, at, at);
        assert_jump(
            &text,
            k,
            &snapshot(&text, k, "computed", "assignment"),
            "computed",
        );
        assert_eq!(doc.to_bytes().unwrap(), bytes);
    }
}

#[test]
fn strictly_rejects_mismatched_metadata_half_names_and_forged_extents() {
    let (_, at) = index(TEXT, "item");
    let k = key(TEXT, at + 1, at + 1);
    let ok = snapshot(TEXT, k, "item", "parameter");
    for (field, value) in [
        ("/schema_version", json!(2)),
        ("/language", json!("rust")),
        ("/coordinate_system", json!("utf16")),
        ("/source_bytes", json!(TEXT.len() + 1)),
        ("/query_byte", json!(at)),
        ("/result/binding", json!("import")),
        ("/result/reference/end", json!(at + 3)),
        ("/result/reference/start", json!(at + 1)),
        ("/result/reference/start", json!(at + 2)),
        ("/result/definition/start", json!(at)),
        ("/result/definition/end", json!(at + 4)),
        ("/result/definition", json!({"start":at,"end":at+4})),
        ("/result/scope/start", json!(1)),
        ("/result/scope/end", json!(at)),
        (
            "/result/reference/start",
            json!(TEXT.find('猫').unwrap() + 1),
        ),
        ("/result/reference/end", json!(TEXT.len() + 1)),
    ] {
        let mut changed = ok.clone();
        *changed.pointer_mut(field).unwrap() = value;
        assert!(
            read(k, TEXT, &raw(&changed)).is_none(),
            "{field}: {changed}"
        );
    }
    let mut extra = ok.clone();
    extra["path"] = json!("should not exist in wire");
    assert!(read(k, TEXT, &raw(&extra)).is_none());
    let mut extra = ok.clone();
    extra["result"]["definition"]["line"] = json!(1);
    assert!(read(k, TEXT, &raw(&extra)).is_none());
    let mut missing = ok.clone();
    missing["result"] = json!({"status":"not_found","reason":"ambiguous_binding"});
    assert_eq!(
        read(k, TEXT, &raw(&missing)),
        Some(Outcome::Refused(Reason::AmbiguousBinding))
    );
    missing["result"]["definition"] = ok["result"]["definition"].clone();
    assert!(read(k, TEXT, &raw(&missing)).is_none());
    missing["result"] = json!({"status":"not_found","reason":"unrecognized"});
    assert!(read(k, TEXT, &raw(&missing)).is_none());

    let long = vec![b' '; MAX_FRAME_BYTES + 1];
    assert!(read(k, TEXT, &long).is_none());
    let source = "a".repeat(MAX_INPUT_BYTES + 1);
    assert!(read(key(&source, 0, 0), &source, &raw(&ok)).is_none());
    assert!(read(k, TEXT, &[0xff]).is_none());
}

#[test]
fn same_length_text_with_different_reference_never_accepts_old_frame() {
    let changed = TEXT.replace("item + 1", "used + 1");
    assert_eq!(changed.len(), TEXT.len());
    let (_, at) = index(TEXT, "item");
    let k = key(TEXT, at, at);
    let previous = snapshot(TEXT, k, "item", "parameter");
    assert_jump(TEXT, k, &previous, "item");
    assert!(read(k, &changed, &raw(&previous)).is_none());
}

fn arm(jobs: &mut Jobs, key: Key) -> Ticket {
    arm_operation(jobs, key, Operation::Definition)
}
fn arm_operation(jobs: &mut Jobs, key: Key, operation: Operation) -> Ticket {
    jobs.cancel();
    let t = jobs.gate.issue(key, operation).unwrap();
    jobs.shared.active.store(t.serial, Ordering::Release);
    t
}

fn reply(ticket: Ticket) -> Reply {
    Reply {
        ticket,
        outcome: Outcome::Jump(4..8),
    }
}

#[test]
fn ignores_old_or_replayed_reply_and_only_consumes_the_latest_live_request() {
    let (_, at) = index(TEXT, "item");
    let k = key(TEXT, at, at);
    let mut jobs = Jobs::new(|_| panic!("this gate test starts no process"));
    let retired = arm(&mut jobs, k);
    let current = arm(&mut jobs, k);
    assert_ne!(retired.serial, current.serial);
    assert!(jobs.accept(Some(k), reply(retired)).is_none());
    assert!(jobs.pending());
    assert_eq!(
        jobs.accept(Some(k), reply(current)),
        Some((Language::Python, Operation::Definition, Outcome::Jump(4..8)))
    );
    assert!(jobs.accept(Some(k), reply(current)).is_none());
    assert!(!jobs.pending());
}

#[test]
fn movement_edit_selection_tab_away_and_back_and_focus_loss_retire_request() {
    let (_, at) = index(TEXT, "item");
    let k = key(TEXT, at, at);
    let mut j = Jobs::new(|_| panic!("this gate test starts no process"));
    for away in [
        Some(Key { tab: 2, ..k }),
        Some(Key {
            generation: k.generation + 1,
            ..k
        }),
        Some(Key {
            cursor: at + 1,
            ..k
        }),
        Some(Key {
            anchor: at + 1,
            ..k
        }),
        None,
    ] {
        let lost = arm(&mut j, k);
        // Observe an intervening state, not just the value at reply time.
        j.observe(away);
        j.observe(Some(k));
        assert_eq!(j.shared.active.load(Ordering::Acquire), 0);
        assert!(j.accept(Some(k), reply(lost)).is_none());
    }
    let lost = arm(&mut j, k);
    j.cancel(); // Explicit editor input, even if the ending caret is unchanged.
    assert!(j.accept(Some(k), reply(lost)).is_none());
}

#[test]
fn model_schedules_only_rust_or_python_normal_buffers_with_single_editor_selection() {
    let dir = tempfile::tempdir().unwrap();
    let mut m = Model::new();
    for (name, language) in [
        ("fixture.PY", Some(Language::Python)),
        ("fixture.pyi", Some(Language::Python)),
        ("fixture.rs", Some(Language::Rust)),
        ("fixture.RS", Some(Language::Rust)),
        ("fixture.cpp", None),
        ("fixture.ts", None),
        ("fixture.txt", None),
    ] {
        let p = dir.path().join(name);
        std::fs::write(&p, TEXT).unwrap();
        m.doc = Document::open(&p).unwrap();
        assert_eq!(Key::model(1, &m).map(Key::language), language, "{name}");
        assert_eq!(
            m.can(Cmd::LocalDefinition),
            language == Some(Language::Python)
        );
        assert_eq!(
            m.can(Cmd::RustLocalDefinition),
            language == Some(Language::Rust)
        );
        assert_eq!(
            m.can(Cmd::PythonNextUse),
            language == Some(Language::Python)
        );
    }
    let p = dir.path().join("fixture.py");
    std::fs::write(&p, TEXT).unwrap();
    m.doc = Document::open(&p).unwrap();
    m.busy = true;
    assert!(Key::model(1, &m).is_none());
    m.busy = false;
    m.preedit = "IME".into();
    assert!(Key::model(1, &m).is_none());
    m.preedit.clear();
    m.add_caret(2, true);
    assert!(Key::model(1, &m).is_none());
    m.clear_extra();
    assert!(Key::model(1, &m).is_some());
    std::fs::write(&p, vec![b' '; MAX_INPUT_BYTES + 1]).unwrap();
    m.doc = Document::open(&p).unwrap();
    assert!(Key::model(1, &m).is_none());
}

const RUST: &str =
    "// Ж猫🙂\npub fn use_it(mut item: i32) -> i32 {\n    let _mark = \"雪🙂\";\n    item + 1\n}\n";

fn rust_key(text: &str, cursor: u32, anchor: u32) -> Key {
    Key {
        language: Language::Rust,
        ..key(text, cursor, anchor)
    }
}
fn rust_frame(text: &str, key: Key) -> Value {
    let mut value = snapshot(text, key, "item", "parameter");
    value["result"]["scope"] = json!({
        "start":text.find("fn ").unwrap(), "end":text.rfind('}').unwrap()+1
    });
    value
}

#[test]
fn rust_wire_accepts_only_full_use_selection_and_exposes_a_valid_earlier_explicit_binding() {
    let disk = RUST.replacen('\n', "\r\n", 1).replace("1\n", "1\r");
    let mut utf16 = vec![254, 255];
    for unit in disk.encode_utf16() {
        utf16.extend(unit.to_be_bytes());
    }
    let doc = Document::from_bytes(&utf16).unwrap();
    let text = doc.text();
    assert_eq!(RUST, text);
    let (_, at) = index(&text, "item");
    for (cursor, anchor) in [(at + 2, at + 2), (at, at + 4), (at + 4, at)] {
        let k = rust_key(&text, cursor, anchor);
        assert_jump(&text, k, &rust_frame(&text, k), "item");
    }
    let partial = rust_key(&text, at, at + 3);
    assert_eq!(
        read(partial, &text, &raw(&rust_frame(&text, partial))),
        Some(Outcome::Refused(Reason::NotAReference))
    );
    let after_use = rust_key(&text, at + 4, at + 4);
    assert!(read(after_use, &text, &raw(&rust_frame(&text, after_use))).is_none());
    assert_eq!(doc.to_bytes().unwrap(), utf16);

    let cmp = "fn f(mut item: i32) -> bool { item!=0 }";
    let (_, at) = index(cmp, "item");
    let k = rust_key(cmp, at, at);
    assert_jump(cmp, k, &rust_frame(cmp, k), "item");
}

#[test]
fn rust_wire_mismatches_and_wrong_destination_spans_fail_closed() {
    let (_, at) = index(RUST, "item");
    let k = rust_key(RUST, at + 1, at + 1);
    let good = rust_frame(RUST, k);
    for (field, invalid) in [
        ("/language", json!("python")),
        ("/source_bytes", json!(RUST.len() - 1)),
        ("/result/scope/start", json!(RUST.find("pub").unwrap())),
        ("/result/scope/end", json!(RUST.len())),
        (
            "/result/definition/start",
            json!(RUST.find('猫').unwrap() + 1),
        ),
        ("/result/definition/end", json!(at + 4)),
        ("/result/reference/start", json!(at + 1)),
        ("/result/reference/end", json!(at + 3)),
    ] {
        let mut frame = good.clone();
        *frame.pointer_mut(field).unwrap() = invalid;
        assert!(read(k, RUST, &raw(&frame)).is_none(), "{field}");
    }
    for text in [
        "fn f(    item: i32) -> i32 { item }",
        "fn f(mut item: i32) -> i32 { r#item }",
        "fn f(mut item: i32) -> i32 { item::thing }",
        "fn f(mut item: i32) -> i32 { obj.item }",
        "fn f(mut item: i32) -> i32 { item!() }",
        "notfn f(mut item: i32) -> i32 { item }",
    ] {
        // Construct ordinary invalid/unmatched frames, not a second parser.
        let (_, at) = index(text, "item");
        let k = rust_key(text, at, at);
        assert!(
            read(k, text, &raw(&rust_frame(text, k))).is_none(),
            "{text}"
        );
    }
}

#[test]
fn rust_generation_and_mode_changes_retire_same_byte_or_away_and_back_replies() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("focus.rs");
    std::fs::write(&path, RUST).unwrap();
    let mut model = Model::new();
    model.doc = Document::open(&path).unwrap();
    let (a, b) = index(RUST, "item");
    model.select_to(u64::from(b + 4), false);
    model.select_to(u64::from(b), true);
    let old = Key::model(1, &model).unwrap();
    let mut jobs = Jobs::new(|_| panic!("this gate test starts no process"));
    let pending = arm(&mut jobs, old);
    let frame = rust_frame(RUST, old);
    let outcome = read(old, RUST, &raw(&frame)).unwrap();
    assert_eq!(outcome, Outcome::Jump(u64::from(a)..u64::from(a + 4)));
    // A real same-size edit, then the original selection and caret. Length
    // and position cannot stand in for the captured document generation.
    model.insert("used");
    model.select_to(u64::from(b + 4), false);
    model.select_to(u64::from(b), true);
    let edited = Key::model(1, &model).unwrap();
    assert_ne!(old.generation, edited.generation);
    assert_eq!(
        old,
        Key {
            generation: old.generation,
            ..edited
        }
    );
    assert!(jobs
        .accept(
            Some(edited),
            Reply {
                ticket: pending,
                outcome
            }
        )
        .is_none());
    // Restoring an identical source spelling or switching away and back
    // does not revive an earlier serial.
    let pending = arm(&mut jobs, edited);
    jobs.observe(Some(Key {
        language: Language::Python,
        ..edited
    }));
    jobs.observe(Some(edited));
    assert!(jobs.accept(Some(edited), reply(pending)).is_none());
    let pending = arm(&mut jobs, edited);
    assert_eq!(
        jobs.accept(Some(edited), reply(pending)),
        Some((Language::Rust, Operation::Definition, Outcome::Jump(4..8)))
    );
    assert!(jobs.accept(Some(edited), reply(pending)).is_none());
}

const PY_USES: &str = concat!(
    "# Ж猫🙂\n",
    "def f(local: str):\n",
    "    left = local\n",
    "    return left + local"
);

fn py_use_offsets(text: &str) -> (u32, u32, u32) {
    (
        text.find("local").unwrap() as u32,
        (text.find("left = ").unwrap() + "left = ".len()) as u32,
        text.rfind("local").unwrap() as u32,
    )
}
fn use_frame(text: &str, key: Key, origin: u32, dest: u32) -> Value {
    let (definition, _, _) = py_use_offsets(text);
    json!({
        "schema_version": 1, "operation": "next-local-use", "language": "python",
        "coordinate_system": COORDS, "source_bytes": text.len(), "query_byte": key.query(),
        "result": {
            "status":"found",
            "origin":{"start":origin, "end":origin+5},
            "target":{"start":dest, "end":dest+5},
            "definition":{"start":definition,"end":definition+5},
            "scope":{"start":text.find("def ").unwrap(),"end":text.len()}
        }
    })
}

#[test]
fn next_use_menu_is_reachable_without_displacing_the_established_tail_shortcuts() {
    use crate::model::Menu;

    assert!(Menu::Edit.commands().contains(&Cmd::PythonNextUse));
    assert!(Menu::All.commands().ends_with(&[
        Cmd::PythonNextUse,
        Cmd::NewFormStarter,
        Cmd::RustLocalDefinition,
    ]));
}

#[test]
fn next_use_wire_full_selection_directions_and_wrap_on_normalized_utf16() {
    let physical = PY_USES
        .replacen('\n', "\r\n", 1)
        .replace("str):\n", "str):\r");
    let mut bytes = vec![255, 254];
    for unit in physical.encode_utf16() {
        bytes.extend(unit.to_le_bytes());
    }
    let doc = Document::from_bytes(&bytes).unwrap();
    let text = doc.text();
    assert_eq!(text, PY_USES);
    let (definition, first, last) = py_use_offsets(&text);
    for (origin, target) in [(definition, first), (first, last), (last, first)] {
        for (cursor, anchor) in [
            (origin + 1, origin + 1),
            (origin, origin + 5),
            (origin + 5, origin),
        ] {
            let k = key(&text, cursor, anchor);
            let wire = raw(&use_frame(&text, k, origin, target));
            assert_eq!(
                next_use::read(k, &text, &wire),
                Some(Outcome::Jump(u64::from(target)..u64::from(target + 5)))
            );
            assert!(read(k, &text, &wire).is_none());
        }
    }
    let partial = key(&text, first, first + 2);
    assert_eq!(
        next_use::read(
            partial,
            &text,
            &raw(&use_frame(&text, partial, first, last))
        ),
        Some(Outcome::Refused(Reason::NotAReference))
    );
    assert_eq!(doc.to_bytes().unwrap(), bytes);
}

#[test]
fn next_use_wire_rejects_repeated_origin_destination_definition_bad_metadata_and_ranges() {
    let (definition, first, last) = py_use_offsets(PY_USES);
    let k = key(PY_USES, first + 1, first + 1);
    let good = use_frame(PY_USES, k, first, last);
    for (field, invalid) in [
        ("/operation", json!("definition")),
        ("/language", json!("rust")),
        ("/schema_version", json!(2)),
        ("/query_byte", json!(first)),
        ("/source_bytes", json!(PY_USES.len() + 1)),
        ("/coordinate_system", json!("utf16")),
        (
            "/result/origin/start",
            json!(PY_USES.find('猫').unwrap() + 1),
        ),
        ("/result/target", json!({"start":first, "end":first+5})),
        (
            "/result/target",
            json!({"start":definition, "end":definition+5}),
        ),
        ("/result/target/end", json!(last + 1000)),
        ("/result/target/start", json!(last + 1)),
        ("/result/scope/start", json!(0)),
        ("/result/scope/end", json!(last)),
    ] {
        let mut frame = good.clone();
        *frame.pointer_mut(field).unwrap() = invalid;
        assert!(
            next_use::read(k, PY_USES, &raw(&frame)).is_none(),
            "{field}"
        );
    }
    let mut wrong = good.clone();
    wrong["path"] = json!("not a protocol field");
    assert!(next_use::read(k, PY_USES, &raw(&wrong)).is_none());
    let rust = Key {
        language: Language::Rust,
        ..k
    };
    assert!(next_use::read(rust, PY_USES, &raw(&good)).is_none());
    let changed = PY_USES.replace(" + local", " + other");
    assert_eq!(changed.len(), PY_USES.len());
    assert!(next_use::read(k, &changed, &raw(&good)).is_none());
    let mut empty = good.clone();
    empty["result"] = json!({"status":"no_other_use"});
    assert_eq!(
        next_use::read(k, PY_USES, &raw(&empty)),
        Some(Outcome::NoOtherUse)
    );
    empty["result"]["target"] = good["result"]["target"].clone();
    assert!(next_use::read(k, PY_USES, &raw(&empty)).is_none());
}

#[test]
fn next_use_and_f12_cannot_consume_each_others_replies_even_at_the_same_position() {
    let (_, first, _) = py_use_offsets(PY_USES);
    let k = key(PY_USES, first, first);
    let mut j = Jobs::new(|_| panic!("this gate test starts no process"));
    let old = arm_operation(&mut j, k, Operation::NextPythonUse);
    let new = arm(&mut j, k);
    assert!(j.accept(Some(k), reply(old)).is_none());
    assert!(j.pending());
    assert_eq!(
        j.accept(Some(k), reply(new)),
        Some((Language::Python, Operation::Definition, Outcome::Jump(4..8)))
    );
    let old = arm(&mut j, k);
    let new = arm_operation(&mut j, k, Operation::NextPythonUse);
    assert!(j.accept(Some(k), reply(old)).is_none());
    assert_eq!(
        j.accept(Some(k), reply(new)),
        Some((
            Language::Python,
            Operation::NextPythonUse,
            Outcome::Jump(4..8)
        ))
    );
    assert!(j.accept(Some(k), reply(new)).is_none());
    for stale in [
        Key {
            generation: k.generation + 1,
            ..k
        },
        Key { tab: 2, ..k },
        Key {
            cursor: k.cursor + 1,
            ..k
        },
        Key {
            anchor: k.anchor + 1,
            ..k
        },
    ] {
        let t = arm_operation(&mut j, k, Operation::NextPythonUse);
        j.observe(Some(stale));
        j.observe(Some(k));
        assert!(j.accept(Some(k), reply(t)).is_none());
    }
    let t = arm_operation(&mut j, k, Operation::NextPythonUse);
    j.cancel();
    assert!(j.accept(Some(k), reply(t)).is_none());
}
