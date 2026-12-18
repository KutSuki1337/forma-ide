//! Real temporary worktrees, no remote server, current-user repository, or
//! mocked Git process. Fixture mutations create synthetic local files only.

use std::fs;
#[cfg(unix)]
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;

use forma_tools::git::{display_patch, DiffSide, EntryKind, GitRepo};
use tempfile::{tempdir, TempDir};

struct Repo {
    _temp: TempDir,
    root: PathBuf,
}

impl Repo {
    fn new() -> Self {
        let temp = tempdir().unwrap();
        let root = temp.path().join("trusted synthetic worktree");
        fs::create_dir(&root).unwrap();
        let repo = Self { _temp: temp, root };
        repo.git(&["init", "--quiet", "--initial-branch=main"]);
        repo.git(&["config", "user.name", "Synthetic Fixture"]);
        repo.git(&["config", "user.email", "fixture@example.invalid"]);
        repo.git(&["config", "commit.gpgSign", "false"]);
        repo.git(&["config", "core.autocrlf", "false"]);
        repo
    }
    fn git(&self, args: &[&str]) {
        let out = Command::new("git")
            .current_dir(&self.root)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .envs(
                ["SystemRoot", "HOME", "TMP", "TEMP", "USERPROFILE"]
                    .into_iter()
                    .filter_map(|n| std::env::var_os(n).map(|v| (n, v))),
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
    }
    fn write(&self, file: &str, bytes: &[u8]) {
        fs::write(self.root.join(file), bytes).unwrap();
    }
    fn open(&self) -> GitRepo {
        GitRepo::open(&self.root).unwrap()
    }
    fn commit(&self, msg: &str) {
        self.git(&["add", "."]);
        self.git(&["commit", "--quiet", "-m", msg]);
    }
}

#[test]
fn status_log_and_diffs_distinguish_real_staged_and_working_state() {
    let repo = Repo::new();
    let unicode = "новый 文件.txt";
    repo.write("old name.txt", b"line for rename\nexact same content\n");
    repo.write("editable.txt", b"original\n");
    repo.write("blob.bin", b"\x00\x01\x02\x03");
    repo.commit("основа commit");
    repo.write("editable.txt", b"original\nsecond commit\n");
    repo.commit("fixture second commit");
    repo.git(&["mv", "old name.txt", unicode]);
    repo.write("editable.txt", b"original\nsecond commit\nstaged value\n");
    repo.git(&["add", "editable.txt"]);
    repo.write(
        "editable.txt",
        b"original\nsecond commit\nstaged value\nworking value\n",
    );
    repo.write("blob.bin", b"\x00\x01\x02\x88");
    repo.write("untracked file.txt", b"draft\n");
    let index = repo.root.join(".git/index");
    let before = fs::read(&index).unwrap();
    let mtime = fs::metadata(&index).unwrap().modified().unwrap();

    let selected = repo.open();
    let status = selected.status().unwrap();
    assert_eq!(status.branch.unwrap().display(), "main");
    assert_eq!(status.entries.len(), 4);
    let edit = status
        .entries
        .iter()
        .find(|e| e.path.as_bytes() == b"editable.txt")
        .unwrap();
    assert_eq!((edit.index, edit.worktree), ('M', 'M'));
    let rename = status
        .entries
        .iter()
        .find(|e| e.kind == EntryKind::RenameOrCopy)
        .unwrap();
    assert_eq!(rename.path.as_bytes(), unicode.as_bytes());
    assert_eq!(
        rename.original_path.as_ref().unwrap().as_bytes(),
        b"old name.txt"
    );
    assert_eq!(rename.similarity, Some(100));
    assert!(status
        .entries
        .iter()
        .any(|e| e.kind == EntryKind::Untracked));

    let recent = selected.log(2).unwrap();
    assert_eq!(recent.len(), 2);
    assert_eq!(recent[0].display_subject(), "fixture second commit");
    assert_eq!(recent[0].parents, [recent[1].oid.clone()]);
    assert_eq!(recent[1].display_subject(), "основа commit");
    assert_eq!(status.head, Some(recent[0].oid.clone()));

    let staged = selected.diff_summary(DiffSide::Staged).unwrap();
    assert!(staged
        .iter()
        .any(|entry| entry.path.as_bytes() == unicode.as_bytes()
            && entry.original_path.as_ref().unwrap().as_bytes() == b"old name.txt"));
    assert!(staged
        .iter()
        .any(|entry| entry.path.as_bytes() == b"editable.txt" && entry.inserted == Some(1)));
    assert!(!staged.iter().any(|entry| entry.is_binary()));
    let working = selected.diff_summary(DiffSide::Unstaged).unwrap();
    assert!(working
        .iter()
        .any(|entry| entry.path.as_bytes() == b"blob.bin" && entry.is_binary()));
    assert!(working
        .iter()
        .any(|entry| entry.path.as_bytes() == b"editable.txt" && entry.inserted == Some(1)));
    assert_eq!(working.len(), 2);

    let staged = display_patch(&selected.diff_patch(DiffSide::Staged).unwrap());
    assert!(staged.contains("+staged value") && !staged.contains("+working value"));
    assert!(staged.contains("similarity index 100%") && staged.contains(unicode));
    let working = display_patch(&selected.diff_patch(DiffSide::Unstaged).unwrap());
    assert!(working.contains("+working value") && !working.contains("+staged value"));
    assert!(working.contains("Binary files") && !working.contains("GIT binary patch"));
    assert_eq!(fs::read(&index).unwrap(), before);
    assert_eq!(fs::metadata(&index).unwrap().modified().unwrap(), mtime);
    assert!(!repo.root.join(".git/index.lock").exists());
}

#[test]
fn initializes_no_child_on_detect_and_handles_unborn_without_fake_log() {
    let repo = Repo::new();
    let nested = repo.root.join("nested");
    fs::create_dir(&nested).unwrap();
    assert!(GitRepo::detect(&repo.root).unwrap());
    assert!(!GitRepo::detect(&nested).unwrap());
    assert!(GitRepo::open(&nested).is_err());
    let selected = repo.open();
    assert!(selected.log(10).unwrap().is_empty());
    assert!(selected.status().unwrap().head.is_none());
    assert!(selected.log(201).is_err());
}

#[cfg(unix)]
fn hook(repo: &Repo, name: &str) {
    use std::os::unix::fs::PermissionsExt;
    let hook = repo.root.join(name);
    let script = format!("#!/bin/sh\nprintf invoked > {name}.called\ncat\n");
    fs::write(&hook, script).unwrap();
    fs::set_permissions(hook, fs::Permissions::from_mode(0o700)).unwrap();
}

#[cfg(unix)]
#[test]
fn configured_helpers_are_not_spawned_by_read_commands() {
    let repo = Repo::new();
    repo.write("file.txt", b"alpha\n");
    repo.commit("base");
    for name in [
        "clean-probe",
        "textconv-probe",
        "external-probe",
        "monitor-probe",
    ] {
        hook(&repo, name);
    }
    // All values are explicit synthetic fixture paths. No discovery outside
    // this tempdir, no remote URL or actual credential.
    repo.git(&["config", "filter.probe.clean", "./clean-probe"]);
    repo.git(&["config", "filter.probe.required", "true"]);
    repo.git(&["config", "diff.view.textconv", "./textconv-probe"]);
    repo.git(&["config", "diff.external", "./external-probe"]);
    repo.git(&["config", "core.fsmonitor", "./monitor-probe"]);
    repo.write(".gitattributes", b"file.txt filter=probe diff=view\n");
    repo.write("file.txt", b"alpha\nbeta changed\n");
    let selected = repo.open();
    let status = selected.status().unwrap();
    assert!(status
        .entries
        .iter()
        .any(|e| e.path.as_bytes() == b"file.txt" && e.worktree == 'M'));
    assert!(
        display_patch(&selected.diff_patch(DiffSide::Unstaged).unwrap()).contains("+beta changed")
    );
    for name in [
        "clean-probe",
        "textconv-probe",
        "external-probe",
        "monitor-probe",
    ] {
        assert!(
            !repo.root.join(format!("{name}.called")).exists(),
            "helper {name} ran"
        );
    }
}

#[cfg(unix)]
#[test]
fn path_records_are_not_split_on_hostile_whitespace_or_invalid_utf8() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    let repo = Repo::new();
    repo.write("tracked", b"fixture");
    repo.commit("base fixture after no file");
    // Linux permits names containing invalid UTF-8 bytes. APFS/HFS can
    // reject such names; keep their native newline/Unicode test meaningful.
    #[cfg(target_os = "linux")]
    let (path, display) = (
        b"bad-utf8-\x80-name\nnext".as_slice(),
        "bad-utf8-\\x80-name\\nnext",
    );
    #[cfg(not(target_os = "linux"))]
    let (path, display) = ("unicode-文件\nnext".as_bytes(), "unicode-文件\\nnext");
    fs::write(
        repo.root.join(Path::new(OsStr::from_bytes(path))),
        b"plain fixture",
    )
    .unwrap();
    let status = repo.open().status().unwrap();
    let name = status
        .entries
        .iter()
        .find(|e| e.kind == EntryKind::Untracked)
        .unwrap();
    assert_eq!(name.path.as_bytes(), path);
    assert_eq!(name.path.display(), display);
}

