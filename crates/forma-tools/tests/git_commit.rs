//! Real temporary repositories and real local Git commits. Never runs against
//! the project repo, writes credentials, or contacts a remote.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use forma_tools::git::{GitRepo, HunkSide};
use tempfile::{tempdir, TempDir};

const ISOLATED: &str = "FORMA_TEST_COMMIT_EMPTY_HOME";

/// Repository hook detection deliberately sees actual global settings.
/// Isolate fixture HOME without mutating test process environment.
fn fixture_home(test: &str) -> bool {
    if std::env::var_os(ISOLATED).is_some_and(|s| s == "synthetic-empty-home") {
        return true;
    }
    let empty = tempdir().unwrap();
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .env_clear()
        .envs(
            [
                "PATH",
                "SystemRoot",
                "TMP",
                "TEMP",
                "TMPDIR",
                "RUSTUP_HOME",
                "CARGO_HOME",
                "RUSTUP_TOOLCHAIN",
            ]
            .into_iter()
            .filter_map(|name| std::env::var_os(name).map(|value| (name, value))),
        )
        .env(ISOLATED, "synthetic-empty-home")
        .env("HOME", empty.path())
        .env("USERPROFILE", empty.path())
        .env("XDG_CONFIG_HOME", empty.path())
        .args(["--exact", test, "--nocapture"]);
    let done = command.output().unwrap();
    assert!(
        done.status.success(),
        "{}",
        String::from_utf8_lossy(&done.stdout)
    );
    false
}

struct Fixture {
    _dir: TempDir,
    root: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        let dir = tempdir().unwrap();
        let root = dir.path().join("local commit fixture");
        fs::create_dir(&root).unwrap();
        let fixture = Self { _dir: dir, root };
        fixture.git(&["init", "--quiet", "--initial-branch=main"]);
        fixture.git(&["config", "user.name", "Synthetic Fixture"]);
        fixture.git(&["config", "user.email", "fixture@example.invalid"]);
        fixture.git(&["config", "commit.gpgSign", "false"]);
        fixture.git(&["config", "core.autocrlf", "false"]);
        fixture
    }
    fn output(&self, args: &[&str]) -> Output {
        Command::new("git")
            .current_dir(&self.root)
            .env_clear()
            .envs(
                [
                    "PATH",
                    "SystemRoot",
                    "TMP",
                    "TEMP",
                    "TMPDIR",
                    "HOME",
                    "USERPROFILE",
                    "XDG_CONFIG_HOME",
                ]
                .into_iter()
                .filter_map(|name| std::env::var_os(name).map(|v| (name, v))),
            )
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env(
                "GIT_CONFIG_GLOBAL",
                if cfg!(windows) { "NUL" } else { "/dev/null" },
            )
            .args(args)
            .output()
            .unwrap()
    }
    fn git(&self, args: &[&str]) -> Vec<u8> {
        let out = self.output(args);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        out.stdout
    }
    fn write(&self, file: &str, bytes: &[u8]) {
        fs::write(self.root.join(file), bytes).unwrap();
    }
    fn baseline(&self) {
        self.write("partial.txt", b"line 1 base\nline 2 base\n");
        self.write("untouched.txt", b"baseline sibling\n");
        self.git(&["add", "."]);
        self.git(&["commit", "--quiet", "-m", "fixture baseline"]);
    }
    fn staged(&self) {
        self.write("partial.txt", b"line 1 staged\nline 2 base\n");
        self.git(&["add", "--", "partial.txt"]);
    }
    fn open(&self) -> GitRepo {
        GitRepo::open(&self.root).unwrap()
    }
    fn git_file(&self, path: &str) -> PathBuf {
        self.root.join(".git").join(path)
    }
}

