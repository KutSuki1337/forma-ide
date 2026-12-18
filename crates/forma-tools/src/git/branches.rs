//! Read-only branch metadata. Ref names are metadata, never file paths. A
//! tracking count is exact only for the two reported local commit tips; this
//! implementation does not ask a remote about its current state.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

use super::{
    complete, execute, failed, input_error, parse, run, secrets, CommandSpec, GitRepo, RunResult,
};

pub const DEFAULT_BRANCH_LIMIT: usize = 50;
pub const MAX_BRANCH_LIMIT: usize = 200;
const MAX_REF_BYTES: usize = 1024;
const MAX_BRANCH_OUTPUT: usize = 1024 * 1024;
const MAX_TRACKED_ROWS: usize = 16;
const MAX_PACK_FILES: usize = 512;
const MAX_DIFFERENCE: u32 = 10_000;
const GRAPH_BUDGET: Duration = Duration::from_secs(5);
const GRAPH_COMMAND_TIMEOUT: Duration = Duration::from_millis(1250);
const GRAPH_OUTPUT: usize = 4096;

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct GitRef(Vec<u8>);

impl GitRef {
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    pub fn display(&self) -> String {
        display_ref(&self.0)
    }

    /// Display a `refs/heads/` name in its usual short form. Other ref
    /// namespaces are deliberately not shortened or conflated with branches.
    pub fn display_branch(&self) -> String {
        display_ref(self.0.strip_prefix(b"refs/heads/").unwrap_or(&self.0))
    }

    fn local_branch(&self) -> bool {
        self.0.starts_with(b"refs/heads/")
    }
}

