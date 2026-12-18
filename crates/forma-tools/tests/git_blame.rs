//! Real local Git attribution on isolated, synthetic stores.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use forma_tools::git::{preview_blame, BlamePreview, BlameRange, BlameSnapshot, BlameUnavailable};
use tempfile::{tempdir, TempDir};

struct Fixture {
    root: PathBuf,
    _dir: TempDir,
}

impl Fixture {
    fn new(format: &str) -> Self {
        let dir = tempdir().unwrap();
        let root = dir.path().join("blame local 例");
        fs::create_dir(&root).unwrap();
        let this = Self { root, _dir: dir };
        this.git(&[
            "init",
            "--quiet",
            "--template=",
            "--initial-branch=main",
            &format!("--object-format={format}"),
        ]);
        this.git(&["config", "user.name", "Synthetic Nonpublic Author"]);
        this.git(&["config", "user.email", "fixture-blame@example.invalid"]);
        this.git(&["config", "commit.gpgSign", "false"]);
        this.git(&["config", "core.autocrlf", "false"]);
        this
    }

    fn git(&self, args: &[&str]) -> Vec<u8> {
        let result = Command::new("git")
            .current_dir(&self.root)
            .env_clear()
            .envs(
                ["PATH", "SystemRoot", "TMP", "TEMP", "TMPDIR"]
                    .into_iter()
                    .filter_map(|name| std::env::var_os(name).map(|value| (name, value))),
            )
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env(
                "GIT_CONFIG_GLOBAL",
                if cfg!(windows) { "NUL" } else { "/dev/null" },
            )
            .env("GIT_ALLOW_PROTOCOL", "")
            .args(args)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "synthetic Git setup: {} ({:?})",
            args[0],
            result.status.code()
        );
        result.stdout
    }

    fn write(&self, path: &str, data: impl AsRef<[u8]>) {
        let target = self.root.join(path);
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(target, data).unwrap();
    }

    fn oid(&self, name: &str) -> String {
        String::from_utf8(self.git(&["rev-parse", name]))
            .unwrap()
            .trim_end()
            .to_owned()
    }

    fn commit(&self, title: &str) -> String {
        self.git(&["add", "--all"]);
        self.git(&[
            "commit",
            "--quiet",
            "-m",
            title,
            "-m",
            "Synthetic unshared body marker",
        ]);
        self.oid("HEAD")
    }

    fn preview(&self, oid: &str, path: &str, first: u32, last: u32) -> BlamePreview {
        preview_blame(&self.root, oid, BlameRange::new(first, last).unwrap(), path).unwrap()
    }
}

fn ready(preview: BlamePreview) -> BlameSnapshot {
    let BlamePreview::Snapshot(value) = preview else {
        panic!("expected a complete snapshot, got {preview:?}");
    };
    value
}

fn unavailable(preview: BlamePreview, reason: BlameUnavailable) {
    assert_eq!(preview, BlamePreview::Unavailable(reason));
}

