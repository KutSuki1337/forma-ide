//! Real synthetic Git fixtures. The product never calls checkout or switch.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

use forma_tools::git::{
    preview_switch, BranchHead, SwitchIndex, SwitchPreview, SwitchReason, SwitchStatus,
    SwitchTarget,
};
use tempfile::{tempdir, TempDir};

struct Fixture {
    root: PathBuf,
    dir: TempDir,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempdir().unwrap();
        let root = dir.path().join("switch preview local 例");
        fs::create_dir(&root).unwrap();
        let this = Self { root, dir };
        this.git(&["init", "--quiet", "--template=", "--initial-branch=main"]);
        this.git(&["config", "user.name", "Synthetic Preview Fixture"]);
        this.git(&["config", "user.email", "switch-fixture@example.invalid"]);
        this.git(&["config", "commit.gpgSign", "false"]);
        this.git(&["config", "core.autocrlf", "false"]);
        this
    }

    fn git_raw(&self, args: &[&str]) -> std::process::Output {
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
            .args(args)
            .output()
            .unwrap()
    }

    fn git(&self, args: &[&str]) -> Vec<u8> {
        let result = self.git_raw(args);
        assert!(
            result.status.success(),
            "fixture git {} ({:?})",
            args[0],
            result.status.code()
        );
        result.stdout
    }

    fn write(&self, file: &str, data: impl AsRef<[u8]>) {
        let path = self.root.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, data).unwrap();
    }

    fn oid(&self, revision: &str) -> String {
        String::from_utf8(self.git(&["rev-parse", revision]))
            .unwrap()
            .trim_end()
            .to_owned()
    }

    fn commit(&self, subject: &str) -> String {
        self.git(&["add", "--all"]);
        self.git(&["commit", "--quiet", "-m", subject]);
        self.oid("HEAD")
    }

    fn prepare(&self, branch: &str) -> (String, String) {
        self.write("dir/frozen.txt", "synthetic private baseline line\n");
        self.write(".gitignore", "cache/\n");
        let main = self.commit("main baseline");
        self.git(&["switch", "--quiet", "-c", branch]);
        self.write("dir/frozen.txt", "different committed target file\n");
        self.write("target-only.txt", "new committed target path\n");
        let other = self.commit("destination synthetic snapshot");
        self.git(&["switch", "--quiet", "main"]);
        (main, other)
    }

    fn preview(&self, branch: &str) -> SwitchPreview {
        preview_switch(&self.root, branch).unwrap()
    }
}

#[test]
fn exact_packed_unicode_target_and_clean_detached_or_unborn_leave_checkout_untouched() {
    let fixture = Fixture::new();
    let branch = "ветка/主";
    let (main, target) = fixture.prepare(branch);
    fixture.git(&["pack-refs", "--all"]);
    let paths = [
        "dir/frozen.txt",
        ".git/HEAD",
        ".git/index",
        ".git/packed-refs",
        ".git/config",
    ];
    let before: Vec<_> = paths
        .iter()
        .map(|name| {
            let path = fixture.root.join(name);
            (
                fs::read(&path).unwrap(),
                fs::metadata(path).unwrap().modified().unwrap(),
            )
        })
        .collect();
    let observed = fixture.preview(branch);
    assert_eq!(observed.status, SwitchStatus::ObservedClean, "{observed:?}");
    assert!(
        matches!(observed.head, Some(BranchHead::Attached {branch, oid}) if branch.display_branch()=="main" && oid==main)
    );
    assert_eq!(observed.target, SwitchTarget::LocalCommit(target.clone()));
    assert_eq!(observed.index, SwitchIndex::Clean);
    assert_eq!(observed.worktree.tracked_changes, Some(0));
    assert_eq!(observed.worktree.extra_roots, Some(0));
    for (name, (data, modified)) in paths.into_iter().zip(before) {
        let path = fixture.root.join(name);
        assert_eq!(fs::read(&path).unwrap(), data);
        assert_eq!(fs::metadata(path).unwrap().modified().unwrap(), modified);
    }
    assert!(!fixture.root.join("target-only.txt").exists());
    assert!(!fixture.root.join(".git/index.lock").exists());

    fixture.git(&["switch", "--quiet", "--detach", &main]);
    let detached = fixture.preview(branch);
    assert_eq!(detached.status, SwitchStatus::ObservedClean, "{detached:?}");
    assert_eq!(
        detached.head,
        Some(BranchHead::Detached { oid: main.clone() })
    );
    assert_eq!(detached.target, SwitchTarget::LocalCommit(target.clone()));

    fixture.git(&["symbolic-ref", "HEAD", "refs/heads/unborn"]);
    fs::remove_file(fixture.root.join(".git/index")).unwrap();
    fs::remove_file(fixture.root.join(".gitignore")).unwrap();
    fs::remove_dir_all(fixture.root.join("dir")).unwrap();
    let unborn = fixture.preview(branch);
    assert_eq!(unborn.status, SwitchStatus::ObservedClean, "{unborn:?}");
    assert!(
        matches!(unborn.head, Some(BranchHead::Unborn {branch}) if branch.display_branch()=="unborn")
    );
    assert_eq!(unborn.target, SwitchTarget::LocalCommit(target));
    assert!(!fixture.root.join(".git/index").exists());
}

