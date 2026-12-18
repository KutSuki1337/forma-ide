//! Read-only checkout observations, not a simulator or guarantee of a switch.
//! No Git child sees the worktree or the writable real index. Current and
//! destination policy that cannot be checked without side effects is refused.

mod refs;
mod worktree;

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::fs::{Dir, Metadata, OpenOptions};

use crate::toolchains::paths::LocalPaths;

use super::branches::reference;
use super::local_read::{
    hex, line, missing_config, object_info, parse_object_info, Budget, ObjectKind, ReadFailure,
    ReadRepository,
};
use super::{input_error, parse, BranchHead, GitRef};

const MAX_TREE_ENTRIES: usize = 2048;
const MAX_INDEX_BYTES: usize = 4 * 1024 * 1024;
const MAX_TREE_OUTPUT: usize = 2 * 1024 * 1024;
const MAX_BLOB_BYTES: usize = 512 * 1024;
const MAX_COMPARISON_BYTES: usize = 12 * 1024 * 1024;
const MAX_BATCH_BYTES: usize = 1024 * 1024;
const MAX_PATH_DEPTH: usize = 32;
const MAX_PATH_BYTES: usize = 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SwitchStatus {
    /// Clean in the bounded, byte-exact local read, not approval to switch.
    ObservedClean,
    Blocked,
    NotVerified,
}

