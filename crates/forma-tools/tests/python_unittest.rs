//! Opt-in tests against an explicitly supplied real CPython. Never probes PATH
//! or downloads a runtime. Each target lives in a disposable synthetic project.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use forma_tools::python_tests::{ErrorKind, PythonSuite, RetryState, Verdict};

fn python() -> PathBuf {
    std::env::var_os("FORMA_TEST_CPYTHON")
        .map(PathBuf::from)
        .expect("set FORMA_TEST_CPYTHON to an explicit absolute native CPython path")
}

fn suite(project: &Path) -> PythonSuite {
    PythonSuite::select_trusted(project, &python(), Some(Path::new("tests"))).unwrap()
}

fn fixture() -> (tempfile::TempDir, PathBuf) {
    let private = tempfile::tempdir().unwrap();
    let root = private.path().join("проект 例");
    fs::create_dir_all(root.join("tests")).unwrap();
    (private, root)
}

#[test]
#[ignore = "requires explicitly supplied local CPython; set FORMA_TEST_CPYTHON"]
fn real_unicode_discovery_run_and_exact_retry_never_run_a_passing_test_again() {
    let (private, root) = fixture();
    fs::write(
        root.join("tests/test_пример.py"),
        r#"
from pathlib import Path
import unittest
Path('imported').write_text('fixture')
class Проверки(unittest.TestCase):
    def id(self):
        raise AssertionError('custom display ID is not a selector')
    def test_прошёл(self):
        with open('calls', 'a', encoding='utf-8') as calls: calls.write('pass\n')
    def test_упал(self):
        with open('calls', 'a', encoding='utf-8') as calls: calls.write('selected\n')
        self.assertTrue(Path('fixed').exists())
    @unittest.skip('synthetic reason')
    def test_пропуск(self):
        raise AssertionError('skipped body must stay inactive')
"#,
    )
    .unwrap();
    let python = suite(&root);
    let listed = python.list().unwrap();
    assert_eq!(listed.len(), 3);
    assert!(listed
        .iter()
        .any(|id| id == "test_пример.Проверки.test_упал"));
    assert!(root.join("imported").exists());
    assert!(!root.join("calls").exists());
    let report = python.run(&[]).unwrap();
    assert!(report.complete());
    assert_eq!(
        (
            report.counts.passed,
            report.counts.failed,
            report.counts.skipped
        ),
        (1, 1, 1)
    );
    let state = RetryState::from_report(&python, &report).unwrap();
    assert_eq!(state.failed(), &["test_пример.Проверки.test_упал"]);
    let original = fs::read(root.join("calls")).unwrap();
    fs::write(root.join("fixed"), b"fixture").unwrap();
    let rerun = python.retry(&state).unwrap();
    assert_eq!(rerun.cases.len(), 1);
    assert_eq!(rerun.cases[0].verdict, Verdict::Passed);
    assert_eq!(rerun.cases[0].id, state.failed()[0]);
    assert_eq!(
        fs::read(root.join("calls")).unwrap(),
        [original.as_slice(), b"selected\n"].concat()
    );
    assert!(!root.join("tests/__pycache__").exists());
    let other = private.path().join("different synthetic project");
    fs::create_dir_all(other.join("tests")).unwrap();
    let other = suite(&other);
    assert_eq!(
        RetryState::from_report(&other, &report).unwrap_err().kind,
        ErrorKind::Input
    );
    assert_eq!(other.retry(&state).unwrap_err().kind, ErrorKind::Input);
}

#[test]
#[ignore = "requires explicitly supplied local CPython; set FORMA_TEST_CPYTHON"]
fn real_setup_failure_and_invalid_id_do_not_fall_back_to_running_cases() {
    let (_private, root) = fixture();
    fs::write(
        root.join("tests/test_case.py"),
        r#"
from pathlib import Path
import unittest
class Case(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        raise RuntimeError('synthetic setup marker must not escape')
    def test_never(self):
        Path('unexpected').write_text('unexpected')
"#,
    )
    .unwrap();
    let python = suite(&root);
    assert_eq!(
        python
            .run(&["invalid.Case.test_missing".into()])
            .unwrap_err()
            .kind,
        ErrorKind::Input
    );
    assert!(!root.join("unexpected").exists());
    let failed = python.run(&[]).unwrap();
    assert_eq!(failed.suite_errors, 1);
    assert_eq!(failed.counts.not_run, 1);
    assert!(RetryState::from_report(&python, &failed).is_err());
    assert!(!root.join("unexpected").exists());
    fs::write(
        root.join("tests/test_bad_import.py"),
        b"raise RuntimeError('unreported import marker')\n",
    )
    .unwrap();
    let error = python.list().unwrap_err();
    assert_eq!(error.kind, ErrorKind::Discovery);
    assert!(!error.to_string().contains("unreported import marker"));
}

#[test]
#[ignore = "requires explicitly supplied local CPython; set FORMA_TEST_CPYTHON"]
fn real_timeout_stops_a_cpython_test_after_it_starts() {
    let (_private, root) = fixture();
    fs::write(
        root.join("tests/test_wait.py"),
        r#"
from pathlib import Path
import time
import unittest
class Case(unittest.TestCase):
    def test_wait(self):
        Path('began').write_text('began')
        time.sleep(8)
        Path('finished').write_text('deadline was not enforced')
"#,
    )
    .unwrap();
    let python = suite(&root).timeout(Duration::from_millis(1500)).unwrap();
    assert_eq!(python.run(&[]).unwrap_err().kind, ErrorKind::Timeout);
    assert!(root.join("began").exists());
    assert!(!root.join("finished").exists());
}

#[test]
#[ignore = "requires explicitly supplied local CPython; set FORMA_TEST_CPYTHON"]
fn real_worker_suppresses_large_raw_output_and_does_not_inherit_secret_environment() {
    const SENTINEL: &str = "FORMA_TEST_UNRELATED_PARENT_TOKEN";
    const VALUE: &str = "synthetic-worker-output-marker";
    if std::env::var_os(SENTINEL).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "real_worker_suppresses_large_raw_output_and_does_not_inherit_secret_environment",
                "--ignored",
                "--nocapture",
            ])
            .env(SENTINEL, VALUE)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "isolated synthetic unittest process fixture failed"
        );
        assert!(!String::from_utf8_lossy(&output.stdout).contains(VALUE));
        assert!(!String::from_utf8_lossy(&output.stderr).contains(VALUE));
        return;
    }
    let (_private, root) = fixture();
    let source = format!(
        r#"
import os
import sys
import unittest
class Case(unittest.TestCase):
    def test_isolated(self):
        self.assertNotIn('{SENTINEL}', os.environ)
        self.assertEqual(sys.stdin.read(), '')
        os.write(1, b'{VALUE}' * 100000)
        os.write(2, b'{VALUE}' * 100000)
"#
    );
    fs::write(root.join("tests/test_profile.py"), source).unwrap();
    let report = suite(&root).run(&[]).unwrap();
    assert!(report.complete());
    assert_eq!(report.counts.passed, 1);
    assert!(!serde_json::to_string(&report).unwrap().contains(VALUE));
}
