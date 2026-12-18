use forma_data::table_inspector::{IndexOrigin, IndexTarget, Limits};
use forma_data::{Cell, SqliteSession, TransactionEnd::Commit};
use rusqlite::Connection;
use serde_json::Value;
use std::path::Path;
use std::time::Duration;
use tempfile::tempdir;

fn fixture(path: &Path) {
    Connection::open(path)
        .unwrap()
        .execute_batch(
            "CREATE TABLE parent(a INT, b TEXT, PRIMARY KEY(a,b)) WITHOUT ROWID;
             CREATE TABLE fallback(id INTEGER PRIMARY KEY);
             CREATE TABLE \"items 'quoted'\"(
               id INTEGER PRIMARY KEY, label TEXT, a INT, b TEXT, implicit INT,
               FOREIGN KEY(a,b) REFERENCES parent(a,b) ON UPDATE CASCADE ON DELETE SET NULL,
               FOREIGN KEY (implicit) REFERENCES fallback ON UPDATE RESTRICT ON DELETE NO ACTION,
               UNIQUE (label,b));
             CREATE UNIQUE INDEX \"index 'composite'\" ON \"items 'quoted'\" (a DESC, label COLLATE NOCASE);
             CREATE INDEX \"index 'expression'\" ON \"items 'quoted'\" (lower(label), b DESC) WHERE label <> 'only-in-definition';
             CREATE VIEW non_table AS SELECT id FROM \"items 'quoted'\";
             CREATE VIRTUAL TABLE virtual_docs USING fts5(entry);
             CREATE TABLE \"main.literal\"(value);
             CREATE TABLE pragma_index_list(name TEXT, origin TEXT);
             INSERT INTO pragma_index_list VALUES ('spoofed','c');
             INSERT INTO \"items 'quoted'\"(id,label) VALUES(7,'never-read-cell');",
        )
        .unwrap();
}

#[test]
fn exact_index_kinds_order_and_foreign_key_links() {
    let t = tempdir().unwrap();
    let path = t.path().join("data.sqlite");
    fixture(&path);
    let db = SqliteSession::open_read_only(&path).unwrap();
    let info = db
        .inspect_table("items 'quoted'", Limits::default())
        .unwrap();
    assert_eq!(info.table(), "items 'quoted'");
    assert!(!info.is_strict() && !info.without_rowid());
    let composite = &info.indexes()[0];
    assert_eq!(composite.name, "index 'composite'");
    assert!(composite.unique && !composite.partial);
    assert_eq!(composite.origin, IndexOrigin::CreateIndex);
    assert_eq!(
        composite.terms[0].target,
        IndexTarget::Column {
            id: 2,
            name: "a".into()
        }
    );
    assert!(composite.terms[0].is_key && composite.terms[0].descending);
    assert_eq!(composite.terms[1].collation.as_deref(), Some("NOCASE"));
    assert_eq!(composite.terms[2].target, IndexTarget::Rowid);
    assert!(!composite.terms[2].is_key);
    let expression = &info.indexes()[1];
    assert!(expression.partial && !expression.unique);
    assert_eq!(expression.terms[0].target, IndexTarget::Expression);
    assert!(expression.terms[0].is_key);
    assert_eq!(info.indexes()[2].origin, IndexOrigin::UniqueConstraint);
    assert!(info.indexes().iter().all(|index| index.name != "spoofed"));
    let fk = info
        .foreign_keys()
        .iter()
        .find(|f| f.references_table == "parent")
        .unwrap();
    assert_eq!(fk.on_update, "CASCADE");
    assert_eq!(fk.on_delete, "SET NULL");
    assert_eq!(
        fk.columns
            .iter()
            .map(|col| (col.from.as_str(), col.to.as_deref()))
            .collect::<Vec<_>>(),
        vec![("a", Some("a")), ("b", Some("b"))]
    );
    let implicit = info
        .foreign_keys()
        .iter()
        .find(|f| f.references_table == "fallback")
        .unwrap();
    assert_eq!(implicit.columns[0].to, None);
    assert_eq!(implicit.on_update, "RESTRICT");
    let mut wire = Vec::new();
    info.write_json(&mut wire).unwrap();
    let wire = String::from_utf8(wire).unwrap();
    assert!(!wire.contains("only-in-definition") && !wire.contains("never-read-cell"));
    let json: Value = serde_json::from_str(&wire).unwrap();
    assert_eq!(json["format"], "forma-sqlite-table-relationships");
    assert_eq!(json["indexes"][1]["terms"][0]["kind"], "expression");
    let wr = db.inspect_table("parent", Limits::default()).unwrap();
    assert!(wr.without_rowid());
    assert_eq!(wr.indexes()[0].origin, IndexOrigin::PrimaryKey);
}

