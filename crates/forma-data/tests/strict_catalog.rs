use forma_data::strict_catalog::{Catalog, Error, MAX_OUTPUT_BYTES, MAX_TABLES};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::fs;
use std::path::Path;
use std::process::Command;

fn setup(path: &Path, sql: &str) {
    Connection::open(path).unwrap().execute_batch(sql).unwrap();
}
fn read(path: &Path) -> Value {
    let catalog = Catalog::read_snapshot(path).unwrap();
    assert!(catalog.as_json().len() < MAX_OUTPUT_BYTES);
    serde_json::from_slice(catalog.as_json()).unwrap()
}
fn failed(path: &Path, error: Error) {
    match Catalog::read_snapshot(path) {
        Ok(_) => panic!("expected sanitized catalog error {}", error.code()),
        Err(observed) => assert_eq!(observed, error),
    }
}
fn command(path: &Path, strict: bool, extra: &[&str]) -> std::process::Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_forma-db"));
    if strict {
        command.arg("--strict-read-only");
    }
    command
        .arg(path)
        .arg("schema")
        .args(extra)
        .output()
        .unwrap()
}
fn error_output(path: &Path, extra: &[&str], strict: bool, code: &str) {
    let report = command(path, strict, extra);
    assert_eq!(report.status.code(), Some(1));
    assert!(report.stdout.is_empty());
    assert_eq!(
        report.stderr.split_inclusive(|&byte| byte == b'\n').count(),
        1
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&report.stderr).unwrap(),
        json!({
            "format":"forma-sqlite-catalog-error", "version":1, "code":code,
        })
    );
}

#[test]
fn exact_unicode_physical_catalog_and_legacy_schema() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("selected fixture.sqlite");
    setup(&path, "CREATE TABLE \"Я\"(v);\
        CREATE TABLE \"A ' \"\"\"(\"ключ \"\"ы\"\"\" INTEGER PRIMARY KEY AUTOINCREMENT,\
         \"размер\" DECIMAL(20, 2) DEFAULT 91238.12, g TEXT GENERATED ALWAYS AS (typeof(\"размер\")) STORED);\
        INSERT INTO \"A ' \"\"\"(\"размер\") VALUES('fixture-private-row-not-output');\
        CREATE INDEX ix_on_v ON \"Я\"(v);\
        CREATE VIEW unrelated AS SELECT * FROM absent_fixture_object;");
    let old = fs::read(&path).unwrap();
    let expected = json!({
        "format":"forma-sqlite-catalog", "version":1, "schema":"main",
        "tables":[
            {"name":"A ' \"", "columns":[
                 {"name":"ключ \"ы\"", "declared_type":"INTEGER"},
                 {"name":"размер", "declared_type":"DECIMAL(20, 2)"},
                 {"name":"g", "declared_type":"TEXT"}]},
            {"name":"Я", "columns":[{"name":"v", "declared_type":""}]},
        ],
    });
    assert_eq!(read(&path), expected);
    let output = command(&path, true, &["--catalog-json"]);
    assert!(output.status.success() && output.stderr.is_empty());
    assert_eq!(
        output.stdout.split_inclusive(|&byte| byte == b'\n').count(),
        1
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap(),
        expected
    );
    for private in [
        "CREATE TABLE",
        "91238.12",
        "typeof(",
        "fixture-private",
        "sqlite_sequence",
        "absent_fixture_object",
    ] {
        assert!(!String::from_utf8_lossy(&output.stdout).contains(private));
    }
    let baseline = command(&path, true, &[]);
    assert!(baseline.status.success());
    assert!(String::from_utf8_lossy(&baseline.stdout).contains("CREATE TABLE"));
    assert_eq!(fs::read(path).unwrap(), old);
    assert_eq!(fs::read_dir(folder.path()).unwrap().count(), 1);
}

