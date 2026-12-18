use forma_data::select_builder::{
    Comparison, Direction, Draft, Filter, Sort, MAX_BINDING_BYTES, MAX_DRAFT_BYTES,
};
use forma_data::{Cell, SqliteSession};
use rusqlite::Connection;
use serde_json::{json, Value};
use tempfile::tempdir;

fn decode(value: Value) -> Draft {
    Draft::from_json(&serde_json::to_vec(&value).unwrap()).unwrap()
}

#[test]
fn exact_names_typed_bindings_stable_order_and_safe_preview_output() {
    let t = tempdir().unwrap();
    let path = t.path().join("preview.sqlite");
    Connection::open(&path).unwrap().execute_batch(
        "CREATE TABLE \"проба 'двойная'\"(rowid TEXT, id INTEGER PRIMARY KEY, \"вещь \"\"tag\"\"\" TEXT, value);
         INSERT INTO \"проба 'двойная'\" VALUES('local',7,'fixture row never printed',NULL);"
    ).unwrap();
    let before = std::fs::read(&path).unwrap();
    let db = SqliteSession::open_read_only(&path).unwrap();
    let raw = "synthetic-bound-' ; SELECT anything";
    let draft = decode(json!([
        "FORMA-SQLITE-SELECT",
        1,
        "проба 'двойная'",
        ["id", "вещь \"tag\""],
        [
            ["eq", "вещь \"tag\"", ["text", raw]],
            ["ge", "id", ["integer", "-9223372036854775808"]],
            ["is_null", "value"]
        ],
        [["вещь \"tag\"", "desc"]],
        12
    ]));
    let plan = db.preview_select(&draft).unwrap();
    assert_eq!(plan.sql_template(), "SELECT \"t\".\"id\", \"t\".\"вещь \"\"tag\"\"\" FROM main.\"проба 'двойная'\" AS \"t\" WHERE \"t\".\"вещь \"\"tag\"\"\" = ?1 AND \"t\".\"id\" >= ?2 AND \"t\".\"value\" IS NULL ORDER BY \"t\".\"вещь \"\"tag\"\"\" DESC, \"t\".\"_rowid_\" ASC LIMIT ?3");
    assert_eq!(
        plan.bindings(),
        &[
            Cell::Text(raw.into()),
            Cell::Integer(i64::MIN),
            Cell::Integer(12)
        ]
    );
    let mut wire = Vec::new();
    plan.write_json(&mut wire).unwrap();
    let output: Value = serde_json::from_slice(&wire).unwrap();
    assert_eq!(output["executed"], false);
    assert_eq!(output["stable_by"], "rowid");
    assert_eq!(
        output["bindings"],
        json!([
            {"slot":1,"type":"text","role":"filter"},
            {"slot":2,"type":"integer","role":"filter"},
            {"slot":3,"type":"integer","role":"limit"}
        ])
    );
    for withheld in [raw, "-9223372036854775808", "fixture row never printed"] {
        assert!(!String::from_utf8_lossy(&wire).contains(withheld));
        assert!(!format!("{plan:?}").contains(withheld));
    }
    assert_eq!(std::fs::read(path).unwrap(), before);
}

#[test]
fn without_rowid_primary_key_ties_and_typed_scalar_storage() {
    let t = tempdir().unwrap();
    let path = t.path().join("without.sqlite");
    Connection::open(&path).unwrap().execute_batch(
        "CREATE TABLE keys(bucket TEXT COLLATE NOCASE, seq INT, payload, data BLOB, raw TEXT, PRIMARY KEY(bucket COLLATE BINARY,seq)) WITHOUT ROWID;"
    ).unwrap();
    let db = SqliteSession::open_read_only(path).unwrap();
    let draft = decode(json!([
        "FORMA-SQLITE-SELECT",
        1,
        "keys",
        ["payload"],
        [
            ["lt", "payload", ["real", "3ff4000000000000"]],
            ["ne", "data", ["blob", "00ff"]],
            ["eq", "raw", ["text-bytes", "ff00"]]
        ],
        [["bucket", "asc"]],
        2
    ]));
    let preview = db.preview_select(&draft).unwrap();
    assert!(preview.sql_template().contains("ORDER BY \"t\".\"bucket\" ASC, \"t\".\"bucket\" COLLATE BINARY ASC, \"t\".\"seq\" COLLATE BINARY ASC"));
    assert_eq!(
        preview.bindings(),
        &[
            Cell::Real(1.25),
            Cell::Blob(vec![0, 255]),
            Cell::InvalidText(vec![255, 0]),
            Cell::Integer(2)
        ]
    );
}

