//! Explicit one-hunk staging into an owned index lock. Git computes the edit
//! ranges; this module validates them against exact byte snapshots before
//! replacing only the selected entry in a private index.

use std::fmt;
use std::fs::{self, Metadata, OpenOptions};
use std::io::{self, Read};
use std::ops::Range;
use std::path::Path;

use super::commit::{oid_line, read_index_file, Head, Lock, Snapshot};
use super::hooks::INDEX_HOOKS;
use super::index::{Blob, Selection};
use super::{
    complete, display_patch, execute, failed, input_error, local_path, parse, run, secrets,
    CommandSpec, GitPath, GitRepo, GIT_TIMEOUT,
};

const MAX_HUNK_FILE: usize = 512 * 1024;
const MAX_HUNK_DIFF: usize = 2 * 1024 * 1024;
const MAX_HUNKS: usize = 128;
const MAX_LINES: usize = 65_536;
const TOKEN_PREFIX: &str = "forma-hunk-v1-";
const ATTRS: [&str; 5] = ["filter", "working-tree-encoding", "ident", "eol", "diff"];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HunkSide {
    Stage,
    Unstage,
}

impl HunkSide {
    fn name(self) -> &'static str {
        match self {
            Self::Stage => "stage",
            Self::Unstage => "unstage",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HunkRange {
    /// A one-based line for a nonempty range. For an empty range, the
    /// insertion position is after this many existing lines.
    pub start: usize,
    pub lines: usize,
}

pub struct GitHunk {
    pub number: usize,
    pub old: HunkRange,
    pub new: HunkRange,
    pub confirmation: String,
    patch: Option<Vec<u8>>,
}

impl fmt::Debug for GitHunk {
    fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt.debug_struct("GitHunk")
            .field("number", &self.number)
            .field("old", &self.old)
            .field("new", &self.new)
            .finish_non_exhaustive()
    }
}

impl GitHunk {
    /// Explicit printable preview of this selected file's hunk only. Returns
    /// None when common credential patterns appear in the source versions.
    pub fn display_patch(&self) -> Option<String> {
        self.patch.as_deref().map(display_patch)
    }
}

#[derive(Debug)]
pub struct HunkPreview {
    pub path: GitPath,
    pub side: HunkSide,
    pub hunks: Vec<GitHunk>,
}

#[derive(Debug, Eq, PartialEq)]
pub struct HunkChange {
    pub path: GitPath,
    pub side: HunkSide,
    pub number: usize,
}

#[derive(Eq, PartialEq)]
struct WorkingFile {
    bytes: Vec<u8>,
    mode: u32,
}

struct ParsedHunk {
    old: HunkRange,
    new: HunkRange,
    old_bytes: Range<usize>,
    new_bytes: Range<usize>,
    patch: Vec<u8>,
}

struct Plan {
    snapshot: Snapshot,
    head: Head,
    file: Selection,
    working: WorkingFile,
    staged_blob: Blob,
    indexed: Vec<u8>,
    head_bytes: Vec<u8>,
    fingerprint: String,
    hunks: Vec<ParsedHunk>,
}

impl GitRepo {
    /// Preview bounded text hunks for one already-tracked file. Reads the
    /// worktree and a private copy of the exact index; never stages anything.
    pub fn preview_hunks(
        &self,
        side: HunkSide,
        selected: impl AsRef<Path>,
    ) -> io::Result<HunkPreview> {
        self.require_modern_git()?;
        self.require_hunk_layout()?;
        let index = self.read_index()?;
        let plan = self.prepare_hunks(side, selected.as_ref(), &index)?;
        self.verify_hunk_inputs(&plan, &index)?;
        let redact = [&plan.working.bytes, &plan.indexed, &plan.head_bytes]
            .into_iter()
            .any(|bytes| secrets::credential_bytes(bytes));
        let hunks = plan
            .hunks
            .into_iter()
            .enumerate()
            .map(|(i, hunk)| GitHunk {
                number: i + 1,
                old: hunk.old,
                new: hunk.new,
                confirmation: token(&plan.fingerprint, i + 1),
                patch: (!redact).then_some(hunk.patch),
            })
            .collect();
        Ok(HunkPreview {
            path: GitPath(plan.file.bytes),
            side,
            hunks,
        })
    }

