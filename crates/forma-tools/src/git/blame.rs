//! Opt-in blame of one immutable committed blob, never of the working copy.
//! Native Git runs in a private bare profile. Only the validated local object
//! directory is borrowed; the project's index, refs, mailmap, attributes,
//! diff drivers, hooks and include files are not used as execution inputs.

use std::io;
use std::path::{Component, Path, PathBuf};

use crate::toolchains::paths::LocalPaths;

use super::local_read::{
    decimal, hex, object_info, strip_cr, Budget, ObjectKind, ReadFailure, ReadRepository,
};
use super::{input_error, parse, CommandSpec, MAX_PATH};

pub const MAX_BLAME_LINES: u32 = 200;
const MAX_BLOB_BYTES: usize = 256 * 1024;
const MAX_FILE_LINES: u32 = 65_536;
const MAX_INCREMENTAL_OUTPUT: usize = 512 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BlameRange {
    first: u32,
    last: u32,
}

impl BlameRange {
    /// Inclusive, one-based Git line numbers. No open, regex or function ranges.
    pub fn new(first: u32, last: u32) -> io::Result<Self> {
        if first == 0 || last < first || last - first >= MAX_BLAME_LINES {
            return Err(input_error(
                "select an inclusive one-based Git blame range of at most 200 lines",
            ));
        }
        Ok(Self { first, last })
    }

    pub fn first(self) -> u32 {
        self.first
    }

    pub fn last(self) -> u32 {
        self.last
    }

