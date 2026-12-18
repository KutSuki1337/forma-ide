//! Shared bounded read-only native Git profile for explicit object inspection.
//! Nothing opens Git in the selected checkout. Its ordinary local object
//! directory is borrowed only after rejecting alternate/promisor layouts.

use std::fs::{self, Metadata};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use crate::toolchains::{paths::LocalPaths, version_profile};

use super::{parse, run, CommandSpec, RunResult};

const MAX_CONFIG_BYTES: u64 = 256 * 1024;
const MAX_LOOSE_OBJECTS: usize = 32_768;
const MAX_PACK_FILES: usize = 512;
const MAX_PATH_DIRS: usize = 64;
const SMALL_OUTPUT: usize = 4096;
const TOTAL_BUDGET: Duration = Duration::from_secs(8);
const COMMAND_BUDGET: Duration = Duration::from_secs(4);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ReadFailure {
    ToolUnavailable,
    PrivateProfileUnavailable,
    UnsupportedRepository,
    ShallowHistory,
    PartialHistory,
    ObjectStoreLimit,
    WrongObjectFormat,
    IncompleteHistory,
    RepositoryChanged,
    BudgetExceeded,
    OutputLimit,
}

use ReadFailure as Unavailable;
type Check<T> = Result<T, ReadFailure>;

pub(super) struct ReadRepository<'a> {
    budget: &'a Budget,
    layout: Layout<'a>,
    initial: Vec<(PathBuf, Stamp)>,
    directory: PathBuf,
    base: CommandSpec,
    config: CommandSpec,
    pub(super) width: usize,
    _scratch: tempfile::TempDir,
}

impl<'a> ReadRepository<'a> {
    pub(super) fn open(
        local: &'a LocalPaths,
        root: &Path,
        budget: &'a Budget,
        expected_width: Option<usize>,
    ) -> Check<Self> {
        let layout = Layout::new(local, root)?;
        let initial = layout.stamp(budget)?;
        let native = locate_native_git(local, root, budget)?;
        let parent = local
            .canonical_local(&std::env::temp_dir())
            .map_err(|_| Unavailable::PrivateProfileUnavailable)?;
        if parent.starts_with(root) {
            return Err(Unavailable::PrivateProfileUnavailable);
        }
        let scratch = tempfile::Builder::new()
            .prefix("forma-local-git-")
            .tempdir_in(parent)
            .map_err(|_| Unavailable::PrivateProfileUnavailable)?;
        let directory = local
            .canonical_local(scratch.path())
            .and_then(|path| local.command_path(&path))
            .map_err(|_| Unavailable::PrivateProfileUnavailable)?;
        let base = bare_profile(local, &native, &directory)?;
        let version = budget.run(base.clone().arg("--version"), SMALL_OUTPUT)?;
        if !version.success() || !parse::supports_no_fsmonitor(&version.stdout) {
            return Err(Unavailable::ToolUnavailable);
        }
        let config_path = local
            .command_path(&layout.config)
            .map_err(|_| Unavailable::UnsupportedRepository)?;
        let config = base.clone().args(["config", "--file"]).arg(config_path);
        let width = repository_format(config.clone(), budget)?;
        if expected_width.is_some_and(|expected| expected != width) {
            return Err(Unavailable::WrongObjectFormat);
        }
        if width == 64 {
            write_private_config(&directory, true)
                .map_err(|_| Unavailable::PrivateProfileUnavailable)?;
        }
        let objects = local
            .command_path(&layout.objects)
            .map_err(|_| Unavailable::UnsupportedRepository)?;
        Ok(Self {
            budget,
            layout,
            initial,
            directory,
            base: base.env("GIT_OBJECT_DIRECTORY", objects),
            config,
            width,
            _scratch: scratch,
        })
    }

    pub(super) fn command(&self) -> CommandSpec {
        self.base.clone()
    }

    /// Original project config is readable only as a stand-alone data file.
    /// Callers must supply --no-includes, and never expose its output as text.
    pub(super) fn config(&self) -> CommandSpec {
        self.config.clone()
    }

    pub(super) fn copy_index(&self, bytes: &[u8]) -> Check<()> {
        fs::write(self.directory.join("index"), bytes)
            .map_err(|_| Unavailable::PrivateProfileUnavailable)
    }

    pub(super) fn verify_store(&self) -> Check<()> {
        match self.layout.stamp(self.budget) {
            Ok(current) if current == self.initial => Ok(()),
            Err(Unavailable::BudgetExceeded) => Err(Unavailable::BudgetExceeded),
            _ => Err(Unavailable::RepositoryChanged),
        }
    }
}

