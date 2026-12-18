//! Real Git fixtures exclusively in disposable private temporary repositories.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

use forma_tools::git::{GitRepo, HunkSide};
use tempfile::{tempdir, TempDir};

const ISOLATED: &str = "FORMA_TEST_HUNK_EMPTY_HOME";
const FILE: &str = "заметки 例.txt";

fn fixture_home(test: &str) -> bool {
    if std::env::var_os(ISOLATED).is_some_and(|s| s == "synthetic-empty-home") {
        return true;
    }
    let home = tempdir().unwrap();
    let done = Command::new(std::env::current_exe().unwrap())
        .env_clear()
        .envs(platform_environment())
        .env(ISOLATED, "synthetic-empty-home")
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .env("XDG_CONFIG_HOME", home.path())
        .args(["--exact", test, "--nocapture"])
        .output()
        .unwrap();
    assert!(
        done.status.success(),
        "{}",
        String::from_utf8_lossy(&done.stdout)
    );
    false
}

fn platform_environment() -> impl Iterator<Item = (&'static str, std::ffi::OsString)> {
    ["PATH", "SystemRoot", "TMP", "TEMP", "TMPDIR"]
        .into_iter()
        .filter_map(|name| std::env::var_os(name).map(|value| (name, value)))
}

struct Fixture {
    _dir: TempDir,
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempdir().unwrap();
        let root = dir.path().join("single hunk fixture");
        fs::create_dir(&root).unwrap();
        let fixture = Self { _dir: dir, root };
        fixture.git(&["init", "--quiet", "--initial-branch=main"]);
        fixture.git(&["config", "user.name", "Synthetic Hunk Fixture"]);
        fixture.git(&["config", "user.email", "fixture@example.invalid"]);
        fixture.git(&["config", "commit.gpgSign", "false"]);
        fixture.git(&["config", "core.autocrlf", "false"]);
        fixture
    }

    fn output(&self, args: &[&str]) -> std::process::Output {
        Command::new("git")
            .current_dir(&self.root)
            .env_clear()
            .envs(platform_environment())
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

    fn write(&self, name: &str, bytes: &[u8]) {
        fs::write(self.root.join(name), bytes).unwrap();
    }

    fn baseline(&self, content: &[u8]) {
        self.write(FILE, content);
        self.write("sibling.txt", b"base sibling\n");
        self.git(&["add", "--", FILE, "sibling.txt"]);
        self.git(&["commit", "--quiet", "-m", "fixture baseline"]);
    }

    fn open(&self) -> GitRepo {
        GitRepo::open(&self.root).unwrap()
    }
    fn staged_file(&self) -> Vec<u8> {
        self.git(&["show", &format!(":{FILE}")])
    }
    fn index(&self) -> Vec<u8> {
        fs::read(self.root.join(".git/index")).unwrap()
    }
    fn head(&self) -> Vec<u8> {
        self.git(&["rev-parse", "HEAD"])
    }
}

fn lines(changes: &[(usize, &str)]) -> Vec<u8> {
    let mut bytes = String::new();
    for i in 1..=34 {
        if let Some((_, replacement)) = changes.iter().find(|(line, _)| *line == i) {
            bytes.push_str(replacement);
        } else {
            bytes.push_str(&format!("line {i:02} — исходный текст"));
        }
        bytes.push('\n');
    }
    bytes.into_bytes()
}

