use forma_data::{typed_json::Limits, Cell, SqliteSession, TransactionEnd::Commit};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::io::{self, Read};
use std::path::Path;
use std::time::Duration;
use tempfile::tempdir;

const DDL: &str = "CREATE TABLE data(id INTEGER PRIMARY KEY, payload, text TEXT, real);";

fn database(path: &Path) -> SqliteSession {
    let mut db = SqliteSession::create_new(path).unwrap();
    db.transaction(DDL, Commit).unwrap();
    db
}

fn count(db: &SqliteSession) -> i64 {
    let page = db.query("SELECT count(*) FROM data").unwrap();
    let Cell::Integer(count) = page.rows[0][0] else {
        panic!("expected row count");
    };
    count
}

fn sample(source: &mut SqliteSession) -> Vec<u8> {
    source.transaction("INSERT INTO data VALUES(-9223372036854775808,X'00FF','[{\"данные 🦀\"}]\r\n',1.25),(9223372036854775807,NULL,CAST(X'FF00' AS TEXT),-0.0);", Commit).unwrap();
    let mut data = Vec::new();
    assert_eq!(
        source
            .export_typed_json("data", &mut data, Limits::default())
            .unwrap(),
        2
    );
    data
}

#[test]
fn exact_values_with_fragmented_standard_json() {
    struct Chunked<R>(R);
    impl<R: Read> Read for Chunked<R> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = 1.min(buf.len());
            self.0.read(&mut buf[..n])
        }
    }
    let dir = tempdir().unwrap();
    let mut source = database(&dir.path().join("source.db"));
    let target_path = dir.path().join("target.db");
    let mut target = database(&target_path);
    let data = sample(&mut source);
    let parsed: Vec<Value> = serde_json::from_slice(&data).unwrap();
    assert_eq!(parsed[0], json!(["FORMA-SQLITE-JSON", 1, 4, false]));
    assert_eq!(
        parsed[1],
        json!(["column", "id", "INTEGER", false, 1, false])
    );
    assert_eq!(parsed[5][1], json!(["integer", "-9223372036854775808"]));
    assert_eq!(parsed[6][1], json!(["integer", "9223372036854775807"]));
    assert_eq!(parsed[6][3], json!(["text-bytes", "ff00"]));
    assert_eq!(parsed[6][4], json!(["real", "8000000000000000"]));
    let reflowed = serde_json::to_string_pretty(&parsed)
        .unwrap()
        .replace('\n', "\r\n");
    assert_eq!(
        target
            .import_typed_json("data", Chunked(reflowed.as_bytes()), Limits::default())
            .unwrap(),
        2
    );
    let sql = "SELECT id, typeof(payload), hex(payload), typeof(text), hex(text), typeof(real), real FROM data ORDER BY id";
    assert_eq!(source.query(sql).unwrap(), target.query(sql).unwrap());
    let independent = Connection::open(target_path).unwrap();
    let (kind, real): (String, f64) = independent
        .query_row(
            "SELECT typeof(real),real FROM data WHERE id=?1",
            [i64::MAX],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        (kind.as_str(), real.to_bits()),
        ("real", (-0.0_f64).to_bits())
    );
}

#[test]
fn byte_and_row_budgets_are_hard_limits() {
    let dir = tempdir().unwrap();
    let mut source = database(&dir.path().join("source.db"));
    let mut target = database(&dir.path().join("target.db"));
    let data = sample(&mut source);
    let exact = Limits {
        max_bytes: data.len(),
        max_rows: 2,
        ..Limits::default()
    };
    let short = Limits {
        max_bytes: data.len() - 1,
        ..exact
    };
    let few = Limits {
        max_rows: 1,
        ..exact
    };
    for limited in [short, few] {
        assert!(source
            .export_typed_json("data", io::sink(), limited)
            .is_err());
        assert!(target
            .import_typed_json("data", data.as_slice(), limited)
            .is_err());
        assert_eq!(count(&target), 0);
    }
    let (mut output, trailing) = (Vec::new(), [data.as_slice(), b"\t"].concat());
    assert!(target
        .import_typed_json("data", trailing.as_slice(), exact)
        .is_err());
    assert_eq!(count(&target), 0);
    assert_eq!(
        source
            .export_typed_json("data", &mut output, exact)
            .unwrap(),
        2
    );
    assert_eq!(output, data);
    assert_eq!(
        target
            .import_typed_json("data", data.as_slice(), exact)
            .unwrap(),
        2
    );
}