#[test]
fn malformed_or_unbounded_wire_drafts_fail_closed() {
    let good = json!(["FORMA-SQLITE-SELECT", 1, "data", ["id"], [], [], 1]);
    assert!(Draft::from_json(&serde_json::to_vec(&good).unwrap()).is_ok());
    let transforms = [
        (0, json!("SELECT")),
        (1, json!(1.0)),
        (1, json!(2)),
        (2, json!({"table":"data"})),
        (2, json!("sqlite_schema")),
        (3, json!([])),
        (3, json!(["id", "id"])),
        (
            3,
            json!((0..49).map(|i| format!("c{i}")).collect::<Vec<_>>()),
        ),
        (3, json!([""])),
        (4, json!([["or", "id", ["integer", "7"]]])),
        (4, json!(vec![json!(["eq", "id", ["integer", "1"]]); 17])),
        (4, json!([["eq", "id"]])),
        (4, json!([["is_null", "id", ["integer", "1"]]])),
        (4, json!([["eq", "id", ["null"]]])),
        (4, json!([["eq", "id", ["integer", 7]]])),
        (4, json!([["eq", "id", ["integer", "9223372036854775808"]]])),
        (4, json!([["eq", "id", ["real", "7ff0000000000000"]]])),
        (4, json!([["eq", "id", ["blob", "00X0"]]])),
        (
            4,
            json!([["eq", "id", ["text", "x".repeat(MAX_BINDING_BYTES + 1)]]]),
        ),
        (5, json!([["id", "desc nulls last"]])),
        (5, json!([["id", "asc"], ["id", "desc"]])),
        (6, json!(0)),
        (6, json!(-1)),
        (6, json!(129)),
        (6, json!(1.0)),
    ];
    for (i, replacement) in transforms {
        let mut bad = good.clone();
        bad[i] = replacement;
        assert!(Draft::from_json(&serde_json::to_vec(&bad).unwrap()).is_err());
    }
    let mut too_big = serde_json::to_vec(&good).unwrap();
    too_big.resize(MAX_DRAFT_BYTES + 1, b' ');
    assert!(Draft::from_json(&too_big).is_err());
    assert!(Draft::from_json(b"{\"table\":\"data\",\"table\":\"duplicate\"}").is_err());
}

#[test]
fn validation_uses_real_exact_ordinary_columns_and_keeps_query_gate() {
    let t = tempdir().unwrap();
    let path = t.path().join("exact.sqlite");
    Connection::open(&path).unwrap().execute_batch(
        "CREATE TABLE data(id INTEGER PRIMARY KEY, label TEXT, generated TEXT AS (upper(label)));
         CREATE TABLE hidden_keys(rowid,_rowid_,oid); CREATE VIEW derived AS SELECT id FROM data;
         CREATE VIRTUAL TABLE virtual_docs USING fts5(entry);"
    ).unwrap();
    let db = SqliteSession::open_existing(path).unwrap();
    let mut draft = Draft {
        table: "data".into(),
        columns: vec!["id".into()],
        filters: vec![],
        order: vec![],
        limit: 3,
    };
    assert!(db.preview_select(&draft).is_ok());
    for table in [
        "DATA",
        "absent",
        "derived",
        "virtual_docs",
        "virtual_docs_data",
        "sqlite_schema",
        "main.data",
        "hidden_keys",
    ] {
        draft.table = table.into();
        assert!(db.preview_select(&draft).is_err());
    }
    draft.table = "data".into();
    for column in [
        "generated",
        "ID",
        "absent",
        "rowid",
        "id); SELECT 1;--",
        "*",
    ] {
        draft.columns = vec![column.into()];
        assert!(db.preview_select(&draft).is_err());
    }
    draft.columns = vec!["id".into()];
    draft.filters = vec![Filter::Compare {
        column: "generated".into(),
        op: Comparison::Eq,
        value: Cell::Text("only bound".into()),
    }];
    assert!(db.preview_select(&draft).is_err());
    draft.filters.clear();
    draft.order = vec![Sort {
        column: "generated".into(),
        direction: Direction::Ascending,
    }];
    assert!(db.preview_select(&draft).is_err());
    assert!(db.query("PRAGMA main.table_xinfo('data')").is_err());
}

#[test]
fn shared_library_rejects_an_oversized_generated_template() {
    let t = tempdir().unwrap();
    let path = t.path().join("wide.sqlite");
    let columns = (0..48)
        .map(|i| format!("c{i}{}", "\"".repeat(900)))
        .collect::<Vec<_>>();
    let declarations = columns
        .iter()
        .map(|name| format!("\"{}\" TEXT", name.replace('"', "\"\"")))
        .collect::<Vec<_>>();
    Connection::open(&path)
        .unwrap()
        .execute_batch(&format!("CREATE TABLE wide({})", declarations.join(",")))
        .unwrap();
    let db = SqliteSession::open_read_only(path).unwrap();
    let draft = Draft {
        table: "wide".into(),
        columns,
        filters: vec![],
        order: vec![],
        limit: 1,
    };
    let error = db.preview_select(&draft).unwrap_err();
    assert!(error.to_string().contains("template exceeds"));

    // Raw SQL fits here, but JSON escaping grows the preview past its limit.
    let encoded = t.path().join("encoded.sqlite");
    let columns = (0..48)
        .map(|i| format!("c{i}{}", "\u{1}".repeat(900)))
        .collect::<Vec<_>>();
    let declarations = columns
        .iter()
        .map(|name| format!("\"{name}\" TEXT"))
        .collect::<Vec<_>>();
    Connection::open(&encoded)
        .unwrap()
        .execute_batch(&format!("CREATE TABLE wide({})", declarations.join(",")))
        .unwrap();
    let db = SqliteSession::open_read_only(encoded).unwrap();
    let draft = Draft {
        table: "wide".into(),
        columns,
        filters: vec![],
        order: vec![],
        limit: 1,
    };
    assert!(db
        .preview_select(&draft)
        .unwrap_err()
        .to_string()
        .contains("preview exceeds"));
}
