//! Only disposable, owned fixtures. No VS Code, shell, or workspace loading.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let parent = std::env::temp_dir().canonicalize().unwrap();
        for _ in 0..64 {
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let dir = parent.join(format!(
                "forma-workspace-fixture-{}-{id}",
                std::process::id()
            ));
            match fs::create_dir(&dir) {
                Ok(()) => return Self(dir),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => panic!("cannot create owned workspace fixture: {error}"),
            }
        }
        panic!("no available owned workspace fixture name")
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn preview(file: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_forma-ide"))
        .env_clear()
        .envs(
            ["SystemRoot", "WINDIR", "TMP", "TEMP", "TMPDIR"]
                .into_iter()
                .filter_map(|name| std::env::var_os(name).map(|value| (name, value))),
        )
        .args(["project", "preview-vscode"])
        .arg(file)
        .output()
        .unwrap()
}

#[test]
fn cli_reports_aggregate_only_without_changing_workspace_or_neighbor() {
    let dir = Fixture::new();
    let file = dir.0.join("fixture-selected-label.code-workspace");
    let ignored = dir.0.join(".vscode");
    fs::create_dir(&ignored).unwrap();
    let sibling = ignored.join("settings.json");
    let bytes = br#"{
        // synthetic workspace declarations
        "folders": [
            {"path":"relative-folder-not-printed","name":"folder title not printed"},
            {"path":"../unselected-relative"},
            {"uri":"https://example.invalid/not-opened"},
        ],
        "settings": {
            "files.encoding":"utf8",
            "files.eol":"\n",
            "fixture-ignored-preference":"fixture ignored preference value",
        },
        "launch":{"program":"fixture-ignored-launch-path"},
        "tasks":{"label":"fixture ignored task"},
    }"#;
    fs::write(&file, bytes).unwrap();
    fs::write(&sibling, b"synthetic neighboring file").unwrap();
    let before = fs::metadata(&file).unwrap().modified().unwrap();
    let sibling_before = fs::metadata(&sibling).unwrap().modified().unwrap();
    let outcome = preview(&file);
    assert!(outcome.status.success());
    assert!(outcome.stderr.is_empty());
    let json: serde_json::Value = serde_json::from_slice(&outcome.stdout).unwrap();
    assert_eq!(
        json,
        serde_json::json!({
            "portable_relative_folders": 1,
            "unsupported_folder_shapes": 1,
            "unsupported_folder_paths": 1,
            "compatible_preferences": 2,
            "incompatible_preferences": 0,
            "unrecognized_preferences": 1,
            "ignored_top_level_sections": 2,
            "files_changed": 0
        })
    );
    for omitted in ["fixture", "https:", "utf8", "relative-folder-not-printed"] {
        assert!(!String::from_utf8_lossy(&outcome.stdout).contains(omitted));
    }
    assert_eq!(fs::read(&file).unwrap().as_slice(), bytes);
    assert_eq!(fs::metadata(&file).unwrap().modified().unwrap(), before);
    assert_eq!(
        fs::read(&sibling).unwrap().as_slice(),
        b"synthetic neighboring file"
    );
    assert_eq!(
        fs::metadata(sibling).unwrap().modified().unwrap(),
        sibling_before
    );
    assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 2);
    assert_eq!(fs::read_dir(ignored).unwrap().count(), 1);
}

#[test]
fn rejects_other_files_and_invalid_workspace_without_echoing_selected_names() {
    let dir = Fixture::new();
    let other = dir.0.join("unreported-test-name.json");
    fs::write(&other, br#"{"folders":[]}"#).unwrap();
    let rejected = preview(&other);
    assert!(!rejected.status.success() && rejected.stdout.is_empty());
    assert!(!String::from_utf8_lossy(&rejected.stderr).contains("unreported-test-name"));

    let invalid = dir.0.join("invalid-fixture.code-workspace");
    fs::write(&invalid, br#"{"no-folders-fixture":"unreported-contents"}"#).unwrap();
    let rejected = preview(&invalid);
    assert!(!rejected.status.success() && rejected.stdout.is_empty());
    let message = String::from_utf8_lossy(&rejected.stderr);
    for marker in [
        "invalid-fixture",
        "no-folders-fixture",
        "unreported-contents",
    ] {
        assert!(!message.contains(marker));
    }
}

#[cfg(unix)]
#[test]
fn selection_refuses_symbolic_and_hard_links_in_owned_fixture() {
    use std::os::unix::fs::symlink;

    let dir = Fixture::new();
    let real = dir.0.join("isolated-folder");
    fs::create_dir(&real).unwrap();
    let target = real.join("actual.code-workspace");
    fs::write(&target, br#"{"folders":[]}"#).unwrap();
    let direct = dir.0.join("unreported-leaf.code-workspace");
    let alias = dir.0.join("unreported-directory");
    let hard = dir.0.join("unreported-hard-link.code-workspace");
    symlink(&target, &direct).unwrap();
    symlink(&real, &alias).unwrap();
    fs::hard_link(&target, &hard).unwrap();
    for path in [direct, alias.join("actual.code-workspace"), hard] {
        let rejected = preview(&path);
        assert!(!rejected.status.success() && rejected.stdout.is_empty());
        assert!(!String::from_utf8_lossy(&rejected.stderr).contains("unreported-"));
    }
}