    /// Apply exactly one numbered hunk from its matching preview to the index.
    /// A concurrent cooperating index writer cannot invalidate this operation:
    /// the real index is never opened for writing, only replaced atomically.
    pub fn apply_hunk(
        &self,
        side: HunkSide,
        selected: impl AsRef<Path>,
        number: usize,
        confirmation: &str,
    ) -> io::Result<HunkChange> {
        validate_token(confirmation, number)?;
        self.require_modern_git()?;
        self.require_hunk_layout()?;
        let mut lock = Lock::index(self)?;
        let initial = self.read_index()?;
        let plan = self.prepare_hunks(side, selected.as_ref(), &initial)?;
        let Some(hunk) = plan.hunks.get(number - 1) else {
            return Err(stale());
        };
        if token(&plan.fingerprint, number) != confirmation {
            return Err(stale());
        }
        let (remove, insert) = match side {
            HunkSide::Stage => (&hunk.old_bytes, &plan.working.bytes[hunk.new_bytes.clone()]),
            HunkSide::Unstage => (&hunk.new_bytes, &plan.head_bytes[hunk.old_bytes.clone()]),
        };
        let mut next = Vec::with_capacity(plan.indexed.len() - remove.len() + insert.len());
        next.extend_from_slice(&plan.indexed[..remove.start]);
        next.extend_from_slice(insert);
        next.extend_from_slice(&plan.indexed[remove.end..]);
        if next.len() > MAX_HUNK_FILE {
            return Err(input_error("resulting staged text exceeds the hunk limit"));
        }
        if side == HunkSide::Stage && secrets::credential_bytes(&next) {
            return Err(input_error(
                "hunk blocked: resulting staged text resembles a private credential",
            ));
        }
        self.verify_hunk_inputs(&plan, &initial)?;
        self.require_hunk_attributes(&plan.file, &plan.snapshot)?;

        let base = plan.snapshot.command(self.base());
        let temporary = plan.snapshot.temporary(base.clone());
        let oid = write_blob(temporary.clone(), &next)?;
        let update = temporary
            .clone()
            .args(["update-index", "--cacheinfo"])
            .arg(&plan.staged_blob.mode)
            .arg(&oid)
            .arg(&plan.file.argument);
        execute(&update, "prepare one selected index hunk")?;
        let entry = self
            .index_file_from(&plan.file, temporary)?
            .ok_or_else(malformed)?;
        if entry.mode != plan.staged_blob.mode || entry.oid != oid {
            return Err(malformed());
        }
        let data = read_index_file(&plan.snapshot.index)?;
        let real_index = self.git_dir.join("index");
        let metadata = fs::symlink_metadata(&real_index)?;
        if !metadata.file_type().is_file() {
            return Err(stale());
        }
        lock.prepare_replace(&data, metadata.permissions())?;
        self.verify_hunk_inputs(&plan, &initial)?;
        self.require_hunk_attributes(&plan.file, &plan.snapshot)?;
        if write_blob(base, &next)? != oid {
            return Err(malformed());
        }
        // A non-cooperating writer can still edit working bytes. Check again
        // immediately before promotion; the blob is always the frozen hunk.
        self.require_hunk_attributes(&plan.file, &plan.snapshot)?;
        self.verify_hunk_inputs(&plan, &initial)?;
        self.require_no_hooks(INDEX_HOOKS)?;
        lock.replace(&real_index)?;
        Ok(HunkChange {
            path: GitPath(plan.file.bytes),
            side,
            number,
        })
    }