#[test]
fn preview_then_commit_records_only_the_exact_partially_staged_tree() {
    if !fixture_home("preview_then_commit_records_only_the_exact_partially_staged_tree") {
        return;
    }
    let f = Fixture::new();
    f.baseline();
    f.staged();
    f.write("partial.txt", b"line 1 staged\nline 2 working\n");
    f.write("untouched.txt", b"sibling working edit\n");
    let git = f.open();
    let before = fs::read(f.git_file("index")).unwrap();
    let old = f.git(&["rev-parse", "HEAD"]);
    let plan = git.preview_commit().unwrap();
    let again = git.preview_commit().unwrap();
    assert_eq!(plan.confirmation, again.confirmation);
    assert_eq!(plan.changed_paths.len(), 1);
    assert_eq!(plan.changed_paths[0].as_bytes(), b"partial.txt");
    assert_eq!(fs::read(f.git_file("index")).unwrap(), before);
    assert_eq!(f.git(&["rev-parse", "HEAD"]), old);
    assert!(
        !f.output(&["cat-file", "-e", &plan.tree]).status.success(),
        "preview tree leaked from the temporary object directory"
    );

    let committed = git
        .commit_confirmed(
            &plan.confirmation,
            "synthetic partial commit\n\nExplicit body",
        )
        .unwrap();
    assert_eq!(committed.tree, plan.tree);
    assert_eq!(
        f.git(&["rev-parse", "HEAD"]),
        format!("{}\n", committed.oid).as_bytes()
    );
    assert_eq!(
        f.git(&["show", "HEAD:partial.txt"]),
        b"line 1 staged\nline 2 base\n"
    );
    assert_eq!(
        f.git(&["show", "HEAD:untouched.txt"]),
        b"baseline sibling\n"
    );
    assert_eq!(
        fs::read(f.root.join("partial.txt")).unwrap(),
        b"line 1 staged\nline 2 working\n"
    );
    assert_eq!(
        fs::read(f.root.join("untouched.txt")).unwrap(),
        b"sibling working edit\n"
    );
    assert_eq!(fs::read(f.git_file("index")).unwrap(), before);
    assert!(!f.git_file("index.lock").exists());
    assert!(git
        .commit_confirmed(&plan.confirmation, "do not repeat")
        .is_err());
    assert_eq!(
        f.git(&["log", "-1", "--format=%s"]),
        b"synthetic partial commit\n"
    );
}

#[test]
fn changed_index_existing_lock_and_mismatched_message_never_commit() {
    if !fixture_home("changed_index_existing_lock_and_mismatched_message_never_commit") {
        return;
    }
    let f = Fixture::new();
    f.baseline();
    f.staged();
    let git = f.open();
    let preview = git.preview_commit().unwrap();
    let old = f.git(&["rev-parse", "HEAD"]);
    for bad in ["", "\nbody without subject", "a\0b", "a\x1bb", "a line\r\n"] {
        assert!(git.commit_confirmed(&preview.confirmation, bad).is_err());
    }
    assert!(git
        .commit_confirmed(
            &preview.confirmation,
            "PASSWORD=synthetic-not-an-actual-secret"
        )
        .is_err());
    assert_eq!(old, f.git(&["rev-parse", "HEAD"]));
    // Metadata-only change can keep the staged tree OID unchanged. It must
    // still invalidate the exact captured index confirmation.
    f.git(&["update-index", "--assume-unchanged", "partial.txt"]);
    let changed = git.preview_commit().unwrap();
    assert_eq!(preview.tree, changed.tree);
    assert_ne!(preview.confirmation, changed.confirmation);
    assert!(git
        .commit_confirmed(&preview.confirmation, "stale plan")
        .is_err());
    assert_eq!(old, f.git(&["rev-parse", "HEAD"]));
    let blocked = f.git_file("index.lock");
    fs::write(&blocked, b"existing fixture lock").unwrap();
    assert_eq!(
        git.commit_confirmed(&changed.confirmation, "must not steal lock")
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::WouldBlock
    );
    assert_eq!(fs::read(blocked).unwrap(), b"existing fixture lock");
    assert_eq!(old, f.git(&["rev-parse", "HEAD"]));
}

