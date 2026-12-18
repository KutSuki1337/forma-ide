use forma_data::select_builder::Draft;
use forma_data::strict_read_only::{Error, Reader};
use forma_data::Cell;
use rusqlite::Connection;
use sha2::{Digest, Sha256};
use std::io::Write;
use std::path::Path;
use tempfile::tempdir;

fn make(path: &Path) {
    Connection::open(path)
        .unwrap()
        .execute_batch(
            "CREATE TABLE fixture(id INTEGER PRIMARY KEY); INSERT INTO fixture VALUES(1)",
        )
        .unwrap();
}

#[test]
fn actual_standalone_schema_query_and_preview_keep_database_and_directory_unchanged() {
    let t = tempdir().unwrap();
    let path = t.path().join("снимок.sqlite");
    make(&path);
    let before = Sha256::digest(std::fs::read(&path).unwrap());
    let reader = Reader::open(&path).unwrap();
    let page = reader.schema().unwrap();
    assert!(page
        .rows
        .iter()
        .any(|row| row[1] == Cell::Text("fixture".into())));
    assert_eq!(
        reader.query("SELECT id FROM fixture").unwrap().rows,
        vec![vec![Cell::Integer(1)]]
    );
    let draft = Draft::from_json(br#"["FORMA-SQLITE-SELECT",1,"fixture",["id"],[],[],1]"#).unwrap();
    let preview = reader.preview_select(&draft).unwrap();
    assert_eq!(preview.bindings(), &[Cell::Integer(1)]);
    assert!(reader.query("DELETE FROM fixture RETURNING id").is_err());
    assert!(reader.query("SELECT id FROM fixture; SELECT 9").is_err());
    assert!(reader.query("PRAGMA main.journal_mode=WAL").is_err());
    drop(reader);
    assert_eq!(Sha256::digest(std::fs::read(path).unwrap()), before);
    assert_eq!(std::fs::read_dir(t.path()).unwrap().count(), 1);
}

#[test]
fn unopened_clean_wal_and_journal_companions_are_distinct_policy_failures() {
    let t = tempdir().unwrap();
    let path = t.path().join("clean.sqlite");
    Connection::open(&path).unwrap().execute_batch(
        "PRAGMA journal_mode=WAL; CREATE TABLE fixture(id INTEGER PRIMARY KEY); INSERT INTO fixture VALUES(1);",
    ).unwrap();
    let before = std::fs::read(&path).unwrap();
    assert_eq!(&before[18..20], &[2, 2]);
    assert_eq!(std::fs::read_dir(t.path()).unwrap().count(), 1);
    let error = Reader::open(&path).err().unwrap();
    assert_eq!(error, Error::WalMissingCompanions);
    assert!(error
        .to_string()
        .contains("already exported standalone SQLite snapshot"));
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert_eq!(std::fs::read_dir(t.path()).unwrap().count(), 1);

    let ordinary = t.path().join("standalone.sqlite");
    make(&ordinary);
    let stale = t.path().join("standalone.sqlite-journal");
    std::fs::write(&stale, b"synthetic existing companion, never recover").unwrap();
    assert_eq!(
        Reader::open(&ordinary).err(),
        Some(Error::JournalCompanions)
    );
    assert_eq!(
        std::fs::read(&stale).unwrap(),
        b"synthetic existing companion, never recover"
    );
    let bogus = t.path().join("not-a-db.sqlite");
    std::fs::write(&bogus, b"synthetic invalid header").unwrap();
    assert_eq!(Reader::open(&bogus).err(), Some(Error::UnsupportedHeader));
}

#[test]
fn refusing_observed_change_does_not_return_stale_output() {
    let t = tempdir().unwrap();
    let path = t.path().join("snapshot.sqlite");
    make(&path);
    let reader = Reader::open(&path).unwrap();
    assert!(reader.schema().is_ok());
    let journal = t.path().join("snapshot.sqlite-journal");
    std::fs::write(&journal, b"synthetic companion after open").unwrap();
    assert_eq!(reader.schema().unwrap_err(), Error::Changed);
    std::fs::remove_file(journal).unwrap();
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    file.write_all(&[1]).unwrap();
    drop(file);
    assert_eq!(
        reader.query("SELECT id FROM fixture").unwrap_err(),
        Error::Changed
    );
}

#[cfg(unix)]
#[test]
fn rejects_leaf_symlink_but_handles_parent_alias_and_path_replacement() {
    use std::os::unix::fs::symlink;
    let t = tempdir().unwrap();
    let real = t.path().join("real");
    std::fs::create_dir(&real).unwrap();
    let path = real.join("actual.sqlite");
    make(&path);
    let leaf = real.join("leaf.sqlite");
    symlink(&path, &leaf).unwrap();
    assert_eq!(Reader::open(&leaf).err(), Some(Error::InvalidSource));
    let alias = t.path().join("directory_alias");
    symlink(&real, &alias).unwrap();
    let reader = Reader::open(alias.join("actual.sqlite")).unwrap();
    assert!(reader.schema().is_ok());
    // Same definition/size is insufficient: this is a different file identity.
    std::fs::rename(&path, real.join("held.sqlite")).unwrap();
    make(&path);
    assert_eq!(reader.schema().unwrap_err(), Error::Changed);
}