    fn require_hunk_layout(&self) -> io::Result<()> {
        self.require_ordinary_layout()?;
        self.require_no_hooks(INDEX_HOOKS)?;
        match fs::symlink_metadata(self.git_dir.join("info/sparse-checkout")) {
            Ok(_) => Err(input_error(
                "use regular Git for a hunk in a sparse worktree",
            )),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }

    fn prepare_hunks(&self, side: HunkSide, selected: &Path, index: &[u8]) -> io::Result<Plan> {
        self.require_unsplit_index()?;
        let file = Selection::new(&self.root, selected)?;
        if !file.existing {
            return Err(ordinary_file());
        }
        if secrets::sensitive_path(&file.bytes) || secrets::credential_bytes(&file.bytes) {
            return Err(input_error(
                "selected path resembles private credential data",
            ));
        }
        let head = self.commit_head()?;
        let old = head.oid.as_deref().ok_or_else(ordinary_file)?;
        let snapshot = Snapshot::new(self, index)?;
        let base = snapshot.command(self.base());
        let private = snapshot.temporary(base.clone());
        let conflicts = execute(
            &private.clone().args(["ls-files", "--unmerged", "-z"]),
            "check unresolved index entries",
        )?;
        if !conflicts.is_empty() {
            return Err(input_error("resolve Git conflicts before selecting a hunk"));
        }
        let staged_blob = self
            .index_file_from(&file, private.clone())?
            .ok_or_else(ordinary_file)?;
        let head_blob = self.head_file_at(&file, old)?.ok_or_else(ordinary_file)?;
        if head_blob.mode != staged_blob.mode {
            return Err(input_error(
                "file mode changes cannot be applied as a text hunk",
            ));
        }
        let flags = execute(
            &private
                .clone()
                .args(["ls-files", "-v", "-z", "--"])
                .arg(&file.argument),
            "check exact index entry flags",
        )?;
        let fields: Vec<_> = parse::fields(&flags)?.collect();
        if !matches!(fields.as_slice(), [entry] if entry.strip_prefix(b"H ")==Some(&file.bytes)) {
            return Err(input_error(
                "skip-worktree or assume-unchanged entry cannot use hunk staging",
            ));
        }
        self.require_hunk_attributes(&file, &snapshot)?;
        let working = read_working(&self.root, &file, &staged_blob.mode)?;
        let indexed = read_blob(&base, &staged_blob.oid)?;
        let head_bytes = read_blob(&base, &head_blob.oid)?;
        let (before, after) = match side {
            HunkSide::Stage => (indexed.as_slice(), working.bytes.as_slice()),
            HunkSide::Unstage => (head_bytes.as_slice(), indexed.as_slice()),
        };
        let hunks = self.compute_hunks(&snapshot, before, after)?;
        let index_hash = oid_line(&execute(
            &base
                .clone()
                .args(["hash-object", "--no-filters", "--"])
                .arg(&snapshot.index),
            "bind exact hunk index",
        )?)?;
        let working_hash = oid_line(&execute(
            &base
                .clone()
                .args(["hash-object", "--stdin", "--no-filters"])
                .stdin_bytes(&working.bytes)?,
            "bind exact hunk worktree bytes",
        )?)?;
        let mut state = Vec::new();
        for field in [
            TOKEN_PREFIX.as_bytes(),
            self.root.as_os_str().as_encoded_bytes(),
            side.name().as_bytes(),
            head.branch.as_bytes(),
            old.as_bytes(),
            &file.bytes,
            index_hash.as_bytes(),
            working_hash.as_bytes(),
        ] {
            state.extend_from_slice(field);
            state.push(0);
        }
        state.extend_from_slice(&working.mode.to_be_bytes());
        // Binds the resulting selection even if a different installed Git
        // versions its diff heuristics between preview and confirmation.
        for hunk in &hunks {
            for i in [
                hunk.old.start,
                hunk.old.lines,
                hunk.new.start,
                hunk.new.lines,
            ] {
                state.extend_from_slice(&(i as u64).to_be_bytes());
            }
        }
        let fingerprint = oid_line(&execute(
            &base.args(["hash-object", "--stdin"]).stdin_bytes(state)?,
            "bind one-hunk preview",
        )?)?;
        Ok(Plan {
            snapshot,
            head,
            file,
            working,
            staged_blob,
            indexed,
            head_bytes,
            fingerprint,
            hunks,
        })
    }

    fn verify_hunk_inputs(&self, plan: &Plan, initial: &[u8]) -> io::Result<()> {
        self.require_ordinary_layout()?;
        self.verify_unchanged(&plan.head, initial)
            .map_err(|_| stale())?;
        let selected = Path::new(&plan.file.argument);
        let actual = Selection::new(&self.root, selected).map_err(|_| stale())?;
        let work =
            read_working(&self.root, &actual, &plan.staged_blob.mode).map_err(|_| stale())?;
        if work != plan.working {
            return Err(stale());
        }
        Ok(())
    }

    fn require_hunk_attributes(&self, file: &Selection, snapshot: &Snapshot) -> io::Result<()> {
        // Unlike inspection, this check must notice effective user and
        // system attributes so a bypassed conversion cannot silently stage
        // bytes. Read attribute tuples only; never load configured helpers.
        if [
            "GIT_CONFIG_GLOBAL",
            "GIT_CONFIG_SYSTEM",
            "GIT_CONFIG_COUNT",
            "GIT_CONFIG_PARAMETERS",
            "GIT_ATTR_SOURCE",
            "GIT_ATTR_NOSYSTEM",
        ]
        .iter()
        .any(|name| std::env::var_os(name).is_some())
        {
            return Err(input_error(
                "custom Git attribute/config environment is present; use regular Git for this hunk",
            ));
        }
        let effective = self.base_config(false).env("GIT_ATTR_NOSYSTEM", "0");
        let mut probe = snapshot.temporary(snapshot.command(effective));
        if let Some(directory) = std::env::var_os("XDG_CONFIG_HOME") {
            let directory = Path::new(&directory);
            if !directory.is_absolute() || local_path(directory).is_err() {
                return Err(input_error(
                    "Git attribute config directory is not a local absolute path",
                ));
            }
            probe = probe.env("XDG_CONFIG_HOME", directory);
        }
        // The raw text projection must not bypass an explicit project CRLF
        // safety check, even when no file attribute requests normalization.
        let safe_crlf = complete(run(&probe.clone().args([
            "config",
            "--includes",
            "--get",
            "core.safecrlf",
        ]))?)?;
        match safe_crlf.exit_code {
            Some(0)
                if safe_crlf.stderr.is_empty()
                    && !safe_crlf.stdout.contains(&0)
                    && matches!(
                        std::str::from_utf8(&safe_crlf.stdout)
                            .ok()
                            .map(str::trim)
                            .map(str::to_ascii_lowercase)
                            .as_deref(),
                        Some("false" | "no" | "off" | "0" | "warn")
                    ) => {}
            Some(1) if safe_crlf.stderr.is_empty() && safe_crlf.stdout.is_empty() => {}
            _ => {
                return Err(input_error(
                    "Git CRLF policy cannot be preserved by this exact text hunk; use regular Git",
                ))
            }
        }
        for cached in [false, true] {
            let mut command = probe.clone().arg("check-attr");
            if cached {
                command = command.arg("--cached");
            }
            let out = execute(
                &command.arg("-z").args(ATTRS).arg("--").arg(&file.argument),
                "check hunk filters and text attributes",
            )?;
            let tuples: Vec<_> = parse::fields(&out)?.collect();
            if tuples.len() != ATTRS.len() * 3 {
                return Err(malformed());
            }
            for (record, attr) in tuples.chunks_exact(3).zip(ATTRS) {
                if record[0] != file.bytes || record[1] != attr.as_bytes() {
                    return Err(malformed());
                }
                let allowed = match attr {
                    "diff" => matches!(record[2], b"set" | b"unspecified"),
                    _ => matches!(record[2], b"unset" | b"unspecified"),
                };
                if !allowed {
                    return Err(input_error("selected file has a content filter, conversion, or nonstandard diff attribute; use regular Git for this hunk"));
                }
            }
        }
        Ok(())
    }

    fn compute_hunks(
        &self,
        snapshot: &Snapshot,
        before: &[u8],
        after: &[u8],
    ) -> io::Result<Vec<ParsedHunk>> {
        if before == after {
            return Ok(Vec::new());
        }
        let directory = snapshot.directory();
        fs::write(directory.join("before.txt"), before)?;
        fs::write(directory.join("after.txt"), after)?;
        let command = CommandSpec::new(&self.executable)
            .cwd(directory)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env(
                "GIT_CONFIG_GLOBAL",
                if cfg!(windows) { "NUL" } else { "/dev/null" },
            )
            .env("GIT_ATTR_NOSYSTEM", "1")
            .env("GIT_TRACE", "0")
            .env("GIT_TRACE2", "0")
            .env("GIT_TRACE2_EVENT", "0")
            .env("GIT_TRACE2_PERF", "0")
            .env(
                "GIT_CEILING_DIRECTORIES",
                directory.parent().ok_or_else(malformed)?,
            )
            .env("LC_ALL", "C")
            .args([
                "--no-pager",
                "diff",
                "--no-index",
                "--patch",
                "--no-color",
                "--no-ext-diff",
                "--no-textconv",
                "--no-renames",
                "--no-indent-heuristic",
                "--diff-algorithm=myers",
                "--unified=3",
                "--text",
                "--",
                "before.txt",
                "after.txt",
            ])
            .timeout(GIT_TIMEOUT)
            .capture_limit(MAX_HUNK_DIFF);
        let outcome = complete(run(&command)?)?;
        if outcome.exit_code != Some(1) || !outcome.stderr.is_empty() {
            return Err(failed("compute isolated text hunks", &outcome));
        }
        parse_hunks(&outcome.stdout, before, after)
    }
}

fn token(hash: &str, number: usize) -> String {
    format!("{TOKEN_PREFIX}{hash}/{number}")
}

fn validate_token(value: &str, number: usize) -> io::Result<()> {
    let invalid =
        || input_error("supply the exact confirmation token for the selected hunk number");
    let (hash, suffix) = value
        .strip_prefix(TOKEN_PREFIX)
        .and_then(|value| value.split_once('/'))
        .ok_or_else(invalid)?;
    if !(1..=MAX_HUNKS).contains(&number)
        || suffix != number.to_string()
        || parse::object_id(hash.as_bytes()).is_err()
    {
        return Err(invalid());
    }
    Ok(())
}

fn stale() -> io::Error {
    input_error("hunk preview no longer matches file, branch, HEAD, or exact index; preview again")
}

fn ordinary_file() -> io::Error {
    input_error("select one ordinary file tracked at the same path in HEAD, index, and worktree; new files, renames and deletions require whole-file Git operations")
}

fn malformed() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "Git hunk or private index did not match the exact text snapshots",
    )
}

