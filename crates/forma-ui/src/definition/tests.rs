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
    }
}
fn raw(frame: &Value) -> Vec<u8> {
    serde_json::to_vec(frame).unwrap()
}
fn snapshot(text: &str, key: Key, name: &str, binding: &str) -> Value {
    let (definition, reference) = index(text, name);
    json!({
        "schema_version": 1, "language": "python", "coordinate_system": COORDS,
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
    jobs.cancel();
    let t = jobs.gate.issue(key).unwrap();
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
        Some(Outcome::Jump(4..8))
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
fn model_schedules_only_python_normal_buffers_with_single_editor_selection() {
    let dir = tempfile::tempdir().unwrap();
    let mut m = Model::new();
    for (name, active) in [
        ("fixture.PY", true),
        ("fixture.pyi", true),
        ("fixture.rs", false),
        ("fixture.cpp", false),
        ("fixture.txt", false),
    ] {
        let p = dir.path().join(name);
        std::fs::write(&p, TEXT).unwrap();
        m.doc = Document::open(&p).unwrap();
        assert_eq!(Key::model(1, &m).is_some(), active, "{name}");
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
