//! Explicit local Git inspection and single-path index changes on a trusted ordinary worktree.
//! Detect does not run Git; status/log/diff are active local requests. No
//! network transports, hooks, external diff, text conversions or configured
//! clean/smudge/process filters. This is not a filesystem sandbox: Git still
//! interprets the trusted repository's ordinary object/configuration format.

mod blame;
mod branch_create;
mod branches;
mod cli;
mod commit;
mod graph;
mod hooks;
mod hunk;
mod index;
mod local_read;
mod parse;
mod secrets;
mod switch_preview;

pub use blame::{
    preview_blame, BlameLine, BlamePreview, BlameRange, BlameSnapshot, BlameUnavailable,
    MAX_BLAME_LINES,
};
pub use branch_create::{
    preview_branch_create, BranchCreatePreview, BranchCreateRefusal, BranchCreateReview,
};
pub use branches::{
    BranchHead, BranchListing, GitRef, LocalBranch, Tracking, TrackingUnavailable, Upstream,
    DEFAULT_BRANCH_LIMIT, MAX_BRANCH_LIMIT,
};
pub use cli::cli;
pub use commit::{CommitPreview, CommitReceipt};
pub use graph::{
    preview_graph, GitGraph, GraphEdge, GraphParent, GraphPreview, GraphSlot, GraphUnavailable,
    DEFAULT_GRAPH_LIMIT, MAX_GRAPH_EDGES, MAX_GRAPH_NODES, MAX_GRAPH_PARENTS,
};
pub use hunk::{GitHunk, HunkChange, HunkPreview, HunkRange, HunkSide};
pub use index::IndexChange;
pub use switch_preview::{
    preview_switch, SwitchIndex, SwitchPreview, SwitchReason, SwitchStatus, SwitchTarget,
    SwitchWorktree,
};

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::{run, CommandSpec, RunResult, MAX_CAPTURE_BYTES};

const MAX_PATH: usize = 8192;
const MAX_RECORDS: usize = 16_384;
const MAX_COMMITS: usize = 200;
const GIT_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_FILTER_DRIVERS: usize = 24;

/// Path bytes from a machine-readable Git output record. Never use these
/// bytes as permission to open a file; they are untrusted metadata.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct GitPath(Vec<u8>);

