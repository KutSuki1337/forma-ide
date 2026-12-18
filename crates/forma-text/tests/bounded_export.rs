#![cfg(target_os = "linux")]

use forma_text::{
    BoundedExportDurability, BoundedExportPath, Error, PagedDocument, StagedByteEdit,
    MAX_BOUNDED_EXPORT_BYTES,
};
use std::{
    fs::{self, DirBuilder, OpenOptions},
    os::unix::fs::{symlink, DirBuilderExt, MetadataExt, PermissionsExt},
    path::PathBuf,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        // Do not inherit a general-purpose, possibly OverlayFS TMPDIR.
        let tmp = std::env::var_os("FORMA_BOUNDED_EXPORT_TEST_ROOT")
            .map_or_else(|| PathBuf::from("/tmp"), PathBuf::from)
            .canonicalize()
            .expect("guarded export tests need an existing root");
        let dir = fs::File::open(&tmp).expect("guarded export tests cannot open their root");
        let kind = rustix::fs::fstatfs(&dir)
            .expect("guarded export tests cannot verify their root")
            .f_type as u32;
        // Test setup check, not a way to bypass the production FD check.
        assert!(
            matches!(kind, 0x0102_1994 | 0x0000_ef53 | 0x5846_5342 | 0x9123_683e),
            "guarded export tests need /tmp on an admitted local filesystem or FORMA_BOUNDED_EXPORT_TEST_ROOT (found 0x{kind:X})",
        );
        for _ in 0..50 {
            let path = tmp.join(format!(
                "forma-bounded-export-test-{}-{}",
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
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn guarded_copy_uses_current_byte_overlay_and_independent_full_byte_oracle() {
    let dir = Fixture::new();
    let source = dir.0.join("original.bin");
    let copy = dir.0.join("copy with space and café.bin");
    let old = (0_u32..141_553)
        .map(|n| (n.wrapping_mul(3_145_729).rotate_left(5) ^ (n / 7)) as u8)
        .collect::<Vec<_>>();
    fs::write(&source, &old).unwrap();
    let doc = PagedDocument::open(&source).unwrap();
    let address = 65_536;
    let byte = old[address] ^ 0xD6;
    let StagedByteEdit::Changed(edited) = doc
        .stage_replace_byte(address as u64, old[address], byte)
        .unwrap()
    else {
        panic!("byte edit did not stage");
    };
    let mut oracle = old.clone();
    oracle[address] = byte;
    let mut observed = Vec::new();
    let receipt = edited
        .export_new_bounded_with_progress(&copy, &AtomicBool::new(false), |done, total| {
            assert_eq!(total, oracle.len() as u64);
            let visible: Vec<_> = fs::read_dir(&dir.0)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .collect();
            assert_eq!(visible.as_slice(), std::slice::from_ref(&source));
            observed.push(done);
        })
        .unwrap();
    assert!(matches!(
        receipt.durability,
        BoundedExportDurability::Synced
    ));
    assert_eq!(receipt.path_status, BoundedExportPath::Verified);
    assert_eq!(receipt.destination, copy);
    assert!(receipt.cleanup_warning.is_none());
    assert!(observed.len() >= 3);
    assert!(observed.windows(2).all(|step| step[0] <= step[1]));
    assert_eq!(observed.last().copied(), Some(oracle.len() as u64));
    let reopened = PagedDocument::open(&copy).unwrap();
    assert_eq!(reopened.read_window(0, oracle.len()).unwrap(), oracle);
    assert_eq!(fs::read(&copy).unwrap(), oracle);
    assert_eq!(
        fs::metadata(copy).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(fs::read(&source).unwrap(), old);
    assert_eq!(edited.path(), source);
    assert!(edited.is_dirty() && !doc.is_dirty());
    assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 2);
}

#[test]
fn existing_names_and_indirect_or_public_destination_parents_refuse() {
    let dir = Fixture::new();
    let source = dir.0.join("original");
    let existing = dir.0.join("existing");
    let dangling = dir.0.join("dangling");
    let alias = dir.0.join("source-alias");
    fs::write(&source, b"source").unwrap();
    fs::write(&existing, b"sentinel").unwrap();
    symlink("missing-file", &dangling).unwrap();
    fs::hard_link(&source, &alias).unwrap();
    let public = dir.0.join("not-private");
    fs::create_dir(&public).unwrap();
    fs::set_permissions(&public, fs::Permissions::from_mode(0o755)).unwrap();
    let via_link = dir.0.join("alias-parent");
    symlink(&dir.0, &via_link).unwrap();
    let real = dir.0.join("existing-dir");
    DirBuilder::new().mode(0o700).create(&real).unwrap();

    let doc = PagedDocument::open(&source).unwrap();
    let cancel = AtomicBool::new(false);
    for dest in [&source, &existing, &dangling, &alias, &real] {
        assert!(matches!(
            doc.export_new_bounded(dest, &cancel),
            Err(Error::WouldOverwrite(p)) if &p == dest
        ));
    }
    for dest in [
        via_link.join("new-file"),
        public.join("new-file"),
        dir.0.join("missing-parent/new-file"),
        real.join("../new-file"),
        dir.0.join("new-file/."),
        PathBuf::from("relative-file"),
    ] {
        assert!(matches!(
            doc.export_new_bounded(dest, &cancel),
            Err(Error::Io(_))
        ));
    }
    assert_eq!(fs::read(source).unwrap(), b"source");
    assert_eq!(fs::read(alias).unwrap(), b"source");
    assert_eq!(fs::read(existing).unwrap(), b"sentinel");
    assert_eq!(
        fs::read_link(dangling).unwrap(),
        PathBuf::from("missing-file")
    );
    assert_eq!(fs::read_dir(real).unwrap().count(), 0);
    assert_eq!(fs::read_dir(public).unwrap().count(), 0);
    assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 7);
}

#[test]
fn cap_and_preexisting_cancellation_do_not_start_publication() {
    let dir = Fixture::new();
    let source = dir.0.join("only-a-sparse-length-stamp");
    let output = dir.0.join("no-output");
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&source)
        .unwrap();
    file.set_len(MAX_BOUNDED_EXPORT_BYTES + 1).unwrap();
    // set_len did not allocate a 64 MiB fixture.
    assert!(file.metadata().unwrap().blocks() <= 8);
    drop(file);
    let doc = PagedDocument::open(&source).unwrap();
    assert!(matches!(
        doc.export_new_bounded(&output, &AtomicBool::new(false)),
        Err(Error::Limit(_))
    ));
    assert!(matches!(
        doc.export_new_bounded(&output, &AtomicBool::new(true)),
        Err(Error::Cancelled)
    ));
    assert!(!output.exists());
    assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
}

#[test]
fn real_stream_cancel_and_outside_source_write_never_publish() {
    let dir = Fixture::new();
    let source = dir.0.join("source");
    let copy = dir.0.join("copy");
    let bytes = vec![0xBC; 158_617];
    fs::write(&source, &bytes).unwrap();
    let doc = PagedDocument::open(&source).unwrap();
    let cancel = AtomicBool::new(false);
    let r = doc.export_new_bounded_with_progress(&copy, &cancel, |at, _| {
        assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
        assert!(!copy.exists());
        if at >= 65_536 {
            cancel.store(true, Ordering::Relaxed);
        }
    });
    assert!(matches!(r, Err(Error::Cancelled)));
    assert_eq!(fs::read(&source).unwrap(), bytes);
    assert!(!copy.exists());
    assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
    cancel.store(false, Ordering::Relaxed);
    let mut truncated = false;
    let r = doc.export_new_bounded_with_progress(&copy, &cancel, |at, _| {
        if at >= 65_536 && !truncated {
            OpenOptions::new()
                .write(true)
                .open(&source)
                .unwrap()
                .set_len(11)
                .unwrap();
            truncated = true;
        }
    });
    assert!(truncated);
    assert!(matches!(r, Err(Error::ExternallyChanged(_))));
    assert_eq!(fs::read(&source).unwrap(), bytes[..11]);
    assert!(!copy.exists());
    assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
}