#[test]
fn malformed_shape_values_and_framing_leave_no_prefix() {
    let dir = tempdir().unwrap();
    let mut source = database(&dir.path().join("source.db"));
    let mut target = database(&dir.path().join("target.db"));
    let data = sample(&mut source);
    let records: Vec<Value> = serde_json::from_slice(&data).unwrap();
    let check = |target: &mut SqliteSession, bytes: &[u8]| {
        assert!(target
            .import_typed_json("data", bytes, Limits::default())
            .is_err());
        assert_eq!(count(target), 0);
    };
    let encode = |records: &[Value]| serde_json::to_vec(records).unwrap();
    let mut changed = records.clone();
    changed[0][1] = json!(1.0); // Not the wire version integer.
    check(&mut target, &encode(&changed));
    check(&mut target, &encode(&records[..records.len() - 1]));
    check(&mut target, &data[..data.len() - 3]);
    check(&mut target, &[data.as_slice(), b"[]"].concat());
    let mut changed = records.clone();
    changed.last_mut().unwrap()[1] = json!(1);
    check(&mut target, &encode(&changed));
    let mut changed = records.clone();
    changed.push(json!(["row", ["null"]]));
    check(&mut target, &encode(&changed));
    let mut changed = records.clone();
    changed[6] = json!(["row", ["integer", "0"]]);
    check(&mut target, &encode(&changed));
    for invalid in [
        json!(["integer", "-0"]),
        json!(["integer", 9223372036854775807i64]),
        json!(["integer", "9223372036854775808"]),
        json!(["blob", "A0"]),
        json!(["text-bytes", "6162"]),
        json!(["real", "7ff8000000000001"]),
        json!(["null", ""]),
        json!({"tag": "null"}),
        json!([["null"]]),
    ] {
        let mut changed = records.clone();
        changed[6][3] = invalid;
        check(&mut target, &encode(&changed));
    }
    let mut oversized_array = records.clone();
    oversized_array[6] = Value::Array(vec![json!(["null"]); 1000]);
    check(&mut target, &encode(&oversized_array));
    let offset = data
        .windows(8)
        .rposition(|window| window == b",\n[\"end\"")
        .unwrap();
    let hanging = (&data[..offset])
        .chain(b", [\"bad\", \"".as_slice())
        .chain(io::repeat(b'x'));
    let error = target
        .import_typed_json("data", hanging, Limits::default())
        .unwrap_err();
    assert!(error.to_string().contains("record exceeds the size limit"));
    assert_eq!(count(&target), 0);
}

#[test]
fn cooperative_deadline_and_deferred_commit_constraints_rollback() {
    struct Stall<'a> {
        prefix: Option<&'a [u8]>,
        suffix: &'a [u8],
    }
    impl Read for Stall<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if let Some(mut prefix) = self.prefix.take() {
                return prefix.read(buf);
            }
            std::thread::sleep(Duration::from_millis(100));
            self.suffix.read(buf)
        }
    }
    let dir = tempdir().unwrap();
    let mut source = database(&dir.path().join("source.db"));
    let mut target = database(&dir.path().join("target.db"));
    let data = sample(&mut source);
    let offset = data
        .windows(8)
        .rposition(|window| window == b",\n[\"end\"")
        .unwrap();
    let delay = Stall {
        prefix: Some(&data[..offset]),
        suffix: &data[offset..],
    };
    let error = target
        .import_typed_json(
            "data",
            delay,
            Limits {
                timeout: Duration::from_millis(50),
                ..Limits::default()
            },
        )
        .unwrap_err();
    assert!(error.to_string().contains("deadline"));
    assert_eq!(count(&target), 0);
    assert_eq!(
        target
            .import_typed_json("data", data.as_slice(), Limits::default())
            .unwrap(),
        2
    );

    source.transaction("CREATE TABLE foreign_rows(id INTEGER PRIMARY KEY, pid INTEGER); INSERT INTO foreign_rows VALUES(1,9)", Commit).unwrap();
    target.transaction("CREATE TABLE parents(id INTEGER PRIMARY KEY); CREATE TABLE foreign_rows(id INTEGER PRIMARY KEY, pid INTEGER REFERENCES parents(id) DEFERRABLE INITIALLY DEFERRED)", Commit).unwrap();
    let mut data = Vec::new();
    source
        .export_typed_json("foreign_rows", &mut data, Limits::default())
        .unwrap();
    assert!(target
        .import_typed_json("foreign_rows", data.as_slice(), Limits::default())
        .is_err());
    assert!(target
        .query("SELECT * FROM foreign_rows")
        .unwrap()
        .rows
        .is_empty());
    // The failed COMMIT left no open transaction, so the same session is usable.
    target
        .transaction("INSERT INTO parents VALUES(9)", Commit)
        .unwrap();
    assert_eq!(
        target
            .import_typed_json("foreign_rows", data.as_slice(), Limits::default())
            .unwrap(),
        1
    );
}

#[test]
fn empty_tables_and_read_only_guards() {
    let dir = tempdir().unwrap();
    let source_path = dir.path().join("source.db");
    drop(database(&source_path));
    let mut source = SqliteSession::open_read_only(source_path).unwrap();
    let mut target = database(&dir.path().join("target.db"));
    let mut output = Vec::new();
    let limits = Limits {
        max_rows: 0,
        ..Limits::default()
    };
    assert_eq!(
        source
            .export_typed_json("data", &mut output, limits)
            .unwrap(),
        0
    );
    assert!(source
        .import_typed_json("data", output.as_slice(), limits)
        .is_err());
    assert_eq!(
        target
            .import_typed_json("data", output.as_slice(), limits)
            .unwrap(),
        0
    );
    target.transaction("CREATE TABLE audit(n INT); CREATE TRIGGER t AFTER INSERT ON data BEGIN INSERT INTO audit VALUES(1); END", Commit).unwrap();
    assert!(target
        .import_typed_json("data", output.as_slice(), limits)
        .is_err());
    assert!(target.query("SELECT * FROM audit").unwrap().rows.is_empty());
}