#[test]
fn exact_stage_and_unstage_preserve_worktree_and_other_index_entries() {
    let repo = Repo::new();
    let chosen = "--choice [literal], 文件.txt";
    repo.write(chosen, b"baseline chosen\n");
    repo.write("sibling.txt", b"baseline sibling\n");
    repo.commit("before explicit index edits");
    repo.write(chosen, b"chosen worktree contents\n");
    repo.write("sibling.txt", b"sibling partial stage\n");
    repo.git(&["add", "--", "sibling.txt"]);
    repo.write("sibling.txt", b"sibling still working\n");
    let selected = repo.open();

    assert!(selected.stage(chosen).unwrap().changed);
    assert!(!selected.stage(chosen).unwrap().changed);
    let status = selected.status().unwrap();
    let entry = status
        .entries
        .iter()
        .find(|e| e.path.as_bytes() == chosen.as_bytes())
        .unwrap();
    assert_eq!((entry.index, entry.worktree), ('M', '.'));
    assert!(selected.unstage(chosen).unwrap().changed);
    assert!(!selected.unstage(chosen).unwrap().changed);
    let status = selected.status().unwrap();
    let entry = status
        .entries
        .iter()
        .find(|e| e.path.as_bytes() == chosen.as_bytes())
        .unwrap();
    assert_eq!((entry.index, entry.worktree), ('.', 'M'));
    let sibling = status
        .entries
        .iter()
        .find(|e| e.path.as_bytes() == b"sibling.txt")
        .unwrap();
    assert_eq!((sibling.index, sibling.worktree), ('M', 'M'));
    let patch = display_patch(&selected.diff_patch(DiffSide::Staged).unwrap());
    assert!(patch.contains("+sibling partial stage") && !patch.contains("chosen worktree"));
    assert_eq!(
        fs::read(repo.root.join(chosen)).unwrap(),
        b"chosen worktree contents\n"
    );
    assert_eq!(
        fs::read(repo.root.join("sibling.txt")).unwrap(),
        b"sibling still working\n"
    );
}