fn text(bytes: &[u8]) -> io::Result<()> {
    let source = std::str::from_utf8(bytes)
        .map_err(|_| input_error("hunk staging requires bounded UTF-8 text"))?;
    if source
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\n' | '\t'))
        || source
            .bytes()
            .filter(|&b| b == b'\n')
            .take(MAX_LINES + 1)
            .count()
            > MAX_LINES
    {
        return Err(input_error(
            "binary, CRLF/encoded, or oversized text cannot use exact hunk staging",
        ));
    }
    Ok(())
}

fn read_working(root: &Path, file: &Selection, expected_mode: &str) -> io::Result<WorkingFile> {
    if !file.existing {
        return Err(ordinary_file());
    }
    let path = root.join(&file.argument);
    if !path.canonicalize()?.starts_with(root) {
        return Err(ordinary_file());
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    }
    let candidate = options.open(path)?;
    let metadata = candidate.metadata()?;
    if !metadata.is_file() || metadata.len() > MAX_HUNK_FILE as u64 {
        return Err(input_error(
            "working file must be direct text no larger than 512 KiB",
        ));
    }
    let mode = worktree_mode(&metadata, expected_mode)?;
    let mut bytes = Vec::new();
    candidate
        .take(MAX_HUNK_FILE as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_HUNK_FILE {
        return Err(input_error("working file grew beyond the hunk limit"));
    }
    text(&bytes)?;
    Ok(WorkingFile { bytes, mode })
}

fn worktree_mode(metadata: &Metadata, expected: &str) -> io::Result<u32> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = metadata.permissions().mode() & 0o777;
        if (mode & 0o100 != 0) != (expected == "100755") {
            return Err(input_error(
                "working file executable mode differs from the index",
            ));
        }
        Ok(mode)
    }
    #[cfg(not(unix))]
    {
        let _ = expected;
        Ok(u32::from(metadata.permissions().readonly()))
    }
}

