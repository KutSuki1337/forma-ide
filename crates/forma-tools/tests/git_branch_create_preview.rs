//! Real, disposable local Git fixtures and a native ref-name/creation oracle.
//! None of the writes below target a project checkout supplied by a user.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use forma_tools::git::{preview_branch_create, BranchCreateRefusal, BranchCreateReview};
use tempfile::{tempdir, TempDir};

struct Fixture {
    root: PathBuf,
    temp: TempDir,
}

impl Fixture {
    fn new(format: &str) -> Self {
        let temp = tempdir().unwrap();
        let root = temp.path().join("branch creation review 例");
        fs::create_dir(&root).unwrap();
        let this = Self { root, temp };
        this.git(&[
            "init",
            "--quiet",
            "--template=",
            "--initial-branch=main",
            &format!("--object-format={format}"),
        ]);
        this.git(&["config", "user.name", "Synthetic Review Fixture"]);
        this.git(&[
            "config",
            "user.email",
            "branch-review-fixture@example.invalid",
        ]);
        this.git(&["config", "commit.gpgSign", "false"]);
        this
    }

    fn raw(&self, args: &[&str]) -> Output {
        Command::new("git")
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
            .env("GIT_AUTHOR_DATE", "2025-01-02T03:04:05+00:00")
            .env("GIT_COMMITTER_DATE", "2025-01-02T03:04:05+00:00")
            .args(args)
            .output()
            .unwrap()
    }

    fn git(&self, args: &[&str]) -> Vec<u8> {
        let out = self.raw(args);
        assert!(
            out.status.success(),
            "synthetic Git {} ({:?})",
            args[0],
            out.status.code()
        );
        out.stdout
    }

    fn oid(&self, name: &str) -> String {
        String::from_utf8(self.git(&["rev-parse", name]))
            .unwrap()
            .trim_end()
            .to_owned()
    }

    fn write(&self, name: &str, data: impl AsRef<[u8]>) {
        let path = self.root.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, data).unwrap();
    }

    fn track(&self, data: &[u8]) -> String {
        self.write("keep.txt", data);
        self.git(&["add", "--", "keep.txt"]);
        self.git(&[
            "commit",
            "--quiet",
            "-m",
            "Synthetic unshared commit body",
            "-m",
            "Synthetic unshared details",
        ]);
        self.oid("HEAD")
    }

    fn preview(&self, name: &str, oid: &str) -> BranchCreateReview {
        let preview = preview_branch_create(&self.root, name, oid).unwrap();
        assert_eq!(preview.name.display_branch(), name);
        assert_eq!(preview.oid, oid.to_ascii_lowercase());
        preview.review
    }

    fn refusal(&self, name: &str, oid: &str, reason: BranchCreateRefusal) {
        assert_eq!(self.preview(name, oid), BranchCreateReview::Refused(reason));
    }
}

fn token(review: BranchCreateReview) -> String {
    let BranchCreateReview::Checkpoint { token } = review else {
        panic!("expected a checkpoint, got {review:?}")
    };
    assert!(token.starts_with("forma-branch-create-review-v1-"));
    token
}

#[test]
fn exact_checkpoint_preserves_refs_index_contents_and_mtime_and_matches_native_oracle() {
    let fixture = Fixture::new("sha1");
    let initial = fixture.track(b"original blob bytes\n");
    let tip = fixture.track(b"different newer snapshot\n");
    let name = "review/topic-1";
    assert_eq!(
        fixture.git(&["check-ref-format", "--branch", name]),
        b"review/topic-1\n"
    );
    fixture.git(&["pack-refs", "--all"]);
    fixture.write(
        "keep.txt",
        b"working edit does not affect a branch creation review\n",
    );
    let paths = [
        "keep.txt",
        ".git/HEAD",
        ".git/index",
        ".git/packed-refs",
        ".git/config",
        ".git/logs/HEAD",
    ];
    let fingerprint = |path: &Path| {
        (
            fs::read(path).unwrap(),
            fs::metadata(path).unwrap().modified().unwrap(),
        )
    };
    let original: Vec<_> = paths
        .iter()
        .map(|name| fingerprint(&fixture.root.join(name)))
        .collect();
    let checkpoint = token(fixture.preview(name, &initial));
    assert_eq!(
        checkpoint,
        token(fixture.preview(name, &initial.to_uppercase()))
    );
    assert_ne!(
        checkpoint,
        token(fixture.preview("review/topic-2", &initial))
    );
    assert_ne!(checkpoint, token(fixture.preview(name, &tip)));
    for (name, before) in paths.into_iter().zip(original) {
        assert_eq!(fingerprint(&fixture.root.join(name)), before);
    }
    assert!(!fixture.root.join(".git/refs/heads/review").exists());
    assert!(!fixture.root.join(".git/logs/refs/heads/review").exists());
    assert!(!fixture.root.join(".git/index.lock").exists());
    assert_eq!(
        fixture
            .raw(&[
                "show-ref",
                "--verify",
                "--quiet",
                "refs/heads/review/topic-1"
            ])
            .status
            .code(),
        Some(1)
    );
    // Native oracle ONLY in this disposable fixture. Forma has no writer.
    fixture.git(&["branch", name, &initial]);
    assert_eq!(fixture.oid("refs/heads/review/topic-1"), initial);
    assert_eq!(fixture.oid("HEAD"), tip);
    fixture.refusal(name, &initial, BranchCreateRefusal::NameExists);
}