#[test]
fn empty_catalog_and_static_wrong_argument_and_source_errors() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("zero items.sqlite");
    setup(&path, "PRAGMA user_version=1");
    assert_eq!(read(&path)["tables"], json!([]));
    error_output(&path, &["--catalog-json"], false, "invalid_arguments");
    error_output(
        &path,
        &["--catalog-json", "private-fixture-arg"],
        true,
        "invalid_arguments",
    );
    let missing = folder.path().join("missing fixture.sqlite");
    error_output(&missing, &["--catalog-json"], true, "invalid_source");
    assert!(!missing.exists());
    let unsupported = folder.path().join("unsupported fixture.sqlite");
    fs::write(&unsupported, b"unrelated local fixture").unwrap();
    error_output(
        &unsupported,
        &["--catalog-json"],
        true,
        "unsupported_header",
    );
}

#[test]
fn whole_virtual_catalog_is_rejected_without_partial_physical_names() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("physical-plus-virtual.sqlite");
    setup(&path, "CREATE TABLE ordinary_fixture(a); CREATE VIRTUAL TABLE synthetic_search USING fts5(title);");
    let old = fs::read(&path).unwrap();
    failed(&path, Error::UnsupportedVirtualDatabase);
    error_output(
        &path,
        &["--catalog-json"],
        true,
        "unsupported_virtual_database",
    );
    assert_eq!(fs::read(&path).unwrap(), old);
    assert_eq!(fs::read_dir(folder.path()).unwrap().count(), 1);
}

#[test]
fn table_metadata_and_encoded_output_caps_fail_without_truncation() {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("tables.sqlite");
    let tables = (0..=MAX_TABLES)
        .map(|i| format!("CREATE TABLE t{i}(v);"))
        .collect::<String>();
    setup(&path, &tables);
    failed(&path, Error::LimitsExceeded);
    error_output(&path, &["--catalog-json"], true, "limits_exceeded");

    let path = folder.path().join("rows.sqlite");
    let columns = (0..210)
        .map(|i| format!("c{i}"))
        .collect::<Vec<_>>()
        .join(",");
    let tables = (0..5)
        .map(|i| format!("CREATE TABLE t{i}({columns});"))
        .collect::<String>();
    setup(&path, &tables);
    failed(&path, Error::LimitsExceeded);

    let path = folder.path().join("escaped.sqlite");
    let prefix = "\u{1}".repeat(900);
    let cols = (0..52)
        .map(|i| format!("\"c{i}{prefix}\""))
        .collect::<Vec<_>>()
        .join(",");
    setup(&path, &format!("CREATE TABLE escaped({cols});"));
    failed(&path, Error::LimitsExceeded);
    error_output(&path, &["--catalog-json"], true, "limits_exceeded");

    let path = folder.path().join("native-cap.sqlite");
    let views = (0..1_040)
        .map(|i| format!("CREATE VIEW v{i} AS SELECT 1;"))
        .collect::<String>();
    setup(&path, &views);
    failed(&path, Error::LimitsExceeded);
}

#[test]
fn wal_and_stale_journal_are_refused_before_sqlite_opens() {
    let folder = tempfile::tempdir().unwrap();
    let wal = folder.path().join("wal.sqlite");
    setup(&wal, "PRAGMA journal_mode=WAL; CREATE TABLE t(c);");
    let wal_bytes = fs::read(&wal).unwrap();
    failed(&wal, Error::WalMissingCompanions);
    error_output(&wal, &["--catalog-json"], true, "wal_missing_companions");
    assert_eq!(fs::read(&wal).unwrap(), wal_bytes);
    assert_eq!(fs::read_dir(folder.path()).unwrap().count(), 1);

    let rollback = folder.path().join("rollback.sqlite");
    setup(&rollback, "CREATE TABLE t(c)");
    let journal = folder.path().join("rollback.sqlite-journal");
    fs::write(&journal, b"fixture journal sentinel").unwrap();
    let before = fs::read(&rollback).unwrap();
    error_output(&rollback, &["--catalog-json"], true, "journal_companions");
    assert_eq!(fs::read(&rollback).unwrap(), before);
    assert_eq!(fs::read(&journal).unwrap(), b"fixture journal sentinel");
}
