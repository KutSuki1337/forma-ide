use super::*;
use serde_json::{json, Value};

fn table() -> Table {
    Table {
        name: "T'表\"".to_owned(),
        columns: vec![Column {
            name: "key".to_owned(),
            declared_type: "TEXT".to_owned(),
        }],
        sampleable: true,
        inspectable: true,
    }
}
fn fixture() -> Value {
    json!({
        "format":FORMAT, "version":1, "schema":"main", "table":table().name,
        "columns":[{"name":"key","declared_type":"TEXT"}],
        "indexes":[{"name":"i'表\"","unique":true,"partial":true,"origin":"create_index","terms":[
            {"position":0,"kind":"column","column_id":0,"name":"key","key":true,"descending":true,"collation":"nocase"},
            {"position":1,"kind":"expression","column_id":-2,"name":null,"key":true,"descending":false,"collation":"BINARY"},
            {"position":2,"kind":"rowid","column_id":-1,"name":null,"key":false,"descending":false,"collation":"BINARY"}
        ]}],
        "foreign_keys":[{"id":0,"references_table":"unopened.对象","on_update":"CASCADE","on_delete":"SET NULL","match":"NONE","columns":[
            {"position":0,"from":"KEY","to":null}
        ]}]
    })
}
fn bytes(v: Value) -> Vec<u8> {
    format!("{v}\n").into_bytes()
}

#[test]
fn exact_selection_and_bounded_complete_compound_metadata() {
    let t = table();
    let r = Request::new(&t).unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&r.bytes).unwrap(),
        json!([
            "FORMA-SQLITE-TABLE-RELATIONSHIPS",
            1,
            t.name,
            [["key", "TEXT"]]
        ])
    );
    let result = r
        .response(RunResult {
            exit_code: Some(0),
            stdout: bytes(fixture()),
            stdin_written: r.bytes.len(),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(result.len(), 10);
    assert_eq!(result.lines().count(), result.len());
    assert!(matches!(
        result.lines().nth(3),
        Some(Entry::Term(Term {
            kind: TermKind::Expression,
            ..
        }))
    ));
    assert!(matches!(
        result.lines().last(),
        Some(Entry::KeyColumn(KeyColumn { to: None, .. }))
    ));
    let mut empty = fixture();
    empty["indexes"] = json!([]);
    empty["foreign_keys"] = json!([]);
    let empty = decode(&bytes(empty), &t).unwrap();
    assert_eq!(empty.len(), 2);
    assert!(matches!(empty.lines().last(), Some(Entry::ForeignKeys(0))));
}

#[test]
fn encoder_and_decoder_reject_wrong_shape_overflow_and_arbitrary_output() {
    let t = table();
    for (path, value) in [
        ("/format", json!("forma-sqlite-table-relationships")),
        ("/version", json!(2)),
        ("/table", json!("different table")),
        ("/columns/0", json!(["key", "TEXT"])),
        ("/indexes/0/predicate", json!("not displayed")),
        ("/indexes/0/terms/1/name", json!("not an expression slot")),
        ("/indexes/0/terms/0/column_id", json!(1)),
        ("/indexes/0/terms/0/position", json!(2)),
        ("/foreign_keys/0/columns/0/from", json!("not in selection")),
        ("/foreign_keys/0/on_delete", json!("not an action")),
    ] {
        let mut v = fixture();
        if path == "/indexes/0/predicate" {
            v["indexes"][0]["predicate"] = value;
        } else {
            *v.pointer_mut(path).unwrap() = value;
        }
        assert_eq!(
            decode(&bytes(v), &t).err(),
            Some(Failure::InvalidReply),
            "{path}"
        );
    }
    let missing = String::from_utf8(bytes(fixture()))
        .unwrap()
        .replace(",\"to\":null", "");
    assert_eq!(
        decode(missing.as_bytes(), &t).err(),
        Some(Failure::InvalidReply)
    );
    let duplicate = String::from_utf8(bytes(fixture()))
        .unwrap()
        .replace("\"name\":\"i'", "\"name\":\"alias\",\"name\":\"i'");
    assert_eq!(
        decode(duplicate.as_bytes(), &t).err(),
        Some(Failure::InvalidReply)
    );
    assert_eq!(
        decode(&vec![b'a'; MAX_FRAME + 1], &t).err(),
        Some(Failure::LimitsExceeded)
    );
    let r = Request::new(&t).unwrap();
    let refusal = bytes(json!({"format":ERROR_FORMAT,"version":1,"code":"selection_mismatch"}));
    assert_eq!(
        r.response(RunResult {
            exit_code: Some(1),
            stderr: refusal.clone(),
            stdin_written: r.bytes.len(),
            ..Default::default()
        })
        .err(),
        Some(Failure::SelectionMismatch)
    );
    assert_eq!(
        r.response(RunResult {
            exit_code: Some(1),
            stdout: bytes(fixture()),
            stderr: refusal,
            stdin_written: r.bytes.len(),
            ..Default::default()
        })
        .err(),
        Some(Failure::InvalidReply)
    );
    assert_eq!(
        r.response(RunResult {
            exit_code: Some(0),
            stdout: bytes(fixture()),
            cancelled: true,
            stdin_written: r.bytes.len(),
            ..Default::default()
        })
        .err(),
        Some(Failure::WorkerFailed)
    );
    let mut huge = table();
    huge.columns = (0..256)
        .map(|id| Column {
            name: format!("c{id}"),
            declared_type: "i".repeat(200),
        })
        .collect();
    assert!(Request::new(&huge).is_none());
}
