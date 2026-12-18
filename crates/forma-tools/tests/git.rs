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
