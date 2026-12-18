//! End-to-end discovery, real failing/passing Cargo builds and exact retries.
//! The fixture intentionally has one known defect, isolated from the workspace.
use std::fs;
use std::path::{Path, PathBuf};

use forma_tools::cargo_tests::{CargoSuite, FailureKind, RetryState, Verdict};
use tempfile::{tempdir, TempDir};

struct Project {
    _temp: TempDir,
    root: PathBuf,
    state: PathBuf,
}

impl Project {
    fn new() -> Self {
        let temp = tempdir().unwrap();
        let root = temp.path().join("trusted project");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join("tests")).unwrap();
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/cargo-suite");
        for file in ["Cargo.toml", "Cargo.lock", "src/lib.rs", "tests/prices.rs"] {
            fs::copy(source.join(file), root.join(file)).unwrap();
        }
        let state = temp.path().join("failed.json");
        Self {
            _temp: temp,
            root,
            state,
        }
    }

    fn suite(&self) -> CargoSuite {
        CargoSuite::detect(&self.root).unwrap().unwrap()
    }

    fn change(&self, file: &str, from: &str, to: &str) {
        let path = self.root.join(file);
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains(from));
        fs::write(path, text.replace(from, to)).unwrap();
    }
}

#[test]
fn detect_does_not_execute_and_never_ascends() {
    let p = Project::new();
    fs::write(
        p.root.join("build.rs"),
        "fn main() { panic!(\"unexpected build\") }",
    )
    .unwrap();
    assert!(CargoSuite::detect(&p.root).unwrap().is_some());
    assert!(CargoSuite::detect(p.root.join("src")).unwrap().is_none());
    assert!(!p.root.join("target").exists());
    assert!(!p.state.exists());
}

#[test]
fn discovers_actual_harnesses_and_keeps_same_names_separate() {
    let p = Project::new();
    let ids = p.suite().discover().unwrap();
    assert_eq!(ids.len(), 4);
    let same: Vec<_> = ids
        .iter()
        .filter(|id| id.name == "checks::same_name")
        .collect();
    assert_eq!(same.len(), 2);
    assert_ne!(same[0].target, same[1].target);
    // A name filter operates on names only; libtest never sees raw filter flags.
    let report = p.suite().run(Some("same_name")).unwrap();
    assert_eq!(report.cases.len(), 2);
    assert_eq!(report.failed().count(), 1);
    assert_eq!(
        p.suite().run(Some("--ignored")).unwrap_err().kind,
        FailureKind::Input
    );
    assert!(!p.root.join("target").exists());
}

#[test]
fn failing_source_location_and_only_failed_case_retries_after_fix() {
    let p = Project::new();
    let lock = fs::read(p.root.join("Cargo.lock")).unwrap();
    let suite = p.suite();
    let report = suite.run(None).unwrap();
    assert_eq!(report.cases.len(), 4);
    assert_eq!(
        report
            .cases
            .iter()
            .filter(|c| c.verdict == Verdict::Passed)
            .count(),
        2
    );
    assert_eq!(
        report
            .cases
            .iter()
            .filter(|c| c.verdict == Verdict::Ignored)
            .count(),
        1
    );
    let failed = report
        .cases
        .iter()
        .find(|c| c.verdict == Verdict::Failed)
        .unwrap();
    assert_eq!(failed.id.target.kind, "test");
    assert_eq!(failed.id.target.name, "prices");
    assert_eq!(failed.id.name, "checks::same_name");
    let location = failed.location.as_ref().unwrap();
    // Windows path separators vary with toolchain.
    assert!(location
        .path
        .replace('\\', "/")
        .ends_with("tests/prices.rs"));
    assert_eq!(location.line, 4);
    assert!(failed.diagnostic.as_deref().unwrap().contains("left: 140"));

    report.retry_state().save(&suite, &p.state).unwrap();
    let text = fs::read_to_string(&p.state).unwrap();
    assert!(!text.contains("left: 140")); // state stores IDs, not child logs
    let ids = RetryState::load(&suite, &p.state).unwrap();
    assert_eq!(ids.failed(), std::slice::from_ref(&failed.id));

    p.change("src/lib.rs", "subtotal + discount", "subtotal - discount");
    // Would now fail if the runner accidentally ran *all* previously passing
    // tests or selected a same-named test in the wrong target.
    p.change(
        "src/lib.rs",
        "assert_eq!(super::after_discount(10, 0), 10);",
        "panic!(\"not selected\");",
    );
    p.change(
        "tests/prices.rs",
        "assert_eq!(forma_price_fixture::after_discount(0, 0), 0);",
        "panic!(\"not selected\");",
    );
    let retry = suite.retry(&ids).unwrap();
    assert_eq!(retry.cases.len(), 1);
    assert_eq!(retry.cases[0].id, failed.id);
    assert_eq!(retry.cases[0].verdict, Verdict::Passed);
    retry.retry_state().save(&suite, &p.state).unwrap();
    assert!(RetryState::load(&suite, &p.state)
        .unwrap()
        .failed()
        .is_empty());
    assert!(suite.retry(&retry.retry_state()).unwrap().cases.is_empty());
    assert_eq!(fs::read(p.root.join("Cargo.lock")).unwrap(), lock);
    assert!(!p.root.join("target").exists());
}