impl SwitchStatus {
    pub fn code(self) -> &'static str {
        match self {
            Self::ObservedClean => "observed_clean",
            Self::Blocked => "blocked",
            Self::NotVerified => "not_verified",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum SwitchReason {
    TargetMissing,
    StagedChanges,
    UnmergedIndex,
    TrackedChanges,
    ExtraEntries,
    ExternalWorktree,
    OperationInProgress,
    ProjectHooks,
    ConfigIncludes,
    ContentRules,
    ExternalMonitor,
    Submodule,
    NonOrdinaryEntry,
    AmbiguousPaths,
    IndexUnverified,
    RefUnverified,
    HistoryUnverified,
    RepositoryUnverified,
    ToolUnavailable,
    ResourceLimit,
    ChangedDuringPreview,
}

impl SwitchReason {
    pub fn code(self) -> &'static str {
        match self {
            Self::TargetMissing => "target_absent_locally",
            Self::StagedChanges => "staged_changes",
            Self::UnmergedIndex => "unmerged_index",
            Self::TrackedChanges => "tracked_worktree_changes",
            Self::ExtraEntries => "untracked_or_ignored_entries",
            Self::ExternalWorktree => "external_or_linked_worktree",
            Self::OperationInProgress => "operation_in_progress",
            Self::ProjectHooks => "project_hooks_not_verified",
            Self::ConfigIncludes => "included_config_not_loaded",
            Self::ContentRules => "content_rules_not_verified",
            Self::ExternalMonitor => "fsmonitor_not_verified",
            Self::Submodule => "submodule_not_verified",
            Self::NonOrdinaryEntry => "nonordinary_entry_not_verified",
            Self::AmbiguousPaths => "ambiguous_path_not_verified",
            Self::IndexUnverified => "index_not_verified",
            Self::RefUnverified => "local_ref_not_verified",
            Self::HistoryUnverified => "local_objects_not_verified",
            Self::RepositoryUnverified => "repository_not_verified",
            Self::ToolUnavailable => "local_git_unavailable",
            Self::ResourceLimit => "inspection_limit",
            Self::ChangedDuringPreview => "changed_during_preview",
        }
    }

    fn is_blocker(self) -> bool {
        matches!(
            self,
            Self::TargetMissing
                | Self::StagedChanges
                | Self::UnmergedIndex
                | Self::TrackedChanges
                | Self::ExtraEntries
        )
    }
}

impl From<ReadFailure> for SwitchReason {
    fn from(reason: ReadFailure) -> Self {
        match reason {
            ReadFailure::ToolUnavailable => Self::ToolUnavailable,
            ReadFailure::BudgetExceeded
            | ReadFailure::OutputLimit
            | ReadFailure::ObjectStoreLimit => Self::ResourceLimit,
            ReadFailure::RepositoryChanged => Self::ChangedDuringPreview,
            ReadFailure::ShallowHistory
            | ReadFailure::PartialHistory
            | ReadFailure::IncompleteHistory => Self::HistoryUnverified,
            ReadFailure::WrongObjectFormat
            | ReadFailure::UnsupportedRepository
            | ReadFailure::PrivateProfileUnavailable => Self::RepositoryUnverified,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SwitchTarget {
    LocalCommit(String),
    Missing,
    NotVerified,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SwitchIndex {
    Clean,
    Staged { paths: usize },
    Conflicted { paths: usize },
    NotVerified,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SwitchWorktree {
    /// None means comparison could not be verified, not zero changes.
    pub tracked_changes: Option<usize>,
    /// Includes ignored files and unexplored extra directories, counted as
    /// roots. Never assume an ignored path can be overwritten by checkout.
    pub extra_roots: Option<usize>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SwitchPreview {
    pub status: SwitchStatus,
    pub head: Option<BranchHead>,
    pub target_name: GitRef,
    pub target: SwitchTarget,
    pub index: SwitchIndex,
    pub worktree: SwitchWorktree,
    pub reasons: BTreeSet<SwitchReason>,
}

impl SwitchPreview {
    fn new(name: GitRef) -> Self {
        Self {
            status: SwitchStatus::NotVerified,
            head: None,
            target_name: name,
            target: SwitchTarget::NotVerified,
            index: SwitchIndex::NotVerified,
            worktree: SwitchWorktree::default(),
            reasons: BTreeSet::new(),
        }
    }

    fn finish(&mut self) {
        self.status = if self.reasons.iter().any(|reason| !reason.is_blocker()) {
            SwitchStatus::NotVerified
        } else if !self.reasons.is_empty() {
            SwitchStatus::Blocked
        } else if self.head.is_some()
            && matches!(self.target, SwitchTarget::LocalCommit(_))
            && self.index == SwitchIndex::Clean
            && self.worktree.tracked_changes == Some(0)
            && self.worktree.extra_roots == Some(0)
        {
            SwitchStatus::ObservedClean
        } else {
            SwitchStatus::NotVerified
        };
    }
}

/// Explicit trusted ordinary local repository and exact short UTF-8 branch
/// name only. No checkout, fetch, index refresh, mtime change, name guessing,
/// file bodies or path listing. User/system checkout policy is not loaded.
/// Even `ObservedClean` is an observation over a bounded read, not a lease.
pub fn preview_switch(repo: impl AsRef<Path>, short_branch: &str) -> io::Result<SwitchPreview> {
    let bad =
        || input_error("select one exact short local Git branch name, not a revision expression");
    if short_branch.is_empty()
        || short_branch.starts_with('-')
        || short_branch.starts_with("refs/")
        || matches!(short_branch, "HEAD" | "@")
    {
        return Err(bad());
    }
    let full = format!("refs/heads/{short_branch}");
    let name = reference(full.as_bytes()).map_err(|_| bad())?;
    let root = std::path::absolute(repo.as_ref())?;
    let mut preview = SwitchPreview::new(name);
    if let Err(reason) = inspect(&root, &full, &mut preview) {
        if reason == SwitchReason::ChangedDuringPreview {
            preview = SwitchPreview::new(preview.target_name);
        }
        preview.reasons.insert(reason);
    }
    preview.finish();
    Ok(preview)
}

use SwitchReason as Reason;
type Check<T> = Result<T, SwitchReason>;

fn inspect(repo: &Path, full: &str, preview: &mut SwitchPreview) -> Check<()> {
    let budget = Budget::new();
    let local = LocalPaths::new().map_err(|_| Reason::RepositoryUnverified)?;
    let root = local
        .canonical_local(repo)
        .map_err(|_| Reason::RepositoryUnverified)?;
    let root_dir = Dir::open_ambient_dir(&root, cap_std::ambient_authority())
        .map_err(|_| Reason::RepositoryUnverified)?;
    let git_path = root.join(".git");
    let git = open_checked(&local, &root_dir, &git_path).map_err(|_| Reason::ExternalWorktree)?;
    let origin = Origin {
        local: &local,
        git,
        path: git_path,
    };
    if origin.marker("commondir")? || origin.marker("config.worktree")? || origin.linked()? {
        return Err(Reason::ExternalWorktree);
    }
    let anchor = origin.anchors(full, &budget)?;
    let profile = ReadRepository::open(&local, &root, &budget, None)?;
    let mut facts = SwitchPreview::new(preview.target_name.clone());
    let result = observe(
        &origin, &root, &root_dir, &anchor, &profile, &budget, &mut facts,
    );
    // Do not surface stale HEAD/target or cleanliness if any anchor changed.
    profile.verify_store()?;
    match origin.anchors(full, &budget) {
        Ok(current) if current == anchor => {}
        Err(Reason::ResourceLimit) => return Err(Reason::ResourceLimit),
        _ => return Err(Reason::ChangedDuringPreview),
    }
    *preview = facts;
    result
}

fn observe(
    origin: &Origin<'_>,
    root: &Path,
    root_dir: &Dir,
    anchor: &refs::Anchors,
    profile: &ReadRepository<'_>,
    budget: &Budget,
    preview: &mut SwitchPreview,
) -> Check<()> {
    let head_oid = match &anchor.head {
        BranchHead::Attached { oid, .. } | BranchHead::Detached { oid } => Some(oid.as_str()),
        BranchHead::Unborn { .. } => None,
    };
    let head = if let Some(oid) = head_oid {
        commit_tree(profile, budget, oid, &mut preview.reasons)?
    } else {
        Inventory::default()
    };
    preview.head = Some(anchor.head.clone());
    let target = match &anchor.target {
        refs::Target::Oid(oid) => {
            let target = commit_tree(profile, budget, oid, &mut preview.reasons)?;
            preview.target = SwitchTarget::LocalCommit(oid.clone());
            target
        }
        refs::Target::Missing => {
            preview.target = SwitchTarget::Missing;
            preview.reasons.insert(Reason::TargetMissing);
            Inventory::default()
        }
        refs::Target::Unverified => {
            preview.reasons.insert(Reason::RefUnverified);
            Inventory::default()
        }
    };
    preview.reasons.extend(anchor.policy.iter().copied());
    read_policy(profile, budget, &mut preview.reasons)?;
    let mut index = read_index(
        profile,
        budget,
        anchor.index.as_deref(),
        &mut preview.reasons,
    )?;
    if head_oid.is_some() && anchor.index.is_none() {
        index.unverified = true;
        preview.reasons.insert(Reason::IndexUnverified);
    }
    if index.conflicts > 0 {
        preview.index = SwitchIndex::Conflicted {
            paths: index.conflicts,
        };
        preview.reasons.insert(Reason::UnmergedIndex);
    } else if !index.unverified {
        let staged = difference(&head.files, &index.files.files);
        let intent = if staged == 0 {
            match (head_oid, anchor.index.as_ref()) {
                (Some(oid), Some(_)) => intent_difference(profile, budget, oid)?,
                _ => 0,
            }
        } else {
            0
        };
        let changes = staged + intent;
        if changes > 0 {
            preview.index = SwitchIndex::Staged { paths: changes };
            preview.reasons.insert(Reason::StagedChanges);
        } else {
            preview.index = SwitchIndex::Clean;
        }
    }
    validate_aliases([&head, &target, &index.files], &mut preview.reasons);
    let comparable = !index.unverified
        && index.conflicts == 0
        && !preview.reasons.iter().any(|why| !why.is_blocker());
    let mut oid_set: BTreeSet<&str> = BTreeSet::new();
    oid_set.extend(target.files.values().map(|file| file.oid.as_str()));
    if comparable {
        oid_set.extend(index.files.files.values().map(|file| file.oid.as_str()));
    }
    let info = blob_info(profile, budget, oid_set)?;
    let blobs = if comparable {
        Some(compare_blobs(profile, budget, &index.files, &info)?)
    } else {
        None
    };
    let selection = worktree::Selection {
        local: origin.local,
        root,
        root_dir,
    };
    let before = selection.scan(budget, &index.files, blobs.as_ref())?;
    let after = selection.scan(budget, &index.files, blobs.as_ref())?;
    if before != after {
        return Err(Reason::ChangedDuringPreview);
    }
    preview.reasons.extend(after.reasons().iter().copied());
    preview.worktree = after.report();
    if preview.worktree.extra_roots.is_some_and(|count| count > 0) {
        preview.reasons.insert(Reason::ExtraEntries);
    }
    if preview
        .worktree
        .tracked_changes
        .is_some_and(|count| count > 0)
    {
        preview.reasons.insert(Reason::TrackedChanges);
    }
    Ok(())
}

struct Origin<'a> {
    local: &'a LocalPaths,
    git: Dir,
    path: PathBuf,
}

#[derive(Eq, PartialEq)]
struct Stamp {
    len: u64,
    modified: SystemTime,
    #[cfg(unix)]
    identity: (u64, u64, u32),
}

impl Stamp {
    fn new(meta: &Metadata) -> Check<Self> {
        #[cfg(unix)]
        use cap_std::fs::MetadataExt;
        Ok(Self {
            len: meta.len(),
            modified: meta
                .modified()
                .map_err(|_| Reason::RepositoryUnverified)?
                .into_std(),
            #[cfg(unix)]
            identity: (meta.dev(), meta.ino(), meta.mode()),
        })
    }
}

fn optional_meta(dir: &Dir, name: &OsStr) -> Check<Option<Metadata>> {
    match dir.symlink_metadata(name) {
        Ok(meta) => Ok(Some(meta)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(Reason::RepositoryUnverified),
    }
}

fn ensure_local(local: &LocalPaths, full: &Path) -> Check<()> {
    if matches!(local.canonical_local(full), Ok(ref actual) if actual==full) {
        Ok(())
    } else {
        Err(Reason::NonOrdinaryEntry)
    }
}

fn open_checked(local: &LocalPaths, parent: &Dir, full: &Path) -> Check<Dir> {
    ensure_local(local, full)?;
    let name = full.file_name().ok_or(Reason::NonOrdinaryEntry)?;
    parent
        .open_dir_nofollow(name)
        .map_err(|_| Reason::NonOrdinaryEntry)
}

fn read_regular(
    local: &LocalPaths,
    parent: &Dir,
    full: &Path,
    limit: usize,
) -> Check<Option<Vec<u8>>> {
    let name = full.file_name().ok_or(Reason::NonOrdinaryEntry)?;
    // Gate on the actual local mount before any file open. The NotFound
    // fallback distinguishes an absent leaf from a dangling link.
    match local.canonical_local(full) {
        Ok(resolved) if resolved == full => {}
        Err(error)
            if error.kind() == io::ErrorKind::NotFound
                && optional_meta(parent, name)?.is_none() =>
        {
            return Ok(None)
        }
        _ => return Err(Reason::NonOrdinaryEntry),
    }
    let meta = optional_meta(parent, name)?.ok_or(Reason::ChangedDuringPreview)?;
    if !meta.file_type().is_file() || reparse(&meta) {
        return Err(Reason::NonOrdinaryEntry);
    }
    if meta.len() > limit as u64 {
        return Err(Reason::ResourceLimit);
    }
    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    #[cfg(unix)]
    {
        use cap_fs_ext::OpenOptionsExt;
        options.custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32);
    }
    let file = parent
        .open_with(name, &options)
        .map_err(|_| Reason::ChangedDuringPreview)?;
    let opened = file.metadata().map_err(|_| Reason::ChangedDuringPreview)?;
    let original = Stamp::new(&meta)?;
    if !opened.file_type().is_file() || reparse(&opened) || Stamp::new(&opened)? != original {
        return Err(Reason::ChangedDuringPreview);
    }
    let mut bytes = Vec::new();
    (&file)
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| Reason::ChangedDuringPreview)?;
    if bytes.len() as u64 != original.len
        || Stamp::new(&file.metadata().map_err(|_| Reason::ChangedDuringPreview)?)? != original
    {
        return Err(Reason::ChangedDuringPreview);
    }
    Ok(Some(bytes))
}

#[cfg(windows)]
fn reparse(meta: &Metadata) -> bool {
    use cap_std::fs::MetadataExt;
    meta.file_attributes() & 0x400 != 0
}

#[cfg(not(windows))]
fn reparse(_: &Metadata) -> bool {
    false
}

fn read_policy(
    profile: &ReadRepository<'_>,
    budget: &Budget,
    reasons: &mut BTreeSet<Reason>,
) -> Check<()> {
    let command = profile.config().args([
        "--no-includes", "--name-only", "--get-regexp",
        r"^(include(if)?\..+|filter\..+|submodule\..+|core\.(attributesfile|hookspath|worktree|bare|sparsecheckout|sparsecheckoutcone|fsmonitor|autocrlf|eol)|extensions\.(worktreeconfig|refstorage)|index\.sparse|diff\.(external|.+\.textconv))$",
    ]);
    let result = budget.run(command, 16 * 1024)?;
    if missing_config(&result) {
        return Ok(());
    }
    if !result.success() || !result.stderr.is_empty() {
        return Err(Reason::RepositoryUnverified);
    }
    for key in result
        .stdout
        .split(|&b| b == b'\n')
        .map(line)
        .filter(|key| !key.is_empty())
    {
        let reason = match key {
            b"core.hookspath" => Reason::ProjectHooks,
            b"core.worktree" | b"extensions.worktreeconfig" => Reason::ExternalWorktree,
            b"core.bare" | b"core.fsmonitor" | b"core.autocrlf" => {
                let key = std::str::from_utf8(key).map_err(|_| Reason::RepositoryUnverified)?;
                let result = budget.run(
                    profile
                        .config()
                        .args(["--no-includes", "--type=bool", "--get", key]),
                    1024,
                )?;
                if result.success() && result.stderr.is_empty() && line(&result.stdout) == b"false"
                {
                    continue;
                }
                match key {
                    "core.bare" => Reason::ExternalWorktree,
                    "core.fsmonitor" => Reason::ExternalMonitor,
                    _ => Reason::ContentRules,
                }
            }
            b"core.sparsecheckout"
            | b"core.sparsecheckoutcone"
            | b"extensions.refstorage"
            | b"index.sparse" => Reason::RepositoryUnverified,
            _ if key.starts_with(b"include") => Reason::ConfigIncludes,
            _ if key.starts_with(b"submodule.") => Reason::Submodule,
            _ => Reason::ContentRules,
        };
        reasons.insert(reason);
    }
    Ok(())
}

#[derive(Eq, PartialEq)]
struct Entry {
    oid: String,
    executable: bool,
}

#[derive(Default)]
struct Inventory {
    files: BTreeMap<String, Entry>,
    paths: BTreeSet<String>,
}

struct IndexInventory {
    files: Inventory,
    conflicts: usize,
    unverified: bool,
}

fn commit_tree(
    profile: &ReadRepository<'_>,
    budget: &Budget,
    oid: &str,
    reasons: &mut BTreeSet<Reason>,
) -> Check<Inventory> {
    if !hex(oid.as_bytes(), profile.width)
        || !matches!(
            object_info(&profile.command(), budget, oid)?,
            Some((ObjectKind::Commit, _))
        )
    {
        return Err(Reason::HistoryUnverified);
    }
    let command = profile
        .command()
        .args(["ls-tree", "-r", "--full-tree", "-z", oid]);
    let output = budget.object_output(command, MAX_TREE_OUTPUT)?;
    let mut inventory = Inventory::default();
    for (i, record) in parse::fields(&output)
        .map_err(|_| Reason::HistoryUnverified)?
        .enumerate()
    {
        if i >= MAX_TREE_ENTRIES {
            return Err(Reason::ResourceLimit);
        }
        let (header, path) = row(record)?;
        let words = words::<3>(header)?;
        let path = classify_path(path, reasons)?;
        if !inventory.paths.insert(path.to_owned()) {
            return Err(Reason::AmbiguousPaths);
        }
        add_entry(
            &mut inventory.files,
            path,
            words[0],
            words[2],
            profile.width,
            reasons,
        )?;
        if matches!(words[0], b"100644" | b"100755") && words[1] != b"blob" {
            return Err(Reason::HistoryUnverified);
        }
    }
    Ok(inventory)
}

fn read_index(
    profile: &ReadRepository<'_>,
    budget: &Budget,
    bytes: Option<&[u8]>,
    reasons: &mut BTreeSet<Reason>,
) -> Check<IndexInventory> {
    let mut inventory = IndexInventory {
        files: Inventory::default(),
        conflicts: 0,
        unverified: false,
    };
    let Some(bytes) = bytes else {
        return Ok(inventory);
    };
    profile.copy_index(bytes)?;
    let base = profile.command();
    let stages = budget
        .object_output(
            base.clone()
                .args(["ls-files", "--stage", "--sparse", "--full-name", "-z"]),
            MAX_TREE_OUTPUT,
        )
        .map_err(index_error)?;
    let mut conflicts = BTreeSet::new();
    let mut seen_stages = BTreeSet::new();
    for (i, record) in parse::fields(&stages)
        .map_err(|_| Reason::IndexUnverified)?
        .enumerate()
    {
        if i >= MAX_TREE_ENTRIES * 3 {
            return Err(Reason::ResourceLimit);
        }
        let (header, path) = row(record)?;
        let [mode, oid, stage] = words::<3>(header)?;
        let path = classify_path(path, reasons)?;
        if !matches!(stage, b"0" | b"1" | b"2" | b"3") || !seen_stages.insert((path, stage)) {
            return Err(Reason::IndexUnverified);
        }
        inventory.files.paths.insert(path.to_owned());
        if stage == b"0" {
            if !add_entry(
                &mut inventory.files.files,
                path,
                mode,
                oid,
                profile.width,
                reasons,
            )? {
                inventory.unverified = true;
            }
        } else {
            conflicts.insert(path);
        }
    }
    if inventory.files.paths.len() > MAX_TREE_ENTRIES {
        return Err(Reason::ResourceLimit);
    }
    inventory.conflicts = conflicts.len();
    let flags = budget
        .object_output(
            base.args(["ls-files", "-v", "--sparse", "--full-name", "-z"]),
            MAX_TREE_OUTPUT,
        )
        .map_err(index_error)?;
    let fields = parse::fields(&flags).map_err(|_| Reason::IndexUnverified)?;
    let mut flagged_paths = BTreeSet::new();
    for record in fields {
        let Some((&flag, name)) = record.split_first() else {
            return Err(Reason::IndexUnverified);
        };
        let name = name.strip_prefix(b" ").ok_or(Reason::IndexUnverified)?;
        let path = std::str::from_utf8(name).map_err(|_| Reason::IndexUnverified)?;
        if !inventory.files.paths.contains(path) {
            return Err(Reason::IndexUnverified);
        }
        flagged_paths.insert(path);
        if !matches!(flag, b'H' | b'M') {
            reasons.insert(Reason::IndexUnverified);
            inventory.unverified = true;
        }
    }
    if flagged_paths.len() != inventory.files.paths.len() {
        return Err(Reason::IndexUnverified);
    }
    Ok(inventory)
}

fn index_error(error: ReadFailure) -> Reason {
    if error == ReadFailure::IncompleteHistory {
        Reason::IndexUnverified
    } else {
        error.into()
    }
}

fn intent_difference(profile: &ReadRepository<'_>, budget: &Budget, oid: &str) -> Check<usize> {
    let command = profile.command().args([
        "diff",
        "--cached",
        "--ita-invisible-in-index",
        "--no-ext-diff",
        "--no-textconv",
        "--name-only",
        oid,
    ]);
    let output = budget
        .object_output(command, MAX_TREE_OUTPUT)
        .map_err(index_error)?;
    // `--name-only` without -z quotes line breaks. Only the count is exposed.
    Ok(output
        .split(|&b| b == b'\n')
        .filter(|row| !row.is_empty())
        .count())
}

fn row(record: &[u8]) -> Check<(&[u8], &[u8])> {
    let tab = record
        .iter()
        .position(|&b| b == b'\t')
        .ok_or(Reason::RepositoryUnverified)?;
    Ok((&record[..tab], &record[tab + 1..]))
}

fn words<const N: usize>(data: &[u8]) -> Check<[&[u8]; N]> {
    let mut words = data.split(|&b| b == b' ');
    let fields = std::array::from_fn(|_| words.next().unwrap_or_default());
    if words.next().is_some() || fields.contains(&b"".as_slice()) {
        return Err(Reason::RepositoryUnverified);
    }
    Ok(fields)
}

fn classify_path<'a>(bytes: &'a [u8], reasons: &mut BTreeSet<Reason>) -> Check<&'a str> {
    let name = std::str::from_utf8(bytes).map_err(|_| Reason::AmbiguousPaths)?;
    if name.len() > MAX_PATH_BYTES || name.split('/').count() > MAX_PATH_DEPTH {
        return Err(Reason::ResourceLimit);
    }
    for part in name.split('/') {
        if !normal_segment(part) {
            return Err(Reason::AmbiguousPaths);
        }
        if part.eq_ignore_ascii_case(".gitattributes") {
            reasons.insert(Reason::ContentRules);
        }
        if part.eq_ignore_ascii_case(".gitmodules") {
            reasons.insert(Reason::Submodule);
        }
    }
    Ok(name)
}

fn normal_segment(part: &str) -> bool {
    if part.is_empty()
        || part.len() > 255
        || part == "."
        || part == ".."
        || part.eq_ignore_ascii_case(".git")
        || part.ends_with(['.', ' '])
        || part
            .chars()
            .any(|c| c.is_control() || matches!(c, '\\' | ':' | '?' | '*' | '<' | '>' | '|' | '"'))
    {
        return false;
    }
    #[cfg(not(target_os = "linux"))]
    if !part.is_ascii() {
        return false;
    }
    let upper = part
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase();
    !matches!(
        upper.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) && !((upper.starts_with("COM") || upper.starts_with("LPT"))
        && matches!(upper.as_bytes().get(3..), Some([b'1'..=b'9'])))
}

fn add_entry(
    map: &mut BTreeMap<String, Entry>,
    path: &str,
    mode: &[u8],
    oid: &[u8],
    width: usize,
    reasons: &mut BTreeSet<Reason>,
) -> Check<bool> {
    if !hex(oid, width) || oid.iter().all(|&b| b == b'0') {
        return Err(Reason::HistoryUnverified);
    }
    let executable = match mode {
        b"100644" => false,
        b"100755" => true,
        b"160000" => {
            reasons.insert(Reason::Submodule);
            return Ok(false);
        }
        _ => {
            reasons.insert(Reason::NonOrdinaryEntry);
            return Ok(false);
        }
    };
    #[cfg(windows)]
    if executable {
        reasons.insert(Reason::NonOrdinaryEntry);
    }
    let oid = parse::object_id(oid).map_err(|_| Reason::HistoryUnverified)?;
    if map
        .insert(path.to_owned(), Entry { oid, executable })
        .is_some()
    {
        return Err(Reason::AmbiguousPaths);
    }
    Ok(true)
}

fn validate_aliases(inventories: [&Inventory; 3], reasons: &mut BTreeSet<Reason>) {
    let mut names = BTreeMap::new();
    for inventory in inventories {
        for path in &inventory.paths {
            for i in path.match_indices('/').map(|(i, _)| i).chain([path.len()]) {
                let prefix = &path[..i];
                let alias = prefix.to_lowercase();
                if names
                    .insert(alias, prefix)
                    .is_some_and(|before| before != prefix)
                {
                    reasons.insert(Reason::AmbiguousPaths);
                }
            }
        }
    }
}

fn difference(a: &BTreeMap<String, Entry>, b: &BTreeMap<String, Entry>) -> usize {
    a.iter()
        .filter(|(path, entry)| b.get(*path) != Some(*entry))
        .count()
        + b.keys().filter(|path| !a.contains_key(*path)).count()
}

fn blob_info<'a>(
    profile: &ReadRepository<'_>,
    budget: &Budget,
    oids: BTreeSet<&'a str>,
) -> Check<BTreeMap<&'a str, u64>> {
    let ids: Vec<_> = oids.into_iter().collect();
    let mut sizes = BTreeMap::new();
    for group in ids.chunks(512) {
        let command = profile
            .command()
            .args([
                "cat-file",
                "--batch-check=%(objectname) %(objecttype) %(objectsize)",
            ])
            .stdin_bytes(input_oids(group))
            .map_err(|_| Reason::ResourceLimit)?;
        let output = budget.object_output(command, 128 * 1024)?;
        let output = output
            .strip_suffix(b"\n")
            .ok_or(Reason::HistoryUnverified)?;
        let mut rows = output.split(|&b| b == b'\n');
        for oid in group {
            let row = rows.next().ok_or(Reason::HistoryUnverified)?;
            let Some((ObjectKind::Blob, size)) = parse_object_info(line(row), oid)? else {
                return Err(Reason::HistoryUnverified);
            };
            sizes.insert(*oid, size);
        }
        if rows.next().is_some() {
            return Err(Reason::HistoryUnverified);
        }
    }
    Ok(sizes)
}

fn compare_blobs(
    profile: &ReadRepository<'_>,
    budget: &Budget,
    inventory: &Inventory,
    sizes: &BTreeMap<&str, u64>,
) -> Check<BTreeMap<String, Vec<u8>>> {
    let mut expected = BTreeMap::<&str, usize>::new();
    let mut full = 0;
    for item in inventory.files.values() {
        let size = usize::try_from(
            *sizes
                .get(item.oid.as_str())
                .ok_or(Reason::HistoryUnverified)?,
        )
        .map_err(|_| Reason::ResourceLimit)?;
        full = usize::checked_add(full, size).ok_or(Reason::ResourceLimit)?;
        if size > MAX_BLOB_BYTES || full > MAX_COMPARISON_BYTES {
            return Err(Reason::ResourceLimit);
        }
        expected.insert(&item.oid, size);
    }
    let mut pending = Vec::new();
    let mut occupied = 0;
    let mut blobs = BTreeMap::new();
    for (oid, size) in expected {
        let framed = size + 96;
        if occupied + framed > MAX_BATCH_BYTES {
            fill_blobs(profile, budget, &pending, &mut blobs)?;
            pending.clear();
            occupied = 0;
        }
        pending.push((oid, size));
        occupied += framed;
    }
    if !pending.is_empty() {
        fill_blobs(profile, budget, &pending, &mut blobs)?;
    }
    Ok(blobs)
}

fn fill_blobs(
    profile: &ReadRepository<'_>,
    budget: &Budget,
    expected: &[(&str, usize)],
    blobs: &mut BTreeMap<String, Vec<u8>>,
) -> Check<()> {
    let ids: Vec<_> = expected.iter().map(|&(oid, _)| oid).collect();
    let command = profile
        .command()
        .args(["cat-file", "--batch"])
        .stdin_bytes(input_oids(&ids))
        .map_err(|_| Reason::ResourceLimit)?;
    let bytes = budget.object_output(command, MAX_BATCH_BYTES)?;
    let mut rest = bytes.as_slice();
    for &(oid, size) in expected {
        let header = rest
            .iter()
            .position(|&byte| byte == b'\n')
            .ok_or(Reason::HistoryUnverified)?;
        if !matches!(parse_object_info(line(&rest[..header]), oid)?, Some((ObjectKind::Blob, len)) if len == size as u64)
        {
            return Err(Reason::HistoryUnverified);
        }
        rest = &rest[header + 1..];
        if rest.get(size) != Some(&b'\n') {
            return Err(Reason::HistoryUnverified);
        }
        blobs.insert(oid.to_owned(), rest[..size].to_vec());
        rest = &rest[size + 1..];
    }
    if !rest.is_empty() {
        return Err(Reason::HistoryUnverified);
    }
    Ok(())
}

fn input_oids(group: &[&str]) -> String {
    let mut input = group.join("\n");
    input.push('\n');
    input
}
