use forma_data::schema_compare::{compare, Limits};
use forma_data::SqliteSession;
use rusqlite::Connection;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::time::Duration;
use tempfile::tempdir;

fn make(path: &Path, sql: &str) -> SqliteSession {
    Connection::open(path).unwrap().execute_batch(sql).unwrap();
    SqliteSession::open_read_only(path).unwrap()
}

fn doc(left: &SqliteSession, right: &SqliteSession) -> Value {
    serde_json::from_slice(compare(left, right, Limits::default()).unwrap().json()).unwrap()
}

#[test]
fn actual_structural_delta_includes_order_types_nullability_pk_indexes_and_fks() {
    let t = tempdir().unwrap();
    let left = t.path().join("left.sqlite");
    let right = t.path().join("right.sqlite");
    let parent = "CREATE TABLE parent(a INT,b TEXT,PRIMARY KEY(a,b));";
    let before = make(&left, &format!("{parent} CREATE TABLE \"общая 'точно'\"(a INT,b TEXT,drop_me,PRIMARY KEY(a,b),FOREIGN KEY(a,b) REFERENCES parent(a,b) ON UPDATE CASCADE); CREATE INDEX ix ON \"общая 'точно'\"(b); CREATE TABLE old_only(x);"));
    let after = make(&right, &format!("{parent} CREATE TABLE \"общая 'точно'\"(b TEXT NOT NULL,a BLOB,new_field,PRIMARY KEY(b,a),FOREIGN KEY(a,b) REFERENCES parent(a,b) ON UPDATE RESTRICT); CREATE UNIQUE INDEX ix ON \"общая 'точно'\"(b DESC); CREATE TABLE new_only(x);"));
    let original = [
        Sha256::digest(std::fs::read(left).unwrap()),
        Sha256::digest(std::fs::read(right).unwrap()),
    ];
    let result = doc(&before, &after);
    assert_eq!(result["status"], "supported_differences");
    assert_eq!(result["tables"]["added"][0]["name"], "new_only");
    assert_eq!(result["tables"]["removed"][0]["name"], "old_only");
    let table = &result["tables"]["changed"][0];
    assert_eq!(table["name"], "общая 'точно'");
    assert_eq!(table["columns"]["added"][0]["name"], "new_field");
    assert_eq!(table["columns"]["removed"][0]["name"], "drop_me");
    assert_eq!(
        table["columns"]["changed"][0]["fields"],
        json!([
            "affinity",
            "declared_type",
            "position",
            "primary_key_position"
        ])
    );
    assert_eq!(
        table["columns"]["changed"][1]["fields"],
        json!(["not_null", "position", "primary_key_position"])
    );
    let ix = table["indexes"]["changed"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["name"] == "ix")
        .unwrap();
    assert!(ix["after"]["unique"].as_bool().unwrap());
    assert!(ix["after"]["terms"][0]["descending"].as_bool().unwrap());
    assert_eq!(
        table["foreign_keys"]["changed"][0]["fields"],
        json!(["on_update"])
    );
    assert_eq!(
        table["foreign_keys"]["changed"][0]["before"]["columns"][1]["to"],
        "b"
    );
    assert_eq!(result, doc(&before, &after));
    let now = [t.path().join("left.sqlite"), t.path().join("right.sqlite")]
        .map(|p| Sha256::digest(std::fs::read(p).unwrap()));
    assert_eq!(now, original);
}