impl GitPath {
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    pub fn display(&self) -> String {
        parse::display(&self.0, false)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EntryKind {
    Tracked,
    RenameOrCopy,
    Unmerged,
    Untracked,
}

/// Index/working-tree codes are the two literal Git porcelain codes, e.g.,
/// `MM` for different staged and unstaged modifications to the same file.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StatusEntry {
    pub kind: EntryKind,
    pub index: char,
    pub worktree: char,
    pub path: GitPath,
    pub original_path: Option<GitPath>,
    pub similarity: Option<u8>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Status {
    pub branch: Option<GitPath>,
    pub detached: bool,
    /// None for an unborn branch, never substituted with an invented OID.
    pub head: Option<String>,
    pub entries: Vec<StatusEntry>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Commit {
    pub oid: String,
    pub parents: Vec<String>,
    pub unix_seconds: i64,
    pub subject: Vec<u8>,
}

impl Commit {
    pub fn display_subject(&self) -> String {
        parse::display(&self.subject, false)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DiffSide {
    Staged,
    Unstaged,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DiffEntry {
    pub path: GitPath,
    pub original_path: Option<GitPath>,
    /// None for binary data as reported by Git; no binary body is exposed.
    pub inserted: Option<u64>,
    pub deleted: Option<u64>,
}

impl DiffEntry {
    pub fn is_binary(&self) -> bool {
        self.inserted.is_none()
    }
}

/// Snapshot boundary for an explicit local read. Each method does its own
/// bounded Git request; different calls can see different concurrent edits.
pub struct GitRepo {
    root: PathBuf,
    command_dir: PathBuf,
    git_dir: PathBuf,
    executable: PathBuf,
}

impl GitRepo {
    /// Metadata-only: does not run Git, read config, or ascend automatically.
    pub fn detect(input: impl AsRef<Path>) -> io::Result<bool> {
        let path = input.as_ref().join(".git");
        match fs::symlink_metadata(path) {
            Ok(meta) => Ok(meta.file_type().is_dir()),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                Ok(false)
            }
            Err(e) => Err(e),
        }
    }

    /// The caller explicitly selects/trusts the exact ordinary local worktree.
    /// This does not execute a child. Linked, bare, and nested subdirectory
    /// selections are intentionally not interpreted as another repository.
    pub fn open(input: impl AsRef<Path>) -> io::Result<Self> {
        let requested = input.as_ref();
        local_path(requested)?;
        let root = requested.canonicalize()?;
        local_path(&root)?;
        if !root.is_dir() || !Self::detect(&root)? {
            return Err(input_error(
                "select the root of a trusted ordinary Git worktree with a real .git directory",
            ));
        }
        let git_dir = root.join(".git");
        #[cfg(windows)]
        let command_dir = git_windows_directory(&root)?;
        #[cfg(not(windows))]
        let command_dir = root.clone();
        let executable = locate_git(&root)?;
        Ok(Self {
            root,
            command_dir,
            git_dir,
            executable,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn status(&self) -> io::Result<Status> {
        let command = self.read_command()?.args([
            "status",
            "--porcelain=v2",
            "-z",
            "--branch",
            "--no-ahead-behind",
            "--untracked-files=normal",
            "--renames",
            "--ignore-submodules=all",
        ]);
        parse::status(&execute(&command, "status")?)
    }

    pub fn log(&self, count: usize) -> io::Result<Vec<Commit>> {
        if !(1..=MAX_COMMITS).contains(&count) {
            return Err(input_error("Git log count must be between 1 and 200"));
        }
        self.require_modern_git()?;
        let Some(head) = self.head_oid()? else {
            return Ok(Vec::new());
        };
        let command = self
            .base()
            .args([
                "log",
                "-z",
                "--no-color",
                "--no-show-signature",
                "--no-notes",
                "--no-patch",
                "--decorate=no",
                "--encoding=UTF-8",
                "--format=tformat:%H%x00%P%x00%ct%x00%s",
            ])
            .arg(format!("--max-count={count}"))
            .arg(head)
            .arg("--");
        parse::log(&execute(&command, "log")?)
    }

    /// Binary rows return None/None. Renames have both paths. Untracked files
    /// appear in status, not diff (standard Git behavior).
    pub fn diff_summary(&self, side: DiffSide) -> io::Result<Vec<DiffEntry>> {
        let command = self
            .diff_command(side)?
            .arg("--numstat")
            .arg("-z")
            .arg("--");
        parse::diff(&execute(&command, "diff summary")?)
    }

    /// Native Git patch bytes. Do not send raw patch bytes to a terminal;
    /// use [`display_patch`] before user-facing rendering.
    pub fn diff_patch(&self, side: DiffSide) -> io::Result<Vec<u8>> {
        let command = self.diff_command(side)?.args(["--patch", "--"]);
        execute(&command, "diff")
    }

    fn head_oid(&self) -> io::Result<Option<String>> {
        let command = self
            .base()
            .args(["rev-parse", "--verify", "--quiet", "HEAD"]);
        let head = complete(run(&command)?)?;
        if head.exit_code == Some(1) && head.stdout.is_empty() && head.stderr.is_empty() {
            return Ok(None);
        }
        if !head.success() {
            return Err(failed("resolve HEAD", &head));
        }
        let bytes = head.stdout.strip_suffix(b"\n").unwrap_or(&head.stdout);
        parse::object_id(bytes.strip_suffix(b"\r").unwrap_or(bytes)).map(Some)
    }

    fn diff_command(&self, side: DiffSide) -> io::Result<CommandSpec> {
        let mut command = self.read_command()?.args([
            "diff",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--no-relative",
            "--ignore-submodules=all",
            "--find-renames=50%",
            "--diff-algorithm=myers",
        ]);
        if side == DiffSide::Staged {
            command = command.arg("--cached");
        }
        Ok(command)
    }

    fn base(&self) -> CommandSpec {
        self.base_pathnames().arg("--literal-pathspecs")
    }

    fn base_pathnames(&self) -> CommandSpec {
        self.base_config(true)
    }

    fn base_config(&self, isolated_config: bool) -> CommandSpec {
        let command = CommandSpec::new(&self.executable)
            .cwd(&self.command_dir)
            .env("GIT_ATTR_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_ALLOW_PROTOCOL", "")
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_TRACE", "0")
            .env("GIT_TRACE2", "0")
            .env("GIT_TRACE2_EVENT", "0")
            .env("GIT_TRACE2_PERF", "0")
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .args(["--no-pager", "--git-dir"])
            // Resolve these fixed selectors from our verified cwd. Passing
            // Rust's verbatim absolute paths here breaks Git for Windows.
            .arg(self.git_dir.file_name().expect("direct .git directory"))
            .args(["--work-tree", "."])
            .args([
                "-c",
                "core.fsmonitor=false",
                "-c",
                "core.untrackedCache=false",
                "-c",
                "credential.helper=",
                "-c",
                "protocol.allow=never",
                "-c",
                "diff.renameLimit=500",
                "-c",
                "log.showSignature=false",
                "-c",
                "color.ui=false",
                "-c",
                "core.quotepath=false",
            ])
            .timeout(GIT_TIMEOUT)
            .capture_limit(MAX_CAPTURE_BYTES);
        if isolated_config {
            command.env("GIT_CONFIG_NOSYSTEM", "1").env(
                "GIT_CONFIG_GLOBAL",
                if cfg!(windows) { "NUL" } else { "/dev/null" },
            )
        } else {
            command
        }
    }

    fn require_modern_git(&self) -> io::Result<()> {
        // Older versions can execute a file named "false" when given a
        // boolean core.fsmonitor override. Do not start repository operations
        // unless its trusted Git binary understands disabling the hook.
        let version = execute(&self.base().arg("--version"), "version check")?;
        if !parse::supports_no_fsmonitor(&version) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "local Git inspection requires Git 2.36 or later",
            ));
        }
        Ok(())
    }

    fn read_command(&self) -> io::Result<CommandSpec> {
        self.require_modern_git()?;
        self.read_command_for_verified_git()
    }

    fn read_command_for_verified_git(&self) -> io::Result<CommandSpec> {
        // Git status/diff may apply "clean" filters when inspecting unstaged
        // changes. Inspect *only effective key names*, never filter commands,
        // URLs or configuration values; neutralize those drivers explicitly.
        let config = self.base().args([
            "config",
            "--includes",
            "--null",
            "--name-only",
            "--get-regexp",
            r"^filter\..+\.(clean|smudge|process|required)$",
        ]);
        let outcome = complete(run(&config)?)?;
        if outcome.exit_code == Some(1) && outcome.stdout.is_empty() && outcome.stderr.is_empty() {
            return Ok(self.base());
        }
        if !outcome.success() {
            return Err(failed("inspect local filter declarations", &outcome));
        }
        let mut drivers = BTreeSet::new();
        for key in parse::fields(&outcome.stdout)? {
            let key = std::str::from_utf8(key)
                .map_err(|_| input_error("unsupported non-Unicode Git filter declaration"))?;
            let (driver, _) = key
                .strip_prefix("filter.")
                .and_then(|tail| tail.rsplit_once('.'))
                .ok_or_else(|| input_error("invalid Git filter declaration"))?;
            if driver.is_empty()
                || driver.len() > 64
                || !driver
                    .bytes()
                    .all(|n| n.is_ascii_alphanumeric() || matches!(n, b'_' | b'.' | b'-'))
            {
                return Err(input_error(
                    "unsupported Git filter name; refusing to run configured helpers",
                ));
            }
            drivers.insert(driver);
            if drivers.len() > MAX_FILTER_DRIVERS {
                return Err(input_error(
                    "too many Git filter declarations to disable safely",
                ));
            }
        }
        let mut command = self.base();
        for driver in drivers {
            for setting in ["clean=", "process=", "smudge=", "required=false"] {
                command = command.arg("-c").arg(format!("filter.{driver}.{setting}"));
            }
        }
        Ok(command)
    }
}

/// A printable, multiline preview with raw escape and direction controls
/// represented visibly rather than forwarded to the terminal.
pub fn display_patch(bytes: &[u8]) -> String {
    parse::display(bytes, true)
}

fn local_path(path: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        if let Some(Component::Prefix(prefix)) = path.components().next() {
            if !matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)) {
                return Err(input_error("Git worktree must be a local drive path"));
            }
        }
    }
    #[cfg(not(windows))]
    let _ = path;
    Ok(())
}

#[cfg(windows)]
fn git_windows_directory(canonical: &Path) -> io::Result<PathBuf> {
    use std::ffi::OsString;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::path::{Component, Prefix};

    let Some(Component::Prefix(prefix)) = canonical.components().next() else {
        return Err(input_error(
            "Git working directory is not an absolute local drive path",
        ));
    };
    match prefix.kind() {
        Prefix::Disk(_) if canonical.is_absolute() => Ok(canonical.to_owned()),
        Prefix::VerbatimDisk(_) => {
            let wide: Vec<_> = canonical.as_os_str().encode_wide().skip(4).collect();
            let conventional = PathBuf::from(OsString::from_wide(&wide));
            if !conventional.is_absolute()
                || !matches!(conventional.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_)))
            {
                return Err(input_error(
                    "Git working directory has no conventional local drive spelling",
                ));
            }
            // Removing the prefix can change how Win32 interprets case,
            // special names, trailing dots/spaces or junctions. Never pass
            // a cwd that no longer resolves to the same validated root.
            if conventional.canonicalize()? != canonical {
                return Err(input_error(
                    "Git working directory changes meaning without the verbatim path prefix",
                ));
            }
            Ok(conventional)
        }
        _ => Err(input_error(
            "Git working directory must not be a UNC or device path",
        )),
    }
}

