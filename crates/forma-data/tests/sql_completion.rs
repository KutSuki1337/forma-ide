use forma_data::sql_completion::{Completer, Context, Match, Prefix, MAX_PREFIX_BYTES};
use rusqlite::Connection;
use sha2::{Digest, Sha256};
use tempfile::tempdir;

#[test]
fn actual_quoted_unicode_and_keyword_identifiers_with_stable_ranking() {
    let t = tempdir().unwrap();
    let path = t.path().join("catalog.sqlite");
    Connection::open(&path).unwrap().execute_batch(
        "CREATE TABLE \"Select\"(\"from\" TEXT DEFAULT 'never_default_output', \"Имя \"\"поля\"\"\" TEXT,
          generated TEXT AS (upper(\"from\"))); CREATE TABLE Selection(a); CREATE TABLE SELECTABLE(a); CREATE TABLE selection_later(a);
          CREATE VIEW selected_view AS SELECT missing FROM nowhere;
          CREATE VIRTUAL TABLE selected_virtual USING fts5(entry);"
    ).unwrap();
    let before = Sha256::digest(std::fs::read(&path).unwrap());
    let completion = Completer::open(&path).unwrap();
    let result = completion
        .complete(Context::Table, &Prefix::parse("Select").unwrap(), 3)
        .unwrap();
    assert!(result.is_truncated());
    assert_eq!(
        result
            .items()
            .iter()
            .map(|item| (item.name.as_str(), item.quality))
            .collect::<Vec<_>>(),
        vec![
            ("Select", Match::Exact),
            ("Selection", Match::Prefix),
            ("SELECTABLE", Match::AsciiPrefix)
        ]
    );
    assert_eq!(result.items()[0].insert_text, "\"Select\"");
    let context = Context::Column { table: "Select" };
    let from = completion
        .complete(context, &Prefix::parse("FROM").unwrap(), 10)
        .unwrap();
    assert_eq!(
        (
            from.items()[0].insert_text.as_str(),
            from.items()[0].quality
        ),
        ("\"from\"", Match::AsciiExact)
    );
    let quoted = completion
        .complete(context, &Prefix::parse("\"Имя \"\"по").unwrap(), 10)
        .unwrap();
    assert_eq!(quoted.items()[0].insert_text, "\"Имя \"\"поля\"\"\"");
    let lower = completion
        .complete(context, &Prefix::parse("имя").unwrap(), 10)
        .unwrap();
    assert!(lower.items().is_empty()); // SQLite ASCII folding is not Unicode case folding.
    let all = completion
        .complete(context, &Prefix::parse("").unwrap(), 10)
        .unwrap();
    assert!(all
        .items()
        .iter()
        .any(|item| item.column_kind == Some("virtual_generated")));
    let mut output = Vec::new();
    all.write_json(&mut output).unwrap();
    assert!(!String::from_utf8_lossy(&output).contains("never_default_output"));
    assert!(!String::from_utf8_lossy(&output).contains("upper("));
    assert_eq!(Sha256::digest(std::fs::read(path).unwrap()), before);
}

#[test]
fn bounded_fragment_and_explicit_object_context_reject_diagnostics_with_input() {
    let t = tempdir().unwrap();
    let p = t.path().join("data.sqlite");
    Connection::open(&p).unwrap().execute_batch("CREATE TABLE Plain(id INT); CREATE VIEW derived AS SELECT id FROM Plain; CREATE VIRTUAL TABLE virtual_docs USING fts5(entry);").unwrap();
    let completion = Completer::open(&p).unwrap();
    let private = "untrusted_private_fragment";
    for input in [
        format!("SELECT {private}"),
        format!("\"x\"; {private}"),
        format!("a;{private}"),
        "from.foo".into(),
        "[foo".into(),
        "`foo".into(),
        "a\0b".into(),
        "x".repeat(MAX_PREFIX_BYTES + 1),
    ] {
        let error = Prefix::parse(&input).err().unwrap().to_string();
        assert!(!error.contains(private));
    }
    let prefix = Prefix::parse("").unwrap();
    for name in [
        "plain",
        "derived",
        "virtual_docs",
        "virtual_docs_data",
        "sqlite_schema",
        private,
    ] {
        assert!(!completion
            .complete(Context::Column { table: name }, &prefix, 20)
            .unwrap_err()
            .to_string()
            .contains(private));
    }
    assert!(completion.complete(Context::Table, &prefix, 0).is_err());
    assert!(completion.complete(Context::Table, &prefix, 65).is_err());
    let missing = t.path().join(private);
    let error = Completer::open(&missing).err().unwrap().to_string();
    assert!(!error.contains(private));
    assert!(!missing.exists());
}

#[test]
fn active_wal_catalog_visible_and_clean_wal_does_not_create_new_sidecars() {
    let t = tempdir().unwrap();
    let p = t.path().join("wal.sqlite");
    let wal = t.path().join("wal.sqlite-wal");
    let shm = t.path().join("wal.sqlite-shm");
    let writer = Connection::open(&p).unwrap();
    writer.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; CREATE TABLE wal_catalog_only(a); CREATE TABLE wal_second(b);").unwrap();
    let original_db = Sha256::digest(std::fs::read(&p).unwrap());
    let original_wal = Sha256::digest(std::fs::read(&wal).unwrap());
    assert!(shm.is_file());
    let c = Completer::open(&p).unwrap();
    let result = c
        .complete(Context::Table, &Prefix::parse("wal").unwrap(), 24)
        .unwrap();
    assert_eq!(result.items()[0].name, "wal_catalog_only");
    drop(c);
    assert_eq!(Sha256::digest(std::fs::read(&p).unwrap()), original_db);
    assert_eq!(Sha256::digest(std::fs::read(&wal).unwrap()), original_wal);
    drop(writer);
    // SQLite's last writer closes cleanly. The header still enables WAL mode.
    assert!(!wal.exists() && !shm.exists());
    let checkpointed = std::fs::read(&p).unwrap();
    assert_eq!(&checkpointed[18..20], &[2, 2]);
    let error = Completer::open(&p).err().unwrap().to_string();
    assert!(error.contains("WAL and SHM sidecars"));
    assert!(!wal.exists() && !shm.exists());
    assert_eq!(std::fs::read(&p).unwrap(), checkpointed);
}