#[test]
fn synthetic_credential_and_opaque_blob_refuse_preview_and_leave_head() {
    if !fixture_home("synthetic_credential_and_opaque_blob_refuse_preview_and_leave_head") {
        return;
    }
    let f = Fixture::new();
    f.baseline();
    let before = f.git(&["rev-parse", "HEAD"]);
    let sample = format!("fixture test key: {}{}", "sk-", "X0y9".repeat(12));
    f.write("synthetic.txt", sample.as_bytes());
    f.git(&["add", "synthetic.txt"]);
    let git = f.open();
    let error = git.preview_commit().unwrap_err().to_string();
    assert!(error.contains("resembles a private credential") && !error.contains(&sample));
    assert_eq!(f.git(&["rev-parse", "HEAD"]), before);
    f.git(&["rm", "--cached", "--", "synthetic.txt"]);
    f.write("opaque.bin", b"\x00\xff\xf0");
    f.git(&["add", "--", "opaque.bin"]);
    assert!(git
        .preview_commit()
        .unwrap_err()
        .to_string()
        .contains("opaque staged content"));
    assert_eq!(f.git(&["rev-parse", "HEAD"]), before);
}

#[test]
fn effective_hooks_are_refused_instead_of_skipped() {
    if !fixture_home("effective_hooks_are_refused_instead_of_skipped") {
        return;
    }
    let f = Fixture::new();
    f.baseline();
    f.staged();
    let git = f.open();
    let preview = git.preview_commit().unwrap();
    let before = f.git(&["rev-parse", "HEAD"]);
    let hook = f.git_file("hooks/pre-commit");
    fs::write(&hook, b"#!/bin/sh\nprintf 'must not run' > hook-ran\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o700)).unwrap();
    }
    assert!(git
        .preview_commit()
        .unwrap_err()
        .to_string()
        .contains("hook"));
    assert!(git
        .commit_confirmed(&preview.confirmation, "blocked by new hook")
        .is_err());
    assert!(!f.root.join("hook-ran").exists());
    fs::remove_file(hook).unwrap();
    f.git(&["config", "core.hooksPath", "explicit-hook-directory"]);
    assert!(git
        .preview_commit()
        .unwrap_err()
        .to_string()
        .contains("hook"));
    assert_eq!(f.git(&["rev-parse", "HEAD"]), before);
}

#[test]
fn confirmed_unborn_branch_creates_first_commit_without_implicit_add() {
    if !fixture_home("confirmed_unborn_branch_creates_first_commit_without_implicit_add") {
        return;
    }
    let f = Fixture::new();
    f.write("first.txt", b"initial tracked\n");
    f.write("only-working.txt", b"must stay untracked\n");
    f.git(&["add", "--", "first.txt"]);
    let git = f.open();
    let plan = git.preview_commit().unwrap();
    assert!(plan.head.is_none());
    assert_eq!(plan.branch, "refs/heads/main");
    git.commit_confirmed(&plan.confirmation, "explicit first commit")
        .unwrap();
    assert_eq!(f.git(&["ls-tree", "--name-only", "HEAD"]), b"first.txt\n");
    assert_eq!(f.git(&["show", "HEAD:first.txt"]), b"initial tracked\n");
    assert!(Path::new(&f.root.join("only-working.txt")).is_file());
}

#[test]
fn different_repository_or_branch_cannot_reuse_same_tree_confirmation() {
    if !fixture_home("different_repository_or_branch_cannot_reuse_same_tree_confirmation") {
        return;
    }
    let a = Fixture::new();
    let b = Fixture::new();
    a.write("draft.txt", b"same synthetic tree\n");
    b.write("draft.txt", b"same synthetic tree\n");
    a.git(&["add", "draft.txt"]);
    b.git(&["add", "draft.txt"]);
    let old = a.open().preview_commit().unwrap();
    let other = b.open().preview_commit().unwrap();
    assert_eq!(old.tree, other.tree);
    assert_ne!(old.confirmation, other.confirmation);
    assert!(b
        .open()
        .commit_confirmed(&old.confirmation, "wrong repo")
        .is_err());
    a.git(&["symbolic-ref", "HEAD", "refs/heads/another"]);
    assert!(a
        .open()
        .commit_confirmed(&old.confirmation, "wrong branch")
        .is_err());
    assert!(!a
        .output(&["rev-parse", "--verify", "HEAD"])
        .status
        .success());
    assert!(!b
        .output(&["rev-parse", "--verify", "HEAD"])
        .status
        .success());
}