fn locate_git(root: &Path) -> io::Result<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    for dir in std::env::split_paths(&path).filter(|p| p.is_absolute()) {
        let candidate = dir.join(format!("git{}", std::env::consts::EXE_SUFFIX));
        if dir.starts_with(root) || local_path(&candidate).is_err() || !candidate.is_file() {
            continue;
        }
        let Ok(resolved) = candidate.canonicalize() else {
            continue;
        };
        if resolved.starts_with(root) || local_path(&resolved).is_err() {
            continue;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if fs::metadata(&resolved)?.permissions().mode() & 0o111 == 0 {
                continue;
            }
        }
        return Ok(candidate);
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "Git is not installed on a trusted absolute PATH entry",
    ))
}

fn complete(outcome: RunResult) -> io::Result<RunResult> {
    if outcome.timed_out || outcome.cancelled {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "local Git inspection timed out",
        ));
    }
    if outcome.stdout_truncated || outcome.stderr_truncated {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "local Git output exceeds capture limit or is incomplete",
        ));
    }
    Ok(outcome)
}

fn failed(operation: &'static str, outcome: &RunResult) -> io::Error {
    // Don't print raw stderr: config errors can include credentials or URLs.
    io::Error::other(format!(
        "local Git {operation} failed (exit {:?})",
        outcome.exit_code
    ))
}

fn execute(command: &CommandSpec, operation: &'static str) -> io::Result<Vec<u8>> {
    let outcome = complete(run(command)?)?;
    if !outcome.success() {
        return Err(failed(operation, &outcome));
    }
    Ok(outcome.stdout)
}

fn input_error(text: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, text)
}