fn read_blob(command: &CommandSpec, oid: &str) -> io::Result<Vec<u8>> {
    let size = execute(
        &command.clone().args(["cat-file", "-s", oid]),
        "bound source blob",
    )?;
    let size = std::str::from_utf8(&size)
        .ok()
        .and_then(|size| size.trim().parse::<usize>().ok())
        .ok_or_else(malformed)?;
    if size > MAX_HUNK_FILE {
        return Err(input_error(
            "indexed or base blob exceeds the 512 KiB hunk limit",
        ));
    }
    let bytes = execute(
        &command
            .clone()
            .args(["cat-file", "blob", oid])
            .capture_limit(MAX_HUNK_FILE),
        "read exact source blob",
    )?;
    if bytes.len() != size {
        return Err(malformed());
    }
    text(&bytes)?;
    Ok(bytes)
}

fn write_blob(command: CommandSpec, bytes: &[u8]) -> io::Result<String> {
    oid_line(&execute(
        &command
            .args(["hash-object", "-w", "--no-filters", "--stdin"])
            .stdin_bytes(bytes)?,
        "materialize selected hunk blob",
    )?)
}

struct Lines<'a> {
    bytes: &'a [u8],
    offsets: Vec<usize>,
}

impl<'a> Lines<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        let mut offsets = vec![0];
        for line in bytes.split_inclusive(|&byte| byte == b'\n') {
            offsets.push(offsets.last().copied().unwrap_or_default() + line.len());
        }
        Self { bytes, offsets }
    }

    fn range(&self, range: HunkRange) -> io::Result<(usize, usize)> {
        let start = if range.lines == 0 {
            range.start
        } else {
            range.start.checked_sub(1).ok_or_else(malformed)?
        };
        let end = start.checked_add(range.lines).ok_or_else(malformed)?;
        if end >= self.offsets.len() {
            return Err(malformed());
        }
        Ok((start, end))
    }

    fn line(&self, index: usize) -> io::Result<&[u8]> {
        let start = *self.offsets.get(index).ok_or_else(malformed)?;
        let end = *self.offsets.get(index + 1).ok_or_else(malformed)?;
        Ok(&self.bytes[start..end])
    }
}