pub(super) struct Budget(Instant);

impl Budget {
    pub(super) fn new() -> Self {
        Self(Instant::now())
    }

    pub(super) fn remaining(&self) -> Check<Duration> {
        let time = TOTAL_BUDGET.saturating_sub(self.0.elapsed());
        if time.is_zero() {
            Err(Unavailable::BudgetExceeded)
        } else {
            Ok(time)
        }
    }

    pub(super) fn run(&self, command: CommandSpec, capture: usize) -> Check<RunResult> {
        let command = command
            .timeout(self.remaining()?.min(COMMAND_BUDGET))
            .capture_limit(capture);
        let result = run(&command).map_err(|_| Unavailable::ToolUnavailable)?;
        if result.timed_out || result.cancelled {
            return Err(Unavailable::BudgetExceeded);
        }
        if result.stdout_truncated || result.stderr_truncated {
            return Err(Unavailable::OutputLimit);
        }
        Ok(result)
    }

    pub(super) fn object_output(&self, command: CommandSpec, capture: usize) -> Check<Vec<u8>> {
        let result = self.run(command, capture)?;
        if !result.success() || !result.stderr.is_empty() {
            return Err(Unavailable::IncompleteHistory);
        }
        Ok(result.stdout)
    }
}

fn locate_native_git(local: &LocalPaths, root: &Path, budget: &Budget) -> Check<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let dirs = std::env::split_paths(&path).take(MAX_PATH_DIRS);
    #[cfg(target_os = "macos")]
    let dirs = dirs.chain([
        PathBuf::from("/Library/Developer/CommandLineTools/usr/bin"),
        PathBuf::from("/Applications/Xcode.app/Contents/Developer/usr/bin"),
    ]);
    let name = format!("git{}", std::env::consts::EXE_SUFFIX);
    for dir in dirs.filter(|dir| dir.is_absolute() && !dir.starts_with(root)) {
        budget.remaining()?;
        // Unlike general Git discovery, this path never starts a wrapper or
        // an Apple developer tools installation launcher.
        let Ok(resolved) = local.plain_native_file(&dir.join(&name)) else {
            continue;
        };
        #[cfg(target_os = "macos")]
        if resolved == Path::new("/usr/bin/git") {
            continue;
        }
        if !resolved.starts_with(root) {
            return Ok(resolved);
        }
    }
    Err(Unavailable::ToolUnavailable)
}

fn bare_profile(local: &LocalPaths, executable: &Path, directory: &Path) -> Check<CommandSpec> {
    let write = || -> io::Result<()> {
        fs::create_dir(directory.join("refs"))?;
        fs::create_dir(directory.join("objects"))?;
        fs::write(directory.join("HEAD"), b"ref: refs/heads/forma-blame\n")?;
        fs::write(directory.join("empty-config"), [])?;
        write_private_config(directory, false)?;
        Ok(())
    };
    write().map_err(|_| Unavailable::PrivateProfileUnavailable)?;
    // The existing minimal/native process profile starts the binary without
    // an execvp shell fallback or user environment, and makes HOME/PATH private.
    let command = version_profile(local, executable, directory)
        .map_err(|_| Unavailable::PrivateProfileUnavailable)?;
    Ok(command
        .env("GIT_DIR", ".")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", directory.join("empty-config"))
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_ALLOW_PROTOCOL", "")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_LITERAL_PATHSPECS", "1"))
}

fn write_private_config(directory: &Path, sha256: bool) -> io::Result<()> {
    let (version, format) = if sha256 {
        (1, "[extensions]\n\tobjectFormat = sha256\n")
    } else {
        (0, "")
    };
    fs::write(
            directory.join("config"),
            format!(
                "[core]\n\trepositoryFormatVersion = {version}\n\tbare = true\n\tfsmonitor = false\n\tcommitGraph = false\n{format}[blame]\n\tshowRoot = true\n[diff]\n\talgorithm = myers\n\trenameLimit = 64\n[gc]\n\tauto = 0\n[maintenance]\n\tauto = false\n[protocol]\n\tallow = never\n"
            ),
        )
}

struct Layout<'a> {
    local: &'a LocalPaths,
    git: PathBuf,
    objects: PathBuf,
    config: PathBuf,
}

impl<'a> Layout<'a> {
    fn new(local: &'a LocalPaths, root: &Path) -> Check<Self> {
        let git = root.join(".git");
        let objects = git.join("objects");
        let config = git.join("config");
        if !root.is_dir() || checked_directory(local, &git)?.is_none() {
            return Err(Unavailable::UnsupportedRepository);
        }
        Ok(Self {
            local,
            git,
            objects,
            config,
        })
    }

