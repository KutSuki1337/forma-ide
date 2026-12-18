use forma_data::{typed_csv::TransferLimits, Cell, SqliteSession, TransactionEnd::Commit};
use rusqlite::Connection;
use std::{
    io::{self, Read},
    path::Path,
    time::Duration,
};
use tempfile::tempdir;

const DDL: &str =
    "CREATE TABLE data(id INTEGER PRIMARY KEY, payload, extra, text TEXT, real REAL);";
fn open(path: &Path) -> SqliteSession {
    let mut d = SqliteSession::create_new(path).unwrap();
    d.transaction(DDL, Commit).unwrap();
    d
}
fn count(db: &SqliteSession) -> i64 {
    let p = db.query("SELECT count(*) FROM data").unwrap();
    if let Cell::Integer(n) = p.rows[0][0] {
        n
    } else {
        panic!("expected row count")
    }
}
fn sample(src: &mut SqliteSession) -> Vec<u8> {
    src.transaction("INSERT INTO data VALUES(-9223372036854775808,X'00FF',NULL,'a,\"中\"\r\nПривет 🦀',1.25),(9223372036854775807,CAST(X'FF00' AS TEXT),X'','',-1.0);",Commit).unwrap();
    let mut csv = Vec::new();
    assert_eq!(
        src.export_typed_csv("data", &mut csv, TransferLimits::default())
            .unwrap(),
        2
    );
    csv
}

#[test]
fn actual_type_and_storage_bytes_survive_round_trip() {
    let tmp = tempdir().unwrap();
    let mut src = open(&tmp.path().join("source.db"));
    let mut dst = open(&tmp.path().join("destination.db"));
    let csv = sample(&mut src);
    let shape = dst.typed_table_info("data").unwrap();
    assert_eq!(shape.columns[0].primary_key_position, 1);
    assert_eq!(shape.columns[0].declared_type, "INTEGER");
    assert_eq!(shape.columns[1].declared_type, "");
    assert_eq!(
        dst.import_typed_csv("data", csv.as_slice(), TransferLimits::default())
            .unwrap(),
        2
    );
    let q = "SELECT * FROM data ORDER BY id";
    assert_eq!(dst.query(q).unwrap(), src.query(q).unwrap());
    drop(dst);
    let observer = Connection::open(tmp.path().join("destination.db")).unwrap();
    let observed=observer.query_row("SELECT typeof(payload), hex(payload), typeof(extra), length(extra) FROM data WHERE id=?1",[i64::MAX],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?,r.get::<_,i64>(3)?))).unwrap();
    assert_eq!(observed, ("text".into(), "FF00".into(), "blob".into(), 0));
}

#[test]
fn bounded_transfers_roll_back_good_prefix_on_corrupt_footer_and_limits() {
    let tmp = tempdir().unwrap();
    let mut src = open(&tmp.path().join("source.db"));
    let mut dst = open(&tmp.path().join("destination.db"));
    let data = sample(&mut src);
    let footer = data.windows(5).rposition(|b| b == b"\nEND,").unwrap() + 1;
    let mut altered = data.clone();
    altered[footer + 4] = b'9';
    let mut suffix = data.clone();
    suffix.extend_from_slice(b"R,i:2\r\n");
    for input in [
        &data[..footer],
        &altered,
        &suffix,
        b"id,payload\n1,anything\n",
    ] {
        assert!(dst
            .import_typed_csv("data", input, TransferLimits::default())
            .is_err());
        assert_eq!(count(&dst), 0);
    }
    let rows = TransferLimits {
        max_rows: 1,
        ..TransferLimits::default()
    };
    assert!(src.export_typed_csv("data", io::sink(), rows).is_err());
    assert!(dst.import_typed_csv("data", data.as_slice(), rows).is_err());
    let bytes = TransferLimits {
        max_bytes: data.len() - 1,
        ..TransferLimits::default()
    };
    assert!(src.export_typed_csv("data", io::sink(), bytes).is_err());
    assert!(dst
        .import_typed_csv("data", data.as_slice(), bytes)
        .is_err());
    assert_eq!(count(&dst), 0);
    let exact = TransferLimits {
        max_bytes: data.len(),
        max_rows: 2,
        ..TransferLimits::default()
    };
    assert_eq!(
        dst.import_typed_csv("data", data.as_slice(), exact)
            .unwrap(),
        2
    );
}