#[test]
fn detects_cached_edit_stage_vs_worktree_and_ignored_untracked_roots_without_names() {
    let fixture = Fixture::new();
    fixture.prepare("local-target");
    fixture.write("dir/frozen.txt", "synthetic staged change\n");
    fixture.git(&["add", "--", "dir/frozen.txt"]);
    let path = fixture.root.join("dir/frozen.txt");
    let mtime = fs::metadata(&path).unwrap().modified().unwrap();
    let staged_size = fs::metadata(&path).unwrap().len();
    fixture.write("dir/frozen.txt", "synthetic hidden change\n");
    assert_eq!(fs::metadata(&path).unwrap().len(), staged_size);
    fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(mtime))
        .unwrap();
    fixture.write(
        "cache/do-not-read-synthetic.txt",
        "unshared ignored content\n",
    );
    fixture.write("private-extra-name.txt", "unshared untracked content\n");
    let before = fs::read(fixture.root.join(".git/index")).unwrap();
    let observed = fixture.preview("local-target");
    assert_eq!(observed.status, SwitchStatus::Blocked, "{observed:?}");
    assert_eq!(observed.index, SwitchIndex::Staged { paths: 1 });
    assert_eq!(observed.worktree.tracked_changes, Some(1));
    assert_eq!(observed.worktree.extra_roots, Some(2));
    assert!(observed.reasons.contains(&SwitchReason::ExtraEntries));
    assert!(observed.reasons.contains(&SwitchReason::TrackedChanges));
    assert!(observed.reasons.contains(&SwitchReason::StagedChanges));
    let content = format!("{observed:?}");
    assert!(!content.contains("private-extra-name"));
    assert!(!content.contains("unshared ignored content"));
    assert!(!content.contains("hidden change"));
    assert_eq!(fs::read(fixture.root.join(".git/index")).unwrap(), before);
    assert_eq!(fs::metadata(path).unwrap().modified().unwrap(), mtime);
}

#[test]
fn real_conflict_and_active_operation_are_separate_from_untracked_evidence() {
    let fixture = Fixture::new();
    let (_, target) = fixture.prepare("destination");
    fixture.write("dir/frozen.txt", "conflict with destination\n");
    let tip = fixture.commit("conflicting local commit");
    let result = fixture.git_raw(&["merge", "--no-edit", "destination"]);
    assert_eq!(result.status.code(), Some(1));
    fixture.write("extra.txt", "extra evidence\n");
    let before = fs::read(fixture.root.join(".git/index")).unwrap();
    let observed = fixture.preview("destination");
    assert_eq!(observed.status, SwitchStatus::NotVerified, "{observed:?}");
    assert!(matches!(observed.head,Some(BranchHead::Attached {oid,..}) if oid==tip));
    assert_eq!(observed.target, SwitchTarget::LocalCommit(target));
    assert_eq!(observed.index, SwitchIndex::Conflicted { paths: 1 });
    assert_eq!(observed.worktree.tracked_changes, None);
    assert_eq!(observed.worktree.extra_roots, Some(1));
    assert!(observed.reasons.contains(&SwitchReason::UnmergedIndex));
    assert!(observed
        .reasons
        .contains(&SwitchReason::OperationInProgress));
    assert_eq!(fs::read(fixture.root.join(".git/index")).unwrap(), before);
    assert!(fixture.root.join(".git/MERGE_HEAD").exists());
}

