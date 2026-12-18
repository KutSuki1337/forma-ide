use forma_data::query_plan::{Limits, MAX_PLAN_PARAMETER_BYTES, MAX_PLAN_SQL_BYTES};
use forma_data::{Cell, SqliteSession, TransactionEnd::Commit};
use serde_json::Value;
use std::time::Duration;
use tempfile::tempdir;

#[test]
fn actual_planner_uses_bound_values_and_preserves_tree_fields() {
    let t = tempdir().unwrap();
    let path = t.path().join("local.sqlite");
    let mut setup = SqliteSession::create_new(&path).unwrap();
    setup.transaction("CREATE TABLE \"заметки\" (tag TEXT, label); CREATE INDEX \"индекс-тегов\" ON \"заметки\"(tag COLLATE NOCASE);", Commit).unwrap();
    drop(setup);
    let db = SqliteSession::open_read_only(&path).unwrap();
    let sql = "-- planner structure\nSELECT label FROM \"заметки\" WHERE tag LIKE ?1; -- allowed tail comment";
    let indexed = db
        .explain_query_plan(sql, &[Cell::Text("Индекс%".into())], Limits::default())
        .unwrap();
    let scan = db
        .explain_query_plan(sql, &[Cell::Text("%Индекс".into())], Limits::default())
        .unwrap();
    assert!(indexed.nodes()[0].detail.contains("SEARCH"));
    assert!(indexed.nodes()[0].detail.contains("индекс-тегов"));
    assert!(scan.nodes()[0].detail.contains("SCAN"));
    assert!(!scan.is_truncated());
    assert_eq!(indexed.nodes()[0].parent, 0);
    let mut json = Vec::new();
    indexed.write_json(&mut json).unwrap();
    let data: Value = serde_json::from_slice(&json).unwrap();
    assert_eq!(data["nodes"][0]["id"], indexed.nodes()[0].id);
    assert_eq!(data["nodes"][0]["parent"], 0);
    assert!(data["nodes"][0]["auxiliary"].is_number());
    assert_eq!(data["sqlite_version"], indexed.sqlite_version());
    assert_eq!(data["version"], 1);
}

#[test]
fn query_plan_does_not_evaluate_even_a_query_that_errors_at_runtime() {
    let t = tempdir().unwrap();
    let mut db = SqliteSession::create_new(t.path().join("tmp.sqlite")).unwrap();
    db.transaction(
        "CREATE TABLE data(value); INSERT INTO data VALUES(5)",
        Commit,
    )
    .unwrap();
    assert!(db.query("SELECT abs(-9223372036854775808)").is_err());
    let plan = db
        .explain_query_plan("SELECT abs(-9223372036854775808)", &[], Limits::default())
        .unwrap();
    assert!(plan.nodes()[0].detail.contains("CONSTANT ROW"));
    let recursive =
        "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n) SELECT sum(i) FROM n";
    let plan = db
        .explain_query_plan(recursive, &[], Limits::default())
        .unwrap();
    assert!(plan.nodes().iter().any(|node| node.parent != 0));
    let bind = Cell::Text("'; DELETE FROM data; --".into());
    assert!(db
        .explain_query_plan("SELECT ?1", &[bind], Limits::default())
        .is_ok());
    assert_eq!(
        db.query("SELECT value FROM data").unwrap().rows,
        vec![vec![Cell::Integer(5)]]
    );
}

