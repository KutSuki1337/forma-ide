use forma_data::database_backup::{copy_snapshot, Cancellation, Error, Limits};
use rusqlite::{Connection, OpenFlags};
use std::{fs, path::Path, time::Duration};
use tempfile::tempdir;

fn large_db(p: &Path) -> Connection {
    let c = Connection::open(p).unwrap();
    c.execute_batch("CREATE TABLE note(id INTEGER PRIMARY KEY, payload BLOB); INSERT INTO note VALUES(1,zeroblob(1900000));").unwrap();
    c
}
fn no_staging(root: &Path) {
    assert!(fs::read_dir(root).unwrap().all(|p| !p
        .unwrap()
        .file_name()
        .to_string_lossy()
        .starts_with(".forma-snapshot-")));
}

#[test]
fn wal_backup_pins_a_committed_snapshot_during_new_writer_activity() {
    let dir = tempdir().unwrap();
    let src = dir.path().join("active.sqlite");
    let dest = dir.path().join("proof.sqlite");
    let writer = large_db(&src);
    assert_eq!(
        writer
            .pragma_update_and_check(None, "journal_mode", "WAL", |r| r.get::<_, String>(0))
            .unwrap(),
        "wal"
    );
    writer.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
    writer
        .execute("INSERT INTO note VALUES(2,x'FE')", [])
        .unwrap();
    let mut changed = false;
    let report = copy_snapshot(
        &src,
        &dest,
        Limits::default(),
        &Cancellation::default(),
        |progress| {
            if !changed {
                assert!(
                    progress.copied_pages < progress.total_pages,
                    "test needs a partially copied snapshot"
                );
                // WAL permits a writer to commit whilst the pinned reader copies.
                writer
                    .execute("INSERT INTO note VALUES(3,x'FF')", [])
                    .unwrap();
                changed = true;
            }
        },
    )
    .unwrap();
    assert!(changed && report.pages > 128);
    assert!(
        writer
            .query_row("SELECT count(*) FROM note", [], |r| r.get::<_, i64>(0))
            .unwrap()
            == 3
    );
    let copied = Connection::open_with_flags(&dest, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    assert_eq!(
        copied
            .query_row("SELECT count(*) FROM note", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        2
    );
    assert_eq!(
        copied
            .query_row("SELECT hex(payload) FROM note WHERE id=2", [], |r| r
                .get::<_, String>(0))
            .unwrap(),
        "FE"
    );
    assert_eq!(
        copied
            .pragma_query_value(None, "journal_mode", |r| r.get::<_, String>(0))
            .unwrap(),
        "delete"
    );
    assert_eq!(fs::metadata(&dest).unwrap().len(), report.bytes);
    no_staging(dir.path());
}

#[test]
fn cancel_and_deadline_after_a_completed_step_never_publish() {
    let dir = tempdir().unwrap();
    let src = dir.path().join("source.sqlite");
    let dest = dir.path().join("copy.sqlite");
    let _writer = large_db(&src);
    let facts = fs::read(&src).unwrap();
    let token = Cancellation::default();
    let mut observed = false;
    let result = copy_snapshot(&src, &dest, Limits::default(), &token, |p| {
        observed = true;
        assert!(p.copied_pages < p.total_pages);
        token.cancel();
    });
    assert!(observed);
    assert_eq!(result, Err(Error::Cancelled));
    assert!(!dest.exists());
    no_staging(dir.path());
    assert_eq!(fs::read(&src).unwrap(), facts);
    let token = Cancellation::default();
    let result = copy_snapshot(
        &src,
        &dest,
        Limits {
            timeout_ms: 75,
            ..Limits::default()
        },
        &token,
        |_| std::thread::sleep(Duration::from_millis(100)),
    );
    assert_eq!(result, Err(Error::Deadline));
    assert!(!dest.exists());
    no_staging(dir.path());
    assert_eq!(fs::read(&src).unwrap(), facts);
}

#[test]
fn explicit_no_clobber_including_stale_sidecars_and_concurrent_creation() {
    let dir = tempdir().unwrap();
    let src = dir.path().join("source.sqlite");
    let dest = dir.path().join("output.sqlite");
    let _ = large_db(&src);
    let side = dir.path().join("output.sqlite-wal");
    fs::write(&side, b"existing sidecar fixture").unwrap();
    let check = || {
        copy_snapshot(
            &src,
            &dest,
            Limits::default(),
            &Cancellation::default(),
            |_| {},
        )
    };
    assert_eq!(check(), Err(Error::DestinationExists));
    assert!(!dest.exists());
    assert_eq!(fs::read(&side).unwrap(), b"existing sidecar fixture");
    fs::remove_file(side).unwrap();
    assert_eq!(
        copy_snapshot(
            &src,
            &dest,
            Limits::default(),
            &Cancellation::default(),
            |_| {
                if !dest.exists() {
                    fs::write(&dest, b"existing output fixture").unwrap();
                }
            }
        ),
        Err(Error::DestinationExists)
    );
    assert_eq!(check(), Err(Error::DestinationExists));
    assert_eq!(fs::read(&dest).unwrap(), b"existing output fixture");
    no_staging(dir.path());
}

#[test]
fn wal_logical_size_is_bounded_even_if_physical_base_is_small() {
    let dir = tempdir().unwrap();
    let src = dir.path().join("s.sqlite");
    let dest = dir.path().join("d.sqlite");
    let writer = Connection::open(&src).unwrap();
    assert_eq!(
        writer
            .pragma_update_and_check(None, "journal_mode", "WAL", |r| r.get::<_, String>(0))
            .unwrap(),
        "wal"
    );
    writer.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
    writer
        .execute_batch("CREATE TABLE large(data);INSERT INTO large VALUES(zeroblob(800000));")
        .unwrap();
    let limit = fs::metadata(&src).unwrap().len() + 4096;
    assert!(limit < 800000);
    assert_eq!(
        copy_snapshot(
            &src,
            &dest,
            Limits {
                max_bytes: limit,
                ..Limits::default()
            },
            &Cancellation::default(),
            |_| {}
        ),
        Err(Error::TooLarge)
    );
    assert!(!dest.exists());
    no_staging(dir.path());
}

#[test]
fn nondefault_page_size_is_copied_and_openable() {
    let dir = tempdir().unwrap();
    let source = dir.path().join("page-source.sqlite");
    let dest = dir.path().join("page-dest.sqlite");
    let src = Connection::open(&source).unwrap();
    src.pragma_update(None, "page_size", 16384).unwrap();
    src.execute_batch("CREATE TABLE fixture(n); INSERT INTO fixture VALUES(7725)")
        .unwrap();
    let result = copy_snapshot(
        &source,
        &dest,
        Limits::default(),
        &Cancellation::default(),
        |_| {},
    )
    .unwrap();
    assert_eq!(result.bytes, result.pages * 16384);
    let reopened = Connection::open_with_flags(dest, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    assert_eq!(
        reopened
            .pragma_query_value(None, "page_size", |r| r.get::<_, i64>(0))
            .unwrap(),
        16384
    );
    assert_eq!(
        reopened
            .query_row("SELECT n FROM fixture", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        7725
    );
}

#[cfg(unix)]
#[test]
fn parent_directory_alias_is_allowed_but_leaf_and_sidecar_links_are_not() {
    use std::os::unix::fs::symlink;
    let tmp = tempdir().unwrap();
    let real = tmp.path().join("real");
    let alias = tmp.path().join("parent-alias");
    fs::create_dir(&real).unwrap();
    symlink(&real, &alias).unwrap();
    let source = alias.join("original.sqlite");
    let destination = alias.join("copy.sqlite");
    let db = large_db(&source);
    let copy = || {
        copy_snapshot(
            &source,
            &destination,
            Limits::default(),
            &Cancellation::default(),
            |_| {},
        )
    };

    let original = fs::read(&source).unwrap();
    symlink(&source, &destination).unwrap();
    assert_eq!(copy(), Err(Error::DestinationExists));
    assert!(fs::symlink_metadata(&destination).unwrap().is_symlink());
    fs::remove_file(&destination).unwrap();

    let side = alias.join("copy.sqlite-wal");
    symlink(&source, &side).unwrap();
    assert_eq!(copy(), Err(Error::DestinationExists));
    assert!(fs::symlink_metadata(&side).unwrap().is_symlink());
    fs::remove_file(&side).unwrap();

    let leaf = alias.join("source-leaf.sqlite");
    symlink(&source, &leaf).unwrap();
    assert_eq!(
        copy_snapshot(
            &leaf,
            &destination,
            Limits::default(),
            &Cancellation::default(),
            |_| {}
        ),
        Err(Error::InvalidSource)
    );
    assert!(!destination.exists());

    copy().unwrap();
    let verified = Connection::open_with_flags(
        real.join("copy.sqlite").canonicalize().unwrap(),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .unwrap();
    assert_eq!(
        verified
            .query_row("SELECT count(*) FROM note", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        1
    );
    assert_eq!(fs::read(&source).unwrap(), original);
    drop(db);
    no_staging(&real);
}

#[cfg(unix)]
#[test]
fn parent_alias_changed_during_copy_publishes_to_neither_directory() {
    use std::os::unix::fs::symlink;
    let tmp = tempdir().unwrap();
    let original = tmp.path().join("selected");
    let other = tmp.path().join("other");
    let alias = tmp.path().join("root-alias");
    fs::create_dir(&original).unwrap();
    fs::create_dir(&other).unwrap();
    symlink(&original, &alias).unwrap();
    let source = tmp.path().join("source.sqlite");
    let _db = large_db(&source);
    let mut switched = false;
    let result = copy_snapshot(
        &source,
        &alias.join("new.sqlite"),
        Limits::default(),
        &Cancellation::default(),
        |_| {
            if !switched {
                switched = true;
                fs::remove_file(&alias).unwrap();
                symlink(&other, &alias).unwrap();
            }
        },
    );
    assert!(switched);
    assert_eq!(result, Err(Error::DestinationChanged));
    assert!(!original.join("new.sqlite").exists() && !other.join("new.sqlite").exists());
    no_staging(&original);
    no_staging(&other);
}