#[test]
fn hostile_local_hooks_monitor_filters_and_includes_are_never_loaded() {
    let fixture = Fixture::new();
    let (_, target) = fixture.prepare("destination");
    fixture.write(".gitattributes", "*.txt filter=preview diff=preview\n");
    fixture.write(
        ".git/hooks/post-checkout",
        "#!/bin/sh\nprintf unexpected > unexpected-ran\n",
    );
    fixture.write(
        ".git/hooks/post-index-change",
        "#!/bin/sh\nprintf unexpected > unexpected-ran\n",
    );
    fixture.write("configuration-include", "[must never be parsed\n");
    #[cfg(unix)]
    for name in [".git/hooks/post-checkout", ".git/hooks/post-index-change"] {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(fixture.root.join(name), fs::Permissions::from_mode(0o755)).unwrap();
    }
    for key in [
        "core.fsmonitor",
        "filter.preview.clean",
        "filter.preview.smudge",
        "diff.preview.textconv",
    ] {
        fixture.git(&["config", key, "./.git/hooks/post-checkout"]);
    }
    fixture.git(&["config", "include.path", "../configuration-include"]);
    let observed = fixture.preview("destination");
    assert_eq!(observed.status, SwitchStatus::NotVerified, "{observed:?}");
    assert_eq!(observed.target, SwitchTarget::LocalCommit(target));
    for reason in [
        SwitchReason::ProjectHooks,
        SwitchReason::ExternalMonitor,
        SwitchReason::ContentRules,
        SwitchReason::ConfigIncludes,
    ] {
        assert!(observed.reasons.contains(&reason), "{observed:?}");
    }
    assert_eq!(observed.worktree.tracked_changes, None);
    assert!(!fixture.root.join("unexpected-ran").exists());
}

#[test]
fn branch_names_are_exact_and_never_resolve_remote_tag_or_symbolic_targets() {
    let fixture = Fixture::new();
    let (_, target) = fixture.prepare("local");
    fixture.git(&["update-ref", "refs/remotes/synthetic/remote-only", &target]);
    fixture.git(&["tag", "tag-only", &target]);
    fixture.git(&["symbolic-ref", "refs/heads/alias", "refs/heads/local"]);
    for branch in ["tag-only", "remote-only", "synthetic/remote-only"] {
        let output = fixture.preview(branch);
        assert_eq!(output.status, SwitchStatus::Blocked, "{output:?}");
        assert_eq!(output.target, SwitchTarget::Missing);
        assert!(output.reasons.contains(&SwitchReason::TargetMissing));
    }
    let symbolic = fixture.preview("alias");
    assert_eq!(symbolic.status, SwitchStatus::NotVerified);
    assert_eq!(symbolic.target, SwitchTarget::NotVerified);
    assert!(symbolic.reasons.contains(&SwitchReason::RefUnverified));
    let wrong_case = fixture.preview("LOCAL");
    assert_eq!(wrong_case.status, SwitchStatus::NotVerified);
    assert!(wrong_case.reasons.contains(&SwitchReason::RefUnverified));
    for branch in [
        "HEAD",
        "@{-1}",
        "local~1",
        "refs/heads/local",
        "--force",
        "local..main",
    ] {
        assert!(preview_switch(&fixture.root, branch).is_err());
    }
}