#[test]
fn explicit_global_hook_setting_cannot_be_bypassed() {
    if !fixture_home("explicit_global_hook_setting_cannot_be_bypassed") {
        return;
    }
    let f = Fixture::new();
    f.baseline();
    f.staged();
    let git = f.open();
    let confirmed = git.preview_commit().unwrap();
    let before = f.git(&["rev-parse", "HEAD"]);
    // Only the isolated fixture HOME is changed, never actual user config.
    let config = PathBuf::from(std::env::var_os("HOME").unwrap()).join(".gitconfig");
    fs::write(
        config,
        b"[core]\n\thooksPath = synthetic-fixture-global-hooks\n",
    )
    .unwrap();
    assert!(git
        .preview_commit()
        .unwrap_err()
        .to_string()
        .contains("hook"));
    assert!(git
        .commit_confirmed(&confirmed.confirmation, "blocked global hook")
        .is_err());
    assert_eq!(f.git(&["rev-parse", "HEAD"]), before);
}

#[test]
fn inert_hook_setting_refuses_every_scoped_write_without_changing_repo_state() {
    if !fixture_home("inert_hook_setting_refuses_every_scoped_write_without_changing_repo_state") {
        return;
    }
    let f = Fixture::new();
    f.baseline();
    f.staged();
    f.write("partial.txt", b"line 1 staged\nline 2 working\n");
    let git = f.open();
    let commit = git.preview_commit().unwrap();
    let stage = git.preview_hunks(HunkSide::Stage, "partial.txt").unwrap();
    let unstage = git.preview_hunks(HunkSide::Unstage, "partial.txt").unwrap();
    let before_index = fs::read(f.git_file("index")).unwrap();
    let before_mtime = fs::metadata(f.git_file("index"))
        .unwrap()
        .modified()
        .unwrap();
    let before_head = fs::read(f.git_file("HEAD")).unwrap();
    let before_ref = fs::read(f.git_file("refs/heads/main")).unwrap();
    let before_file = fs::read(f.root.join("partial.txt")).unwrap();

    // Neither an event nor a command is registered: pure inert metadata.
    let key = "hook.FixturePolicyOnly.enabled";
    f.git(&["config", key, "false"]);
    let list = [
        forma_tools::git::cli(&[
            "stage".into(),
            f.root.as_os_str().to_owned(),
            "--".into(),
            "partial.txt".into(),
        ])
        .unwrap_err(),
        git.stage("partial.txt").unwrap_err(),
        git.unstage("partial.txt").unwrap_err(),
        git.apply_hunk(
            HunkSide::Stage,
            "partial.txt",
            1,
            &stage.hunks[0].confirmation,
        )
        .unwrap_err(),
        git.apply_hunk(
            HunkSide::Unstage,
            "partial.txt",
            1,
            &unstage.hunks[0].confirmation,
        )
        .unwrap_err(),
        git.preview_commit().unwrap_err(),
        git.commit_confirmed(&commit.confirmation, "must remain a preview")
            .unwrap_err(),
    ];
    for err in list {
        assert_eq!(
            err.to_string(),
            "a Git hook is configured; use regular Git to honor project checks"
        );
    }
    assert!(git.status().is_ok(), "read-only status was not disabled");
    assert_eq!(fs::read(f.git_file("index")).unwrap(), before_index);
    assert_eq!(
        fs::metadata(f.git_file("index"))
            .unwrap()
            .modified()
            .unwrap(),
        before_mtime
    );
    assert_eq!(fs::read(f.git_file("HEAD")).unwrap(), before_head);
    assert_eq!(fs::read(f.git_file("refs/heads/main")).unwrap(), before_ref);
    assert_eq!(fs::read(f.root.join("partial.txt")).unwrap(), before_file);
    assert!(!f.git_file("index.lock").exists());
    assert!(!f.output(&["cat-file", "-e", &commit.tree]).status.success());
}

