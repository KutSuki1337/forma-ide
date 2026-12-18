//! Real read-only Git branch fixtures with no remote operations.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

use forma_tools::git::{BranchHead, GitRepo, Tracking, TrackingUnavailable};
use tempfile::{tempdir, TempDir};

struct Fixture {
    root: PathBuf,
    _dir: TempDir,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempdir().unwrap();
        let root = dir.path().join("branch fixture 例");
        fs::create_dir(&root).unwrap();
        let this = Self { root, _dir: dir };
        this.git(&["init", "--quiet", "--initial-branch=main"]);
        this.git(&["config", "user.name", "Synthetic Fixture"]);
        this.git(&["config", "user.email", "fixture@example.invalid"]);
        this.git(&["config", "commit.gpgSign", "false"]);
        this.git(&["config", "core.autocrlf", "false"]);
        this
    }

    fn git(&self, args: &[&str]) -> Vec<u8> {
        let out = Command::new("git")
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
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        out.stdout
    }

    fn head(&self) -> String {
        String::from_utf8(self.git(&["rev-parse", "HEAD"]))
            .unwrap()
            .trim()
            .to_owned()
    }

    fn tracked_baseline(&self) {
        fs::write(self.root.join("file.txt"), b"baseline\n").unwrap();
        self.git(&["add", "--", "file.txt"]);
        self.git(&["commit", "--quiet", "-m", "baseline"]);
    }

    fn open(&self) -> GitRepo {
        GitRepo::open(&self.root).unwrap()
    }
}