fn parse_hunks(patch: &[u8], before: &[u8], after: &[u8]) -> io::Result<Vec<ParsedHunk>> {
    let old = Lines::new(before);
    let new = Lines::new(after);
    let mut lines = patch.split_inclusive(|&b| b == b'\n').peekable();
    if !matches!(lines.next(), Some(line) if line.starts_with(b"diff --git ")) {
        return Err(malformed());
    }
    while lines.peek().is_some_and(|line| {
        line.starts_with(b"index ") || line.starts_with(b"--- ") || line.starts_with(b"+++ ")
    }) {
        lines.next();
    }
    let mut result = Vec::new();
    let (mut last_old, mut last_new) = (0, 0);
    while let Some(header) = lines.next() {
        if result.len() >= MAX_HUNKS {
            return Err(input_error(
                "selected file exceeds the 128 hunk preview limit",
            ));
        }
        let (left, right) = parse_header(header)?;
        let (start_old, end_old) = old.range(left)?;
        let (start_new, end_new) = new.range(right)?;
        let (old_start, old_end) = (old.offsets[start_old], old.offsets[end_old]);
        let (new_start, new_end) = (new.offsets[start_new], new.offsets[end_new]);
        if old_start < last_old
            || new_start < last_new
            || before[last_old..old_start] != after[last_new..new_start]
            || before[old_start..old_end] == after[new_start..new_end]
        {
            return Err(malformed());
        }
        let mut rendered = header.to_vec();
        let (mut l, mut r) = (start_old, start_new);
        let mut expect_marker = false;
        while let Some(line) = lines.next_if(|line| !line.starts_with(b"@@ ")) {
            rendered.extend_from_slice(line);
            if expect_marker {
                if line != b"\\ No newline at end of file\n" {
                    return Err(malformed());
                }
                expect_marker = false;
                continue;
            }
            let (&op, content) = line.split_first().ok_or_else(malformed)?;
            if !matches!(op, b' ' | b'-' | b'+') {
                return Err(malformed());
            }
            if matches!(op, b' ' | b'-') {
                if l >= end_old {
                    return Err(malformed());
                }
                expect_marker |= verify_line(old.line(l)?, content)?;
                l += 1;
            }
            if matches!(op, b' ' | b'+') {
                if r >= end_new {
                    return Err(malformed());
                }
                expect_marker |= verify_line(new.line(r)?, content)?;
                r += 1;
            }
        }
        if expect_marker || l != end_old || r != end_new {
            return Err(malformed());
        }
        result.push(ParsedHunk {
            old: left,
            new: right,
            old_bytes: old_start..old_end,
            new_bytes: new_start..new_end,
            patch: rendered,
        });
        (last_old, last_new) = (old_end, new_end);
    }
    if result.is_empty() || before[last_old..] != after[last_new..] {
        return Err(malformed());
    }
    Ok(result)
}