#[test]
fn packed_and_loose_ref_conflicts_include_case_prefix_and_stale_reflog_paths() {
    let fixture = Fixture::new("sha1");
    let oid = fixture.track(b"synthetic snapshot\n");
    for name in ["Group/inner", "release", "packed-only"] {
        fixture.git(&["branch", name, &oid]);
    }
    fixture.git(&["pack-refs", "--all"]);
    fixture.git(&["branch", "loose-only", &oid]);
    for present in ["packed-only", "loose-only"] {
        fixture.refusal(present, &oid, BranchCreateRefusal::NameExists);
    }
    fixture.refusal(
        "release/nested",
        &oid,
        BranchCreateRefusal::RefPrefixConflict,
    );
    fixture.refusal("Group", &oid, BranchCreateRefusal::RefPrefixConflict);
    fixture.refusal(
        "group/new",
        &oid,
        BranchCreateRefusal::CaseOrUnicodeConflict,
    );
    fixture.refusal(
        "GROUP/INNER",
        &oid,
        BranchCreateRefusal::CaseOrUnicodeConflict,
    );
    assert!(!fixture.raw(&["branch", "Group", &oid]).status.success());
    assert!(!fixture
        .raw(&["branch", "release/nested", &oid])
        .status
        .success());
    fixture.write(
        ".git/logs/refs/heads/stale/nested",
        "not read by the product\n",
    );
    fixture.refusal("stale", &oid, BranchCreateRefusal::ReflogConflict);
    fixture.refusal("stale/nested", &oid, BranchCreateRefusal::ReflogConflict);
    fixture.write(".git/refs/heads/pending.lock", []);
    fixture.refusal("new", &oid, BranchCreateRefusal::RepositoryBusy);
}

#[cfg(target_os = "linux")]
#[test]
fn native_linux_unicode_candidate_and_portable_case_normalization_conflicts() {
    let fixture = Fixture::new("sha1");
    let oid = fixture.track(b"synthetic branch data\n");
    let branch = "проект/Café-主";
    assert_eq!(
        fixture.git(&["check-ref-format", "--branch", branch]),
        format!("{branch}\n").as_bytes()
    );
    token(fixture.preview(branch, &oid));
    fixture.git(&["branch", "Cafe\u{301}/old", &oid]);
    fixture.git(&["branch", "Straße", &oid]);
    fixture.git(&["pack-refs", "--all"]);
    fixture.refusal("Café/new", &oid, BranchCreateRefusal::CaseOrUnicodeConflict);
    fixture.refusal("STRASSE", &oid, BranchCreateRefusal::CaseOrUnicodeConflict);
    assert!(preview_branch_create(&fixture.root, "Cafe\u{301}/new", &oid).is_err());
    assert!(preview_branch_create(&fixture.root, "no-join\u{200d}er", &oid).is_err());
    assert!(!fixture.root.join(".git/refs/heads/проект").exists());
}

#[cfg(not(target_os = "linux"))]
#[test]
fn unchecked_platform_unicode_never_yields_a_checkpoint() {
    let fixture = Fixture::new("sha1");
    let oid = fixture.track(b"synthetic branch data\n");
    fixture.refusal(
        "Unicode/Café",
        &oid,
        BranchCreateRefusal::UnicodePlatformUnverified,
    );
}