#[test]
fn staged_deletion_restores_only_head_index_entry_and_unborn_unstage_removes_only_index() {
    let repo = Repo::new();
    repo.write("selected.txt", b"unchanged bytes\n");
    repo.commit("fixture before deletion");
    fs::remove_file(repo.root.join("selected.txt")).unwrap();
    let git = repo.open();
    assert!(git.stage("selected.txt").unwrap().changed);
    let status = git.status().unwrap();
    assert_eq!(
        (status.entries[0].index, status.entries[0].worktree),
        ('D', '.')
    );
    assert!(git.unstage("selected.txt").unwrap().changed);
    let status = git.status().unwrap();
    assert_eq!(
        (status.entries[0].index, status.entries[0].worktree),
        ('.', 'D')
    );
    assert!(!repo.root.join("selected.txt").exists());

    let initial = Repo::new();
    initial.write("first.txt", b"first draft\n");
    let git = initial.open();
    assert!(git.stage("first.txt").unwrap().changed);
    assert!(git.status().unwrap().head.is_none());
    assert_eq!(git.status().unwrap().entries[0].index, 'A');
    assert!(git.unstage("first.txt").unwrap().changed);
    assert_eq!(git.status().unwrap().entries[0].kind, EntryKind::Untracked);
    assert_eq!(
        fs::read(initial.root.join("first.txt")).unwrap(),
        b"first draft\n"
    );
}

