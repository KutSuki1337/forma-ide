use forma_data::reviewed_edit::Review;
use std::{
    fs,
    path::{Path, PathBuf},
};
use tempfile::{Builder, TempDir};

struct Fixture {
    _dir: TempDir,
    work: PathBuf,
    state: PathBuf,
    rel: PathBuf,
}
impl Fixture {
    fn new(data: &[u8]) -> Self {
        let dir = Builder::new().prefix("forma-reviewed-").tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let work = base.join("work");
        let state = base.join("state");
        fs::create_dir_all(work.join("src")).unwrap();
        fs::create_dir(&state).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let rel = PathBuf::from("src/note.txt");
        fs::write(work.join(&rel), data).unwrap();
        Self {
            _dir: dir,
            work,
            state,
            rel,
        }
    }
    fn target(&self) -> PathBuf {
        self.work.join(&self.rel)
    }
    fn approve(&self, r: Review) {
        let yes = r.confirmation().to_owned();
        r.commit(&self.state, &yes).unwrap();
    }
}

#[test]
fn accepted_real_file_edit_and_guarded_undo_are_byte_exact() {
    let original = b"\xEF\xBB\xBFone\r\nlast";
    let f = Fixture::new(original);
    let make = || Review::edit(&f.work, &f.rel, 3..6, "текст").unwrap();
    let preview = make();
    assert!(preview.preview().contains("before_sha256:"));
    assert!(preview.preview().contains("+ \"текст\""));
    assert_eq!(fs::read(f.target()).unwrap(), original);
    assert_eq!(fs::read_dir(&f.state).unwrap().count(), 0);
    let stale = preview.confirmation().to_owned();
    assert!(make().commit(&f.state, &stale).is_err());
    assert!(preview.commit(&f.state, "yes").is_err());
    assert_eq!(fs::read_dir(&f.state).unwrap().count(), 0);
    f.approve(make());
    let after = "\u{FEFF}текст\r\nlast".as_bytes();
    assert_eq!(fs::read(f.target()).unwrap(), after);
    let conflicting = Review::edit(&f.work, &f.rel, 3..13, "test").unwrap();
    let answer = conflicting.confirmation().to_owned();
    assert!(conflicting.commit(&f.state, &answer).is_err());
    assert_eq!(fs::read(f.target()).unwrap(), after);
    f.approve(Review::rollback(&f.work, &f.rel, &f.state).unwrap());
    assert_eq!(fs::read(f.target()).unwrap(), original);
    assert!(Review::rollback(&f.work, &f.rel, &f.state).is_err());
}

#[test]
fn changes_since_preview_or_apply_are_not_erased() {
    let f = Fixture::new(b"abc");
    let p = Review::edit(&f.work, &f.rel, 0..1, "x").unwrap();
    fs::write(f.target(), b"manual").unwrap();
    let a = p.confirmation().to_owned();
    assert!(p.commit(&f.state, &a).is_err());
    assert_eq!(fs::read(f.target()).unwrap(), b"manual");
    let p = Review::edit(&f.work, &f.rel, 0..1, "M").unwrap();
    f.approve(p);
    let rollback = Review::rollback(&f.work, &f.rel, &f.state).unwrap();
    fs::write(f.target(), b"Manual + user's next edit").unwrap();
    let a = rollback.confirmation().to_owned();
    assert!(rollback.commit(&f.state, &a).is_err());
    assert!(Review::rollback(&f.work, &f.rel, &f.state).is_err());
    assert_eq!(fs::read(f.target()).unwrap(), b"Manual + user's next edit");
    assert!(fs::read_dir(&f.state).unwrap().any(|e| e
        .unwrap()
        .path()
        .extension()
        .is_some_and(|s| s == "undo")));
}

#[test]
fn no_hidden_sibling_traversal_or_sensitive_snapshot() {
    let f = Fixture::new(b"public");
    let open = |n: &str| Review::edit(&f.work, Path::new(n), 0..1, "x");
    for name in [
        "../escape.txt",
        "/outside.txt",
        "src/.hidden.txt",
        "src/keys/name.txt",
        "src/credentials.json",
        "src/key.json",
        "src/auth.json",
        "src/key.pem",
        "src/note.txt:stream",
        "src/../../outside.txt",
        "src/CON.txt",
        "src\\..\\name.txt",
    ] {
        assert!(open(name).is_err());
    }
    let marker = ["auth", "orization", ": ", "synthetic-placeholder"].concat();
    assert!(Review::edit(&f.work, &f.rel, 0..1, &marker).is_err());
    fs::write(f.target(), &marker).unwrap();
    assert!(Review::edit(&f.work, &f.rel, 0..1, "x").is_err());
    assert_eq!(fs::read_dir(&f.state).unwrap().count(), 0);
    fs::write(f.target(), b"public").unwrap();
    let p = Review::edit(&f.work, &f.rel, 0..1, "P").unwrap();
    let a = p.confirmation().to_owned();
    assert!(p.commit(&f.work, &a).is_err());
    assert_eq!(fs::read(f.target()).unwrap(), b"public");
}

#[cfg(unix)]
#[test]
fn links_and_moved_parent_are_refused_and_mode_is_preserved() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let f = Fixture::new(b"abc");
    let outside = f._dir.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("note.txt"), b"leave alone").unwrap();
    symlink(outside.join("note.txt"), f.work.join("src/link.txt")).unwrap();
    symlink(&outside, f.work.join("linked")).unwrap();
    for n in ["src/link.txt", "linked/note.txt"] {
        assert!(Review::edit(&f.work, Path::new(n), 0..1, "q").is_err());
    }
    fs::hard_link(outside.join("note.txt"), f.work.join("src/hard.txt")).unwrap();
    assert!(Review::edit(&f.work, Path::new("src/hard.txt"), 0..1, "q").is_err());
    fs::set_permissions(f.target(), fs::Permissions::from_mode(0o640)).unwrap();
    f.approve(Review::edit(&f.work, &f.rel, 0..1, "A").unwrap());
    assert_eq!(
        fs::metadata(f.target()).unwrap().permissions().mode() & 0o777,
        0o640
    );
    let r = Review::rollback(&f.work, &f.rel, &f.state).unwrap();
    fs::rename(f.work.join("src"), f.work.join("moved")).unwrap();
    symlink(&outside, f.work.join("src")).unwrap();
    let a = r.confirmation().to_owned();
    assert!(r.commit(&f.state, &a).is_err());
    assert_eq!(fs::read(outside.join("note.txt")).unwrap(), b"leave alone");
    assert_eq!(fs::read(f.work.join("moved/note.txt")).unwrap(), b"Abc");
}

#[test]
fn binary_bom_crlf_and_hunk_boundaries_fail_closed() {
    let f = Fixture::new("\u{FEFF}一\r\nX".as_bytes());
    for (start, end) in [(0, 1), (4, 5), (6, 7), (9, 20)] {
        assert!(Review::edit(&f.work, &f.rel, start..end, "q").is_err());
    }
    assert!(Review::edit(&f.work, &f.rel, 3..6, &"q".repeat(4097)).is_err());
    fs::write(f.target(), [0, 255, 1]).unwrap();
    assert!(Review::edit(&f.work, &f.rel, 0..1, "q").is_err());
}
