use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use super::{input, tool, validate_ids, PythonSuite, Result, TestReport, MAX_RESULT};
use crate::toolchains::paths::{local_absolute, LocalPaths};

const FORMAT: &str = "forma.unittest.failed-tests/1";

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RetryState {
    format: String,
    project: PathBuf,
    start: PathBuf,
    interpreter: PathBuf,
    failed: Vec<String>,
}

impl RetryState {
    pub fn from_report(suite: &PythonSuite, report: &TestReport) -> Result<Self> {
        if report.origin != suite.origin() {
            return Err(input(
                "unittest report belongs to a different project or interpreter",
            ));
        }
        if !report.complete() {
            return Err(input(
                "incomplete unittest results cannot replace saved retry state",
            ));
        }
        let state = Self {
            format: FORMAT.to_owned(),
            project: suite.project.clone(),
            start: suite.start.clone(),
            interpreter: suite.interpreter.clone(),
            failed: report.failed().map(str::to_owned).collect(),
        };
        state.validate(suite)?;
        Ok(state)
    }

    pub fn failed(&self) -> &[String] {
        &self.failed
    }

    pub(super) fn validate(&self, suite: &PythonSuite) -> Result<()> {
        if self.format != FORMAT
            || self.project != suite.project
            || self.start != suite.start
            || self.interpreter != suite.interpreter
        {
            return Err(input(
                "retry state is unsupported or belongs to a different unittest selection",
            ));
        }
        validate_ids(self.failed.iter().map(String::as_str))
    }

    pub fn load(suite: &PythonSuite, path: &Path) -> Result<Self> {
        let (_, state) = PreparedState::open(suite, path, true)?;
        state.ok_or_else(|| input("unittest retry state file is missing"))
    }
}

pub(super) struct PreparedState {
    path: PathBuf,
    existing: Option<Vec<u8>>,
}

impl PreparedState {
    /// Check the state destination before importing project code and bind the
    /// later replacement to exactly the existing state that was inspected.
    pub(super) fn open(
        suite: &PythonSuite,
        selected: &Path,
        required: bool,
    ) -> Result<(Self, Option<RetryState>)> {
        let path = state_path(suite, selected)?;
        let existing = read_if_present(&path)?;
        let parsed = match existing.as_ref() {
            Some(raw) => {
                let state: RetryState = serde_json::from_slice(raw)
                    .map_err(|_| input("unrecognized unittest retry state"))?;
                state.validate(suite)?;
                Some(state)
            }
            None if required => return Err(input("unittest retry state file is missing")),
            None => None,
        };
        Ok((Self { path, existing }, parsed))
    }

    pub(super) fn save(self, suite: &PythonSuite, state: &RetryState) -> Result<()> {
        state.validate(suite)?;
        if state_path(suite, &self.path)? != self.path
            || read_if_present(&self.path)? != self.existing
        {
            return Err(input("unittest retry state changed during this operation"));
        }
        let bytes = serde_json::to_vec_pretty(state)
            .map_err(|_| tool("cannot encode unittest retry state"))?;
        if bytes.len() + 1 > MAX_RESULT {
            return Err(input("unittest retry state exceeds 768 KiB"));
        }
        let parent = self
            .path
            .parent()
            .ok_or_else(|| input("unittest retry state has no directory"))?;
        let mut file = NamedTempFile::new_in(parent)
            .map_err(|_| tool("cannot prepare unittest retry state"))?;
        file.write_all(&bytes)
            .and_then(|_| file.write_all(b"\n"))
            .and_then(|_| file.as_file().sync_all())
            .map_err(|_| tool("cannot write the private unittest retry state"))?;
        if read_if_present(&self.path)? != self.existing {
            return Err(input("unittest retry state changed during this operation"));
        }
        if self.existing.is_some() {
            file.persist(&self.path)
                .map_err(|_| tool("cannot replace unittest retry state"))?;
        } else {
            file.persist_noclobber(&self.path)
                .map_err(|_| tool("cannot create unittest retry state"))?;
        }
        Ok(())
    }
}

fn state_path(suite: &PythonSuite, path: &Path) -> Result<PathBuf> {
    if !local_absolute(path) {
        return Err(input(
            "select an explicit absolute local unittest retry state file",
        ));
    }
    let name = path
        .file_name()
        .ok_or_else(|| input("unittest retry-state filename is missing"))?;
    let parent = path
        .parent()
        .ok_or_else(|| input("unittest retry-state directory is missing"))?;
    let local = LocalPaths::new()
        .map_err(|_| input("unittest retry-state local filesystem policy is unavailable"))?;
    let parent = local
        .canonical_local(parent)
        .map_err(|_| input("unittest retry-state directory must already exist locally"))?;
    if !parent.is_dir() || parent.starts_with(&suite.project) {
        return Err(input(
            "unittest retry state must stay outside the selected project directory",
        ));
    }
    Ok(parent.join(name))
}

fn read_if_present(path: &Path) -> Result<Option<Vec<u8>>> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(input("cannot inspect unittest retry state")),
    };
    if !metadata.file_type().is_file() || metadata.len() > MAX_RESULT as u64 {
        return Err(input(
            "unittest retry state must be a regular file no larger than 768 KiB",
        ));
    }
    let local = LocalPaths::new()
        .map_err(|_| input("unittest retry-state local filesystem policy is unavailable"))?;
    // Refuse leaf symlinks/reparse redirects, including a change after the
    // first metadata check. The canonical state directory was chosen above.
    if local.canonical_local(path).ok().as_deref() != Some(path) {
        return Err(input("unittest retry state must be a direct local file"));
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x0020_0000); // FILE_FLAG_OPEN_REPARSE_POINT
    }
    let file = options
        .open(path)
        .map_err(|_| input("cannot open unittest retry state"))?;
    let opened = file
        .metadata()
        .map_err(|_| input("cannot verify unittest retry state"))?;
    if !opened.file_type().is_file() || opened.len() > MAX_RESULT as u64 {
        return Err(input(
            "unittest retry state is no longer a bounded regular file",
        ));
    }
    let mut bytes = Vec::new();
    file.take(MAX_RESULT as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| input("cannot read unittest retry state"))?;
    if bytes.len() > MAX_RESULT {
        return Err(input("unittest retry state exceeds 768 KiB"));
    }
    Ok(Some(bytes))
}
