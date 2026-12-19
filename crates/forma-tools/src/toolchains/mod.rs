//! Passive local tool inventory and explicitly selected bounded version probes.
//! Discovery never runs a candidate or reads project/user tool configurations.
//! A version probe runs only an explicitly trusted installed executable; it is
//! an isolated environment, not an operating-system sandbox for hostile code.

mod cli;
pub(crate) mod paths;
mod rust_targets;
#[cfg(test)]
mod tests;
mod versions;

pub use cli::cli;
pub use rust_targets::{
    rust_targets, RustTargetInventory, RustTargetProblem, RustTargetRow, RustTargetStatus,
};

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use crate::{run, CommandSpec, RunResult};

#[cfg(unix)]
pub(super) use paths::prepare_exact_unix_exec;

/// Check a direct absolute local path before later capability-relative I/O.
/// Refuses symbolic links, reparse points and remote mounts. This is a path
/// preflight, not a held file or permission to follow a later replacement.
pub fn direct_local_path(path: &Path) -> io::Result<PathBuf> {
    paths::LocalPaths::new()?.direct_local(path)
}

const MAX_DIRECTORIES: usize = 96;
const MAX_INSTALLED: usize = 48;
const MAX_CANDIDATES: usize = 192;
const OUTPUT_LIMIT: usize = 4096;
const TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Tool {
    Rustc,
    Cargo,
    Python,
    Cmake,
    Ninja,
    Make,
    Node,
    Npm,
}