#[test]
fn submodule_destination_assume_unchanged_split_index_and_linked_worktree_are_not_verified() {
    let fixture = Fixture::new();
    let (main, target) = fixture.prepare("destination");
    fixture.git(&["switch", "--quiet", "-c", "submodule-destination"]);
    fixture.git(&[
        "update-index",
        "--add",
        "--cacheinfo",
        "160000",
        &main,
        "embedded",
    ]);
    fixture.git(&["commit", "--quiet", "-m", "real gitlink in destination"]);
    fixture.git(&["switch", "--quiet", "main"]);
    let submodule = fixture.preview("submodule-destination");
    assert_eq!(submodule.status, SwitchStatus::NotVerified, "{submodule:?}");
    assert!(submodule.reasons.contains(&SwitchReason::Submodule));
    fixture.git(&["update-index", "--assume-unchanged", "--", "dir/frozen.txt"]);
    fixture.write(
        "dir/frozen.txt",
        "undiscoverable through index stat flags\n",
    );
    let assumed = fixture.preview("destination");
    assert_eq!(assumed.status, SwitchStatus::NotVerified, "{assumed:?}");
    assert!(assumed.reasons.contains(&SwitchReason::IndexUnverified));
    fixture.git(&[
        "update-index",
        "--no-assume-unchanged",
        "--",
        "dir/frozen.txt",
    ]);
    fixture.git(&["restore", "--", "dir/frozen.txt"]);

    fixture.git(&["update-index", "--split-index"]);
    let companions: Vec<_> = fs::read_dir(fixture.root.join(".git"))
        .unwrap()
        .filter_map(|e| {
            let p = e.unwrap().path();
            p.file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("sharedindex.")
                .then(|| {
                    let modified = fs::metadata(&p).unwrap().modified().unwrap();
                    (p, modified)
                })
        })
        .collect();
    assert!(!companions.is_empty());
    let split = fixture.preview("destination");
    assert_eq!(split.status, SwitchStatus::NotVerified, "{split:?}");
    assert!(split.reasons.contains(&SwitchReason::IndexUnverified));
    for (path, mtime) in companions {
        assert_eq!(fs::metadata(path).unwrap().modified().unwrap(), mtime);
    }
    fixture.git(&["update-index", "--no-split-index"]);
    fixture.git(&[
        "worktree",
        "add",
        "--quiet",
        fixture.dir.path().join("linked").to_str().unwrap(),
        "destination",
    ]);
    let linked = preview_switch(fixture.dir.path().join("linked"), "main").unwrap();
    assert_eq!(linked.status, SwitchStatus::NotVerified);
    assert!(linked.reasons.contains(&SwitchReason::ExternalWorktree));
    let main = fixture.preview("destination");
    assert_eq!(main.status, SwitchStatus::NotVerified);
    assert!(main.reasons.contains(&SwitchReason::ExternalWorktree));
    assert_eq!(fixture.oid("destination"), target);
}

#[test]
fn intent_to_add_and_missing_target_blob_are_not_a_clean_checkout_observation() {
    let fixture = Fixture::new();
    fixture.prepare("destination");
    fixture.write("empty.txt", []);
    fixture.commit("tracked empty file");
    fixture.git(&["rm", "--quiet", "--cached", "--", "empty.txt"]);
    fixture.git(&["add", "--intent-to-add", "--", "empty.txt"]);
    let intent = fixture.preview("destination");
    assert_eq!(intent.status, SwitchStatus::Blocked, "{intent:?}");
    assert_eq!(intent.index, SwitchIndex::Staged { paths: 1 });
    let blob = fixture.oid("destination:target-only.txt");
    fs::remove_file(
        fixture
            .root
            .join(".git/objects")
            .join(&blob[..2])
            .join(&blob[2..]),
    )
    .unwrap();
    let missing = fixture.preview("destination");
    assert_eq!(missing.status, SwitchStatus::NotVerified, "{missing:?}");
    assert!(missing.reasons.contains(&SwitchReason::HistoryUnverified));
}

#[cfg(target_os = "linux")]
#[test]
fn case_only_target_transition_is_reported_as_ambiguous_without_switching() {
    let fixture = Fixture::new();
    fixture.write("same.txt", "same bytes\n");
    let baseline = fixture.commit("synthetic baseline");
    fixture.git(&["switch", "--quiet", "-c", "case-destination"]);
    fixture.git(&["mv", "--", "same.txt", "SAME.txt"]);
    fixture.commit("case-only path change");
    fixture.git(&["switch", "--quiet", "main"]);
    let observation = fixture.preview("case-destination");
    assert_eq!(observation.status, SwitchStatus::NotVerified);
    assert!(observation.reasons.contains(&SwitchReason::AmbiguousPaths));
    assert!(fixture.root.join("same.txt").is_file());
    assert!(!fixture.root.join("SAME.txt").exists());
    assert_eq!(fixture.oid("HEAD"), baseline);
}
