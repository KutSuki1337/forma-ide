use forma_text::{Document, Encoding, Error, MAX_DOCUMENT_BYTES};
use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};
static SEQ: AtomicU64 = AtomicU64::new(0);
struct Dir(PathBuf);
impl Dir {
    fn new() -> Self {
        loop {
            let p = std::env::temp_dir().join(format!(
                "forma-editor-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::create_dir(&p) {
                Ok(()) => return Self(p),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("temporary test folder: {e}"),
            }
        }
    }
    fn join(&self, p: &str) -> PathBuf {
        self.0.join(p)
    }
}
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn open_type_undo_redo_save_reopen_exact_bytes() {
    let tmp = Dir::new();
    let path = tmp.join("Код.rs");
    let src = "\u{feff}fn main() {\r\n}\r\n// 尾";
    fs::write(&path, src).unwrap();
    let mut d = Document::open(&path).unwrap();
    let off = d.offset_at(1, 0).unwrap();
    d.insert(off, "    // Привет🙂\n").unwrap();
    assert_eq!(d.saved_bytes().unwrap(), src.as_bytes());
    assert!(d.undo());
    assert_eq!(d.to_bytes().unwrap(), src.as_bytes());
    assert!(!d.is_dirty());
    assert!(d.redo());
    assert!(d.is_dirty());
    d.save().unwrap();
    assert!(!d.is_dirty());
    let expected = "\u{feff}fn main() {\r\n    // Привет🙂\r\n}\r\n// 尾";
    assert_eq!(fs::read(&path).unwrap(), expected.as_bytes());
    assert_eq!(
        Document::open(&path).unwrap().to_bytes().unwrap(),
        expected.as_bytes()
    );
    assert!(d.undo());
    assert!(d.is_dirty());
    assert!(d.redo());
    assert!(!d.is_dirty());
    assert_eq!(fs::read_dir(&tmp.0).unwrap().count(), 1);
}

#[test]
fn external_edit_rename_deletion_never_clobbered() {
    let tmp = Dir::new();
    let p = tmp.join("source");
    fs::write(&p, b"cat\n").unwrap();
    let mut d = Document::open(&p).unwrap();
    d.insert(0, "1").unwrap();
    fs::write(&p, b"dog\n").unwrap(); // same length as the original
    assert!(matches!(d.save(), Err(Error::ExternallyChanged(_))));
    assert_eq!(fs::read(&p).unwrap(), b"dog\n");
    assert!(d.is_dirty());
    fs::remove_file(&p).unwrap();
    assert!(matches!(d.save_as(&p), Err(Error::ExternallyChanged(_))));
    assert!(!p.exists());
    let copy = tmp.join("копия");
    d.save_as(&copy).unwrap();
    assert_eq!(fs::read(copy).unwrap(), b"1cat\n");
    assert_eq!(fs::read_dir(&tmp.0).unwrap().count(), 1);
}

#[test]
fn unrelated_destination_never_overwritten() {
    let dir = Dir::new();
    let existing = dir.join("old.txt");
    fs::write(&existing, "don't replace").unwrap();
    let mut d = Document::untitled();
    d.insert(0, "new\n").unwrap();
    assert!(matches!(d.save(), Err(Error::NoPath)));
    assert!(matches!(
        d.save_as(&existing),
        Err(Error::WouldOverwrite(_))
    ));
    assert_eq!(fs::read(existing).unwrap(), b"don't replace");
    assert!(d.is_dirty());
    let new = dir.join("new.txt");
    d.save_as(&new).unwrap();
    d.insert(0, "updated: ").unwrap();
    d.save_as(&new).unwrap();
    assert_eq!(fs::read(new).unwrap(), b"updated: new\n");
}

#[test]
fn recovery_does_not_replace_base_or_overwrite_a_conflict() {
    let dir = Dir::new();
    let p = dir.join("test");
    fs::write(&p, b"\xff\xfeA\x00\r\x00\n\x00").unwrap();
    let mut d = Document::open(&p).unwrap();
    d.insert(1, "🐈").unwrap();
    let journal_bytes = d.to_bytes().unwrap();
    drop(d);
    let mut reopened = Document::open(&p).unwrap();
    reopened.restore_bytes(&journal_bytes).unwrap();
    assert!(reopened.is_dirty());
    assert_eq!(reopened.encoding(), Encoding::Utf16Le);
    assert_eq!(reopened.text(), "A🐈\n");
    assert!(reopened.undo());
    assert!(!reopened.is_dirty());
    assert!(reopened.redo());
    fs::write(&p, b"external").unwrap();
    assert!(matches!(reopened.save(), Err(Error::ExternallyChanged(_))));
    assert_eq!(fs::read(p).unwrap(), b"external");
}

#[test]
fn normal_editor_limits_oversize_sparse_files_before_read() {
    let dir = Dir::new();
    let p = dir.join("sparse");
    let f = fs::File::create(&p).unwrap();
    f.set_len(MAX_DOCUMENT_BYTES + 1).unwrap();
    assert!(matches!(Document::open(&p), Err(Error::TooLarge { .. })));
    assert!(matches!(Document::open(&dir.0), Err(Error::NotRegular(_))));
}

#[cfg(unix)]
#[test]
fn unix_readonly_link_and_permission_safety() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let d = Dir::new();
    let p = d.join("code");
    fs::write(&p, b"abc").unwrap();
    fs::set_permissions(&p, fs::Permissions::from_mode(0o751)).unwrap();
    let sy = d.join("link");
    symlink(&p, &sy).unwrap();
    let mut doc = Document::open(&sy).unwrap();
    doc.insert(0, "x").unwrap();
    doc.save().unwrap();
    assert!(fs::symlink_metadata(&sy).unwrap().is_symlink());
    assert_eq!(
        fs::metadata(&p).unwrap().permissions().mode() & 0o777,
        0o751
    );
    fs::set_permissions(&p, fs::Permissions::from_mode(0o444)).unwrap();
    doc.insert(0, "y").unwrap();
    assert!(matches!(doc.save(), Err(Error::ReadOnly(_))));
    assert_eq!(fs::read(&p).unwrap(), b"xabc");
    assert!(doc.is_dirty());
    fs::set_permissions(&p, fs::Permissions::from_mode(0o644)).unwrap();
    let hard = d.join("hard");
    fs::hard_link(&p, hard).unwrap();
    assert!(matches!(doc.save(), Err(Error::SpecialFile(_))));
    fs::remove_file(&p).unwrap();
    let decoy = d.join("other");
    fs::write(&decoy, b"outside").unwrap();
    symlink(std::path::Path::new("other"), &p).unwrap();
    assert!(matches!(doc.save(), Err(Error::ExternallyChanged(_))));
    assert_eq!(fs::read(decoy).unwrap(), b"outside");
}