impl Tool {
    pub const ALL: [Self; 8] = [
        Self::Rustc,
        Self::Cargo,
        Self::Python,
        Self::Cmake,
        Self::Ninja,
        Self::Make,
        Self::Node,
        Self::Npm,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::Rustc => "rustc",
            Self::Cargo => "cargo",
            Self::Python => "python",
            Self::Cmake => "cmake",
            Self::Ninja => "ninja",
            Self::Make => "make",
            Self::Node => "node",
            Self::Npm => "npm",
        }
    }

    fn names(self) -> &'static [&'static str] {
        match self {
            Self::Rustc => &["rustc"],
            Self::Cargo => &["cargo"],
            Self::Python => &["python3", "python"],
            Self::Cmake => &["cmake"],
            Self::Ninja => &["ninja", "ninja-build"],
            Self::Make => &["make", "gmake", "mingw32-make"],
            Self::Node => &["node", "nodejs"],
            Self::Npm => &[],
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CandidateOrigin {
    Path,
    InstalledRustToolchain,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CandidateKind {
    /// A matching pathname only; its executable format is unverified.
    ExecutableCandidate,
    /// Known shim or launcher. No direct version probe is allowed.
    ManagedLauncher,
    /// Invoke only with a separately selected native Node executable.
    NpmEntry,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Candidate {
    pub tool: Tool,
    /// An absolute discovered pathname; symlinks may resolve elsewhere locally.
    pub path: PathBuf,
    pub origin: CandidateOrigin,
    pub kind: CandidateKind,
}

#[derive(Clone, Debug, Default)]
pub struct Inventory {
    pub candidates: Vec<Candidate>,
    /// The bounded search stopped; this is not a full machine inventory.
    pub capped: bool,
}

/// Reads PATH and optional standard Rust installation paths, never executes a
/// tool, searches the project tree, enumerates arbitrary environment variables,
/// loads configuration or opens an installer. Relative PATH entries are skipped.
pub fn discover() -> io::Result<Inventory> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let rustup = std::env::var_os("RUSTUP_HOME")
        .map(PathBuf::from)
        .or_else(|| profile().map(|directory| directory.join(".rustup")));
    discover_in(&path, rustup.as_deref())
}

/// Useful for callers that already supply an explicit search list. No launch.
pub fn discover_in(path: &OsStr, rustup_home: Option<&Path>) -> io::Result<Inventory> {
    let local = paths::LocalPaths::new()?;
    let mut out = Inventory::default();
    if let Some(installed) = rustup_home
        .filter(|root| paths::local_absolute(root))
        .map(|root| root.join("toolchains"))
        .and_then(|root| local.canonical_local(&root).ok())
        .and_then(|root| fs::read_dir(root).ok())
    {
        let mut dirs = Vec::new();
        for (i, entry) in installed.enumerate() {
            if i >= MAX_INSTALLED {
                out.capped = true;
                break;
            }
            if let Ok(entry) = entry {
                dirs.push(entry.path().join("bin"));
            }
        }
        dirs.sort();
        for dir in dirs {
            for tool in [Tool::Rustc, Tool::Cargo] {
                out.register(
                    &local,
                    tool,
                    dir.join(native_name(tool.name())),
                    CandidateOrigin::InstalledRustToolchain,
                );
            }
        }
    }
    for (i, directory) in std::env::split_paths(path).enumerate() {
        if i >= MAX_DIRECTORIES || out.candidates.len() >= MAX_CANDIDATES {
            out.capped = true;
            break;
        }
        if !local.discovery_directory(&directory) {
            continue;
        }
        for tool in Tool::ALL {
            for name in tool.names() {
                out.register(
                    &local,
                    tool,
                    directory.join(native_name(name)),
                    CandidateOrigin::Path,
                );
            }
        }
        out.register(
            &local,
            Tool::Npm,
            directory.join(if cfg!(windows) { "npm.cmd" } else { "npm" }),
            CandidateOrigin::Path,
        );
        out.register(
            &local,
            Tool::Npm,
            directory.join("node_modules/npm/bin/npm-cli.js"),
            CandidateOrigin::Path,
        );
        if !cfg!(windows) {
            if let Some(parent) = directory.parent() {
                out.register(
                    &local,
                    Tool::Npm,
                    parent.join("lib/node_modules/npm/bin/npm-cli.js"),
                    CandidateOrigin::Path,
                );
            }
        }
    }
    Ok(out)
}

impl Inventory {
    fn register(
        &mut self,
        local: &paths::LocalPaths,
        tool: Tool,
        display: PathBuf,
        origin: CandidateOrigin,
    ) {
        if self.candidates.len() >= MAX_CANDIDATES {
            self.capped = true;
            return;
        }
        let Ok(resolved) = local.plain_file(&display) else {
            return;
        };
        let (path, kind) = if tool == Tool::Npm && paths::is_npm_entry(&resolved) {
            (resolved, CandidateKind::NpmEntry)
        } else if tool == Tool::Npm || paths::managed_launcher(tool, &display, &resolved) {
            (display, CandidateKind::ManagedLauncher)
        } else {
            (resolved, CandidateKind::ExecutableCandidate)
        };
        if self
            .candidates
            .iter()
            .any(|entry| entry.tool == tool && entry.path == path)
        {
            return;
        }
        self.candidates.push(Candidate {
            tool,
            path,
            origin,
            kind,
        });
    }
}

pub enum Selection<'a> {
    /// Explicit path of a native, directly executable installed tool.
    Executable { tool: Tool, path: &'a Path },
    /// Do not execute npm.cmd or an npm shebang. Both paths are explicit.
    Npm { node: &'a Path, entry: &'a Path },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Version {
    pub tool: Tool,
    /// Bounded numeric version and recognized pre-release markers only.
    pub number: String,
    /// A nonstandard or very long build suffix was not copied from the child.
    pub qualifier_omitted: bool,
}

/// Only use with a local executable the caller explicitly trusts. No PATH
/// lookup, shell, project current directory, install, or raw output reporting.
pub fn probe(selection: Selection<'_>) -> io::Result<Version> {
    let local = paths::LocalPaths::new()?;
    let (tool, executable, entry) = match selection {
        Selection::Executable {
            tool: Tool::Npm, ..
        } => {
            return Err(input(
                "select both the native Node executable and npm-cli.js",
            ))
        }
        Selection::Executable { tool, path } => (tool, local.native_binary(tool, path)?, None),
        Selection::Npm { node, entry } => {
            let node = local.native_binary(Tool::Node, node)?;
            let script = local.plain_file(entry)?;
            if !paths::is_npm_entry(&script) || fs::metadata(&script)?.len() > 512 * 1024 {
                return Err(input(
                    "select the installed local npm-cli.js entry, not npm.cmd or a shell wrapper",
                ));
            }
            (Tool::Npm, node, Some(script))
        }
    };
    let parent = local.canonical_local(&std::env::temp_dir())?;
    let profile = tempfile::Builder::new()
        .prefix("forma-version-")
        .tempdir_in(parent)?;
    let private = local.command_path(&local.canonical_local(profile.path())?)?;
    let mut command = version_profile(&local, &executable, &private)?;
    if let Some(script) = entry {
        command = npm_profile(
            command.arg("--").arg(local.command_path(&script)?),
            &private,
        )?;
    } else if tool == Tool::Python {
        command = command.args(["-I", "-S"]);
    }
    let outcome = run(&command.arg("--version"))?;
    read_outcome(tool, outcome)
}

fn npm_profile(command: CommandSpec, private: &Path) -> io::Result<CommandSpec> {
    // npm identifies settings by file path and rejects the same empty
    // source loaded at both scopes. Neither file belongs to the user.
    let user = private.join("empty-user-npmrc");
    let global = private.join("empty-global-npmrc");
    fs::write(&user, [])?;
    fs::write(&global, [])?;
    Ok(command
        .env("NPM_CONFIG_USERCONFIG", user)
        .env("NPM_CONFIG_GLOBALCONFIG", global)
        .env("NPM_CONFIG_CACHE", private.join("npm-cache"))
        .env("NPM_CONFIG_OFFLINE", "true")
        .env("NPM_CONFIG_UPDATE_NOTIFIER", "false")
        .env("NPM_CONFIG_AUDIT", "false")
        .env("NPM_CONFIG_LOGS_MAX", "0"))
}

pub(crate) fn version_profile(
    local: &paths::LocalPaths,
    executable: &Path,
    private: &Path,
) -> io::Result<CommandSpec> {
    let mut command = CommandSpec::new(local.command_path(executable)?)
        .cwd(private)
        .env("PATH", private)
        .env("HOME", private)
        .env("USERPROFILE", private)
        .env("APPDATA", private)
        .env("LOCALAPPDATA", private)
        .env("XDG_CONFIG_HOME", private)
        .env("XDG_CACHE_HOME", private)
        .env("XDG_DATA_HOME", private)
        .env("XDG_STATE_HOME", private)
        .env("TMPDIR", private)
        .env("TMP", private)
        .env("TEMP", private)
        .env("CARGO_HOME", private.join("cargo-home"))
        .env("RUSTUP_HOME", private.join("rustup-home"))
        .env("RUSTUP_AUTO_INSTALL", "0")
        .env("CARGO_NET_OFFLINE", "true")
        .env("LC_ALL", "C")
        .env("LANG", "C")
        .capture_limit(OUTPUT_LIMIT)
        .timeout(TIMEOUT);
    command.isolated_version = true;
    Ok(command)
}

pub(super) fn clear_version_environment(cmd: &mut Command) {
    cmd.env_clear();
    // These are OS installation paths, not profile/configuration locations.
    #[cfg(windows)]
    for name in ["SystemRoot", "WINDIR"] {
        let Ok(local) = paths::LocalPaths::new() else {
            continue;
        };
        if let Some(value) =
            std::env::var_os(name).filter(|path| local.discovery_directory(Path::new(path)))
        {
            cmd.env(name, value);
        }
    }
}

fn read_outcome(tool: Tool, result: RunResult) -> io::Result<Version> {
    if result.timed_out || result.cancelled {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "local tool version probe timed out",
        ));
    }
    if result.stdout_truncated || result.stderr_truncated {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "local tool version output exceeded its capture limit",
        ));
    }
    if !result.success() {
        return Err(io::Error::other(
            "local tool version command did not exit successfully",
        ));
    }
    versions::parse(tool, &result.stdout, &result.stderr).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "local tool did not report an unambiguous supported version",
        )
    })
}

fn native_name(name: &str) -> OsString {
    let mut name = OsString::from(name);
    if cfg!(windows) {
        name.push(".exe");
    }
    name
}

fn profile() -> Option<PathBuf> {
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .map(PathBuf::from)
        .filter(|path| paths::local_absolute(path))
}

fn input(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, reason)
}