fn verify_line(exact: &[u8], shown: &[u8]) -> io::Result<bool> {
    if exact.ends_with(b"\n") {
        return (exact == shown).then_some(false).ok_or_else(malformed);
    }
    (shown.strip_suffix(b"\n") == Some(exact))
        .then_some(true)
        .ok_or_else(malformed)
}

fn parse_header(header: &[u8]) -> io::Result<(HunkRange, HunkRange)> {
    let line = header.strip_prefix(b"@@ -").ok_or_else(malformed)?;
    let (old, rest) = line.split_at(line.iter().position(|&b| b == b' ').ok_or_else(malformed)?);
    let rest = rest.strip_prefix(b" +").ok_or_else(malformed)?;
    let (new, suffix) = rest.split_at(rest.iter().position(|&b| b == b' ').ok_or_else(malformed)?);
    if !suffix.starts_with(b" @@") || !suffix.ends_with(b"\n") {
        return Err(malformed());
    }
    Ok((parse_range(old)?, parse_range(new)?))
}

fn parse_range(field: &[u8]) -> io::Result<HunkRange> {
    let parse = |bytes: &str| {
        if !bytes.is_empty() && bytes.bytes().all(|b| b.is_ascii_digit()) {
            bytes.parse().map_err(|_| malformed())
        } else {
            Err(malformed())
        }
    };
    let num = std::str::from_utf8(field).map_err(|_| malformed())?;
    Ok(if let Some((start, lines)) = num.split_once(',') {
        HunkRange {
            start: parse(start)?,
            lines: parse(lines)?,
        }
    } else {
        HunkRange {
            start: parse(num)?,
            lines: 1,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patch_body_and_uncovered_gap_must_match_exact_snapshots() {
        let patch = b"diff --git a/x b/y\n--- a/x\n+++ b/y\n@@ -1 +1 @@\n-old\n+new\n";
        assert_eq!(
            parse_hunks(patch, b"old\nunmodified\n", b"new\nunmodified\n")
                .unwrap()
                .len(),
            1
        );
        assert!(parse_hunks(patch, b"not-old\nunmodified\n", b"new\nunmodified\n").is_err());
        assert!(parse_hunks(patch, b"old\nunmodified\n", b"new\nhidden change\n").is_err());
    }
}