#[test]
fn opaque_changes_and_views_never_imply_equivalence() {
    let t = tempdir().unwrap();
    let before = make(&t.path().join("a.sqlite"), "CREATE TABLE data(x INT DEFAULT 37591 CHECK(x>=0), y INT AS (x+1)); CREATE INDEX exp ON data(abs(x)) WHERE x > 14531; CREATE VIEW unavailable AS SELECT * FROM non_existing_source; CREATE VIRTUAL TABLE fts USING fts5(entry); CREATE TRIGGER tr AFTER INSERT ON data BEGIN SELECT 1; END;");
    let after = make(&t.path().join("b.sqlite"), "CREATE TABLE data(x INT DEFAULT 63842 CHECK(x>=1), y INT AS (x+2)); CREATE INDEX exp ON data(-x) WHERE x > 78912; CREATE VIEW unavailable AS SELECT * FROM another_non_existing_source; CREATE VIRTUAL TABLE fts USING fts5(entry); CREATE TRIGGER tr AFTER INSERT ON data BEGIN SELECT 2; END;");
    let report = compare(&before, &after, Limits::default()).unwrap();
    let wire = std::str::from_utf8(report.json()).unwrap();
    let result: Value = serde_json::from_slice(report.json()).unwrap();
    assert_eq!(result["status"], "no_supported_differences");
    assert_eq!(result["schema_equivalence"], "not_assessed");
    assert_eq!(
        result["unsupported"]["before"],
        result["unsupported"]["after"]
    );
    let kinds = result["unsupported"]["before"].as_array().unwrap();
    for kind in [
        "view",
        "virtual_table",
        "shadow_table",
        "trigger",
        "column_default_value",
        "generated_expression",
        "index_expression",
        "partial_index_predicate",
    ] {
        assert!(kinds.iter().any(|entry| entry["kind"] == kind));
    }
    for withheld in [
        "37591",
        "63842",
        "14531",
        "78912",
        "non_existing_source",
        "CREATE INDEX",
    ] {
        assert!(!wire.contains(withheld));
    }
    assert!(before.query("PRAGMA main.table_list").is_err());
    assert!(before
        .explain_query_plan("PRAGMA main.table_xinfo('data')", &[], Default::default())
        .is_err());
}

#[test]
fn fk_multisets_ignore_declaration_order_but_show_action_changes() {
    let t = tempdir().unwrap();
    let make_fk = |name, body| {
        make(
            &t.path().join(name),
            &format!("CREATE TABLE p(id INT PRIMARY KEY); CREATE TABLE c(x INT, y INT, {body});"),
        )
    };
    let a = make_fk("a.sqlite", "FOREIGN KEY(x) REFERENCES p(id) ON DELETE CASCADE, FOREIGN KEY(y) REFERENCES p, FOREIGN KEY(x) REFERENCES p(id) ON DELETE SET NULL");
    let reorder = make_fk("b.sqlite", "FOREIGN KEY(x) REFERENCES p(id) ON DELETE SET NULL, FOREIGN KEY(x) REFERENCES p(id) ON DELETE CASCADE, FOREIGN KEY(y) REFERENCES p");
    let revised = make_fk("c.sqlite", "FOREIGN KEY(x) REFERENCES p(id) ON DELETE RESTRICT, FOREIGN KEY(y) REFERENCES p, FOREIGN KEY(x) REFERENCES p(id) ON DELETE CASCADE");
    assert_eq!(doc(&a, &reorder)["status"], "no_supported_differences");
    let result = doc(&a, &revised);
    let delta = &result["tables"]["changed"][0]["foreign_keys"];
    assert_eq!(delta["added"], json!([]));
    assert_eq!(delta["removed"], json!([]));
    assert_eq!(delta["changed"].as_array().unwrap().len(), 1);
    assert_eq!(delta["changed"][0]["before"]["on_delete"], "SET NULL");
    assert_eq!(delta["changed"][0]["after"]["on_delete"], "RESTRICT");
}

#[test]
fn schema_compare_budgets_are_total_and_fail_closed() {
    let t = tempdir().unwrap();
    let a = make(
        &t.path().join("a.sqlite"),
        "CREATE TABLE a(x TEXT NOT NULL); CREATE INDEX some_index ON a(x);",
    );
    let b = make(
        &t.path().join("b.sqlite"),
        "CREATE TABLE b(y INTEGER DEFAULT 95); CREATE INDEX other_index ON b(y);",
    );
    let all = compare(&a, &b, Limits::default()).unwrap();
    let exact = Limits {
        max_bytes: all.json().len() + 1,
        ..Limits::default()
    };
    assert_eq!(compare(&a, &b, exact).unwrap().json(), all.json());
    let denied = [
        (
            Limits {
                max_bytes: exact.max_bytes - 1,
                ..exact
            },
            "byte limit",
        ),
        (
            Limits {
                max_rows: 2,
                ..exact
            },
            "row limit",
        ),
        (
            Limits {
                timeout: Duration::from_nanos(1),
                ..exact
            },
            "deadline",
        ),
    ];
    for (limits, expected) in denied {
        assert!(compare(&a, &b, limits)
            .unwrap_err()
            .to_string()
            .contains(expected));
    }
    assert!(compare(&a, &b, exact).is_ok());
}