#[test]
fn authorizer_tail_check_and_parameter_slots_fail_closed_on_writable_sessions() {
    let t = tempdir().unwrap();
    let mut db = SqliteSession::create_new(t.path().join("data.sqlite")).unwrap();
    db.transaction(
        "CREATE TABLE seen(id INTEGER PRIMARY KEY); INSERT INTO seen VALUES(7)",
        Commit,
    )
    .unwrap();
    for forbidden in [
        "UPDATE seen SET id=8 RETURNING id",
        "WITH x AS (SELECT id FROM seen) DELETE FROM seen WHERE id IN (SELECT id FROM x)",
        "SELECT 1; SELECT 2",
        "SELECT 1; /* hidden */ DROP TABLE seen",
        "PRAGMA user_version=1",
        "BEGIN IMMEDIATE",
        "EXPLAIN SELECT 1",
        "SELECT load_extension('synthetic-placeholder')",
        "SELECT everything FROM missing_marker_synthetic",
    ] {
        let error = db
            .explain_query_plan(forbidden, &[], Limits::default())
            .unwrap_err();
        assert!(!error.to_string().contains("missing_marker_synthetic"));
    }
    assert_eq!(
        db.query("SELECT id FROM seen").unwrap().rows,
        vec![vec![Cell::Integer(7)]]
    );
    assert!(db
        .explain_query_plan("SELECT ?", &[], Limits::default())
        .is_err());
    assert!(db
        .explain_query_plan("SELECT ?1", &[Cell::Null, Cell::Null], Limits::default())
        .is_err());
    assert!(db
        .explain_query_plan(
            "SELECT :p, :p, ?2",
            &[Cell::Null, Cell::Blob(vec![0, 255])],
            Limits::default()
        )
        .is_ok());
    assert!(db
        .explain_query_plan("SELECT ?1", &[Cell::Real(f64::NAN)], Limits::default())
        .is_err());
    let bulk = vec![
        Cell::Blob(vec![0; MAX_PLAN_PARAMETER_BYTES]),
        Cell::Text("x".into()),
    ];
    assert!(db
        .explain_query_plan("SELECT ?1,?2", &bulk, Limits::default())
        .is_err());
    assert!(db
        .explain_query_plan("SELECT ?65", &[], Limits::default())
        .is_err());
    // The operation caps are temporary; ordinary read-only validation remains unchanged.
    let regular = db.query("SELECT ?65").unwrap_err();
    assert!(matches!(
        regular,
        forma_data::Error::Sqlite(rusqlite::Error::InvalidParameterCount(0, 65))
    ));
    assert!(db
        .explain_query_plan("SELECT 1\0 -- cannot split", &[], Limits::default())
        .is_err());
    assert!(db
        .explain_query_plan(
            &format!("SELECT 1 /*{}*/", "x".repeat(MAX_PLAN_SQL_BYTES)),
            &[],
            Limits::default()
        )
        .is_err());
}

#[test]
fn row_and_serialized_byte_limits_never_return_partial_nodes() {
    let t = tempdir().unwrap();
    let mut db = SqliteSession::create_new(t.path().join("data.sqlite")).unwrap();
    let sql = "SELECT 1 UNION ALL SELECT 2 UNION ALL SELECT 3 UNION ALL SELECT 4";
    let all = db.explain_query_plan(sql, &[], Limits::default()).unwrap();
    assert!(all.nodes().len() > 3 && !all.is_truncated());
    let small = db
        .explain_query_plan(
            sql,
            &[],
            Limits {
                max_rows: 3,
                ..Limits::default()
            },
        )
        .unwrap();
    assert_eq!(small.nodes(), &all.nodes()[..3]);
    assert!(small.is_truncated());
    let exact = db
        .explain_query_plan(
            sql,
            &[],
            Limits {
                max_rows: all.nodes().len(),
                ..Limits::default()
            },
        )
        .unwrap();
    assert!(!exact.is_truncated());

    let quoted = format!("long{}", "名\t\\\"\"".repeat(800));
    db.transaction(&format!("CREATE TABLE \"{quoted}\" (data);"), Commit)
        .unwrap();
    let sql = format!("SELECT data FROM \"{quoted}\"");
    let plan = db
        .explain_query_plan(
            &sql,
            &[],
            Limits {
                max_bytes: 256,
                ..Limits::default()
            },
        )
        .unwrap();
    assert!(plan.is_truncated());
    assert!(plan.nodes().is_empty());
    let mut encoded = Vec::new();
    plan.write_json(&mut encoded).unwrap();
    assert!(encoded.len() < 256);
    let timed = db.explain_query_plan(
        &sql,
        &[],
        Limits {
            timeout: Duration::from_nanos(1),
            ..Limits::default()
        },
    );
    assert!(timed.unwrap_err().to_string().contains("deadline"));
}