#[test]
fn directories_parent_paths_ignored_files_and_filters_cannot_change_the_index() {
    let repo = Repo::new();
    repo.write("anchor.txt", b"fixture baseline\n");
    repo.write(".gitignore", b"ignored.txt\n");
    repo.write(".gitattributes", b"filtered.bin filter=quoted\n");
    repo.commit("before guarded selections");
    repo.write("ignored.txt", b"explicit ignored fixture\n");
    repo.write("filtered.bin", b"content would need a configured filter");
    fs::create_dir(repo.root.join("folder")).unwrap();
    repo.write("folder/nested.txt", b"must not stage directory recursively");
    let git = repo.open();
    let index = repo.root.join(".git/index");
    let before = fs::read(&index).unwrap();
    for file in [
        "folder",
        "../outside.txt",
        ".git/config",
        "ignored.txt",
        "filtered.bin",
    ] {
        assert!(git.stage(file).is_err(), "unexpected stage of {file}");
    }
    assert!(git.unstage("folder").is_err());
    assert!(git.unstage(repo.root.join("anchor.txt")).is_err());
    assert_eq!(fs::read(&index).unwrap(), before);
    assert!(!repo.root.join(".git/index.lock").exists());
    assert!(git.diff_summary(DiffSide::Staged).unwrap().is_empty());
}

#[cfg(unix)]
#[test]
fn refuses_symlink_or_symlink_ancestor_without_reading_or_indexing_destination() {
    use std::os::unix::fs::symlink;
    let repo = Repo::new();
    let external = tempdir().unwrap();
    let target = external.path().join("outside");
    fs::write(&target, b"leave external fixture alone").unwrap();
    symlink(&target, repo.root.join("link")).unwrap();
    symlink(external.path(), repo.root.join("link-dir")).unwrap();
    let git = repo.open();
    assert!(git.stage("link").is_err());
    assert!(git.stage("link-dir/outside").is_err());
    assert!(git.unstage("link").is_err());
    assert!(!repo.root.join(".git/index").exists());
    assert_eq!(fs::read(&target).unwrap(), b"leave external fixture alone");
}

#[test]
fn canonical_worktree_with_spaces_is_the_exact_git_command_directory() {
    let repo = Repo::new();
    let canonical = repo.root.canonicalize().unwrap();
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        assert!(matches!(
            canonical.components().next(),
            Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::VerbatimDisk(_))
        ));
    }
    let selected = GitRepo::open(&canonical).unwrap();
    assert_eq!(selected.root(), canonical);
    assert!(selected.status().unwrap().head.is_none());
    assert!(selected.log(1).unwrap().is_empty());

    repo.write("exact file.txt", b"fixture\n");
    repo.commit("canonical worktree fixture");
    assert_eq!(
        selected.log(1).unwrap()[0].display_subject(),
        "canonical worktree fixture"
    );
    repo.write("exact file.txt", b"changed fixture\n");
    assert_eq!(
        selected.diff_summary(DiffSide::Unstaged).unwrap()[0]
            .path
            .as_bytes(),
        b"exact file.txt",
    );
}