#[test]
fn deadline_after_some_rows_and_no_partial_commit() {
    struct Stall<'a> {
        first: Option<&'a [u8]>,
        rest: &'a [u8],
    }
    impl Read for Stall<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if let Some(mut f) = self.first.take() {
                return f.read(buf);
            }
            std::thread::sleep(Duration::from_millis(100));
            self.rest.read(buf)
        }
    }
    let tmp = tempdir().unwrap();
    let mut src = open(&tmp.path().join("s.db"));
    let mut dst = open(&tmp.path().join("d.db"));
    let data = sample(&mut src);
    let footer = data.windows(5).rposition(|b| b == b"\nEND,").unwrap() + 1;
    let delayed = Stall {
        first: Some(&data[..footer]),
        rest: &data[footer..],
    };
    let limits = TransferLimits {
        timeout: Duration::from_millis(50),
        ..TransferLimits::default()
    };
    let e = dst.import_typed_csv("data", delayed, limits).unwrap_err();
    assert!(e.to_string().contains("deadline"));
    assert_eq!(count(&dst), 0);
}

#[test]
fn constraint_schema_and_trigger_changes_fail_without_mutation() {
    let tmp = tempdir().unwrap();
    let mut src = open(&tmp.path().join("source.db"));
    let mut dst = open(&tmp.path().join("destination.db"));
    let csv = sample(&mut src);
    dst.transaction("INSERT INTO data(id) VALUES(9223372036854775807)", Commit)
        .unwrap();
    assert!(dst
        .import_typed_csv("data", csv.as_slice(), TransferLimits::default())
        .is_err());
    assert_eq!(count(&dst), 1);
    dst.transaction("CREATE TABLE wrong(id TEXT PRIMARY KEY, payload, extra, text TEXT, real REAL); CREATE TABLE generated(x, y AS (x)); CREATE TABLE w(id INT PRIMARY KEY) WITHOUT ROWID; CREATE VIEW alias AS SELECT * FROM data",Commit).unwrap();
    for n in [
        "wrong",
        "w",
        "alias",
        "generated",
        "sqlite_schema",
        "DATA",
        "absent",
    ] {
        assert!(dst
            .import_typed_csv(n, csv.as_slice(), TransferLimits::default())
            .is_err());
    }
    dst.transaction("CREATE TABLE audit(n INT); CREATE TRIGGER t AFTER INSERT ON data BEGIN INSERT INTO audit VALUES(1); END;",Commit).unwrap();
    assert!(dst.typed_table_info("data").unwrap().has_triggers);
    assert!(dst
        .import_typed_csv("data", csv.as_slice(), TransferLimits::default())
        .is_err());
    assert_eq!(count(&dst), 1);
    assert!(dst.query("SELECT * FROM audit").unwrap().rows.is_empty());
}

#[test]
fn extra_fields_are_bounded_and_empty_tables_round_trip() {
    let tmp = tempdir().unwrap();
    let mut src = open(&tmp.path().join("source.db"));
    let mut dst = open(&tmp.path().join("destination.db"));
    let mut csv = Vec::new();
    assert_eq!(
        src.export_typed_csv("data", &mut csv, TransferLimits::default())
            .unwrap(),
        0
    );
    assert_eq!(
        dst.import_typed_csv("data", csv.as_slice(), TransferLimits::default())
            .unwrap(),
        0
    );
    let footer = csv.windows(5).rposition(|b| b == b"\nEND,").unwrap() + 1;
    csv.truncate(footer);
    csv.push(b'R');
    csv.extend(std::iter::repeat_n(b',', 20_000));
    csv.push(b'\n');
    let e = dst
        .import_typed_csv("data", csv.as_slice(), TransferLimits::default())
        .unwrap_err();
    assert!(e.to_string().contains("record exceeds"));
    assert_eq!(count(&dst), 0);
}

#[test]
fn deferred_constraint_at_commit_is_not_reported_as_imported() {
    let tmp = tempdir().unwrap();
    let src = tmp.path().join("source.db");
    let dest = tmp.path().join("dest.db");
    let mut src = SqliteSession::create_new(src).unwrap();
    let mut dest = SqliteSession::create_new(dest).unwrap();
    src.transaction(
        "CREATE TABLE sample(id INTEGER PRIMARY KEY,pid INTEGER); INSERT INTO sample VALUES(1,9)",
        Commit,
    )
    .unwrap();
    dest.transaction("CREATE TABLE parent(id INTEGER PRIMARY KEY); CREATE TABLE sample(id INTEGER PRIMARY KEY,pid INTEGER REFERENCES parent(id) DEFERRABLE INITIALLY DEFERRED);",Commit).unwrap();
    let mut payload = Vec::new();
    src.export_typed_csv("sample", &mut payload, TransferLimits::default())
        .unwrap();
    assert!(dest
        .import_typed_csv("sample", payload.as_slice(), TransferLimits::default())
        .is_err());
    assert!(dest.query("SELECT * FROM sample").unwrap().rows.is_empty());
    dest.transaction("INSERT INTO parent VALUES(9)", Commit)
        .unwrap();
    assert_eq!(
        dest.import_typed_csv("sample", payload.as_slice(), TransferLimits::default())
            .unwrap(),
        1
    );
}