fn display_ref(value: &[u8]) -> String {
    if secrets::credential_bytes(value)
        || value
            .split(|&byte| byte == b'/')
            .any(secrets::credential_bytes)
    {
        "(reference name withheld)".to_owned()
    } else {
        parse::display(value, false)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BranchHead {
    Attached { branch: GitRef, oid: String },
    Detached { oid: String },
    Unborn { branch: GitRef },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TrackingUnavailable {
    MissingLocalRef,
    UnverifiedLocalRef,
    UnsupportedRef,
    UnverifiableHistory,
    DifferenceLimit,
    ComparisonBudget,
}

impl TrackingUnavailable {
    pub fn label(self) -> &'static str {
        match self {
            Self::MissingLocalRef => "upstream ref absent locally",
            Self::UnverifiedLocalRef => "upstream ref could not be verified locally",
            Self::UnsupportedRef => "unsupported local ref layout",
            Self::UnverifiableHistory => "incomplete or unsupported local history",
            Self::DifferenceLimit => "local history difference exceeds limit",
            Self::ComparisonBudget => "local comparison budget exhausted",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Tracking {
    Exact { ahead: u32, behind: u32 },
    Unavailable(TrackingUnavailable),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Upstream {
    /// A locally mapped tracking-ref name, not a remote connection.
    pub reference: GitRef,
    /// The exact upstream tip used in a local comparison, if verified.
    pub local_oid: Option<String>,
    pub tracking: Tracking,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LocalBranch {
    pub reference: GitRef,
    pub oid: String,
    pub current: bool,
    pub symbolic_target: Option<GitRef>,
    pub upstream: Option<Upstream>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BranchListing {
    /// Head is shown separately even when its branch falls outside the limit.
    pub head: BranchHead,
    /// Sorted by the full local ref name. Not an ordered switch selection.
    pub branches: Vec<LocalBranch>,
    pub more: bool,
}

struct HistoryBudget {
    start: Instant,
}

impl HistoryBudget {
    fn new() -> Self {
        Self {
            start: Instant::now(),
        }
    }

    fn run(&self, command: CommandSpec) -> io::Result<Option<RunResult>> {
        let remaining = GRAPH_BUDGET.saturating_sub(self.start.elapsed());
        if remaining.is_zero() {
            return Ok(None);
        }
        run(&command
            .timeout(remaining.min(GRAPH_COMMAND_TIMEOUT))
            .capture_limit(GRAPH_OUTPUT))
        .map(Some)
    }
}

#[derive(Clone)]
enum VerifiedRef {
    Present(String),
    Unavailable(TrackingUnavailable),
}

impl GitRepo {
    /// List actual local branch refs without opening the index/worktree, running
    /// hooks or contacting a remote. The repo must be explicitly trusted, as
    /// for the other local Git actions. Counts are bounded and may be absent.
    pub fn branches(&self, limit: usize) -> io::Result<BranchListing> {
        if !(1..=MAX_BRANCH_LIMIT).contains(&limit) {
            return Err(input_error("Git branch limit must be between 1 and 200"));
        }
        if !absent(&self.git_dir.join("commondir")) {
            return Err(input_error(
                "branch listing requires an ordinary worktree without a linked Git directory",
            ));
        }
        self.require_modern_git()?;
        let head = self.branch_head()?;
        let command = self
            .branch_read()
            .args(["for-each-ref", "--sort=refname"])
            .arg(format!("--count={}", limit + 1))
            // Deliberately omit upstream:track and object/commit metadata
            // atoms, which can read or traverse object data implicitly.
            .args([
                "--format=%(refname)%00%(objectname)%00%(upstream)%00%(symref)%00",
                "--",
                "refs/heads/",
            ])
            .capture_limit(MAX_BRANCH_OUTPUT);
        let mut branches = parse_branches(&execute(&command, "list local branches")?, limit + 1)?;
        let more = branches.len() > limit;
        branches.truncate(limit);
        for branch in &mut branches {
            if let BranchHead::Attached {
                branch: current,
                oid,
            } = &head
            {
                if current == &branch.reference {
                    if oid != &branch.oid {
                        return Err(changed_head());
                    }
                    branch.current = true;
                }
            }
        }
        if branches.iter().any(|branch| branch.upstream.is_some()) {
            self.fill_tracking(&mut branches);
        }
        // Independent Git subprocesses do not promise a full repo transaction.
        // Do not report a visibly changed HEAD as the current branch; each
        // returned count remains tied to its two reported, immutable OIDs.
        if head != self.branch_head()? {
            return Err(changed_head());
        }
        Ok(BranchListing {
            head,
            branches,
            more,
        })
    }

    fn branch_read(&self) -> CommandSpec {
        self.base().args([
            "-c",
            "gc.auto=0",
            "-c",
            "maintenance.auto=false",
            "-c",
            "core.commitGraph=false",
        ])
    }

    fn branch_head(&self) -> io::Result<BranchHead> {
        let symbol = complete(run(&self.branch_read().args([
            "symbolic-ref",
            "--quiet",
            "--no-recurse",
            "HEAD",
        ]))?)?;
        let name = if symbol.success() {
            let reference = reference(line(&symbol.stdout))?;
            if !reference.local_branch() {
                return Err(input_error("Git HEAD does not name a local branch"));
            }
            Some(reference)
        } else if symbol.exit_code == Some(1)
            && symbol.stdout.is_empty()
            && symbol.stderr.is_empty()
        {
            None
        } else {
            return Err(failed("inspect the HEAD reference", &symbol));
        };
        // Raw HEAD OID only: do not ask Git to peel/check the referred object
        // before checking whether the repository promises absent objects.
        match (name, self.head_oid()?) {
            (Some(branch), Some(oid)) => Ok(BranchHead::Attached { branch, oid }),
            (Some(branch), None) => Ok(BranchHead::Unborn { branch }),
            (None, Some(oid)) => Ok(BranchHead::Detached { oid }),
            (None, None) => Err(input_error("detached Git HEAD has no readable object ID")),
        }
    }

    fn fill_tracking(&self, branches: &mut [LocalBranch]) {
        let budget = HistoryBudget::new();
        let local_history = self.verifiable_history(&budget);
        let mut lookup = BTreeMap::<GitRef, VerifiedRef>::new();
        let mut comparisons = 0;
        for branch in branches {
            let Some(upstream) = &mut branch.upstream else {
                continue;
            };
            if branch.symbolic_target.is_some()
                || !(upstream.reference.local_branch()
                    || upstream.reference.as_bytes().starts_with(b"refs/remotes/"))
            {
                upstream.tracking = Tracking::Unavailable(TrackingUnavailable::UnsupportedRef);
                continue;
            }
            if !local_history {
                continue;
            }
            if comparisons >= MAX_TRACKED_ROWS {
                upstream.tracking = Tracking::Unavailable(TrackingUnavailable::ComparisonBudget);
                continue;
            }
            comparisons += 1;
            let local = lookup
                .entry(upstream.reference.clone())
                .or_insert_with(|| self.verify_tracking_ref(&upstream.reference, &budget));
            match local {
                VerifiedRef::Present(oid) => {
                    upstream.local_oid = Some(oid.clone());
                    upstream.tracking = self.compare_tips(&branch.oid, oid, &budget);
                }
                VerifiedRef::Unavailable(why) => upstream.tracking = Tracking::Unavailable(*why),
            }
        }
    }

    fn verifiable_history(&self, budget: &HistoryBudget) -> bool {
        // A shallow boundary is not full ancestry. A promise/alternate can
        // cause an object lookup to consult another store or fetch even on
        // older Git. Refuse the graph operation entirely in those layouts.
        if ["commondir", "shallow", "info/grafts"]
            .iter()
            .any(|marker| !absent(&self.git_dir.join(marker)))
        {
            return false;
        }
        let objects = self.git_dir.join("objects");
        if !directory(&objects) {
            return false;
        }
        let info = objects.join("info");
        if !directory_or_absent(&info)
            || ["alternates", "http-alternates"]
                .iter()
                .any(|file| !absent(&info.join(file)))
        {
            return false;
        }
        let pack = objects.join("pack");
        if directory(&pack) {
            let Ok(entries) = fs::read_dir(&pack) else {
                return false;
            };
            for (i, entry) in entries.enumerate() {
                let Ok(entry) = entry else { return false };
                let name = entry.file_name();
                let bytes = name.as_encoded_bytes();
                let promise = bytes
                    .len()
                    .checked_sub(b".promisor".len())
                    .is_some_and(|i| bytes[i..].eq_ignore_ascii_case(b".promisor"));
                if i >= MAX_PACK_FILES
                    || promise
                    || !entry.file_type().is_ok_and(|kind| !kind.is_symlink())
                {
                    return false;
                }
            }
        } else if !absent(&pack) {
            return false;
        }
        let probe = self.branch_read().args([
            "config",
            "--includes",
            "--null",
            "--name-only",
            "--get-regexp",
            r"^extensions\.partialclone$|^remote\..+\.(promisor|partialclonefilter)$",
        ]);
        matches!(budget.run(probe), Ok(Some(out)) if out.exit_code==Some(1) && !out.timed_out && !out.cancelled && !out.stdout_truncated && !out.stderr_truncated && out.stdout.is_empty() && out.stderr.is_empty())
    }

    fn verify_tracking_ref(&self, reference: &GitRef, budget: &HistoryBudget) -> VerifiedRef {
        // show-ref --verify uses the exact full ref, unlike a DWIM revision
        // lookup that could fall back to another ref when one has vanished.
        let Ok(reference) = arg_ref(reference) else {
            return VerifiedRef::Unavailable(TrackingUnavailable::UnverifiedLocalRef);
        };
        let checked = budget.run(
            self.branch_read()
                .args(["show-ref", "--verify", "--hash", "--"])
                .arg(&reference),
        );
        match checked {
            Ok(None) => VerifiedRef::Unavailable(TrackingUnavailable::ComparisonBudget),
            Ok(Some(out)) if out.timed_out || out.cancelled => {
                VerifiedRef::Unavailable(TrackingUnavailable::ComparisonBudget)
            }
            Ok(Some(out))
                if out.success()
                    && !out.stdout_truncated
                    && !out.stderr_truncated
                    && out.stderr.is_empty() =>
            {
                parse::object_id(line(&out.stdout)).map_or(
                    VerifiedRef::Unavailable(TrackingUnavailable::UnverifiedLocalRef),
                    VerifiedRef::Present,
                )
            }
            Ok(Some(out))
                if out.exit_code == Some(128)
                    && !out.stdout_truncated
                    && !out.stderr_truncated
                    && out.stdout.is_empty() =>
            {
                // The exact hash form uses 128 for a missing ref. Only label
                // it absent if the older, quiet verify form proves that.
                let quiet = budget.run(
                    self.branch_read()
                        .args(["show-ref", "--verify", "--quiet", "--"])
                        .arg(reference),
                );
                if matches!(quiet, Ok(Some(ref out)) if out.exit_code == Some(1) && !out.stdout_truncated && !out.stderr_truncated && out.stdout.is_empty() && out.stderr.is_empty())
                {
                    VerifiedRef::Unavailable(TrackingUnavailable::MissingLocalRef)
                } else {
                    VerifiedRef::Unavailable(TrackingUnavailable::UnverifiedLocalRef)
                }
            }
            _ => VerifiedRef::Unavailable(TrackingUnavailable::UnverifiedLocalRef),
        }
    }

    fn compare_tips(&self, branch: &str, upstream: &str, budget: &HistoryBudget) -> Tracking {
        if branch.len() != upstream.len() {
            return Tracking::Unavailable(TrackingUnavailable::UnverifiableHistory);
        }
        // A wrongly populated tracking ref can point to a tag/blob. Do not
        // silently peel a different commit and report a count for this OID.
        let input = format!("{branch}\n{upstream}\n");
        let Ok(types) = self
            .branch_read()
            .args(["cat-file", "--batch-check=%(objectname) %(objecttype)"])
            .stdin_bytes(&input)
        else {
            return Tracking::Unavailable(TrackingUnavailable::UnverifiableHistory);
        };
        match budget.run(types) {
            Ok(None) => return Tracking::Unavailable(TrackingUnavailable::ComparisonBudget),
            Ok(Some(out)) if out.timed_out || out.cancelled => {
                return Tracking::Unavailable(TrackingUnavailable::ComparisonBudget)
            }
            Ok(Some(out))
                if out.success()
                    && !out.stdout_truncated
                    && !out.stderr_truncated
                    && out.stderr.is_empty()
                    && commit_tip_rows(&out.stdout, branch, upstream) => {}
            _ => return Tracking::Unavailable(TrackingUnavailable::UnverifiableHistory),
        }
        if branch == upstream {
            return Tracking::Exact {
                ahead: 0,
                behind: 0,
            };
        }
        let revs = format!("{branch}...{upstream}");
        let command = self
            .branch_read()
            .args(["rev-list", "--left-right", "--count"])
            .arg(format!("--max-count={}", MAX_DIFFERENCE + 1))
            .arg(revs)
            .arg("--");
        match budget.run(command) {
            Ok(None) => Tracking::Unavailable(TrackingUnavailable::ComparisonBudget),
            Ok(Some(out)) if out.timed_out || out.cancelled => {
                Tracking::Unavailable(TrackingUnavailable::ComparisonBudget)
            }
            Ok(Some(out))
                if out.success()
                    && !out.stdout_truncated
                    && !out.stderr_truncated
                    && out.stderr.is_empty() =>
            {
                counts(&out.stdout)
            }
            _ => Tracking::Unavailable(TrackingUnavailable::UnverifiableHistory),
        }
    }
}

fn absent(path: &Path) -> bool {
    matches!(fs::symlink_metadata(path), Err(error) if error.kind()==io::ErrorKind::NotFound)
}
fn directory(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_dir())
}
fn directory_or_absent(path: &Path) -> bool {
    directory(path) || absent(path)
}

fn validate_ref(bytes: &[u8]) -> bool {
    if !bytes.starts_with(b"refs/")
        || bytes.len() > MAX_REF_BYTES
        || bytes.ends_with(b".")
        || bytes.windows(2).any(|pair| matches!(pair, b".." | b"@{"))
        || bytes.iter().any(|&byte| {
            byte <= b' '
                || byte == 0x7f
                || matches!(byte, b'~' | b'^' | b':' | b'?' | b'*' | b'[' | b'\\')
        })
    {
        return false;
    }
    bytes.split(|&byte| byte == b'/').all(|segment| {
        !segment.is_empty() && !segment.starts_with(b".") && !segment.ends_with(b".lock")
    })
}

pub(super) fn reference(bytes: &[u8]) -> io::Result<GitRef> {
    validate_ref(bytes)
        .then(|| GitRef(bytes.to_vec()))
        .ok_or_else(malformed)
}

fn arg_ref(reference: &GitRef) -> io::Result<std::ffi::OsString> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        Ok(std::ffi::OsString::from_vec(reference.0.clone()))
    }
    #[cfg(windows)]
    {
        std::str::from_utf8(&reference.0)
            .map(std::ffi::OsString::from)
            .map_err(|_| malformed())
    }
}

fn parse_branches(bytes: &[u8], max: usize) -> io::Result<Vec<LocalBranch>> {
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    let mut records = Vec::new();
    let mut unique = BTreeSet::new();
    for row in bytes.split_inclusive(|&byte| byte == b'\n') {
        if !row.ends_with(b"\n") || records.len() >= max {
            return Err(malformed());
        }
        let fields: Vec<_> = parse::fields(line(row))?.collect();
        let [name, oid, upstream, symbolic] = fields.as_slice() else {
            return Err(malformed());
        };
        let branch = reference(name)?;
        if !branch.local_branch() || !unique.insert(branch.clone()) {
            return Err(malformed());
        }
        let upstream = if upstream.is_empty() {
            None
        } else {
            Some(Upstream {
                reference: reference(upstream)?,
                local_oid: None,
                tracking: Tracking::Unavailable(TrackingUnavailable::UnverifiableHistory),
            })
        };
        let symbolic_target = if symbolic.is_empty() {
            None
        } else {
            Some(reference(symbolic)?)
        };
        records.push(LocalBranch {
            reference: branch,
            oid: parse::object_id(oid)?,
            current: false,
            symbolic_target,
            upstream,
        });
    }
    Ok(records)
}

fn commit_tip_rows(raw: &[u8], branch: &str, upstream: &str) -> bool {
    let mut rows = raw.split_inclusive(|&byte| byte == b'\n');
    let exact = |row: &[u8], oid: &str| {
        row.ends_with(b"\n") && line(row).strip_prefix(oid.as_bytes()) == Some(b" commit")
    };
    rows.next().is_some_and(|row| exact(row, branch))
        && rows.next().is_some_and(|row| exact(row, upstream))
        && rows.next().is_none()
}

fn counts(raw: &[u8]) -> Tracking {
    let parsed = || {
        let text = std::str::from_utf8(line(raw)).ok()?;
        let (ahead, behind) = text.split_once('\t')?;
        if [ahead, behind]
            .into_iter()
            .any(|part| part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()))
        {
            return None;
        }
        Some((ahead.parse::<u32>().ok()?, behind.parse::<u32>().ok()?))
    };
    match parsed() {
        Some((ahead, behind)) if ahead.saturating_add(behind) <= MAX_DIFFERENCE => {
            Tracking::Exact { ahead, behind }
        }
        Some(_) => Tracking::Unavailable(TrackingUnavailable::DifferenceLimit),
        None => Tracking::Unavailable(TrackingUnavailable::UnverifiableHistory),
    }
}

fn line(bytes: &[u8]) -> &[u8] {
    let bytes = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    bytes.strip_suffix(b"\r").unwrap_or(bytes)
}

fn malformed() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "malformed or oversized machine-readable Git branch result",
    )
}

fn changed_head() -> io::Error {
    io::Error::other("Git HEAD changed while listing branches; refresh the listing")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_require_both_precise_nonnegative_fields_without_truncating_the_graph() {
        assert_eq!(
            counts(b"3\t2\n"),
            Tracking::Exact {
                ahead: 3,
                behind: 2
            }
        );
        assert_eq!(
            counts(b"10000\t1\n"),
            Tracking::Unavailable(TrackingUnavailable::DifferenceLimit)
        );
        assert_eq!(
            counts(b"3\t2\t1\n"),
            Tracking::Unavailable(TrackingUnavailable::UnverifiableHistory)
        );
        assert_eq!(
            counts(b"-1\t1\n"),
            Tracking::Unavailable(TrackingUnavailable::UnverifiableHistory)
        );
    }

    #[test]
    fn parses_byte_exact_refs_without_accepting_revision_or_option_syntax() {
        let id = "a".repeat(40);
        let row = format!("refs/heads/разработка\0{id}\0refs/remotes/origin/主\0\0\n");
        let untrusted = parse_branches(row.as_bytes(), 1).unwrap();
        assert_eq!(
            untrusted[0].reference.as_bytes(),
            "refs/heads/разработка".as_bytes()
        );
        assert_eq!(
            untrusted[0].upstream.as_ref().unwrap().reference.display(),
            "refs/remotes/origin/主"
        );
        for bad in [
            "refs/heads/a..b",
            "refs/heads/a.lock",
            "refs/heads/a@{1}",
            "refs/heads/a*b",
            "refs/heads/a/b\n",
            "--output",
            "refs/heads/.hidden",
        ] {
            assert!(reference(bad.as_bytes()).is_err());
        }
        assert!(parse_branches(&[row.as_bytes(), row.as_bytes()].concat(), 3).is_err());
        assert!(parse_branches(row.trim_end().as_bytes(), 3).is_err());
    }
}