#[test]
fn stages_and_unstages_only_one_unicode_hunk_and_preserves_every_other_byte() {
    if !fixture_home("stages_and_unstages_only_one_unicode_hunk_and_preserves_every_other_byte") {
        return;
    }
    let f = Fixture::new();
    f.baseline(&lines(&[]));
    f.write(FILE, &lines(&[(17, "середина уже в индексе")]));
    f.write("sibling.txt", b"explicitly staged sibling\n");
    f.git(&["add", "--", FILE, "sibling.txt"]);
    f.write("sibling.txt", b"more sibling in worktree\n");
    let working = lines(&[
        (3, "выбранный верхний фрагмент"),
        (17, "середина уже в индексе"),
        (31, "нижний фрагмент пока не выбран"),
    ]);
    f.write(FILE, &working);
    let old = f.head();
    let original = f.index();
    let repo = f.open();
    let options = repo.preview_hunks(HunkSide::Stage, FILE).unwrap();
    assert_eq!(options.path.as_bytes(), FILE.as_bytes());
    assert_eq!(options.hunks.len(), 2);
    assert!(options.hunks[0]
        .display_patch()
        .unwrap()
        .contains("+выбранный верхний фрагмент"));
    assert_eq!(f.index(), original);
    assert_eq!(f.head(), old);
    let change = repo
        .apply_hunk(HunkSide::Stage, FILE, 1, &options.hunks[0].confirmation)
        .unwrap();
    assert_eq!(change.number, 1);
    assert_eq!(
        f.staged_file(),
        lines(&[
            (3, "выбранный верхний фрагмент"),
            (17, "середина уже в индексе")
        ])
    );
    assert_eq!(fs::read(f.root.join(FILE)).unwrap(), working);
    assert!(repo
        .apply_hunk(HunkSide::Stage, FILE, 2, &options.hunks[1].confirmation)
        .is_err());
    let unstage = repo.preview_hunks(HunkSide::Unstage, FILE).unwrap();
    assert_eq!(unstage.hunks.len(), 2);
    assert!(unstage.hunks[1]
        .display_patch()
        .unwrap()
        .contains("+середина уже в индексе"));
    repo.apply_hunk(HunkSide::Unstage, FILE, 2, &unstage.hunks[1].confirmation)
        .unwrap();
    assert_eq!(f.staged_file(), lines(&[(3, "выбранный верхний фрагмент")]));
    assert_eq!(fs::read(f.root.join(FILE)).unwrap(), working);
    assert_eq!(
        f.git(&["show", ":sibling.txt"]),
        b"explicitly staged sibling\n"
    );
    assert_eq!(
        fs::read(f.root.join("sibling.txt")).unwrap(),
        b"more sibling in worktree\n"
    );
    assert_eq!(f.head(), old);
    assert!(!f.root.join(".git/index.lock").exists());
}

#[test]
fn refuses_worktree_and_exact_index_races_and_never_steals_the_index_lock() {
    if !fixture_home("refuses_worktree_and_exact_index_races_and_never_steals_the_index_lock") {
        return;
    }
    let f = Fixture::new();
    f.baseline(&lines(&[]));
    f.write(FILE, &lines(&[(3, "first edit"), (31, "second edit")]));
    let repo = f.open();
    let plan = repo.preview_hunks(HunkSide::Stage, FILE).unwrap();
    let head = f.head();
    let old_index = f.index();
    assert!(repo
        .apply_hunk(HunkSide::Stage, FILE, 2, &plan.hunks[0].confirmation)
        .is_err());
    f.write(
        FILE,
        &lines(&[
            (3, "first edit"),
            (31, "later unrelated bytes in same file"),
        ]),
    );
    assert!(repo
        .apply_hunk(HunkSide::Stage, FILE, 1, &plan.hunks[0].confirmation)
        .unwrap_err()
        .to_string()
        .contains("preview again"));
    assert_eq!(old_index, f.index());
    let plan = repo.preview_hunks(HunkSide::Stage, FILE).unwrap();
    f.git(&["update-index", "--assume-unchanged", "sibling.txt"]);
    let externally_changed = f.index();
    assert_ne!(old_index, externally_changed);
    assert!(repo
        .apply_hunk(HunkSide::Stage, FILE, 1, &plan.hunks[0].confirmation)
        .unwrap_err()
        .to_string()
        .contains("preview again"));
    assert_eq!(externally_changed, f.index());
    assert_eq!(head, f.head());
    let plan = repo.preview_hunks(HunkSide::Stage, FILE).unwrap();
    let locked = f.root.join(".git/index.lock");
    fs::write(&locked, b"other cooperating lock").unwrap();
    assert_eq!(
        repo.apply_hunk(HunkSide::Stage, FILE, 1, &plan.hunks[0].confirmation)
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::WouldBlock
    );
    assert_eq!(fs::read(locked).unwrap(), b"other cooperating lock");
}