#[test]
fn compiler_errors_are_not_reported_as_failed_tests() {
    let p = Project::new();
    fs::write(p.root.join("src/lib.rs"), "fn incomplete( {").unwrap();
    let err = p.suite().run(None).unwrap_err();
    assert_eq!(err.kind, FailureKind::Build);
    assert!(err.message.contains("src/lib.rs") || err.message.contains("src\\lib.rs"));
    assert!(!p.state.exists());
}

#[test]
fn retry_state_rejects_foreign_stale_and_unrelated_paths() {
    let p = Project::new();
    let suite = p.suite();
    let initial = suite.run(Some("same_name")).unwrap().retry_state();
    let in_project = p.root.join("misleading.json");
    assert_eq!(
        initial.save(&suite, &in_project).unwrap_err().kind,
        FailureKind::Input
    );
    assert!(!in_project.exists());
    fs::write(&p.state, "unrelated file").unwrap();
    assert!(initial.save(&suite, &p.state).is_err());
    assert_eq!(fs::read_to_string(&p.state).unwrap(), "unrelated file");

    // Use a fresh, explicitly chosen retry file for all following operations.
    let state = p.state.with_file_name("real-failed.json");
    initial.save(&suite, &state).unwrap();
    let other = Project::new();
    assert_eq!(
        RetryState::load(&other.suite(), &state).unwrap_err().kind,
        FailureKind::Input
    );
    p.change("tests/prices.rs", "fn same_name()", "fn renamed_test()");
    let stale = suite.retry(&initial).unwrap_err();
    assert_eq!(stale.kind, FailureKind::Input);
    assert!(stale.message.contains("no longer present"));
}

#[cfg(unix)]
#[test]
fn refuses_state_symlinks_and_leaves_target_untouched() {
    use std::os::unix::fs::symlink;
    let p = Project::new();
    let target = p.root.join("src/lib.rs");
    let bytes = fs::read(&target).unwrap();
    symlink(&target, &p.state).unwrap();
    let suite = p.suite();
    let state = suite.run(Some("same_name")).unwrap().retry_state();
    assert_eq!(
        state.save(&suite, &p.state).unwrap_err().kind,
        FailureKind::Input
    );
    assert_eq!(fs::read(target).unwrap(), bytes);
}

#[test]
fn selecting_one_member_does_not_build_a_sibling() {
    let member = Project::new();
    let outer = member._temp.path();
    // Turn the test package into a member of a workspace. Another member
    // has an intentionally broken build: opening the first must not run it.
    member.change("Cargo.toml", "[workspace]", "");
    fs::create_dir_all(outer.join("sibling/src")).unwrap();
    fs::write(
        outer.join("sibling/Cargo.toml"),
        "[package]\nname='sibling'\nversion='0.1.0'\nedition='2021'\n",
    )
    .unwrap();
    fs::write(
        outer.join("sibling/src/lib.rs"),
        "compile_error!(\"sibling must not build\");",
    )
    .unwrap();
    fs::write(
        outer.join("Cargo.toml"),
        "[workspace]\nresolver='2'\nmembers=['trusted project','sibling']\n",
    )
    .unwrap();
    fs::write(outer.join("Cargo.lock"), "version=4\n[[package]]\nname='forma-price-fixture'\nversion='0.1.0'\n[[package]]\nname='sibling'\nversion='0.1.0'\n").unwrap();
    assert_eq!(member.suite().discover().unwrap().len(), 4);
}