#[test]
fn reconcile_background_save_preserves_subsequent_input() {
    let dir = Dir::new();
    let path = dir.join("async");
    let mut live = Document::untitled();
    live.insert(0, "one").unwrap();
    let mut snapshot = live.clone();
    live.insert(3, " two").unwrap();
    snapshot.save_as(&path).unwrap();
    assert!(live.adopt_saved_baseline(&snapshot));
    assert!(live.is_dirty());
    assert_eq!(live.text(), "one two");
    assert_eq!(live.saved_bytes().unwrap(), b"one");
    assert!(live.undo());
    assert!(!live.is_dirty());
    assert!(live.redo());
    live.save().unwrap();
    assert_eq!(fs::read(path).unwrap(), b"one two");
    let mut unrelated = Document::untitled();
    assert!(!unrelated.adopt_saved_baseline(&snapshot));
    assert!(unrelated.path().is_none());
}

#[cfg(target_os = "linux")]
#[test]
fn preserving_opaque_user_attrs_including_empty_and_nul_values() {
    use rustix::fs::{fgetxattr, fsetxattr, XattrFlags};
    use std::fs::File;
    let tmp = Dir::new();
    let path = tmp.join("tagged");
    fs::write(&path, b"data").unwrap();
    let f = File::open(&path).unwrap();
    fsetxattr(&f, "user.forma.test", b"\x00tag\xff", XattrFlags::empty()).unwrap();
    fsetxattr(&f, "user.forma.empty", b"", XattrFlags::empty()).unwrap();
    drop(f);
    let mut d = Document::open(&path).unwrap();
    d.insert(0, "!").unwrap();
    d.save().unwrap();
    let f = File::open(&path).unwrap();
    let mut buf = [0u8; 32];
    let n = fgetxattr(&f, "user.forma.test", &mut buf[..]).unwrap();
    assert_eq!(&buf[..n], b"\x00tag\xff");
    assert_eq!(fgetxattr(&f, "user.forma.empty", &mut buf[..]).unwrap(), 0);
    assert_eq!(fs::read(&path).unwrap(), b"!data");
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires POSIX ACL-enabled TMPDIR; some tmpfs mounts do not implement ACLs"]
fn preexisting_posix_acl_survives_atomic_replace() {
    use rustix::fs::{fgetxattr, fsetxattr, XattrFlags};
    use std::fs::File;
    let tmp = Dir::new();
    let path = tmp.join("acl");
    fs::write(&path, b"data").unwrap();
    let f = File::open(&path).unwrap();
    // Linux UAPI POSIX ACL xattr v2. Named UID grants read only for this
    // throwaway fixture; no real user, directory or external ACL is altered.
    let mut acl = 2u32.to_le_bytes().to_vec();
    for (tag, access, id) in [
        (1u16, 6u16, u32::MAX),
        (
            2,
            4,
            std::os::unix::fs::MetadataExt::uid(&f.metadata().unwrap()),
        ),
        (4, 0, u32::MAX),
        (16, 4, u32::MAX),
        (32, 0, u32::MAX),
    ] {
        acl.extend(tag.to_le_bytes());
        acl.extend(access.to_le_bytes());
        acl.extend(id.to_le_bytes());
    }
    fsetxattr(&f, "system.posix_acl_access", &acl, XattrFlags::empty()).unwrap();
    let mut buf = [0u8; 256];
    let n = fgetxattr(&f, "system.posix_acl_access", &mut buf[..]).unwrap();
    let original = buf[..n].to_vec();
    drop(f);
    let mut d = Document::open(&path).unwrap();
    d.insert(0, "!").unwrap();
    d.save().unwrap();
    let f = File::open(&path).unwrap();
    let n = fgetxattr(&f, "system.posix_acl_access", &mut buf[..]).unwrap();
    assert_eq!(&buf[..n], original);
}