#[test]
fn rejects_binary_filtered_staged_attributes_and_rename_without_writes_or_helpers() {
    if !fixture_home(
        "rejects_binary_filtered_staged_attributes_and_rename_without_writes_or_helpers",
    ) {
        return;
    }
    let f = Fixture::new();
    f.baseline(b"plain\n");
    f.write(FILE, b"opaque\0 bytes\n");
    let repo = f.open();
    let index = f.index();
    assert!(repo
        .preview_hunks(HunkSide::Stage, FILE)
        .unwrap_err()
        .to_string()
        .contains("binary"));
    f.write(FILE, b"line one\r\nline two\r\n");
    assert!(repo
        .preview_hunks(HunkSide::Stage, FILE)
        .unwrap_err()
        .to_string()
        .contains("CRLF"));
    f.write(FILE, b"ordinary changed content\n");
    f.git(&[
        "config",
        "filter.fixture.clean",
        "echo unexpected > helper-ran",
    ]);
    let plan = repo.preview_hunks(HunkSide::Stage, FILE).unwrap();
    f.write(".git/info/attributes", b"*.txt filter=fixture\n");
    assert!(repo
        .apply_hunk(HunkSide::Stage, FILE, 1, &plan.hunks[0].confirmation)
        .unwrap_err()
        .to_string()
        .contains("filter"));
    assert_eq!(index, f.index());
    assert!(
        !f.root.join("helper-ran").exists(),
        "worktree attribute refusal ran a helper"
    );
    fs::remove_file(f.root.join(".git/info/attributes")).unwrap();
    f.write(".gitattributes", b"*.txt filter=fixture\n");
    f.git(&["config", "--unset", "filter.fixture.clean"]);
    f.git(&["add", "--", ".gitattributes"]);
    f.git(&[
        "config",
        "filter.fixture.clean",
        "echo unexpected > helper-ran",
    ]);
    f.write(
        ".gitattributes",
        b"# conversion removed from working copy only\n",
    );
    assert!(
        !f.root.join("helper-ran").exists(),
        "fixture attribute insertion ran a helper"
    );
    assert!(repo
        .preview_hunks(HunkSide::Stage, FILE)
        .unwrap_err()
        .to_string()
        .contains("filter"));
    assert!(
        !f.root.join("helper-ran").exists(),
        "staged attribute refusal ran a helper"
    );
    f.git(&["config", "--unset", "filter.fixture.clean"]);
    f.git(&["update-index", "--force-remove", "--", ".gitattributes"]);
    f.git(&["mv", "--", FILE, "renamed.txt"]);
    assert!(repo
        .preview_hunks(HunkSide::Unstage, "renamed.txt")
        .unwrap_err()
        .to_string()
        .contains("renames"));
    assert!(repo.preview_hunks(HunkSide::Stage, FILE).is_err());
    assert!(!f.root.join("helper-ran").exists());
}

