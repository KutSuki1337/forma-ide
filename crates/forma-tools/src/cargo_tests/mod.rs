//! Explicit, local Cargo/libtest operations. Detection only inspects the
//! chosen manifest. Discovery and execution are *trusted, active* operations:
//! even listing tests may run build scripts, proc macros, and test harnesses.
//! Uses Cargo's stable artifact JSON and stable libtest output, not nightly
//! JSON. Never interprets a program, arguments, or directory from retry state.

mod cli;
mod parse;
mod state;

pub use cli::cli;
pub use state::RetryState;

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fmt;
#[cfg(unix)]
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tempfile::TempDir;

use super::{run, CommandSpec, RunResult, MAX_CAPTURE_BYTES};

const MAX_TARGETS: usize = 128;
const MAX_CASES: usize = 10_000;
const MAX_NAME: usize = 4096;
const MAX_BATCH: usize = 32;
const MAX_BATCH_BYTES: usize = 8192;

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TestTarget {
    /// Exact Cargo package ID: disambiguates otherwise identical workspace tests.
    pub package_id: String,
    /// lib, bin, or test (integration harness).
    pub kind: String,
    pub name: String,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TestId {
    pub target: TestTarget,
    pub name: String,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum Verdict {
    Passed,
    Failed,
    Ignored,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct SourceLocation {
    /// As printed by rustc/libtest; not an instruction to open an external path.
    pub path: String,
    pub line: u32,
    pub column: u32,
}

#[derive(Debug)]
pub struct TestCase {
    pub id: TestId,
    pub verdict: Verdict,
    pub diagnostic: Option<String>,
    pub location: Option<SourceLocation>,
}

#[derive(Debug)]
pub struct TestReport {
    pub manifest: PathBuf,
    pub cases: Vec<TestCase>,
}

impl TestReport {
    pub fn failed(&self) -> impl Iterator<Item = &TestId> {
        self.cases
            .iter()
            .filter(|case| case.verdict == Verdict::Failed)
            .map(|case| &case.id)
    }

    pub fn retry_state(&self) -> RetryState {
        RetryState::from_report(self)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FailureKind {
    Input,
    Build,
    Tool,
}

#[derive(Debug)]
pub struct TestError {
    pub kind: FailureKind,
    pub message: String,
}

impl TestError {
    fn new(kind: FailureKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    fn input(message: impl Into<String>) -> Self {
        Self::new(FailureKind::Input, message)
    }

    fn tool(message: impl Into<String>) -> Self {
        Self::new(FailureKind::Tool, message)
    }
}

impl fmt::Display for TestError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(&self.message)
    }
}

impl std::error::Error for TestError {}

impl From<io::Error> for TestError {
    fn from(error: io::Error) -> Self {
        Self::tool(error.to_string())
    }
}

type Result<T> = std::result::Result<T, TestError>;

#[derive(Debug)]
pub struct CargoSuite {
    manifest: PathBuf,
}

impl CargoSuite {
    /// No executable is looked up or run. Does not search ancestor directories.
    pub fn detect(input: impl AsRef<Path>) -> io::Result<Option<Self>> {
        let input = input.as_ref();
        let candidate = if input.is_dir() {
            input.join("Cargo.toml")
        } else if input.file_name() == Some(OsStr::new("Cargo.toml")) {
            input.to_owned()
        } else {
            return Ok(None);
        };
        match candidate.metadata() {
            Ok(meta) if meta.is_file() => Ok(Some(Self {
                manifest: candidate.canonicalize()?,
            })),
            Ok(_) => Ok(None),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    }

    pub fn manifest(&self) -> &Path {
        &self.manifest
    }

    fn root(&self) -> &Path {
        // Canonical filename always has a parent.
        self.manifest
            .parent()
            .expect("manifest must have a parent directory")
    }

    pub fn discover(&self) -> Result<Vec<TestId>> {
        Session::new(self)?.discover()
    }

    /// Literal substring match against test names. No shell, wildcard, or
    /// libtest option is constructed from the user's filter.
    pub fn run(&self, filter: Option<&str>) -> Result<TestReport> {
        let session = Session::new(self)?;
        let mut ids = session.discover()?;
        if let Some(filter) = filter {
            ids.retain(|id| id.name.contains(filter));
            if ids.is_empty() {
                return Err(TestError::input(format!("no tests match {filter:?}")));
            }
        }
        session.run_ids(ids)
    }

    /// Rediscover the trusted project's tests; pass only *live*, exact IDs
    /// to Cargo. A stale/foreign report fails closed, never selecting all tests.
    pub fn retry(&self, previous: &RetryState) -> Result<TestReport> {
        previous.validate(self)?;
        if previous.failed().is_empty() {
            return Ok(TestReport {
                manifest: self.manifest.clone(),
                cases: Vec::new(),
            });
        }
        let session = Session::new(self)?;
        let live: BTreeSet<_> = session.discover()?.into_iter().collect();
        let mut ids = Vec::new();
        for saved in previous.failed() {
            let id = live.get(saved).ok_or_else(|| {
                TestError::input(format!(
                    "previously failed test is no longer present: {}",
                    saved.name
                ))
            })?;
            ids.push(id.clone());
        }
        session.run_ids(ids)
    }
}

struct Session<'a> {
    suite: &'a CargoSuite,
    cargo: PathBuf,
    /// Compiler output is isolated per operation; no target/ in the project.
    build: TempDir,
}

impl<'a> Session<'a> {
    fn new(suite: &'a CargoSuite) -> Result<Self> {
        let cargo = find_cargo(suite.root())?;
        let temp_parent = std::env::temp_dir().canonicalize()?;
        if temp_parent.starts_with(suite.root()) {
            return Err(TestError::input(
                "temporary build directory would be inside the project",
            ));
        }
        let build = tempfile::Builder::new()
            .prefix("forma-cargo-")
            .tempdir_in(temp_parent)?;
        Ok(Self {
            suite,
            cargo,
            build,
        })
    }

    fn base(&self) -> CommandSpec {
        CommandSpec::new(&self.cargo)
            .cwd(self.suite.root())
            .env("RUSTUP_AUTO_INSTALL", "0")
            .env("CARGO_NET_OFFLINE", "true")
            .args([
                "test",
                "--offline",
                "--locked",
                "--color",
                "never",
                "--manifest-path",
            ])
            .arg(self.suite.manifest())
            .arg("--target-dir")
            .arg(self.build.path())
            .capture_limit(MAX_CAPTURE_BYTES)
    }

    fn for_target(&self, target: &TestTarget) -> Result<CommandSpec> {
        let spec = self.base().arg("--package").arg(&target.package_id);
        Ok(match target.kind.as_str() {
            "lib" => spec.arg("--lib"),
            "bin" => spec.arg("--bin").arg(&target.name),
            "test" => spec.arg("--test").arg(&target.name),
            _ => return Err(TestError::tool("unsupported Cargo target kind")),
        })
    }

    fn discover(&self) -> Result<Vec<TestId>> {
        let build = run(&self
            .base()
            .args(["--tests", "--no-run", "--message-format=json"]))?;
        ensure_complete(&build)?;
        if !build.success() {
            return Err(TestError::new(
                FailureKind::Build,
                parse::build_failure(&build),
            ));
        }
        let targets = parse::artifacts(&build.stdout)?;
        let mut ids = BTreeSet::new();
        for target in targets {
            let listing = run(&self
                .for_target(&target)?
                .args(["--", "--list", "--format", "terse", "--color", "never"]))?;
            ensure_complete(&listing)?;
            if !listing.success() {
                return Err(TestError::tool(format!(
                    "test discovery failed for {}: {}",
                    target.name,
                    excerpt(&listing.stderr)
                )));
            }
            for name in parse::names(&listing.stdout)? {
                if ids.len() >= MAX_CASES {
                    return Err(TestError::tool("test count exceeds 10,000"));
                }
                if !ids.insert(TestId {
                    target: target.clone(),
                    name,
                }) {
                    return Err(TestError::tool("duplicate test name in one harness"));
                }
            }
        }
        Ok(ids.into_iter().collect())
    }

    fn run_ids(&self, ids: Vec<TestId>) -> Result<TestReport> {
        let mut groups: BTreeMap<TestTarget, Vec<String>> = BTreeMap::new();
        for id in ids {
            groups.entry(id.target).or_default().push(id.name);
        }
        let mut cases = Vec::new();
        for (target, names) in groups {
            let mut start = 0;
            while start < names.len() {
                // Bound argv length as well as case count on Windows.
                let mut end = start;
                let mut bytes = 0;
                while end < names.len() && end - start < MAX_BATCH {
                    let cost = names[end].len() + 1;
                    if end > start && bytes + cost > MAX_BATCH_BYTES {
                        break;
                    }
                    bytes += cost;
                    end += 1;
                }
                let selected = &names[start..end];
                let command = self
                    .for_target(&target)?
                    .args([
                        "--",
                        "--test-threads=1",
                        "--format",
                        "pretty",
                        "--color",
                        "never",
                        "--exact",
                        "--",
                    ])
                    .args(selected);
                let actual = run(&command)?;
                ensure_complete(&actual)?;
                cases.extend(parse::verdicts(&target, selected, &actual)?);
                start = end;
            }
        }
        Ok(TestReport {
            manifest: self.suite.manifest.clone(),
            cases,
        })
    }
}

/// Do not pick a cargo shim from the workspace or a relative PATH entry.
/// Keep the lexical absolute path (rustup proxies dispatch by executable name).
fn find_cargo(project_root: &Path) -> Result<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    for dir in std::env::split_paths(&path).filter(|entry| entry.is_absolute()) {
        let candidate = dir.join(format!("cargo{}", std::env::consts::EXE_SUFFIX));
        if dir.starts_with(project_root) || !candidate.is_file() {
            continue;
        }
        if let Ok(actual) = candidate.canonicalize() {
            if actual.starts_with(project_root) {
                continue;
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if fs::metadata(&actual)?.permissions().mode() & 0o111 == 0 {
                    continue;
                }
            }
            return Ok(candidate);
        }
    }
    Err(TestError::tool(
        "Cargo is not installed on a trusted absolute PATH entry",
    ))
}

fn ensure_complete(r: &RunResult) -> Result<()> {
    if r.timed_out || r.cancelled {
        return Err(TestError::tool("Cargo command timed out or was cancelled"));
    }
    if r.stdout_truncated || r.stderr_truncated {
        return Err(TestError::tool(
            "Cargo output exceeded capture limit or a writer did not close; results are incomplete",
        ));
    }
    Ok(())
}

pub(super) fn excerpt(bytes: &[u8]) -> String {
    const LIMIT: usize = 8192;
    if bytes.len() <= LIMIT {
        return String::from_utf8_lossy(bytes).trim().to_owned();
    }
    format!(
        "{}\n[…]\n{}",
        String::from_utf8_lossy(&bytes[..4096]).trim(),
        String::from_utf8_lossy(&bytes[bytes.len() - 4096..]).trim()
    )
}
