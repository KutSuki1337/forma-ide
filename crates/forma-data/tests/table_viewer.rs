use forma_data::table_viewer::{
    Cell, Error, Options, ValueKind, Viewer, MAX_CELL_BYTES, MAX_PAGE_BYTES,
};
use rusqlite::Connection;
use std::path::Path;
use tempfile::tempdir;

fn setup(path: &Path) -> Connection {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch("CREATE TABLE fixture(id INTEGER PRIMARY KEY, label TEXT, payload BLOB, score REAL, mixed); INSERT INTO fixture VALUES (-9223372036854775808,'Ош🦀',x'00FF',1.125,NULL),(0,CAST(x'FF00' AS TEXT),x'',-2.0,0),(9223372036854775807,'',zeroblob(6300000),1e999,CAST(x'610062' AS TEXT));CREATE VIEW sibling AS SELECT * FROM fixture;").unwrap();
    conn
}

#[test]
fn exact_values_at_signed_edges_and_no_materialization_for_huge_blob() {
    let t = tempdir().unwrap();
    let path = t.path().join("sample.sqlite");
    let _create = setup(&path);
    let mut view = Viewer::open(&path).unwrap();
    let p = view
        .page(
            "fixture",
            Options {
                limit: 2,
                after: None,
            },
        )
        .unwrap();
    assert_eq!(p.rows[0].rowid, i64::MIN);
    assert_eq!(p.rows[1].rowid, 0);
    assert!(p.rows[0].cells.iter().eq(&[
        Cell::Integer(i64::MIN),
        Cell::Text("Ош🦀".into()),
        Cell::Blob(vec![0, 255]),
        Cell::RealBits(1.125f64.to_bits()),
        Cell::Null
    ]));
    assert!(p.rows[1].cells[1] == Cell::InvalidText(vec![255, 0]));
    assert!(p.rows[1].cells[2] == Cell::Blob(vec![]));
    let q = view
        .page(
            "fixture",
            Options {
                limit: 1,
                after: p.next_cursor.as_deref(),
            },
        )
        .unwrap();
    assert_eq!(q.rows.len(), 1);
    assert_eq!(q.rows[0].rowid, i64::MAX);
    assert!(
        q.rows[0].cells[2]
            == Cell::Omitted {
                kind: ValueKind::Blob,
                bytes: 6_300_000
            }
    );
    assert!(q.rows[0].cells[4] == Cell::Text("a\0b".into()));
    assert!(q.next_cursor.is_none());
}

#[test]
fn cursors_bind_file_and_schema_and_common_writes_invalidate() {
    let t = tempdir().unwrap();
    let path = t.path().join("sample.sqlite");
    let conn = setup(&path);
    let mut view = Viewer::open(&path).unwrap();
    let build = |after| Options { limit: 1, after };
    let token = view
        .page("fixture", build(None))
        .unwrap()
        .next_cursor
        .unwrap();
    conn.execute_batch(
        "CREATE TABLE other(id INTEGER PRIMARY KEY, label TEXT, payload BLOB, score REAL, mixed);",
    )
    .unwrap();
    assert!(matches!(
        view.page("fixture", build(Some(&token))),
        Err(Error::Changed)
    ));
    let token = view
        .page("fixture", build(None))
        .unwrap()
        .next_cursor
        .unwrap();
    assert!(matches!(
        view.page("other", build(Some(&token))),
        Err(Error::Changed)
    ));
    let wrong = t.path().join("other.sqlite");
    let _c = setup(&wrong);
    let mut other = Viewer::open(&wrong).unwrap();
    assert!(matches!(
        other.page("fixture", build(Some(&token))),
        Err(Error::Changed)
    ));
    assert!(matches!(
        view.page("fixture", build(Some("invalid"))),
        Err(Error::BadCursor)
    ));
    conn.execute("UPDATE fixture SET label='new' WHERE id=0", [])
        .unwrap();
    assert!(matches!(
        view.page("fixture", build(Some(&token))),
        Err(Error::Changed)
    ));
    assert!(view.page("fixture", build(None)).is_ok());
}

#[test]
fn physical_rowid_alias_fallback_fails_closed_for_opaque_shapes() {
    let t = tempdir().unwrap();
    let path = t.path().join("sample.sqlite");
    let conn = setup(&path);
    conn.execute_batch("CREATE TABLE ordinary(rowid TEXT, n); INSERT INTO ordinary VALUES('visible',99); CREATE TABLE blocked(rowid,_rowid_,oid); CREATE TABLE generated(n, v AS (n)); CREATE TABLE keyed(id INTEGER PRIMARY KEY) WITHOUT ROWID;").unwrap();
    let mut view = Viewer::open(&path).unwrap();
    let page = view.page("ordinary", Options::default()).unwrap();
    assert_eq!(page.schema.rowid_alias, "_rowid_");
    assert_eq!(page.rows[0].rowid, 1);
    assert!(page.rows[0].cells[0] == Cell::Text("visible".into()));
    for table in [
        "sibling",
        "keyed",
        "blocked",
        "generated",
        "sqlite_schema",
        "missing",
        "fixture; SELECT 1",
    ] {
        assert!(matches!(
            view.page(table, Options::default()),
            Err(Error::Unsupported)
        ));
    }
    assert!(matches!(
        view.page(
            "fixture",
            Options {
                limit: 129,
                after: None
            }
        ),
        Err(Error::BadLimit)
    ));
}

#[test]
fn page_budget_paginates_before_row_and_never_uses_partial_values() {
    let t = tempdir().unwrap();
    let path = t.path().join("wide.sqlite");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch("CREATE TABLE batches(body BLOB); WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<92) INSERT INTO batches SELECT zeroblob(16384) FROM n;").unwrap();
    let mut viewer = Viewer::open(&path).unwrap();
    let p = viewer
        .page(
            "batches",
            Options {
                limit: 128,
                after: None,
            },
        )
        .unwrap();
    assert!(p.rows.len() < 92 && !p.rows.is_empty());
    let mut json = Vec::new();
    p.write_json(&mut json).unwrap();
    assert!(json.len() <= MAX_PAGE_BYTES);
    assert!(p
        .rows
        .iter()
        .all(|r| matches!(&r.cells[0],Cell::Blob(b) if b.len()==MAX_CELL_BYTES)));
    let q = viewer
        .page(
            "batches",
            Options {
                limit: 128,
                after: p.next_cursor.as_deref(),
            },
        )
        .unwrap();
    assert_eq!(q.rows[0].rowid, p.rows.last().unwrap().rowid + 1);
    assert_eq!(q.rows.len() + p.rows.len(), 92);
    assert!(q.next_cursor.is_none());
}

#[cfg(unix)]
#[test]
fn reopened_path_with_different_file_identity_is_not_the_same_view() {
    let t = tempdir().unwrap();
    let old = t.path().join("sample.sqlite");
    let swap = t.path().join("new.sqlite");
    let _a = setup(&old);
    let _b = setup(&swap);
    let mut view = Viewer::open(&old).unwrap();
    std::fs::rename(swap, &old).unwrap();
    assert!(matches!(
        view.page("fixture", Options::default()),
        Err(Error::Changed)
    ));
}