#[test]
fn applies_empty_and_no_final_newline_ranges_without_inventing_newline_bytes() {
    if !fixture_home("applies_empty_and_no_final_newline_ranges_without_inventing_newline_bytes") {
        return;
    }
    let f = Fixture::new();
    f.baseline(b"");
    f.write(FILE, "first\nпоследняя".as_bytes());
    let repo = f.open();
    let plan = repo.preview_hunks(HunkSide::Stage, FILE).unwrap();
    assert_eq!(plan.hunks[0].old.lines, 0);
    assert_eq!(plan.hunks[0].new.lines, 2);
    repo.apply_hunk(HunkSide::Stage, FILE, 1, &plan.hunks[0].confirmation)
        .unwrap();
    assert_eq!(f.staged_file(), "first\nпоследняя".as_bytes());
    let staged = repo.preview_hunks(HunkSide::Unstage, FILE).unwrap();
    assert_eq!(staged.hunks[0].old.lines, 0);
    repo.apply_hunk(HunkSide::Unstage, FILE, 1, &staged.hunks[0].confirmation)
        .unwrap();
    assert_eq!(f.staged_file(), b"");
    assert_eq!(
        fs::read(f.root.join(FILE)).unwrap(),
        "first\nпоследняя".as_bytes()
    );
}

#[test]
fn refuses_conflict_and_skip_worktree_without_changing_user_index() {
    if !fixture_home("refuses_conflict_and_skip_worktree_without_changing_user_index") {
        return;
    }
    let f = Fixture::new();
    f.baseline(b"baseline\n");
    f.write(FILE, b"local edit\n");
    f.git(&["update-index", "--skip-worktree", FILE]);
    let repo = f.open();
    let before = f.index();
    assert!(repo
        .preview_hunks(HunkSide::Stage, FILE)
        .unwrap_err()
        .to_string()
        .contains("skip-worktree"));
    assert_eq!(before, f.index());
    f.git(&["update-index", "--no-skip-worktree", FILE]);
    f.git(&["switch", "-c", "fixture-conflict"]);
    f.write(FILE, b"different branch edit\n");
    f.git(&["add", "--", FILE]);
    f.git(&["commit", "--quiet", "-m", "branch edit"]);
    f.git(&["switch", "main"]);
    f.write(FILE, b"conflicting main edit\n");
    f.git(&["add", "--", FILE]);
    f.git(&["commit", "--quiet", "-m", "main edit"]);
    let head = f.head();
    assert_eq!(
        f.output(&["merge", "--no-edit", "fixture-conflict"])
            .status
            .code(),
        Some(1)
    );
    assert!(!f.git(&["ls-files", "--unmerged", "-z"]).is_empty());
    let original = f.index();
    assert!(repo
        .preview_hunks(HunkSide::Stage, FILE)
        .unwrap_err()
        .to_string()
        .contains("merge"));
    assert_eq!(original, f.index());
    assert_eq!(head, f.head());
    // Even without operation metadata, the real stages 1–3 refuse a hunk.
    fs::remove_file(f.root.join(".git/MERGE_HEAD")).unwrap();
    assert!(repo
        .preview_hunks(HunkSide::Stage, FILE)
        .unwrap_err()
        .to_string()
        .contains("conflicts"));
    assert_eq!(original, f.index());
}

#[test]
fn refuses_active_index_hook_without_invoking_it_or_changing_staging() {
    if !fixture_home("refuses_active_index_hook_without_invoking_it_or_changing_staging") {
        return;
    }
    let f = Fixture::new();
    f.baseline(b"plain\n");
    f.write(FILE, b"updated\n");
    let r = f.open();
    let plan = r.preview_hunks(HunkSide::Stage, FILE).unwrap();
    let before = f.index();
    let hook = f.root.join(".git/hooks/post-index-change");
    fs::write(&hook, b"#!/bin/sh\nprintf fixture > index-hook-ran\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    }
    assert!(r
        .apply_hunk(HunkSide::Stage, FILE, 1, &plan.hunks[0].confirmation)
        .unwrap_err()
        .to_string()
        .contains("index hook"));
    assert!(r
        .preview_hunks(HunkSide::Stage, FILE)
        .unwrap_err()
        .to_string()
        .contains("index hook"));
    assert_eq!(f.index(), before);
    assert!(!f.root.join("index-hook-ran").exists());
}
