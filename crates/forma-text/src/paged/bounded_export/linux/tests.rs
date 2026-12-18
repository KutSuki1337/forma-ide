use super::*;
use std::{
    fs::{self as stdfs, DirBuilder},
    io::Write,
    os::unix::fs::DirBuilderExt,
    sync::atomic::{AtomicU64, Ordering},
};

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        // The general TMPDIR may be OverlayFS, which guarded export must
        // reject. CI uses /tmp; alternate runners can explicitly choose
        // an admitted volume without weakening the product allowlist.
        let tmp = std::env::var_os("FORMA_BOUNDED_EXPORT_TEST_ROOT")
            .map_or_else(|| PathBuf::from("/tmp"), PathBuf::from)
            .canonicalize()
            .expect("guarded export tests need an existing root");
        let dir = directory(&tmp).expect("guarded export tests cannot open their root");
        require_local(&dir).expect(
            "guarded export tests need /tmp on an admitted local filesystem or FORMA_BOUNDED_EXPORT_TEST_ROOT",
        );
        for _ in 0..50 {
            let path = tmp.join(format!(
                "forma-fault-export-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            if DirBuilder::new().mode(0o700).create(&path).is_ok() {
                return Self(path);
            }
        }
        panic!("no private synthetic test directory");
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = stdfs::remove_dir_all(&self.0);
    }
}
fn names(dir: &Path) -> Vec<OsString> {
    let mut names = stdfs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect::<Vec<_>>();
    names.sort();
    names
}

#[test]
fn actual_stage_fd_reaches_injected_capacity_check_before_writer() {
    let root = Fixture::new();
    let dst = root.0.join("nothing");
    let r = publish_checked(
        &dst,
        3,
        &AtomicBool::new(false),
        |_| panic!("writer must not run with a refused preflight"),
        || panic!("source verification must not run after preflight refusal"),
        Checks {
            capacity: |file: &File, len| {
                let stat = fs::fstat(file).unwrap();
                assert!(private_file(&stat));
                assert_eq!(stat.st_size, 0);
                assert_eq!(stat.st_dev, fs::stat(&root.0).unwrap().st_dev);
                assert!(fs::fstatvfs(file).unwrap().f_frsize > 0);
                assert_eq!(stat.st_nlink, 0);
                assert!(names(&root.0).is_empty());
                check_capacity(u128::from(len + RESERVE_BYTES - 1), len)
            },
            sync_dir: |_: &OwnedFd| panic!("uncommitted failure cannot sync a publication"),
        },
    );
    assert!(matches!(r, Err(Error::Io(e)) if e.kind()==io::ErrorKind::StorageFull));
    assert!(names(&root.0).is_empty());
    assert!(check_capacity(u128::from(3 + RESERVE_BYTES), 3).is_ok());
    assert!(matches!(
        check_capacity(u128::MAX, u64::MAX),
        Err(Error::Limit(_))
    ));
}

#[test]
fn partial_storage_full_and_late_cancel_are_noncommit() {
    let root = Fixture::new();
    let dst = root.0.join("nothing");
    let cancel = AtomicBool::new(false);
    let r = publish(
        &dst,
        3,
        &cancel,
        |file| {
            file.write_all(b"n")?;
            Err(io::Error::from(io::ErrorKind::StorageFull).into())
        },
        || panic!("failed writer cannot reach commit verify"),
    );
    assert!(matches!(r, Err(Error::Io(e)) if e.kind()==io::ErrorKind::StorageFull));
    assert!(names(&root.0).is_empty());

    let r = publish(
        &dst,
        3,
        &cancel,
        |out| {
            out.write_all(b"new")?;
            Ok(())
        },
        || {
            // This hook runs only after the actual staging file was synced.
            assert!(names(&root.0).is_empty());
            cancel.store(true, Ordering::Relaxed);
            Ok(())
        },
    );
    assert!(matches!(r, Err(Error::Cancelled)));
    assert!(names(&root.0).is_empty());
}

#[test]
fn copy_created_by_someone_else_at_commit_boundary_is_never_overwritten() {
    let root = Fixture::new();
    let dest = root.0.join("arrival");
    let r = publish(
        &dest,
        3,
        &AtomicBool::new(false),
        |file| {
            file.write_all(b"new")?;
            Ok(())
        },
        || {
            stdfs::write(&dest, b"sentinel")?;
            Ok(())
        },
    );
    assert!(matches!(r, Err(Error::WouldOverwrite(p)) if p == dest));
    assert_eq!(stdfs::read(dest).unwrap(), b"sentinel");
    assert_eq!(names(&root.0), [OsString::from("arrival")]);
}