    fn stamp(&self, budget: &Budget) -> Check<Vec<(PathBuf, Stamp)>> {
        budget.remaining()?;
        if present(&self.git.join("shallow"))? {
            return Err(Unavailable::ShallowHistory);
        }
        if present(&self.git.join("commondir"))? {
            return Err(Unavailable::UnsupportedRepository);
        }
        let info = self.git.join("info");
        if checked_directory(self.local, &info)?.is_some() && present(&info.join("grafts"))? {
            return Err(Unavailable::UnsupportedRepository);
        }
        let info = self.objects.join("info");
        let root = checked_directory(self.local, &self.objects)?
            .ok_or(Unavailable::UnsupportedRepository)?;
        if checked_directory(self.local, &info)?.is_some()
            && (present(&info.join("alternates"))? || present(&info.join("http-alternates"))?)
        {
            return Err(Unavailable::UnsupportedRepository);
        }
        let config = checked_file(self.local, &self.config)?;
        if config.len() > MAX_CONFIG_BYTES {
            return Err(Unavailable::UnsupportedRepository);
        }
        let mut stamp = vec![
            (self.config.clone(), Stamp::new(&config)?),
            (self.objects.clone(), Stamp::new(&root)?),
        ];
        let mut loose = 0;
        for (i, entry) in directory_entries(&self.objects)?.enumerate() {
            if i >= 258 {
                return Err(Unavailable::ObjectStoreLimit);
            }
            budget.remaining()?;
            let entry = entry.map_err(|_| Unavailable::IncompleteHistory)?;
            let name = entry.file_name();
            if name == "info" {
                continue;
            }
            let folder = entry.path();
            let Some(meta) = checked_directory(self.local, &folder)? else {
                return Err(Unavailable::IncompleteHistory);
            };
            stamp.push((folder.clone(), Stamp::new(&meta)?));
            if name == "pack" {
                for (i, file) in directory_entries(&folder)?.enumerate() {
                    if i >= MAX_PACK_FILES {
                        return Err(Unavailable::ObjectStoreLimit);
                    }
                    budget.remaining()?;
                    let file = file.map_err(|_| Unavailable::IncompleteHistory)?;
                    if file
                        .path()
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("promisor"))
                    {
                        return Err(Unavailable::PartialHistory);
                    }
                    let path = file.path();
                    stamp.push((path.clone(), Stamp::new(&checked_file(self.local, &path)?)?));
                }
                continue;
            }
            if !hex(name.as_encoded_bytes(), 2) {
                return Err(Unavailable::UnsupportedRepository);
            }
            for file in directory_entries(&folder)? {
                budget.remaining()?;
                loose += 1;
                if loose > MAX_LOOSE_OBJECTS {
                    return Err(Unavailable::ObjectStoreLimit);
                }
                let file = file.map_err(|_| Unavailable::IncompleteHistory)?;
                let name = file.file_name();
                let bytes = name.as_encoded_bytes();
                if !hex(bytes, 38) && !hex(bytes, 62) {
                    return Err(Unavailable::UnsupportedRepository);
                }
                #[cfg(unix)]
                if !file.file_type().is_ok_and(|kind| kind.is_file()) {
                    return Err(Unavailable::UnsupportedRepository);
                }
                #[cfg(windows)]
                plain_file(&file.path())?;
            }
        }
        stamp.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        Ok(stamp)
    }
}

#[derive(Eq, PartialEq)]
struct Stamp {
    modified: SystemTime,
    len: u64,
    #[cfg(unix)]
    file: (u64, u64),
}

impl Stamp {
    fn new(metadata: &Metadata) -> Check<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Ok(Self {
            modified: metadata
                .modified()
                .map_err(|_| Unavailable::IncompleteHistory)?,
            len: metadata.len(),
            #[cfg(unix)]
            file: (metadata.dev(), metadata.ino()),
        })
    }
}

fn directory_entries(path: &Path) -> Check<fs::ReadDir> {
    fs::read_dir(path).map_err(|_| Unavailable::IncompleteHistory)
}

fn metadata(path: &Path) -> Check<Option<Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(Unavailable::UnsupportedRepository),
    }
}

fn present(path: &Path) -> Check<bool> {
    metadata(path).map(|meta| meta.is_some())
}

