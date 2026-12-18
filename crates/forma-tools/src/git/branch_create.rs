//! Review-only exact local branch creation prerequisites. No command in this
//! module creates a ref, writes an index, starts a checkout, or runs a hook.
//! A checkpoint is local evidence, never authority to perform a future write.

mod namespace;

use std::io;
use std::path::Path;

use crate::toolchains::paths::LocalPaths;
use unicode_normalization::{char::is_combining_mark, is_nfc, UnicodeNormalization};

use super::branches::reference;
use super::local_read::{
    hex, line, missing_config, object_info, Budget, ObjectKind, ReadFailure, ReadRepository,
};
use super::{input_error, parse, secrets, GitRef};

const MAX_NEW_REF_BYTES: usize = 240;
const MAX_COMPONENT_BYTES: usize = 96;
const MAX_COMPONENTS: usize = 16;
const MAX_COMMIT_BYTES: usize = 128 * 1024;
const TOKEN_PREFIX: &str = "forma-branch-create-review-v1-";

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BranchCreateReview {
    Checkpoint { token: String },
    Refused(BranchCreateRefusal),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BranchCreatePreview {
    pub name: GitRef,
    pub oid: String,
    pub review: BranchCreateReview,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BranchCreateRefusal {
    NameRejected,
    NameExists,
    RefPrefixConflict,
    CaseOrUnicodeConflict,
    UnicodePlatformUnverified,
    ReflogConflict,
    UnbornHeadConflict,
    ExternalWorktree,
    RepositoryBusy,
    HookPolicyUnverified,
    ProjectConfigUnverified,
    NamespaceUnverified,
    HeadUnverified,
    RepositoryUnverified,
    CommitAbsent,
    NotACommit,
    ObjectUnverified,
    ToolUnavailable,
    ResourceLimit,
    ChangedDuringPreview,
}

impl BranchCreateRefusal {
    pub fn code(self) -> &'static str {
        match self {
            Self::NameRejected => "git_branch_name_rejected",
            Self::NameExists => "local_branch_exists",
            Self::RefPrefixConflict => "ref_path_conflict",
            Self::CaseOrUnicodeConflict => "case_or_unicode_path_conflict",
            Self::UnicodePlatformUnverified => "unicode_platform_not_verified",
            Self::ReflogConflict => "reflog_path_conflict",
            Self::UnbornHeadConflict => "unborn_head_path_conflict",
            Self::ExternalWorktree => "linked_or_external_worktree",
            Self::RepositoryBusy => "repository_busy",
            Self::HookPolicyUnverified => "project_hook_policy_not_verified",
            Self::ProjectConfigUnverified => "project_config_not_verified",
            Self::NamespaceUnverified => "ref_namespace_not_verified",
            Self::HeadUnverified => "head_not_verified",
            Self::RepositoryUnverified => "repository_not_verified",
            Self::CommitAbsent => "commit_absent_locally",
            Self::NotACommit => "not_a_commit",
            Self::ObjectUnverified => "local_object_not_verified",
            Self::ToolUnavailable => "local_git_unavailable",
            Self::ResourceLimit => "inspection_limit",
            Self::ChangedDuringPreview => "changed_during_preview",
        }
    }
}

use BranchCreateRefusal as Refusal;
type Check<T> = Result<T, Refusal>;

impl From<ReadFailure> for Refusal {
    fn from(reason: ReadFailure) -> Self {
        match reason {
            ReadFailure::ToolUnavailable => Self::ToolUnavailable,
            ReadFailure::WrongObjectFormat => Self::CommitAbsent,
            ReadFailure::IncompleteHistory => Self::ObjectUnverified,
            ReadFailure::RepositoryChanged => Self::ChangedDuringPreview,
            ReadFailure::BudgetExceeded
            | ReadFailure::OutputLimit
            | ReadFailure::ObjectStoreLimit => Self::ResourceLimit,
            ReadFailure::PrivateProfileUnavailable
            | ReadFailure::UnsupportedRepository
            | ReadFailure::ShallowHistory
            | ReadFailure::PartialHistory => Self::RepositoryUnverified,
        }
    }
}

/// Review one portable NFC short branch name and full immutable local commit
/// ID in a trusted ordinary worktree. Only bounded project metadata and the
/// selected commit are inspected. User/system checkout policy and write
/// permissions are intentionally not evaluated; the checkpoint is no lease.
pub fn preview_branch_create(
    repo: impl AsRef<Path>,
    name: &str,
    commit: &str,
) -> io::Result<BranchCreatePreview> {
    let name_ref = requested_name(name)?;
    let oid = parse::object_id(commit.as_bytes())
        .ok()
        .filter(|oid| !oid.bytes().all(|byte| byte == b'0'))
        .ok_or_else(|| input_error("select one full nonzero Git commit OID (40 or 64 hex digits)"))?
        .to_ascii_lowercase();
    let repo = std::path::absolute(repo.as_ref())?;
    let review = match review(&repo, name, &oid) {
        Ok(token) => BranchCreateReview::Checkpoint { token },
        Err(reason) => BranchCreateReview::Refused(reason),
    };
    Ok(BranchCreatePreview {
        name: name_ref,
        oid,
        review,
    })
}

fn requested_name(name: &str) -> io::Result<GitRef> {
    let invalid = || {
        input_error("select one portable NFC short Git branch name (not a revision, path alias, or reserved component)")
    };
    if name.is_empty()
        || name.len() > MAX_NEW_REF_BYTES
        || name.starts_with('-')
        || name.eq_ignore_ascii_case("HEAD")
        || name
            .get(..5)
            .is_some_and(|s| s.eq_ignore_ascii_case("refs/"))
        || !is_nfc(name)
        || name.split('/').count() > MAX_COMPONENTS
        || secrets::credential_bytes(name.as_bytes())
    {
        return Err(invalid());
    }
    for component in name.split('/') {
        if component.len() > MAX_COMPONENT_BYTES
            || !component
                .chars()
                .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.'))
            || secrets::credential_bytes(component.as_bytes())
            || !portable_component(component)
        {
            return Err(invalid());
        }
    }
    reference(format!("refs/heads/{name}").as_bytes()).map_err(|_| invalid())
}

fn alias_key(segment: &str) -> String {
    // Deliberately conservative compatibility/case comparison, not a claim
    // to model every mounted filesystem's name equivalence. The second case
    // map handles expansions such as lower sharp-s to upper SS.
    segment
        .nfkc()
        .flat_map(char::to_lowercase)
        .flat_map(char::to_uppercase)
        .nfkc()
        .collect()
}

fn portable_component(component: &str) -> bool {
    let key = alias_key(component);
    if key.is_empty()
        || key.starts_with('.')
        || key.ends_with(['.', ' '])
        || key.ends_with(".LOCK")
        || key.chars().any(|c| {
            c.is_control()
                || c.is_whitespace()
                || is_combining_mark(c)
                || !(c.is_alphanumeric() || c.is_ascii_graphic())
                || secrets::bidi_control(c)
                || matches!(
                    c,
                    '/' | '\\' | ':' | '<' | '>' | '|' | '"' | '?' | '*' | '[' | '~' | '^'
                )
        })
    {
        return false;
    }
    let stem = key.split('.').next().unwrap_or_default();
    !matches!(stem, "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
        && !((stem.starts_with("COM") || stem.starts_with("LPT"))
            && matches!(stem.as_bytes().get(3..), Some([b'1'..=b'9'])))
}

fn review(repo: &Path, name: &str, oid: &str) -> Check<String> {
    let budget = Budget::new();
    let paths = LocalPaths::new().map_err(|_| Refusal::RepositoryUnverified)?;
    let root = paths
        .canonical_local(repo)
        .map_err(|_| Refusal::RepositoryUnverified)?;
    let local = namespace::Repository::open(&paths, &root)?;
    // Establish the real object hash format before decoding stored refs.
    // No real index, working-tree file or reflog body is opened.
    let profile = ReadRepository::open(&paths, &root, &budget, Some(oid.len()))?;
    let initial = local.observe(profile.width, &budget)?;
    local.check_candidate(&initial, name, &budget)?;
    check_policy(&profile, &budget)?;
    check_native_name(&profile, &budget, name)?;
    check_commit(&profile, &budget, oid)?;
    if let Some(head) = initial.head.oid() {
        if head != oid
            && !matches!(
                object_info(&profile.command(), &budget, head)?,
                Some((ObjectKind::Commit, _))
            )
        {
            return Err(Refusal::HeadUnverified);
        }
    }
    let state = initial.bind(&root, name, oid)?;
    let token = git_hash(&profile, &budget, "blob", &state)?;
    // Reopen the repository directory to catch even a replaced .git root.
    // The pair of observations is not an OS lock or a guarantee of persistence.
    let final_read = namespace::Repository::open(&paths, &root)
        .and_then(|current| current.observe(oid.len(), &budget));
    match final_read {
        Ok(current) if current == initial => {}
        Err(Refusal::ResourceLimit) => return Err(Refusal::ResourceLimit),
        _ => return Err(Refusal::ChangedDuringPreview),
    }
    profile.verify_store()?;
    Ok(format!("{TOKEN_PREFIX}{token}"))
}

fn check_policy(profile: &ReadRepository<'_>, budget: &Budget) -> Check<()> {
    let checked = budget.run(profile.config().args([
        "--no-includes", "--name-only", "--get-regexp",
        r"^(core\.(hookspath|worktree|bare)|hook\..*|include(if)?\..+|extensions\.(worktreeconfig|refstorage))$",
    ]), 16 * 1024)?;
    if missing_config(&checked) {
        return Ok(());
    }
    if !checked.success() || !checked.stderr.is_empty() || checked.stdout.is_empty() {
        return Err(Refusal::ProjectConfigUnverified);
    }
    for key in checked
        .stdout
        .split(|&byte| byte == b'\n')
        .map(line)
        .filter(|row| !row.is_empty())
    {
        match key {
            b"core.hookspath" => return Err(Refusal::HookPolicyUnverified),
            key if key.starts_with(b"hook.") => return Err(Refusal::HookPolicyUnverified),
            b"core.worktree" | b"extensions.worktreeconfig" => {
                return Err(Refusal::ExternalWorktree)
            }
            b"core.bare" => {
                let result = budget.run(
                    profile
                        .config()
                        .args(["--no-includes", "--type=bool", "--get", "core.bare"]),
                    1024,
                )?;
                if !result.success()
                    || !result.stderr.is_empty()
                    || line(&result.stdout) != b"false"
                {
                    return Err(Refusal::ExternalWorktree);
                }
            }
            b"extensions.refstorage" => {
                let result = budget.run(
                    profile
                        .config()
                        .args(["--no-includes", "--get", "extensions.refstorage"]),
                    1024,
                )?;
                if !result.success()
                    || !result.stderr.is_empty()
                    || line(&result.stdout) != b"files"
                {
                    return Err(Refusal::ProjectConfigUnverified);
                }
            }
            _ => return Err(Refusal::ProjectConfigUnverified),
        }
    }
    Ok(())
}

fn check_native_name(profile: &ReadRepository<'_>, budget: &Budget, name: &str) -> Check<()> {
    // `name` passed the narrow lexical filter, so `--branch` cannot expand
    // @{-N}, look at a reflog, or interpret it as an option.
    let checked = budget.run(
        profile
            .command()
            .args(["check-ref-format", "--branch", name]),
        MAX_NEW_REF_BYTES + 32,
    )?;
    if !checked.success() || !checked.stderr.is_empty() || line(&checked.stdout) != name.as_bytes()
    {
        return Err(Refusal::NameRejected);
    }
    Ok(())
}

fn check_commit(profile: &ReadRepository<'_>, budget: &Budget, oid: &str) -> Check<()> {
    let data = match object_info(&profile.command(), budget, oid)? {
        None => return Err(Refusal::CommitAbsent),
        Some((ObjectKind::Commit, bytes)) if bytes <= MAX_COMMIT_BYTES as u64 => bytes,
        Some((ObjectKind::Commit, _)) => return Err(Refusal::ResourceLimit),
        _ => return Err(Refusal::NotACommit),
    };
    // Verify the exact bytes hash to this OID, not just an object filename
    // with an apparently valid header. No content leaves this private read.
    let raw = budget.object_output(
        profile.command().args(["cat-file", "commit", oid]),
        MAX_COMMIT_BYTES,
    )?;
    if raw.len() as u64 != data || git_hash(profile, budget, "commit", &raw)? != oid {
        return Err(Refusal::ObjectUnverified);
    }
    let parsed = budget.object_output(
        profile.command().args([
            "log",
            "--max-count=1",
            "--format=%H",
            "--no-patch",
            "--no-notes",
            "--no-show-signature",
            oid,
        ]),
        256,
    )?;
    if line(&parsed) != oid.as_bytes() {
        return Err(Refusal::ObjectUnverified);
    }
    Ok(())
}

fn git_hash(
    profile: &ReadRepository<'_>,
    budget: &Budget,
    kind: &str,
    state: &[u8],
) -> Check<String> {
    let command = profile
        .command()
        .args(["hash-object", "--no-filters", "-t", kind, "--stdin"])
        .stdin_bytes(state)
        .map_err(|_| Refusal::ResourceLimit)?;
    let bytes = budget.object_output(command, 256)?;
    let oid = line(&bytes);
    if !hex(oid, profile.width) || oid.iter().all(|&b| b == b'0') {
        return Err(Refusal::ObjectUnverified);
    }
    parse::object_id(oid).map_err(|_| Refusal::ObjectUnverified)
}