#[test]
fn real_unicode_local_branches_and_exact_local_upstreams_do_not_touch_checkout() {
    let fixture = Fixture::new();
    fixture.tracked_baseline();
    fixture.git(&["branch", "ветка/主"]);
    fixture.git(&["branch", "gone"]);
    fixture.git(&["branch", "idle"]);
    fixture.git(&["switch", "--quiet", "ветка/主"]);
    fixture.git(&[
        "commit",
        "--allow-empty",
        "--quiet",
        "-m",
        "local ahead one",
    ]);
    fixture.git(&[
        "commit",
        "--allow-empty",
        "--quiet",
        "-m",
        "local ahead two",
    ]);
    let feature = fixture.head();
    fixture.git(&["switch", "--quiet", "main"]);
    fixture.git(&[
        "commit",
        "--allow-empty",
        "--quiet",
        "-m",
        "upstream-only commit",
    ]);
    let upstream = fixture.head();
    fixture.git(&["update-ref", "refs/remotes/origin/主", &upstream]);
    // These are inert local ref metadata. No remote is requested or needed.
    fixture.git(&[
        "config",
        "remote.origin.url",
        "https://example.invalid/synthetic-not-contacted",
    ]);
    fixture.git(&[
        "config",
        "remote.origin.fetch",
        "+refs/heads/*:refs/remotes/origin/*",
    ]);
    fixture.git(&["config", "branch.ветка/主.remote", "origin"]);
    fixture.git(&["config", "branch.ветка/主.merge", "refs/heads/主"]);
    fixture.git(&["config", "branch.gone.remote", "origin"]);
    fixture.git(&["config", "branch.gone.merge", "refs/heads/removed"]);
    fixture.git(&["config", "branch.idle.remote", "."]);
    fixture.git(&["config", "branch.idle.merge", "refs/heads/main"]);
    fixture.git(&["pack-refs", "--all"]);
    fs::write(fixture.root.join("file.txt"), b"staged work\n").unwrap();
    fixture.git(&["add", "--", "file.txt"]);
    fs::write(fixture.root.join("file.txt"), b"different unstaged work\n").unwrap();
    let head_before = fs::read(fixture.root.join(".git/HEAD")).unwrap();
    let index = fixture.root.join(".git/index");
    let worktree = fixture.root.join("file.txt");
    let index_before = fs::read(&index).unwrap();
    let work_before = fs::read(&worktree).unwrap();
    let index_mtime = fs::metadata(&index).unwrap().modified().unwrap();
    let work_mtime = fs::metadata(&worktree).unwrap().modified().unwrap();
    let refs_before = fixture.git(&["show-ref"]);
    fixture.git(&["config", "core.fsmonitor", "./unexpected-inspection-helper"]);
    fixture.git(&["config", "core.hooksPath", ".git/hooks"]);
    let helper = fixture.root.join("unexpected-inspection-helper");
    let hook = fixture.root.join(".git/hooks/post-checkout");
    for path in [&helper, &hook] {
        fs::write(path, b"#!/bin/sh\nprintf unexpected > unexpected-ran\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        }
    }
    let listed = fixture.open().branches(8).unwrap();
    assert!(
        matches!(&listed.head, BranchHead::Attached {branch, oid} if branch.as_bytes()==b"refs/heads/main" && oid==&upstream)
    );
    assert_eq!(listed.branches.len(), 4);
    assert!(!listed.more);
    assert_eq!(listed.branches.iter().filter(|row| row.current).count(), 1);
    let row = listed
        .branches
        .iter()
        .find(|row| row.reference.display_branch() == "ветка/主")
        .unwrap();
    assert_eq!(row.oid, feature);
    let origin = row.upstream.as_ref().unwrap();
    assert_eq!(
        origin.reference.as_bytes(),
        "refs/remotes/origin/主".as_bytes()
    );
    assert_eq!(origin.local_oid.as_deref(), Some(upstream.as_str()));
    assert_eq!(
        origin.tracking,
        Tracking::Exact {
            ahead: 2,
            behind: 1
        }
    );
    let gone = listed
        .branches
        .iter()
        .find(|row| row.reference.display_branch() == "gone")
        .unwrap()
        .upstream
        .as_ref()
        .unwrap();
    assert_eq!(gone.reference.as_bytes(), b"refs/remotes/origin/removed");
    assert_eq!(
        gone.tracking,
        Tracking::Unavailable(TrackingUnavailable::MissingLocalRef)
    );
    let idle = listed
        .branches
        .iter()
        .find(|row| row.reference.display_branch() == "idle")
        .unwrap()
        .upstream
        .as_ref()
        .unwrap();
    assert_eq!(idle.reference.as_bytes(), b"refs/heads/main");
    assert_eq!(
        idle.tracking,
        Tracking::Exact {
            ahead: 0,
            behind: 1
        }
    );
    assert_eq!(
        fs::read(fixture.root.join(".git/HEAD")).unwrap(),
        head_before
    );
    assert_eq!(fs::read(&index).unwrap(), index_before);
    assert_eq!(fs::read(&worktree).unwrap(), work_before);
    assert_eq!(
        fs::metadata(index).unwrap().modified().unwrap(),
        index_mtime
    );
    assert_eq!(
        fs::metadata(worktree).unwrap().modified().unwrap(),
        work_mtime
    );
    assert_eq!(fixture.git(&["show-ref"]), refs_before);
    assert!(!fixture.root.join("unexpected-ran").exists());
}

#[test]
fn real_unborn_detached_and_sorted_bounded_inventory_preserve_head() {
    let fixture = Fixture::new();
    let repo = fixture.open();
    let unborn = repo.branches(1).unwrap();
    assert!(
        matches!(unborn.head, BranchHead::Unborn{branch} if branch.as_bytes()==b"refs/heads/main")
    );
    assert!(unborn.branches.is_empty() && !unborn.more);
    assert!(!fixture.root.join(".git/index").exists());
    fixture.tracked_baseline();
    fixture.git(&["branch", "alpha"]);
    fixture.git(&["branch", "beta"]);
    fixture.git(&["branch", "omega"]);
    fixture.git(&["symbolic-ref", "refs/heads/alias", "refs/heads/main"]);
    let tight = repo.branches(2).unwrap();
    assert!(
        matches!(tight.head, BranchHead::Attached{branch,..} if branch.as_bytes()==b"refs/heads/main")
    );
    assert!(tight.more);
    assert_eq!(tight.branches.len(), 2);
    assert_eq!(tight.branches[0].reference.display_branch(), "alias");
    assert_eq!(
        tight.branches[0]
            .symbolic_target
            .as_ref()
            .unwrap()
            .as_bytes(),
        b"refs/heads/main"
    );
    assert_eq!(tight.branches[1].reference.display_branch(), "alpha");
    assert!(tight.branches.iter().all(|row| !row.current));
    assert!(repo.branches(0).is_err());
    assert!(repo.branches(201).is_err());
    fixture.git(&["switch", "--quiet", "--detach", "HEAD"]);
    let before = fs::read(fixture.root.join(".git/HEAD")).unwrap();
    let detached = repo.branches(20).unwrap();
    assert!(matches!(detached.head, BranchHead::Detached{oid} if oid==fixture.head()));
    assert_eq!(detached.branches.len(), 5);
    assert!(detached.branches.iter().all(|row| !row.current));
    assert!(!detached.more);
    assert_eq!(fs::read(fixture.root.join(".git/HEAD")).unwrap(), before);
}

#[test]
fn partial_shallow_and_alternate_graphs_never_report_guessed_counts() {
    let fixture = Fixture::new();
    fixture.tracked_baseline();
    fixture.git(&["branch", "baseline"]);
    fixture.git(&["config", "branch.main.remote", "."]);
    fixture.git(&["config", "branch.main.merge", "refs/heads/baseline"]);
    let repo = fixture.open();
    let count = || {
        repo.branches(8)
            .unwrap()
            .branches
            .into_iter()
            .find(|row| row.current)
            .unwrap()
            .upstream
            .unwrap()
    };
    assert_eq!(
        count().tracking,
        Tracking::Exact {
            ahead: 0,
            behind: 0
        }
    );
    let shallow = fixture.root.join(".git/shallow");
    fs::write(&shallow, format!("{}\n", fixture.head())).unwrap();
    assert_eq!(
        count().tracking,
        Tracking::Unavailable(TrackingUnavailable::UnverifiableHistory)
    );
    fs::remove_file(shallow).unwrap();
    let alt = fixture.root.join(".git/objects/info/alternates");
    fs::write(&alt, b"").unwrap();
    assert_eq!(
        count().tracking,
        Tracking::Unavailable(TrackingUnavailable::UnverifiableHistory)
    );
    fs::remove_file(alt).unwrap();
    fixture.git(&["config", "core.repositoryformatversion", "1"]);
    fixture.git(&["config", "extensions.partialClone", "fixture"]);
    fixture.git(&[
        "config",
        "remote.fixture.url",
        "https://example.invalid/synthetic-not-contacted",
    ]);
    fixture.git(&["config", "remote.fixture.promisor", "true"]);
    // Ref metadata remains available even when its promised object is absent.
    // Do not call Git update-ref here: the fixture intentionally has no object.
    let missing = fixture.root.join(".git/refs/heads/baseline");
    fs::write(&missing, format!("{}\n", "1a2b".repeat(10))).unwrap();
    let withheld = count();
    assert_eq!(withheld.reference.as_bytes(), b"refs/heads/baseline");
    assert_eq!(withheld.local_oid, None);
    assert_eq!(
        withheld.tracking,
        Tracking::Unavailable(TrackingUnavailable::UnverifiableHistory)
    );
}

#[test]
fn noncommit_tracking_ref_does_not_get_a_guessed_ahead_behind_count() {
    let fixture = Fixture::new();
    fixture.tracked_baseline();
    let blob = String::from_utf8(fixture.git(&["rev-parse", "HEAD:file.txt"])).unwrap();
    let blob = blob.trim();
    fixture.git(&["update-ref", "refs/remotes/origin/noncommit", blob]);
    fixture.git(&[
        "config",
        "remote.origin.fetch",
        "+refs/heads/*:refs/remotes/origin/*",
    ]);
    fixture.git(&["config", "branch.main.remote", "origin"]);
    fixture.git(&["config", "branch.main.merge", "refs/heads/noncommit"]);
    let listed = fixture.open().branches(2).unwrap();
    let upstream = listed.branches[0].upstream.as_ref().unwrap();
    assert_eq!(upstream.local_oid.as_deref(), Some(blob));
    assert_eq!(
        upstream.tracking,
        Tracking::Unavailable(TrackingUnavailable::UnverifiableHistory)
    );
}
