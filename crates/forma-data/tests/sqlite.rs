use forma_data::{
    Cell, SqliteSession,
    TransactionEnd::{Commit, Rollback},
    MAX_RESULT_ROWS,
};
use rusqlite::{Connection, OpenFlags};
use std::path::Path;
use tempfile::tempdir;

fn observer(path: &Path) -> rusqlite::Result<Connection> {
    Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
}

#[test]
fn on_disk_commit_preview_and_typed_values() -> Result<(), Box<dyn std::error::Error>> {
    let tmp = tempdir()?;
    let path = tmp.path().join("Данные 数据.sqlite");
    let mut db = SqliteSession::create_new(&path)?;
    assert_eq!(&std::fs::read(&path)?[..16], b"SQLite format 3\0");
    assert!(db.schema()?.rows.is_empty());
    let sql = "CREATE TABLE sample(id INTEGER PRIMARY KEY, label TEXT, missing, bytes BLOB);\nINSERT INTO sample VALUES(9223372036854775807, 'Привет 世界; 🦀', NULL, x'00FF');";
    let report = db.transaction(sql, Rollback)?;
    assert_eq!(report.end, Rollback);
    assert_eq!((report.statements, report.changed_rows), (2, 1));
    // Observe the actual file through another connection, not the session's cache.
    let external = observer(&path)?;
    assert_eq!(
        external.query_row(
            "SELECT count(*) FROM sqlite_schema WHERE name='sample'",
            [],
            |r| r.get::<_, i64>(0)
        )?,
        0
    );
    db.transaction(sql, Commit)?;
    let check = external.query_row("SELECT id, label, missing, bytes FROM sample", [], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, Option<i64>>(2)?,
            r.get::<_, Vec<u8>>(3)?,
        ))
    })?;
    assert_eq!(
        check,
        (i64::MAX, "Привет 世界; 🦀".to_owned(), None, vec![0, 255])
    );
    let typed =
        db.query("SELECT id, label, missing, bytes, 2.0, cast(x'FF' as text) FROM sample")?;
    assert_eq!(
        typed.rows,
        vec![vec![
            Cell::Integer(i64::MAX),
            Cell::Text("Привет 世界; 🦀".into()),
            Cell::Null,
            Cell::Blob(vec![0, 255]),
            Cell::Real(2.),
            Cell::InvalidText(vec![255])
        ]]
    );
    let report = db.transaction(
        "UPDATE sample SET label='new'; DELETE FROM sample;",
        Rollback,
    )?;
    assert_eq!(report.changed_rows, 2);
    drop(db);
    drop(external);
    assert_eq!(
        SqliteSession::open_read_only(&path)?
            .query("SELECT label FROM sample")?
            .rows,
        vec![vec![Cell::Text("Привет 世界; 🦀".into())]]
    );
    Ok(())
}

#[test]
fn failure_mid_batch_and_at_commit_rolls_back() -> Result<(), Box<dyn std::error::Error>> {
    let tmp = tempdir()?;
    let path = tmp.path().join("data.sqlite");
    let mut db = SqliteSession::create_new(&path)?;
    db.transaction("CREATE TABLE parent(id INTEGER PRIMARY KEY); CREATE TABLE child(pid INTEGER REFERENCES parent(id) DEFERRABLE INITIALLY DEFERRED)",Commit)?;
    for script in [
        "INSERT INTO parent VALUES(5); INSERT INTO parent VALUES(5)",
        "INSERT INTO parent VALUES(5); INSERT INTO child VALUES(9)",
        "INSERT INTO parent VALUES(5); SELECT 123",
        "INSERT INTO parent VALUES(5); INSERT OR ROLLBACK INTO parent VALUES(5)",
    ] {
        assert!(db.transaction(script, Commit).is_err());
        let count = observer(&path)?.query_row(
            "SELECT (SELECT count(*) FROM parent)+(SELECT count(*) FROM child)",
            [],
            |r| r.get::<_, i64>(0),
        )?;
        assert_eq!(count, 0);
    }
    db.transaction(
        "INSERT INTO parent VALUES(5); INSERT INTO child VALUES(5)",
        Commit,
    )?;
    assert_eq!(
        db.query("SELECT pid FROM child")?.rows,
        vec![vec![Cell::Integer(5)]]
    );
    Ok(())
}