#[test]
fn inert_global_hook_key_and_unexpanded_config_include_fail_closed() {
    if !fixture_home("inert_global_hook_key_and_unexpanded_config_include_fail_closed") {
        return;
    }
    let f = Fixture::new();
    f.baseline();
    f.staged();
    let git = f.open();
    let index = fs::read(f.git_file("index")).unwrap();
    let global = PathBuf::from(std::env::var_os("HOME").unwrap()).join(".gitconfig");
    // Pure inert metadata in the fixture HOME, not in the real user's config.
    fs::write(
        &global,
        b"[hook \"FixtureScopeOnly\"]\n    enabled = false\n",
    )
    .unwrap();
    assert_eq!(
        git.unstage("partial.txt").unwrap_err().to_string(),
        "a Git hook is configured; use regular Git to honor project checks"
    );
    fs::remove_file(global).unwrap();
    // Existing inert fixture data distinguishes refusing the include from
    // opening it and reporting the disabled key it points to.
    f.write(
        ".git/fixture-included-policy",
        b"[hook \"FixtureIncludeOnly\"]\n    enabled = false\n",
    );
    f.git(&["config", "include.path", "fixture-included-policy"]);
    assert_eq!(
        git.stage("partial.txt").unwrap_err().to_string(),
        "Git hook policy could not be verified; use regular Git to honor project checks"
    );
    assert_eq!(fs::read(f.git_file("index")).unwrap(), index);
    assert!(!f.git_file("index.lock").exists());
}

#[test]
fn split_index_is_refused_without_freshening_real_git_metadata() {
    if !fixture_home("split_index_is_refused_without_freshening_real_git_metadata") {
        return;
    }
    let f = Fixture::new();
    f.baseline();
    f.staged();
    let git = f.open();
    let plan = git.preview_commit().unwrap();
    let head = f.git(&["rev-parse", "HEAD"]);
    f.git(&["update-index", "--split-index"]);
    let unchanged = fs::read(f.git_file("index")).unwrap();
    let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000);
    let shared: Vec<_> = fs::read_dir(f.git_file(""))
        .unwrap()
        .filter_map(|entry| {
            let entry = entry.unwrap();
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with("sharedindex."))
                .then_some(entry.path())
        })
        .map(|path| {
            fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_times(fs::FileTimes::new().set_modified(old))
                .unwrap();
            let bytes = fs::read(&path).unwrap();
            let mtime = fs::metadata(&path).unwrap().modified().unwrap();
            (path, bytes, mtime)
        })
        .collect();
    assert!(
        !shared.is_empty(),
        "Git must have installed a real split-index companion"
    );
    assert!(git
        .preview_commit()
        .unwrap_err()
        .to_string()
        .contains("split-index"));
    assert!(git
        .commit_confirmed(&plan.confirmation, "must not touch split index")
        .unwrap_err()
        .to_string()
        .contains("split-index"));
    assert_eq!(f.git(&["rev-parse", "HEAD"]), head);
    assert_eq!(fs::read(f.git_file("index")).unwrap(), unchanged);
    assert!(!f.git_file("index.lock").exists());
    for (path, bytes, mtime) in shared {
        assert_eq!(fs::read(&path).unwrap(), bytes);
        assert_eq!(fs::metadata(path).unwrap().modified().unwrap(), mtime);
    }
}

#[test]
fn local_diff_configuration_does_not_hide_unreviewable_gitlinks() {
    if !fixture_home("local_diff_configuration_does_not_hide_unreviewable_gitlinks") {
        return;
    }
    let f = Fixture::new();
    f.baseline();
    f.staged();
    let head = String::from_utf8(f.git(&["rev-parse", "HEAD"])).unwrap();
    f.git(&["config", "diff.ignoreSubmodules", "all"]);
    f.git(&[
        "update-index",
        "--add",
        "--cacheinfo",
        &format!("160000,{},vendor", head.trim()),
    ]);
    assert!(f
        .open()
        .preview_commit()
        .unwrap_err()
        .to_string()
        .contains("only regular-file changes"));
    assert_eq!(f.git(&["rev-parse", "HEAD"]), head.as_bytes());
}
