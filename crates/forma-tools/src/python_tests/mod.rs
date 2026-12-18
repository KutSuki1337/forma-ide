//! Active local CPython unittest operations. Even `list` imports trusted
//! project code. Never call this adapter on merely opening a project. Its
//! process environment is isolated but it is not an OS sandbox for tests.

mod cli;
mod state;

pub use cli::cli;
pub use state::RetryState;

use std::collections::BTreeSet;
use std::fmt;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::run;
use crate::toolchains::{paths, version_profile, Tool};

const PROTOCOL: &str = "forma.unittest/1";
const MAX_CASES: usize = 1024;
const MAX_ID_BYTES: usize = 512;
const MAX_RESULT: usize = 768 * 1024;
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_TIMEOUT: Duration = Duration::from_secs(120);
const MIN_TIMEOUT: Duration = Duration::from_millis(25);
const WORKER: &str = include_str!("worker.py");

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ErrorKind {
    Input,
    Tool,
    Timeout,
    Discovery,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TestError {
    pub kind: ErrorKind,
    pub message: &'static str,
}

impl fmt::Display for TestError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(self.message)
    }
}
impl std::error::Error for TestError {}

type Result<T> = std::result::Result<T, TestError>;

fn input(message: &'static str) -> TestError {
    TestError {
        kind: ErrorKind::Input,
        message,
    }
}
fn tool(message: &'static str) -> TestError {
    TestError {
        kind: ErrorKind::Tool,
        message,
    }
}
fn discovery(message: &'static str) -> TestError {
    TestError {
        kind: ErrorKind::Discovery,
        message,
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Passed,
    Failed,
    Error,
    Skipped,
    ExpectedFailure,
    UnexpectedSuccess,
    NotRun,
}

impl Verdict {
    fn failed(self) -> bool {
        matches!(self, Self::Failed | Self::Error | Self::UnexpectedSuccess)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TestCase {
    pub id: String,
    pub verdict: Verdict,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
pub struct Counts {
    pub passed: usize,
    pub failed: usize,
    pub errors: usize,
    pub skipped: usize,
    pub expected_failures: usize,
    pub unexpected_successes: usize,
    pub not_run: usize,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct TestReport {
    #[serde(skip)]
    origin: Origin,
    pub cases: Vec<TestCase>,
    pub counts: Counts,
    /// A module/class setup, teardown or unsupported suite result prevented
    /// safe complete selection. Never automatically fall back to all tests.
    pub suite_errors: usize,
}

impl TestReport {
    fn new(suite: &PythonSuite, cases: Vec<TestCase>, suite_errors: usize) -> Self {
        let mut counts = Counts::default();
        for case in &cases {
            match case.verdict {
                Verdict::Passed => counts.passed += 1,
                Verdict::Failed => counts.failed += 1,
                Verdict::Error => counts.errors += 1,
                Verdict::Skipped => counts.skipped += 1,
                Verdict::ExpectedFailure => counts.expected_failures += 1,
                Verdict::UnexpectedSuccess => counts.unexpected_successes += 1,
                Verdict::NotRun => counts.not_run += 1,
            }
        }
        Self {
            origin: suite.origin(),
            cases,
            counts,
            suite_errors,
        }
    }

    pub fn complete(&self) -> bool {
        self.suite_errors == 0 && self.counts.not_run == 0
    }

    pub fn failed(&self) -> impl Iterator<Item = &str> {
        self.cases
            .iter()
            .filter(|case| case.verdict.failed())
            .map(|case| case.id.as_str())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct Origin {
    project: PathBuf,
    start: PathBuf,
    interpreter: PathBuf,
}

#[derive(Clone, Debug)]
pub struct PythonSuite {
    project: PathBuf,
    start: PathBuf,
    interpreter: PathBuf,
    timeout: Duration,
}

impl PythonSuite {
    fn origin(&self) -> Origin {
        Origin {
            project: self.project.clone(),
            start: self.start.clone(),
            interpreter: self.interpreter.clone(),
        }
    }

    /// Open an explicitly approved local project/interpreter selection. No
    /// process runs here. Calling `list` below will import project modules.
    pub fn select_trusted(
        project: &Path,
        interpreter: &Path,
        start: Option<&Path>,
    ) -> Result<Self> {
        let local = paths::LocalPaths::new()
            .map_err(|_| input("could not establish local filesystem policy"))?;
        let project = local
            .canonical_local(project)
            .map_err(|_| input("select an explicit absolute local Python project directory"))?;
        let interpreter = local.native_binary(Tool::Python, interpreter).map_err(|_| input("select an explicit absolute local native CPython binary, not a launcher or shell wrapper"))?;
        if !cpython_binary_name(&interpreter) {
            return Err(input(
                "select an installed CPython executable, not an arbitrary native program",
            ));
        }
        let start = start.unwrap_or_else(|| Path::new("."));
        if start.as_os_str().is_empty()
            || start
                .components()
                .any(|part| !matches!(part, Component::Normal(_) | Component::CurDir))
        {
            return Err(input(
                "unittest start directory must be relative to the selected project",
            ));
        }
        let start = local
            .canonical_local(&project.join(start))
            .map_err(|_| input("unittest start directory does not exist on a local filesystem"))?;
        if !project.is_dir()
            || !start.is_dir()
            || !start.starts_with(&project)
            || [&project, &start, &interpreter]
                .into_iter()
                .any(|path| path.to_str().is_none())
        {
            return Err(input(
                "select an existing UTF-8 project directory and a start directory inside it",
            ));
        }
        Ok(Self {
            project,
            start,
            interpreter,
            timeout: DEFAULT_TIMEOUT,
        })
    }

    pub fn timeout(mut self, deadline: Duration) -> Result<Self> {
        if !(MIN_TIMEOUT..=MAX_TIMEOUT).contains(&deadline) {
            return Err(input(
                "unittest timeout must be between 25 and 120000 milliseconds",
            ));
        }
        self.timeout = deadline;
        Ok(self)
    }

    /// Active discovery; CPython imports the selected project's modules.
    pub fn list(&self) -> Result<Vec<String>> {
        let result = self.invoke(Mode::List, &[])?;
        if result.suite_errors != 0 || result.rows.iter().any(|case| case.verdict.is_some()) {
            return Err(tool("malformed unittest discovery response"));
        }
        Ok(result.rows.into_iter().map(|case| case.id).collect())
    }

    /// Run all discovered unit cases, or only these literal exact IDs.
    pub fn run(&self, selected: &[String]) -> Result<TestReport> {
        self.report(Mode::Run, selected)
    }

    /// Rediscover live cases, filter by the previously failed exact IDs, and
    /// never route stored strings into import, path, shell or filter parsing.
    pub fn retry(&self, state: &RetryState) -> Result<TestReport> {
        state.validate(self)?;
        if state.failed().is_empty() {
            return Ok(TestReport::new(self, Vec::new(), 0));
        }
        self.report(Mode::Retry, state.failed())
    }

    fn report(&self, mode: Mode, selected: &[String]) -> Result<TestReport> {
        let result = self.invoke(mode, selected)?;
        if !selected.is_empty() {
            let expected: BTreeSet<_> = selected.iter().map(String::as_str).collect();
            let observed: BTreeSet<_> = result.rows.iter().map(|case| case.id.as_str()).collect();
            if expected != observed {
                return Err(tool(
                    "unittest returned a different set of test IDs than selected",
                ));
            }
        }
        let cases = result
            .rows
            .into_iter()
            .map(|case| {
                let verdict = case
                    .verdict
                    .ok_or_else(|| tool("unittest result is missing a status"))?;
                Ok(TestCase {
                    id: case.id,
                    verdict,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(TestReport::new(self, cases, result.suite_errors))
    }

    fn invoke(&self, mode: Mode, selected: &[String]) -> Result<Wire> {
        validate_ids(selected.iter().map(String::as_str))?;
        let local = paths::LocalPaths::new()
            .map_err(|_| tool("local unittest filesystem policy is unavailable"))?;
        let parent = local
            .canonical_local(&std::env::temp_dir())
            .map_err(|_| tool("local unittest temporary directory is unavailable"))?;
        if parent.starts_with(&self.project) {
            return Err(input(
                "unittest requires a local temporary directory outside the project",
            ));
        }
        let temp = tempfile::Builder::new()
            .prefix("forma-unittest-")
            .tempdir_in(parent)
            .map_err(|_| tool("cannot create an isolated unittest profile"))?;
        let private = local
            .canonical_local(temp.path())
            .and_then(|path| local.command_path(&path))
            .map_err(|_| tool("cannot establish an isolated unittest profile"))?;
        let cwd = local
            .command_path(&self.project)
            .map_err(|_| tool("unittest project path is unavailable"))?;
        let start = local
            .command_path(&self.start)
            .map_err(|_| tool("unittest start path is unavailable"))?;
        let request = serde_json::to_vec(&Request {
            mode,
            start: &start,
            selected,
        })
        .map_err(|_| input("cannot encode the explicit unittest selection"))?;
        if request.len() > MAX_RESULT {
            return Err(input("unittest selection exceeds 768 KiB"));
        }
        let spec = version_profile(&local, &self.interpreter, &private)
            .map_err(|_| tool("cannot prepare the isolated CPython command"))?
            .cwd(cwd)
            .args(["-I", "-S", "-B", "-c", WORKER])
            .stdin_bytes(&request)
            .map_err(|_| input("cannot deliver the explicit unittest selection"))?
            .capture_limit(MAX_RESULT)
            .timeout(self.timeout);
        let result = run(&spec)
            .map_err(|_| tool("could not start or supervise the selected local CPython"))?;
        if result.timed_out || result.cancelled {
            return Err(TestError {
                kind: ErrorKind::Timeout,
                message: "unittest operation exceeded its deadline or was cancelled",
            });
        }
        if !result.success() || result.stdout_truncated || result.stderr_truncated {
            return Err(tool(
                "CPython unittest worker did not produce a complete bounded result",
            ));
        }
        let wire: Wire = serde_json::from_slice(&result.stdout)
            .map_err(|_| tool("unrecognized structured unittest worker result"))?;
        if wire.format != PROTOCOL || wire.suite_errors > MAX_CASES {
            return Err(tool("invalid structured unittest worker result"));
        }
        if let Some(issue) = wire.issue {
            if !wire.rows.is_empty() || wire.suite_errors != 0 {
                return Err(tool("invalid incomplete unittest worker result"));
            }
            return Err(issue.error());
        }
        validate_ids(wire.rows.iter().map(|case| case.id.as_str()))
            .map_err(|_| tool("unittest worker returned invalid or duplicate case IDs"))?;
        Ok(wire)
    }
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum Mode {
    List,
    Run,
    Retry,
}

#[derive(Serialize)]
struct Request<'a> {
    mode: Mode,
    start: &'a Path,
    selected: &'a [String],
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Wire {
    format: String,
    issue: Option<Issue>,
    suite_errors: usize,
    rows: Vec<WireCase>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WireCase {
    id: String,
    verdict: Option<Verdict>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Issue {
    Interpreter,
    Input,
    Discovery,
    UnsupportedSuite,
    Limit,
    StaleSelection,
    Internal,
}

impl Issue {
    fn error(self) -> TestError {
        match self {
            Self::Interpreter => input("unittest requires the selected CPython 3.8 or later"),
            Self::Input => input("the selected unittest project or start directory is invalid"),
            Self::Discovery => {
                discovery("unittest discovery/import failed; no project output was retained")
            }
            Self::UnsupportedSuite => discovery(
                "unittest contains unsupported custom suites, case IDs, or indirect project paths",
            ),
            Self::Limit => tool("unittest discovery or report exceeded its fixed bounds"),
            Self::StaleSelection => {
                input("one or more exact unittest IDs are absent; no test cases ran")
            }
            Self::Internal => tool("unittest worker failed without a safe structured report"),
        }
    }
}

fn validate_ids<'a>(ids: impl Iterator<Item = &'a str>) -> Result<()> {
    let mut seen = BTreeSet::new();
    for id in ids {
        if seen.len() >= MAX_CASES || !safe_id(id) || !seen.insert(id) {
            return Err(input(
                "unittest selection has invalid, duplicate, or too many exact IDs",
            ));
        }
    }
    Ok(())
}

fn safe_id(id: &str) -> bool {
    if id.len() > MAX_ID_BYTES || !(3..=32).contains(&id.split('.').count()) {
        return false;
    }
    id.split('.').all(|segment| {
        let mut chars = segment.chars();
        chars.next().is_some_and(|c| c == '_' || c.is_alphabetic())
            && chars.all(|c| c == '_' || c.is_alphanumeric())
    })
}

fn cpython_binary_name(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    let name = name.to_ascii_lowercase();
    let name = if cfg!(windows) {
        name.strip_suffix(".exe").unwrap_or("")
    } else {
        &name
    };
    let Some(version) = name
        .strip_prefix("python")
        .or_else(|| name.strip_prefix("cpython"))
    else {
        return false;
    };
    if matches!(version, "" | "3") {
        return true;
    }
    let Some(minor) = version.strip_prefix("3.") else {
        return false;
    };
    let minor = minor
        .strip_suffix("td")
        .or_else(|| minor.strip_suffix("dt"))
        .or_else(|| minor.strip_suffix(['t', 'd']))
        .unwrap_or(minor);
    (1..=3).contains(&minor.len()) && minor.bytes().all(|byte| byte.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literal_ids_are_structural_unicode_not_import_or_cli_expressions() {
        assert!(safe_id("test_μέρος.Проверки.test_успех"));
        for id in [
            "x.y",
            "../a.py",
            "a.b.C[*]",
            "a.b.-q",
            "mod.C.test_\u{202e}",
            "a..b.c",
            "a.b.test_now(secret)",
        ] {
            assert!(!safe_id(id));
        }
        assert!(validate_ids(["a.b.c", "a.b.c"].into_iter()).is_err());
    }

    #[test]
    fn explicit_choices_still_reject_obvious_non_cpython_native_programs() {
        let ex = if cfg!(windows) {
            "python3.12.exe"
        } else {
            "python3.12"
        };
        assert!(cpython_binary_name(Path::new(ex)));
        assert!(!cpython_binary_name(Path::new("/bin/sh")));
        assert!(!cpython_binary_name(Path::new("cmd.exe")));
        assert!(!cpython_binary_name(Path::new("python2")));
    }

    #[test]
    fn wire_rejects_unknown_raw_result_fields_and_values() {
        assert!(serde_json::from_slice::<Wire>(br#"{"format":"forma.unittest/1","issue":null,"suite_errors":0,"rows":[{"id":"a.B.test_x","verdict":"passed","traceback":"omitted"}]}"#).is_err());
        assert!(serde_json::from_slice::<Wire>(br#"{"format":"forma.unittest/1","issue":null,"suite_errors":0,"rows":[{"id":"a.B.test_x","verdict":"unknown"}]}"#).is_err());
    }
}