    fn len(self) -> usize {
        (self.last - self.first + 1) as usize
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BlameLine {
    pub line: u32,
    pub original_line: u32,
    pub commit_oid: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BlameSnapshot {
    pub commit_oid: String,
    pub blob_oid: String,
    pub file_lines: u32,
    pub range: BlameRange,
    pub lines: Vec<BlameLine>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BlamePreview {
    Snapshot(BlameSnapshot),
    Unavailable(BlameUnavailable),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BlameUnavailable {
    ToolUnavailable,
    PrivateProfileUnavailable,
    UnsupportedRepository,
    ShallowHistory,
    PartialHistory,
    ObjectStoreLimit,
    CommitAbsent,
    NotACommit,
    PathAbsent,
    NotOrdinaryFile,
    FileLimit,
    NotText,
    RangeOutsideFile,
    IncompleteHistory,
    RepositoryChanged,
    BudgetExceeded,
    OutputLimit,
}

impl BlameUnavailable {
    /// Stable, non-content-derived status for CLI and UI use.
    pub fn code(self) -> &'static str {
        match self {
            Self::ToolUnavailable => "local-git-unavailable",
            Self::PrivateProfileUnavailable => "private-profile-unavailable",
            Self::UnsupportedRepository => "unsupported-repository",
            Self::ShallowHistory => "shallow-history",
            Self::PartialHistory => "partial-history",
            Self::ObjectStoreLimit => "object-store-limit",
            Self::CommitAbsent => "commit-absent",
            Self::NotACommit => "not-a-commit",
            Self::PathAbsent => "path-absent-at-commit",
            Self::NotOrdinaryFile => "not-an-ordinary-file",
            Self::FileLimit => "file-limit",
            Self::NotText => "not-supported-utf8-text",
            Self::RangeOutsideFile => "range-outside-file",
            Self::IncompleteHistory => "incomplete-local-history",
            Self::RepositoryChanged => "local-object-store-changed",
            Self::BudgetExceeded => "local-blame-budget-exceeded",
            Self::OutputLimit => "local-blame-output-limit",
        }
    }
}

/// Compute blame for an explicit full SHA-1/SHA-256 commit OID and exact
/// relative tree path in a trusted ordinary local repository. No revision
/// name expansion, worktree inspection or networking. Git still interprets
/// local object data with the user's permissions; this is not an OS sandbox.
/// No line content or free-form metadata enters the returned model.
pub fn preview_blame(
    repo: impl AsRef<Path>,
    commit: &str,
    range: BlameRange,
    selected: impl AsRef<Path>,
) -> io::Result<BlamePreview> {
    let oid = parse::object_id(commit.as_bytes())
        .ok()
        .filter(|oid| !oid.bytes().all(|byte| byte == b'0'))
        .ok_or_else(|| input_error("select one full nonzero Git commit OID (40 or 64 hex digits)"))?
        .to_ascii_lowercase();
    let path = selected_path(selected.as_ref())?;
    let repo = std::path::absolute(repo.as_ref())?;
    Ok(match inspect(repo, oid, path, range) {
        Ok(snapshot) => BlamePreview::Snapshot(snapshot),
        Err(reason) => BlamePreview::Unavailable(reason),
    })
}

impl From<ReadFailure> for BlameUnavailable {
    fn from(reason: ReadFailure) -> Self {
        match reason {
            ReadFailure::ToolUnavailable => Self::ToolUnavailable,
            ReadFailure::PrivateProfileUnavailable => Self::PrivateProfileUnavailable,
            ReadFailure::UnsupportedRepository => Self::UnsupportedRepository,
            ReadFailure::ShallowHistory => Self::ShallowHistory,
            ReadFailure::PartialHistory => Self::PartialHistory,
            ReadFailure::ObjectStoreLimit => Self::ObjectStoreLimit,
            ReadFailure::WrongObjectFormat => Self::CommitAbsent,
            ReadFailure::IncompleteHistory => Self::IncompleteHistory,
            ReadFailure::RepositoryChanged => Self::RepositoryChanged,
            ReadFailure::BudgetExceeded => Self::BudgetExceeded,
            ReadFailure::OutputLimit => Self::OutputLimit,
        }
    }
}

use BlameUnavailable as Unavailable;
type Check<T> = Result<T, Unavailable>;

fn inspect(repo: PathBuf, oid: String, path: String, range: BlameRange) -> Check<BlameSnapshot> {
    let budget = Budget::new();
    let local = LocalPaths::new().map_err(|_| Unavailable::UnsupportedRepository)?;
    let root = local
        .canonical_local(&repo)
        .map_err(|_| Unavailable::UnsupportedRepository)?;
    let profile = ReadRepository::open(&local, &root, &budget, Some(oid.len()))?;
    let result = snapshot(profile.command(), &budget, oid, &path, range);
    profile.verify_store()?;
    result
}

fn selected_path(path: &Path) -> io::Result<String> {
    let invalid = || input_error("select one exact relative UTF-8 path in the committed tree");
    let spelling = path.to_str().ok_or_else(invalid)?;
    #[cfg(windows)]
    let spelling = spelling.replace('\\', "/");
    if spelling.is_empty() || spelling.len() > MAX_PATH || spelling.as_bytes().contains(&0) {
        return Err(invalid());
    }
    let mut parts = Vec::new();
    for component in path.components() {
        let Component::Normal(name) = component else {
            return Err(invalid());
        };
        let name = name.to_str().ok_or_else(invalid)?;
        if name.eq_ignore_ascii_case(".git") {
            return Err(invalid());
        }
        parts.push(name);
    }
    if parts.join("/") != spelling {
        return Err(invalid());
    }
    Ok(spelling.to_string())
}

fn snapshot(
    base: CommandSpec,
    budget: &Budget,
    commit_oid: String,
    path: &str,
    range: BlameRange,
) -> Check<BlameSnapshot> {
    match object_info(&base, budget, &commit_oid)? {
        None => return Err(Unavailable::CommitAbsent),
        Some((kind, _)) if kind != ObjectKind::Commit => return Err(Unavailable::NotACommit),
        _ => {}
    }
    let tree = budget.object_output(
        base.clone()
            .args(["ls-tree", "--full-tree", "-z", &commit_oid, "--", path]),
        MAX_PATH + 128,
    )?;
    let blob_oid = tree_blob(&tree, path, commit_oid.len())?;
    let file_lines = {
        let Some((ObjectKind::Blob, size)) = object_info(&base, budget, &blob_oid)? else {
            return Err(Unavailable::IncompleteHistory);
        };
        if size > MAX_BLOB_BYTES as u64 {
            return Err(Unavailable::FileLimit);
        }
        let bytes = budget.object_output(
            base.clone().args(["cat-file", "blob", &blob_oid]),
            MAX_BLOB_BYTES,
        )?;
        if bytes.len() as u64 != size {
            return Err(Unavailable::IncompleteHistory);
        }
        text_lines(&bytes)?
    };
    if range.last > file_lines {
        return Err(Unavailable::RangeOutsideFile);
    }
    let selection = format!("-L{},{}", range.first, range.last);
    let out = budget.object_output(
        base.args([
            "blame",
            "--incremental",
            "--no-textconv",
            &selection,
            &commit_oid,
            "--",
            path,
        ]),
        MAX_INCREMENTAL_OUTPUT,
    )?;
    Ok(BlameSnapshot {
        lines: incremental(&out, range, commit_oid.len())?,
        commit_oid,
        blob_oid,
        file_lines,
        range,
    })
}

fn tree_blob(output: &[u8], path: &str, width: usize) -> Check<String> {
    if output.is_empty() {
        return Err(Unavailable::PathAbsent);
    }
    let mut fields = parse::fields(output).map_err(|_| Unavailable::IncompleteHistory)?;
    let record = fields.next().ok_or(Unavailable::IncompleteHistory)?;
    let tab = record
        .iter()
        .position(|&byte| byte == b'\t')
        .ok_or(Unavailable::IncompleteHistory)?;
    if &record[tab + 1..] != path.as_bytes() || fields.next().is_some() {
        return Err(Unavailable::IncompleteHistory);
    }
    let mut head = record[..tab].split(|&byte| byte == b' ');
    if !matches!(head.next(), Some(b"100644" | b"100755")) || head.next() != Some(b"blob") {
        return Err(Unavailable::NotOrdinaryFile);
    }
    let oid = head.next().ok_or(Unavailable::IncompleteHistory)?;
    if !hex(oid, width) || head.next().is_some() {
        return Err(Unavailable::IncompleteHistory);
    }
    parse::object_id(oid).map_err(|_| Unavailable::IncompleteHistory)
}

fn text_lines(bytes: &[u8]) -> Check<u32> {
    let text = std::str::from_utf8(bytes).map_err(|_| Unavailable::NotText)?;
    if text
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\t' | '\r' | '\n'))
    {
        return Err(Unavailable::NotText);
    }
    let lines = bytes.iter().filter(|&&byte| byte == b'\n').count()
        + usize::from(!bytes.is_empty() && bytes.last() != Some(&b'\n'));
    if lines > MAX_FILE_LINES as usize {
        return Err(Unavailable::FileLimit);
    }
    Ok(lines as u32)
}

fn incremental(output: &[u8], range: BlameRange, width: usize) -> Check<Vec<BlameLine>> {
    let output = output
        .strip_suffix(b"\n")
        .ok_or(Unavailable::IncompleteHistory)?;
    let mut records = output.split(|&byte| byte == b'\n').map(strip_cr);
    let mut rows = vec![None; range.len()];
    while let Some(header) = records.next() {
        let mut fields = header.split(|&byte| byte == b' ');
        let oid = fields.next().ok_or(Unavailable::IncompleteHistory)?;
        let original = fields.next().and_then(positive);
        let first = fields.next().and_then(positive);
        let count = fields.next().and_then(positive);
        let (Some(original), Some(first), Some(count)) = (original, first, count) else {
            return Err(Unavailable::IncompleteHistory);
        };
        if !hex(oid, width)
            || oid.iter().all(|&b| b == b'0')
            || fields.next().is_some()
            || first < range.first
            || first
                .checked_add(count - 1)
                .is_none_or(|end| end > range.last)
            || original.checked_add(count - 1).is_none()
        {
            return Err(Unavailable::IncompleteHistory);
        }
        loop {
            let metadata = records.next().ok_or(Unavailable::IncompleteHistory)?;
            let name = metadata.split(|&b| b == b' ').next().unwrap_or_default();
            if !name.is_empty() && name.iter().all(|b| b.is_ascii_lowercase() || *b == b'-') {
                match name {
                    // A boundary or ignored attribution is not an exact result.
                    b"boundary" | b"ignored" | b"unblamable" => {
                        return Err(Unavailable::IncompleteHistory)
                    }
                    b"filename" if metadata.len() > b"filename ".len() => break,
                    // Ignore (do not copy) all author, mail, summary and path metadata.
                    _ => {}
                }
            } else {
                return Err(Unavailable::IncompleteHistory);
            }
        }
        let commit_oid = parse::object_id(oid).map_err(|_| Unavailable::IncompleteHistory)?;
        for offset in 0..count {
            let line = first + offset;
            let slot = &mut rows[(line - range.first) as usize];
            if slot.is_some() {
                return Err(Unavailable::IncompleteHistory);
            }
            *slot = Some(BlameLine {
                line,
                original_line: original + offset,
                commit_oid: commit_oid.clone(),
            });
        }
    }
    rows.into_iter()
        .collect::<Option<_>>()
        .ok_or(Unavailable::IncompleteHistory)
}

fn positive(bytes: &[u8]) -> Option<u32> {
    u32::try_from(decimal(bytes)?)
        .ok()
        .filter(|&value| value > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "1111111111111111111111111111111111111111";
    const B: &str = "2222222222222222222222222222222222222222";

    #[test]
    fn validates_exact_coverage_even_when_groups_arrive_out_of_order() {
        let range = BlameRange::new(2, 4).unwrap();
        let output = format!(
            "{A} 8 4 1\nauthor dropped\nauthor-mail dropped\nsummary dropped\nfilename dropped\n{B} 1 2 2\nfuture-field dropped\nfilename dropped\n"
        );
        let lines = incremental(output.as_bytes(), range, 40).unwrap();
        assert_eq!(lines[0].line, 2);
        assert_eq!(lines[0].original_line, 1);
        assert_eq!(lines[0].commit_oid, B);
        assert_eq!(lines[1].line, 3);
        assert_eq!(lines[2].line, 4);
        assert_eq!(lines[2].original_line, 8);
        assert_eq!(lines[2].commit_oid, A);
    }

    #[test]
    fn refuses_overlap_gap_overflow_truncation_and_unverified_boundary() {
        let range = BlameRange::new(2, 3).unwrap();
        for output in [
            format!("{A} 1 2 2\nfilename a\n{B} 1 3 1\nfilename b\n"),
            format!("{A} 1 2 1\nfilename a\n"),
            format!("{A} 4294967295 2 2\nfilename a\n"),
            format!("{A} 1 2 2\nfilename a"),
            format!("{A} 1 2 2\nsummary no final record\n"),
            format!("{A} 1 2 2\nboundary\nfilename a\n"),
            format!("{A} 1 2 2\n\tline contents should never arrive\nfilename a\n"),
        ] {
            assert_eq!(
                incremental(output.as_bytes(), range, 40),
                Err(Unavailable::IncompleteHistory)
            );
        }
    }
}