#[test]
fn table_lookup_is_exact_and_catalog_scope_does_not_weaken_sql_policy() {
    let t = tempdir().unwrap();
    let path = t.path().join("data.sqlite");
    fixture(&path);
    let mut db = SqliteSession::open_existing(&path).unwrap();
    let before = std::fs::read(&path).unwrap();
    assert!(db.query("PRAGMA main.table_list('parent')").is_err());
    assert!(db.query("PRAGMA main.user_version=7").is_err());
    for rejected in [
        "non_table",
        "virtual_docs",
        "virtual_docs_data",
        "PARENT",
        "absent",
        "sqlite_schema",
        "sqlite_master",
        "\0",
        "'); DROP TABLE parent; --",
        "main.parent",
    ] {
        assert!(
            db.inspect_table(rejected, Limits::default()).is_err(),
            "{rejected:?}"
        );
    }
    let named = db.inspect_table("main.literal", Limits::default()).unwrap();
    assert!(named.indexes().is_empty() && named.foreign_keys().is_empty());
    assert!(db.query("PRAGMA main.table_list('parent')").is_err());
    assert!(db
        .explain_query_plan("PRAGMA main.table_list('parent')", &[], Default::default())
        .is_err());
    assert_eq!(
        db.query("SELECT id FROM \"items 'quoted'\"").unwrap().rows,
        vec![vec![Cell::Integer(7)]]
    );
    let other = t.path().join("not-created.sqlite");
    assert!(db
        .transaction(
            &format!("ATTACH '{}' AS another", other.to_string_lossy()),
            Commit
        )
        .is_err());
    assert!(!other.exists());
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

#[test]
fn exact_limits_fail_closed_instead_of_hiding_constraints() {
    let t = tempdir().unwrap();
    let path = t.path().join("data.sqlite");
    fixture(&path);
    let db = SqliteSession::open_read_only(path).unwrap();
    let info = db
        .inspect_table("items 'quoted'", Limits::default())
        .unwrap();
    let row_count = 1
        + info
            .indexes()
            .iter()
            .map(|i| 1 + i.terms.len())
            .sum::<usize>()
        + info
            .foreign_keys()
            .iter()
            .map(|f| f.columns.len())
            .sum::<usize>();
    let mut bytes = Vec::new();
    info.write_json(&mut bytes).unwrap();
    let exact = Limits {
        max_rows: row_count,
        max_bytes: bytes.len() + 1,
        ..Limits::default()
    };
    assert_eq!(db.inspect_table("items 'quoted'", exact).unwrap(), info);
    let rows = Limits {
        max_rows: exact.max_rows - 1,
        ..exact
    };
    assert!(db
        .inspect_table("items 'quoted'", rows)
        .unwrap_err()
        .to_string()
        .contains("row limit"));
    let output = Limits {
        max_bytes: exact.max_bytes - 1,
        ..exact
    };
    assert!(db
        .inspect_table("items 'quoted'", output)
        .unwrap_err()
        .to_string()
        .contains("byte limit"));
    let timeout = Limits {
        timeout: Duration::from_nanos(1),
        ..exact
    };
    assert!(db
        .inspect_table("items 'quoted'", timeout)
        .unwrap_err()
        .to_string()
        .contains("deadline"));
    assert!(db.inspect_table("items 'quoted'", exact).is_ok());
}
