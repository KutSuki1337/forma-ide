use forma_data::er_graph::{EdgeStatus, Limits, NodeStatus};
use forma_data::SqliteSession;
use rusqlite::Connection;
use sha2::{Digest, Sha256};
use std::path::Path;
use std::time::Duration;
use tempfile::tempdir;

fn fixture(path: &Path) -> SqliteSession {
    Connection::open(path).unwrap().execute_batch(
        "CREATE TABLE \"Родитель_P\" (\"A'name\" INT, \"B\"\"name\" TEXT, PRIMARY KEY(\"B\"\"name\",\"A'name\")) WITHOUT ROWID;
         CREATE TABLE child (
            implicit_first TEXT, implicit_last INT, exact_first TEXT, exact_last INT,
            missing INT REFERENCES \"lost.sqlite.parent\"(id),
            v INT REFERENCES not_table(id), broken INT REFERENCES \"Родитель_P\"(not_column),
            wrong_arity INT REFERENCES \"Родитель_P\",
            FOREIGN KEY(implicit_first,implicit_last) REFERENCES \"Родитель_p\" ON UPDATE CASCADE ON DELETE RESTRICT,
            FOREIGN KEY(exact_first, exact_last) REFERENCES \"Родитель_p\"(\"b\"\"Name\",\"a'Name\") ON DELETE SET NULL);
         CREATE TABLE tree(id INTEGER PRIMARY KEY,parent INT REFERENCES Tree);
         CREATE TABLE metadata_only(x TEXT DEFAULT 'never_default_output' CHECK(x <> 'never_predicate_output'),
             lower_x TEXT AS (lower(x)) VIRTUAL);
         INSERT INTO metadata_only(x) VALUES('never_row_output');
         CREATE INDEX conditional ON metadata_only (x) WHERE x <> 'never_index_predicate';
         CREATE VIEW not_table AS SELECT id FROM tree;
         CREATE VIRTUAL TABLE virt USING fts5(entry);"
    ).unwrap();
    SqliteSession::open_read_only(path).unwrap()
}

#[test]
fn actual_composite_self_and_implicit_pk_mapping_preserves_native_declarations() {
    let t = tempdir().unwrap();
    let path = t.path().join("data.sqlite");
    let db = fixture(&path);
    let before = Sha256::digest(std::fs::read(&path).unwrap());
    let graph = db.er_graph(Limits::default()).unwrap();
    assert!(graph.nodes().windows(2).all(|p| p[0].id < p[1].id));
    assert!(graph
        .edges()
        .windows(2)
        .all(|p| (&p[0].source, p[0].fk_id) < (&p[1].source, p[1].fk_id)));
    assert!(graph
        .edges()
        .iter()
        .all(|edge| graph.nodes().iter().any(|n| n.id == edge.target)));
    let self_edge = graph.edges().iter().find(|e| e.self_relation).unwrap();
    assert_eq!(self_edge.source, "main:tree");
    assert_eq!(self_edge.declared_target, "Tree");
    assert_eq!(self_edge.target, self_edge.source);
    assert_eq!(self_edge.columns[0].from.as_deref(), Some("parent"));
    assert_eq!(self_edge.columns[0].to.as_deref(), Some("id"));
    let implicit = graph
        .edges()
        .iter()
        .find(|e| e.on_update == "CASCADE")
        .unwrap();
    assert_eq!(implicit.target, "main:Родитель_P");
    assert_eq!(implicit.on_delete, "RESTRICT");
    assert_eq!(implicit.status, EdgeStatus::Resolved);
    assert_eq!(implicit.columns[0].declared_to, None);
    assert_eq!(implicit.columns[0].to.as_deref(), Some("B\"name"));
    assert_eq!(implicit.columns[1].to.as_deref(), Some("A'name"));
    assert_eq!(implicit.columns[1].resolution, "implicit_primary_key");
    let exact = graph
        .edges()
        .iter()
        .find(|e| e.on_delete == "SET NULL")
        .unwrap();
    assert_eq!(exact.columns[0].declared_to.as_deref(), Some("b\"Name"));
    assert_eq!(exact.columns[0].to.as_deref(), Some("B\"name"));
    assert_eq!(exact.columns[0].resolution, "explicit");
    let missing = graph
        .edges()
        .iter()
        .find(|e| e.status == EdgeStatus::MissingTable)
        .unwrap();
    assert_eq!(missing.target, "missing:lost.sqlite.parent");
    assert!(graph
        .nodes()
        .iter()
        .any(|n| n.id == missing.target && n.status == NodeStatus::Missing));
    assert!(graph.nodes().iter().any(|n| n.name == "not_table"
        && n.status == NodeStatus::Unsupported
        && n.columns.is_empty()));
    assert!(graph
        .nodes()
        .iter()
        .any(|n| n.name == "virt" && n.kind == "virtual_table"));
    assert!(graph
        .edges()
        .iter()
        .any(|e| e.target == "main:not_table" && e.status == EdgeStatus::UnsupportedTable));
    for unresolved in ["missing_target_column", "implicit_primary_key_unavailable"] {
        assert!(graph
            .edges()
            .iter()
            .any(|e| e.status == EdgeStatus::UnresolvedColumns
                && e.columns[0].resolution == unresolved));
    }
    let wire = std::str::from_utf8(graph.json()).unwrap();
    for withheld in [
        "never_default_output",
        "never_predicate_output",
        "never_index_predicate",
        "never_row_output",
        "CREATE TABLE",
        "has_default",
    ] {
        assert!(!wire.contains(withheld));
    }
    assert_eq!(graph.json(), db.er_graph(Limits::default()).unwrap().json());
    assert_eq!(before, Sha256::digest(std::fs::read(path).unwrap()));
}

#[test]
fn all_resource_limits_fail_closed_and_scopes_are_restored() {
    let t = tempdir().unwrap();
    let path = t.path().join("data.sqlite");
    let db = fixture(&path);
    let graph = db.er_graph(Limits::default()).unwrap();
    let exact = Limits {
        max_nodes: graph.nodes().len(),
        max_edges: graph.edges().len(),
        max_bytes: graph.json().len() + 1,
        ..Limits::default()
    };
    assert_eq!(db.er_graph(exact).unwrap().json(), graph.json());
    let too_small = [
        (
            Limits {
                max_nodes: exact.max_nodes - 1,
                ..exact
            },
            "node limit",
        ),
        (
            Limits {
                max_edges: exact.max_edges - 1,
                ..exact
            },
            "edge limit",
        ),
        (
            Limits {
                max_rows: 1,
                ..exact
            },
            "row limit",
        ),
        (
            Limits {
                max_bytes: exact.max_bytes - 1,
                ..exact
            },
            "byte limit",
        ),
        (
            Limits {
                timeout: Duration::from_nanos(1),
                ..exact
            },
            "deadline",
        ),
    ];
    for (limits, label) in too_small {
        assert!(db.er_graph(limits).unwrap_err().to_string().contains(label));
    }
    assert!(db.query("PRAGMA main.table_list").is_err());
    assert!(db
        .explain_query_plan(
            "PRAGMA main.foreign_key_list('child')",
            &[],
            Default::default()
        )
        .is_err());
    assert!(db.inspect_table("child", Default::default()).is_ok());
    assert!(db.er_graph(exact).is_ok());
}

#[test]
fn empty_catalog_is_valid_and_missing_spelling_is_deterministic() {
    let t = tempdir().unwrap();
    let path = t.path().join("empty.sqlite");
    drop(SqliteSession::create_new(&path).unwrap());
    let db = SqliteSession::open_read_only(&path).unwrap();
    let empty = db
        .er_graph(Limits {
            max_edges: 0,
            ..Limits::default()
        })
        .unwrap();
    assert!(empty.nodes().is_empty() && empty.edges().is_empty());
    drop(db);
    Connection::open(&path)
        .unwrap()
        .execute_batch(
            "CREATE TABLE Z(b REFERENCES Target(id)); CREATE TABLE A(a REFERENCES target(id));",
        )
        .unwrap();
    let db = SqliteSession::open_read_only(&path).unwrap();
    let graph = db.er_graph(Limits::default()).unwrap();
    let missing = graph
        .nodes()
        .iter()
        .filter(|n| n.status == NodeStatus::Missing)
        .collect::<Vec<_>>();
    assert_eq!(missing.len(), 1);
    assert_eq!(missing[0].id, "missing:target");
    assert_eq!(missing[0].name, "Target");
    assert_eq!(graph.edges()[0].declared_target, "target");
    assert_eq!(graph.edges()[1].declared_target, "Target");
}