fn checked_directory(local: &LocalPaths, path: &Path) -> Check<Option<Metadata>> {
    let resolved = local.canonical_local(path);
    let missing = matches!(&resolved, Err(error) if error.kind() == io::ErrorKind::NotFound);
    if missing && !present(path)? {
        return Ok(None);
    }
    if !matches!(resolved, Ok(ref actual) if actual == path) {
        return Err(Unavailable::UnsupportedRepository);
    }
    metadata(path)?
        .filter(|meta| meta.file_type().is_dir() && !reparse(meta))
        .map(Some)
        .ok_or(Unavailable::UnsupportedRepository)
}

fn checked_file(local: &LocalPaths, path: &Path) -> Check<Metadata> {
    if !matches!(local.canonical_local(path), Ok(ref actual) if actual == path) {
        return Err(Unavailable::UnsupportedRepository);
    }
    plain_file(path)
}

fn plain_file(path: &Path) -> Check<Metadata> {
    metadata(path)?
        .filter(|meta| meta.file_type().is_file() && !reparse(meta))
        .ok_or(Unavailable::UnsupportedRepository)
}

#[cfg(windows)]
fn reparse(meta: &Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    meta.file_attributes() & 0x400 != 0
}

#[cfg(not(windows))]
fn reparse(_: &Metadata) -> bool {
    false
}

fn repository_format(config: CommandSpec, budget: &Budget) -> Check<usize> {
    // No project configuration is applied to Git; query only this bounded
    // file, with includes off. Never copy or diagnose its arbitrary values.
    let query = config.clone().args([
        "--no-includes",
        "--name-only",
        "--get-regexp",
        r"^(extensions\.partialclone|remote\..+\.(promisor|partialclonefilter))$",
    ]);
    let result = budget.run(query, SMALL_OUTPUT)?;
    if result.success() && !result.stdout.is_empty() {
        return Err(Unavailable::PartialHistory);
    }
    if !missing_config(&result) {
        return Err(Unavailable::UnsupportedRepository);
    }
    let result = budget.run(
        config.args(["--no-includes", "--get", "extensions.objectformat"]),
        SMALL_OUTPUT,
    )?;
    let expected = if missing_config(&result) {
        40
    } else if result.success() && result.stderr.is_empty() {
        match line(&result.stdout) {
            b"sha1" => 40,
            b"sha256" => 64,
            _ => return Err(Unavailable::UnsupportedRepository),
        }
    } else {
        return Err(Unavailable::UnsupportedRepository);
    };
    Ok(expected)
}

pub(super) fn missing_config(result: &RunResult) -> bool {
    result.exit_code == Some(1) && result.stdout.is_empty() && result.stderr.is_empty()
}

#[derive(Eq, PartialEq)]
pub(super) enum ObjectKind {
    Blob,
    Commit,
    Other,
}

pub(super) fn object_info(
    base: &CommandSpec,
    budget: &Budget,
    oid: &str,
) -> Check<Option<(ObjectKind, u64)>> {
    let command = base
        .clone()
        .args([
            "cat-file",
            "--batch-check=%(objectname) %(objecttype) %(objectsize)",
        ])
        .stdin_bytes(format!("{oid}\n"))
        .map_err(|_| Unavailable::IncompleteHistory)?;
    let output = budget.object_output(command, SMALL_OUTPUT)?;
    parse_object_info(line(&output), oid)
}

pub(super) fn parse_object_info(row: &[u8], oid: &str) -> Check<Option<(ObjectKind, u64)>> {
    let mut fields = row.split(|&byte| byte == b' ');
    let same_oid = fields.next() == Some(oid.as_bytes());
    let kind = fields.next();
    if same_oid && kind == Some(b"missing") && fields.next().is_none() {
        return Ok(None);
    }
    let size = fields
        .next()
        .and_then(decimal)
        .filter(|_| same_oid && fields.next().is_none())
        .ok_or(Unavailable::IncompleteHistory)?;
    let kind = match kind {
        Some(b"blob") => ObjectKind::Blob,
        Some(b"commit") => ObjectKind::Commit,
        Some(b"tag" | b"tree") => ObjectKind::Other,
        _ => return Err(Unavailable::IncompleteHistory),
    };
    Ok(Some((kind, size)))
}

pub(super) fn line(output: &[u8]) -> &[u8] {
    strip_cr(output.strip_suffix(b"\n").unwrap_or(output))
}

pub(super) fn strip_cr(line: &[u8]) -> &[u8] {
    line.strip_suffix(b"\r").unwrap_or(line)
}

pub(super) fn decimal(bytes: &[u8]) -> Option<u64> {
    if bytes.is_empty() || !bytes.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(bytes).ok()?.parse().ok()
}

pub(super) fn hex(bytes: &[u8], len: usize) -> bool {
    bytes.len() == len
        && bytes
            .iter()
            .all(|&byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}
