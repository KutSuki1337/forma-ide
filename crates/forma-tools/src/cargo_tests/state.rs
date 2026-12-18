use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use super::{CargoSuite, Result, TestError, TestId, TestReport, MAX_CASES, MAX_NAME};

const FORMAT: &str = "forma.cargo.failed-tests/1";
const MAX_STATE: u64 = 2 * 1024 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RetryState {
    format: String,
    manifest: PathBuf,
    failed: Vec<TestId>,
}

impl RetryState {
    pub(super) fn from_report(report: &TestReport) -> Self {
        Self {
            format: FORMAT.to_owned(),
            manifest: report.manifest.clone(),
            failed: report.failed().cloned().collect(),
        }
    }

    pub fn failed(&self) -> &[TestId] {
        &self.failed
    }

    pub(super) fn validate(&self, suite: &CargoSuite) -> Result<()> {
        if self.format != FORMAT || self.manifest != suite.manifest {
            return Err(TestError::input(
                "retry state is unsupported or belongs to a different project",
            ));
        }
        if self.failed.len() > MAX_CASES {
            return Err(TestError::input("too many test IDs in retry state"));
        }
        let mut unique = BTreeSet::new();
        for id in &self.failed {
            if [&id.name, &id.target.name, &id.target.package_id]
                .iter()
                .any(|s| s.is_empty() || s.len() > MAX_NAME || s.chars().any(|c| c.is_control()))
                || !matches!(id.target.kind.as_str(), "lib" | "bin" | "test")
                || !unique.insert(id)
            {
                return Err(TestError::input(
                    "invalid or duplicate test ID in retry state",
                ));
            }
        }
        Ok(())
    }

    /// The caller explicitly chooses a file outside the selected project.
    /// Never overwrite symlinks, devices, directories, or unrelated files.
    pub fn load(suite: &CargoSuite, path: impl AsRef<Path>) -> Result<Self> {
        let path = checked_path(suite, path.as_ref())?;
        let meta = fs::symlink_metadata(&path)
            .map_err(|e| TestError::input(format!("cannot read retry state: {e}")))?;
        if !meta.file_type().is_file() || meta.len() > MAX_STATE {
            return Err(TestError::input(
                "retry state must be a regular file no larger than 2 MiB",
            ));
        }
        let mut bytes = Vec::new();
        File::open(path)?
            .take(MAX_STATE + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_STATE {
            return Err(TestError::input("retry state grew beyond 2 MiB"));
        }
        let state: Self = serde_json::from_slice(&bytes)
            .map_err(|_| TestError::input("unrecognized retry-state file"))?;
        state.validate(suite)?;
        Ok(state)
    }

    pub fn save(&self, suite: &CargoSuite, path: impl AsRef<Path>) -> Result<()> {
        self.validate(suite)?;
        let path = checked_path(suite, path.as_ref())?;
        let exists = match fs::symlink_metadata(&path) {
            Ok(_) => {
                Self::load(suite, &path)?;
                true
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => false,
            Err(err) => return Err(err.into()),
        };
        let bytes =
            serde_json::to_vec_pretty(self).map_err(|err| TestError::input(err.to_string()))?;
        if bytes.len() as u64 + 1 > MAX_STATE {
            return Err(TestError::input("retry state exceeds 2 MiB"));
        }
        let mut tmp = NamedTempFile::new_in(path.parent().expect("checked parent"))?;
        tmp.write_all(&bytes)?;
        tmp.write_all(b"\n")?;
        tmp.as_file().sync_all()?;
        if exists {
            tmp.persist(&path)
                .map_err(|err| TestError::tool(err.to_string()))?;
        } else {
            tmp.persist_noclobber(&path)
                .map_err(|err| TestError::tool(err.to_string()))?;
        }
        Ok(())
    }
}

pub(super) fn checked_path(suite: &CargoSuite, path: &Path) -> Result<PathBuf> {
    let filename = path
        .file_name()
        .ok_or_else(|| TestError::input("retry-state filename is missing"))?;
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let dir = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    let dir = dir
        .canonicalize()
        .map_err(|e| TestError::input(format!("retry-state directory must already exist: {e}")))?;
    if !dir.is_dir() || dir.starts_with(suite.root()) {
        return Err(TestError::input(
            "retry-state file must be outside the selected project directory",
        ));
    }
    Ok(dir.join(filename))
}