#[test]
fn real_pinned_unicode_blame_follows_rename_without_touching_checkout() {
    let fixture = Fixture::new("sha1");
    let prior = "история 例/old.txt";
    let path = "история 例/[new] β.txt";
    let original = "text marker never in output\nkeep green\nkeep blue\nkeep black\nkeep orange\n";
    let changed = "prepend coral\ntext marker never in output\nchange green\nkeep blue\nkeep black\nkeep orange\n";
    fixture.write(prior, original);
    let first = fixture.commit("Synthetic original subject marker");
    fixture.git(&["mv", "--", prior, path]);
    fixture.git(&["commit", "--quiet", "-m", "Synthetic rename subject marker"]);
    fixture.write(path, changed);
    let pinned = fixture.commit("Synthetic change subject marker");
    let blob = fixture.oid(&format!("{pinned}:{path}"));
    fixture.write(path, "a later commit is not the selected version\n");
    let tip = fixture.commit("A different current tip");
    fixture.write(path, "different staged content\n");
    fixture.git(&["--literal-pathspecs", "add", "--", path]);
    fixture.write(path, "completely unrelated unstaged content\n");

    fixture.write(".gitattributes", "*.txt diff=synthetic filter=synthetic\n");
    fixture.write(
        ".mailmap",
        "Private Mailmap Marker <mailmap@example.invalid>\n",
    );
    fixture.write("unused-config", "[this intentionally cannot be parsed\n");
    fixture.write(
        "would-run",
        "#!/bin/sh\nprintf unexpected > unexpected-ran\n",
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(
            fixture.root.join("would-run"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
    }
    for key in [
        "core.fsmonitor",
        "filter.synthetic.clean",
        "filter.synthetic.smudge",
        "diff.synthetic.textconv",
        "diff.external",
    ] {
        fixture.git(&["config", key, "./would-run"]);
    }
    fixture.git(&["config", "core.hooksPath", "hooks-not-for-blame"]);
    fixture.write(
        "hooks-not-for-blame/post-index-change",
        "#!/bin/sh\nexit 91\n",
    );
    // Configure the hostile include last; it is deliberately not applied.
    fixture.git(&["config", "include.path", "../unused-config"]);
    let files = [
        path,
        ".git/HEAD",
        ".git/refs/heads/main",
        ".git/index",
        ".git/config",
        ".gitattributes",
        ".mailmap",
    ];
    let frozen: Vec<_> = files
        .iter()
        .map(|file| {
            let path = fixture.root.join(file);
            (
                fs::read(&path).unwrap(),
                fs::metadata(path).unwrap().modified().unwrap(),
            )
        })
        .collect();
    let snapshot = ready(fixture.preview(&pinned, path, 1, 5));
    assert_eq!(snapshot.commit_oid, pinned);
    assert_ne!(snapshot.commit_oid, tip);
    assert_eq!(snapshot.blob_oid, blob);
    assert_eq!(snapshot.file_lines, 6);
    assert_eq!(
        snapshot
            .lines
            .iter()
            .map(|row| (row.line, row.original_line, row.commit_oid.as_str()))
            .collect::<Vec<_>>(),
        [
            (1, 1, pinned.as_str()),
            (2, 1, first.as_str()),
            (3, 3, pinned.as_str()),
            (4, 3, first.as_str()),
            (5, 4, first.as_str()),
        ]
    );
    let serialized = format!("{snapshot:?}");
    for marker in ["text marker", "Synthetic", "example.invalid", "[new]"] {
        assert!(!serialized.contains(marker));
    }
    for (name, (data, modified)) in files.into_iter().zip(frozen) {
        let path = fixture.root.join(name);
        assert_eq!(fs::read(&path).unwrap(), data);
        assert_eq!(fs::metadata(path).unwrap().modified().unwrap(), modified);
    }
    assert!(!fixture.root.join("unexpected-ran").exists());
    assert!(!fixture.root.join(".git/index.lock").exists());
}

#[test]
fn exact_selection_and_text_limits_have_distinct_refusals() {
    let fixture = Fixture::new("sha1");
    fixture.write("-exact.txt", "line\n".repeat(205));
    fixture.write("folder/ordinary.txt", b"ordinary\n");
    fixture.write("binary.bin", [b'A', 0, b'\n']);
    fixture.write("invalid-utf8.txt", [b'A', 0xff, b'\n']);
    fixture.write("empty.txt", []);
    fixture.write("large.txt", vec![b'X'; 256 * 1024 + 1]);
    fixture.write("many-lines.txt", vec![b'\n'; 65_537]);
    fixture.write("crlf.txt", "строка\r\nlast line with no terminator");
    fixture.git(&["add", "--all"]);
    let link_target = fixture.oid(":folder/ordinary.txt");
    fixture.git(&[
        "update-index",
        "--add",
        "--cacheinfo",
        "120000",
        &link_target,
        "link-to-text",
    ]);
    fixture.git(&["commit", "--quiet", "-m", "fixture"]);
    let commit = fixture.oid("HEAD");
    fixture.write("untracked.txt", "not part of the selected commit");

    assert_eq!(
        ready(fixture.preview(&commit, "-exact.txt", 6, 205))
            .lines
            .len(),
        200
    );
    assert_eq!(
        ready(fixture.preview(&commit, "crlf.txt", 2, 2)).file_lines,
        2
    );
    assert!(BlameRange::new(1, 201).is_err());
    assert!(BlameRange::new(0, 1).is_err());
    assert!(BlameRange::new(2, 1).is_err());
    for (file, first, last, reason) in [
        ("-exact.txt", 205, 206, BlameUnavailable::RangeOutsideFile),
        ("untracked.txt", 1, 1, BlameUnavailable::PathAbsent),
        ("folder", 1, 1, BlameUnavailable::NotOrdinaryFile),
        ("link-to-text", 1, 1, BlameUnavailable::NotOrdinaryFile),
        ("binary.bin", 1, 1, BlameUnavailable::NotText),
        ("invalid-utf8.txt", 1, 1, BlameUnavailable::NotText),
        ("empty.txt", 1, 1, BlameUnavailable::RangeOutsideFile),
        ("large.txt", 1, 1, BlameUnavailable::FileLimit),
        ("many-lines.txt", 1, 1, BlameUnavailable::FileLimit),
    ] {
        unavailable(fixture.preview(&commit, file, first, last), reason);
    }
    unavailable(
        fixture.preview(&"de".repeat(20), "-exact.txt", 1, 1),
        BlameUnavailable::CommitAbsent,
    );
    unavailable(
        fixture.preview(&link_target, "-exact.txt", 1, 1),
        BlameUnavailable::NotACommit,
    );
    for path in [
        "../crlf.txt",
        ".git/config",
        "folder//ordinary.txt",
        "folder/",
    ] {
        assert!(preview_blame(
            &fixture.root,
            &commit,
            BlameRange::new(1, 1).unwrap(),
            Path::new(path)
        )
        .is_err());
    }
    for revision in ["HEAD", &commit[..12], &"0".repeat(40)] {
        assert!(preview_blame(
            &fixture.root,
            revision,
            BlameRange::new(1, 1).unwrap(),
            "crlf.txt"
        )
        .is_err());
    }
}

#[test]
fn packed_sha256_git_objects_work_and_partial_or_shallow_do_not() {
    let fixture = Fixture::new("sha256");
    fixture.write("notes.txt", b"real sha256 commit\n");
    let commit = fixture.commit("packed sha256 fixture");
    assert_eq!(commit.len(), 64);
    fixture.git(&["gc", "--quiet"]);
    let snapshot = ready(fixture.preview(&commit.to_uppercase(), "notes.txt", 1, 1));
    assert_eq!(snapshot.commit_oid, commit);
    assert_eq!(snapshot.lines[0].commit_oid, commit);
    assert_eq!(snapshot.blob_oid.len(), 64);
    fixture.write(".git/shallow", format!("{commit}\n"));
    assert_eq!(
        fixture.git(&["rev-parse", "--is-shallow-repository"]),
        b"true\n"
    );
    unavailable(
        fixture.preview(&commit, "notes.txt", 1, 1),
        BlameUnavailable::ShallowHistory,
    );
    fs::remove_file(fixture.root.join(".git/shallow")).unwrap();
    let pack = fs::read_dir(fixture.root.join(".git/objects/pack"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "pack"))
        .unwrap();
    let promise = pack.with_extension("promisor");
    fs::write(&promise, b"synthetic promise marker\n").unwrap();
    unavailable(
        fixture.preview(&commit, "notes.txt", 1, 1),
        BlameUnavailable::PartialHistory,
    );
    fs::remove_file(promise).unwrap();
    fixture.git(&["config", "remote.synthetic.promisor", "true"]);
    unavailable(
        fixture.preview(&commit, "notes.txt", 1, 1),
        BlameUnavailable::PartialHistory,
    );
}

#[test]
fn missing_ancestor_and_alternate_do_not_yield_unproven_lines() {
    let fixture = Fixture::new("sha1");
    fixture.write("one.txt", b"keep\nold\n");
    let first = fixture.commit("fixture base");
    fixture.write("one.txt", b"keep\nnew\n");
    let second = fixture.commit("fixture continuation");
    assert_eq!(
        ready(fixture.preview(&second, "one.txt", 1, 1)).lines[0].commit_oid,
        first
    );
    fs::remove_file(
        fixture
            .root
            .join(".git/objects")
            .join(&first[..2])
            .join(&first[2..]),
    )
    .unwrap();
    unavailable(
        fixture.preview(&second, "one.txt", 1, 1),
        BlameUnavailable::IncompleteHistory,
    );
    fixture.write(
        ".git/objects/info/alternates",
        b"/would-not-use-another-store\n",
    );
    unavailable(
        fixture.preview(&second, "one.txt", 1, 1),
        BlameUnavailable::UnsupportedRepository,
    );
}

#[test]
fn oversized_git_summary_never_becomes_a_partial_model() {
    let fixture = Fixture::new("sha1");
    fixture.write("file.txt", b"line\n");
    fixture.write("large-message", "M".repeat(525_000));
    fixture.git(&["add", "--", "file.txt"]);
    fixture.git(&["commit", "--quiet", "--file", "large-message"]);
    let commit = fixture.oid("HEAD");
    unavailable(
        fixture.preview(&commit, "file.txt", 1, 1),
        BlameUnavailable::OutputLimit,
    );
}

#[cfg(unix)]
#[test]
fn linked_object_file_cannot_expand_the_profile() {
    use std::os::unix::fs::symlink;
    let fixture = Fixture::new("sha1");
    fixture.write("file.txt", b"line\n");
    let commit = fixture.commit("fixture");
    let source = fixture
        .root
        .join(".git/objects")
        .join(&commit[..2])
        .join(&commit[2..]);
    let borrowed = fixture._dir.path().join("would-be-other-object");
    fs::rename(&source, &borrowed).unwrap();
    symlink(borrowed, source).unwrap();
    unavailable(
        fixture.preview(&commit, "file.txt", 1, 1),
        BlameUnavailable::UnsupportedRepository,
    );
}