#[test]
fn postlink_cancel_and_directory_sync_fault_return_a_committed_receipt() {
    let root = Fixture::new();
    let dest = root.0.join("copy");
    let cancel = AtomicBool::new(false);
    let receipt = publish_checked(
        &dest,
        3,
        &cancel,
        |out| {
            out.write_all(b"new")?;
            Ok(())
        },
        || Ok(()),
        Checks {
            capacity: check_space,
            sync_dir: |_: &OwnedFd| {
                assert_eq!(stdfs::read(&dest).unwrap(), b"new");
                cancel.store(true, Ordering::Relaxed);
                Err(io::Error::other("injected sync failure after real link"))
            },
        },
    )
    .unwrap();
    assert!(matches!(
        receipt.durability,
        BoundedExportDurability::CommittedButNotSynced(_)
    ));
    assert_eq!(receipt.path_status, BoundedExportPath::Verified);
    assert_eq!(receipt.destination, dest);
    assert!(receipt.cleanup_warning.is_none());
    assert_eq!(names(&root.0), [OsString::from("copy")]);
}

#[test]
fn renamed_parent_before_link_does_not_redirect_a_copy_or_its_cleanup() {
    let root = Fixture::new();
    let intended = root.0.join("intended");
    let moved = root.0.join("moved");
    DirBuilder::new().mode(0o700).create(&intended).unwrap();
    let dest = intended.join("copy");
    let r = publish(
        &dest,
        3,
        &AtomicBool::new(false),
        |out| {
            out.write_all(b"new")?;
            Ok(())
        },
        || {
            stdfs::rename(&intended, &moved)?;
            DirBuilder::new().mode(0o700).create(&intended)?;
            Ok(())
        },
    );
    assert!(matches!(r, Err(Error::ExternallyChanged(dir)) if dir == intended));
    assert!(names(&intended).is_empty());
    assert!(names(&moved).is_empty());
}

#[test]
fn moved_parent_after_link_leaves_copy_only_in_held_directory_and_reports_path() {
    let root = Fixture::new();
    let intended = root.0.join("intended");
    let moved = root.0.join("moved");
    DirBuilder::new().mode(0o700).create(&intended).unwrap();
    let dest = intended.join("copy");
    let receipt = publish_checked(
        &dest,
        3,
        &AtomicBool::new(false),
        |out| {
            out.write_all(b"new")?;
            Ok(())
        },
        || Ok(()),
        Checks {
            capacity: check_space,
            sync_dir: |dir: &OwnedFd| {
                stdfs::rename(&intended, &moved)?;
                DirBuilder::new().mode(0o700).create(&intended)?;
                fs::fsync(dir).map_err(io::Error::from)
            },
        },
    )
    .unwrap();
    assert!(matches!(
        receipt.durability,
        BoundedExportDurability::Synced
    ));
    assert_eq!(receipt.path_status, BoundedExportPath::Unverified);
    assert!(receipt.cleanup_warning.is_none());
    assert!(names(&intended).is_empty());
    assert_eq!(stdfs::read(moved.join("copy")).unwrap(), b"new");
    assert_eq!(names(&moved), [OsString::from("copy")]);
}

#[test]
fn no_staging_name_and_proc_witness_only_accepts_its_own_still_open_file() {
    let root = Fixture::new();
    let dest = Destination::new(&root.0.join("copy")).unwrap();
    let stage = Stage::create(&dest).unwrap();
    let other = Stage::create(&dest).unwrap();
    let witness = ProcLink::for_file(&stage.file).unwrap();
    assert_eq!(fs::fstat(&stage.file).unwrap().st_nlink, 0);
    assert_eq!(fs::fstat(&other.file).unwrap().st_nlink, 0);
    assert!(names(&root.0).is_empty());
    assert!(witness.verify(&stage, 0).is_ok());
    assert!(matches!(
        witness.verify(&other, 0),
        Err(Error::Io(e)) if e.kind() == io::ErrorKind::InvalidData
    ));
    drop(other);
    drop(stage);
    assert!(names(&root.0).is_empty());
}