#[test]
fn exact_commit_type_format_and_identity_are_required() {
    let fixture = Fixture::new("sha256");
    let oid = fixture.track(b"original blob\n");
    let another = fixture.track(b"different blob\n");
    assert_eq!(oid.len(), 64);
    fixture.git(&[
        "tag",
        "--annotate",
        "signed-not-needed",
        "-m",
        "synthetic tag",
        &oid,
    ]);
    let tag = fixture.oid("signed-not-needed");
    let blob = fixture.oid("HEAD:keep.txt");
    for not_commit in [&blob, &tag] {
        fixture.refusal("candidate", not_commit, BranchCreateRefusal::NotACommit);
    }
    fixture.refusal(
        "candidate",
        &"ef".repeat(32),
        BranchCreateRefusal::CommitAbsent,
    );
    fixture.refusal(
        "candidate",
        &"ef".repeat(20),
        BranchCreateRefusal::CommitAbsent,
    );
    assert_eq!(
        token(fixture.preview("candidate", &oid))
            .rsplit('-')
            .next()
            .unwrap()
            .len(),
        64
    );
    for bad in ["HEAD", &oid[..12], &"0".repeat(64)] {
        assert!(preview_branch_create(&fixture.root, "candidate", bad).is_err());
    }
    let loose = |id: &str| {
        fixture
            .root
            .join(".git/objects")
            .join(&id[..2])
            .join(&id[2..])
    };
    // Swapping two real local loose objects in this synthetic fixture must
    // never make the wrong contents count as the selected immutable commit.
    let selected = loose(&oid);
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{
            GetFileAttributesW, SetFileAttributesW, FILE_ATTRIBUTE_READONLY,
            INVALID_FILE_ATTRIBUTES,
        };
        let wide: Vec<_> = selected.as_os_str().encode_wide().chain([0]).collect();
        // SAFETY: this is a NUL-terminated path to the exact disposable
        // fixture object. No other attributes or files are changed.
        unsafe {
            let flags = GetFileAttributesW(wide.as_ptr());
            assert_ne!(flags, INVALID_FILE_ATTRIBUTES);
            if flags & FILE_ATTRIBUTE_READONLY != 0 {
                assert_ne!(
                    SetFileAttributesW(wide.as_ptr(), flags & !FILE_ATTRIBUTE_READONLY),
                    0
                );
            }
        }
    }
    fs::remove_file(&selected).unwrap();
    fs::copy(loose(&another), selected).unwrap();
    fixture.refusal("candidate", &oid, BranchCreateRefusal::ObjectUnverified);
}

#[test]
fn unborn_head_and_unverifiable_local_policy_never_get_a_token() {
    let fixture = Fixture::new("sha1");
    let oid = fixture.track(b"fixture original\n");
    fixture.git(&["symbolic-ref", "HEAD", "refs/heads/not-born/child"]);
    fixture.refusal(
        "not-born/child",
        &oid,
        BranchCreateRefusal::UnbornHeadConflict,
    );
    fixture.refusal("not-born", &oid, BranchCreateRefusal::UnbornHeadConflict);
    token(fixture.preview("independent", &oid));
    for name in [
        "HEAD",
        "head",
        "@{-1}",
        "tag~1",
        "--force",
        "bad//ref",
        "invalid/COM¹",
        "hidden/.git",
        "x.LOCK",
        "refs/heads/fake",
    ] {
        assert!(preview_branch_create(&fixture.root, name, &oid).is_err());
    }
    fixture.git(&["symbolic-ref", "HEAD", "refs/heads/main"]);
    fixture.write(
        ".git/hooks/reference-transaction",
        "#!/bin/sh\nprintf unexpected > unexpected-ran\n",
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(
            fixture.root.join(".git/hooks/reference-transaction"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
    }
    fixture.refusal("candidate", &oid, BranchCreateRefusal::HookPolicyUnverified);
    assert!(!fixture.root.join("unexpected-ran").exists());
    fs::remove_file(fixture.root.join(".git/hooks/reference-transaction")).unwrap();
    fixture.git(&["config", "core.hooksPath", "a configured path never opened"]);
    fixture.refusal("candidate", &oid, BranchCreateRefusal::HookPolicyUnverified);
    fixture.git(&["config", "--unset", "core.hooksPath"]);
    fixture.write("ignored-extra-include", "[must never be parsed\n");
    fixture.git(&["config", "include.path", "../ignored-extra-include"]);
    fixture.refusal(
        "candidate",
        &oid,
        BranchCreateRefusal::ProjectConfigUnverified,
    );
}

#[test]
fn checkpoint_binds_repo_head_and_ref_namespace_and_refuses_linked_worktree() {
    let fixture = Fixture::new("sha1");
    let oid = fixture.track(b"same plain data row\n");
    let head_checkpoint = token(fixture.preview("candidate", &oid));
    fixture.git(&["branch", "unrelated", &oid]);
    let names_checkpoint = token(fixture.preview("candidate", &oid));
    assert_ne!(head_checkpoint, names_checkpoint);
    fixture.git(&["symbolic-ref", "HEAD", "refs/heads/unrelated"]);
    assert_ne!(names_checkpoint, token(fixture.preview("candidate", &oid)));
    let other = Fixture::new("sha1");
    assert_eq!(other.track(b"same plain data row\n"), oid);
    assert_ne!(
        token(other.preview("candidate", &oid)),
        token(fixture.preview("candidate", &oid))
    );
    let linked = fixture.temp.path().join("linked");
    fixture.git(&[
        "worktree",
        "add",
        "--detach",
        "--quiet",
        linked.to_str().unwrap(),
        &oid,
    ]);
    assert_eq!(
        preview_branch_create(linked, "candidate", &oid)
            .unwrap()
            .review,
        BranchCreateReview::Refused(BranchCreateRefusal::ExternalWorktree)
    );
    fixture.refusal("candidate", &oid, BranchCreateRefusal::ExternalWorktree);
}