#[test]
fn host_controls_transaction_boundary_and_read_scope() -> Result<(), Box<dyn std::error::Error>> {
    let tmp = tempdir()?;
    let path = tmp.path().join("one.sqlite");
    let mut db = SqliteSession::create_new(&path)?;
    db.transaction("CREATE TABLE list(id INTEGER)", Commit)?;
    for script in [
        "INSERT INTO list VALUES(1); COMMIT;",
        "INSERT INTO list VALUES(1); SAVEPOINT t;",
        "INSERT INTO list VALUES(1); PRAGMA user_version=9",
        "INSERT INTO list VALUES(1); ATTACH ':memory:' AS other;",
        "INSERT INTO list VALUES(1); BEGIN TRANSACTION",
    ] {
        assert!(db.transaction(script, Rollback).is_err());
    }
    for query in [
        "INSERT INTO list VALUES (111) RETURNING id",
        "SELECT 1; INSERT INTO list VALUES(2)",
        "SELECT 1; SELECT 2",
        "PRAGMA user_version=9",
        "SELECT ?1",
        "",
        "SELECT 1\0;",
    ] {
        assert!(db.query(query).is_err());
    }
    let obs = observer(&path)?;
    assert_eq!(
        obs.query_row("SELECT count(*) FROM list", [], |r| r.get::<_, i64>(0))?,
        0
    );
    assert_eq!(
        obs.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))?,
        0
    );
    assert!(SqliteSession::open_read_only(&path)?
        .transaction("DELETE FROM list", Commit)
        .is_err());
    Ok(())
}

#[test]
fn sqlite_handles_trigger_bodies_and_quoted_semicolons() -> Result<(), Box<dyn std::error::Error>> {
    let tmp = tempdir()?;
    let path = tmp.path().join("notes.sqlite");
    let mut db = SqliteSession::create_new(&path)?;
    let report=db.transaction("CREATE TABLE notes(s TEXT); CREATE TABLE changes(s TEXT);\nCREATE TRIGGER log AFTER INSERT ON notes BEGIN INSERT INTO changes VALUES('one;two'); INSERT INTO changes VALUES(new.s); END;\n-- trailing ; inside comment\nINSERT INTO notes VALUES('文;б');",Commit)?;
    assert_eq!((report.statements, report.changed_rows), (4, 3));
    assert_eq!(
        db.query("SELECT s FROM changes ORDER BY rowid; -- ; ")?
            .rows,
        vec![
            vec![Cell::Text("one;two".into())],
            vec![Cell::Text("文;б".into())]
        ]
    );
    Ok(())
}

#[test]
fn bounded_results_are_explicit_and_infinite_queries_stop() -> Result<(), Box<dyn std::error::Error>>
{
    let tmp = tempdir()?;
    let db = SqliteSession::create_new(tmp.path().join("bounded.sqlite"))?;
    for extra in [0, 1] {
        let sql=format!("WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i < {}) SELECT i FROM n", MAX_RESULT_ROWS+extra);
        let rows = db.query(&sql)?;
        assert_eq!(rows.rows.len(), MAX_RESULT_ROWS);
        assert_eq!(rows.truncated, extra == 1);
    }
    let page=db.query("WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i < 10) SELECT zeroblob(600000) FROM n")?;
    assert_eq!(page.rows.len(), 3);
    assert!(page.truncated);
    assert!(db
        .query(
            "WITH RECURSIVE n(x) AS (VALUES(0) UNION ALL SELECT x+1 FROM n) SELECT sum(x) FROM n"
        )
        .is_err());
    assert_eq!(db.query("SELECT 4")?.rows, vec![vec![Cell::Integer(4)]]);
    Ok(())
}

#[test]
fn missing_path_and_collisions_do_not_overwrite_data() -> Result<(), Box<dyn std::error::Error>> {
    let tmp = tempdir()?;
    let path = tmp.path().join("note.txt");
    assert!(SqliteSession::open_read_only(&path).is_err());
    assert!(SqliteSession::open_existing(&path).is_err());
    assert!(!path.exists());
    std::fs::write(&path, b"not a SQLite database; keep me")?;
    assert!(SqliteSession::create_new(&path).is_err());
    assert!(SqliteSession::open_existing(&path).is_err());
    assert_eq!(std::fs::read(path)?, b"not a SQLite database; keep me");
    Ok(())
}
