//! Local commit transaction. Preview uses copied index and a temporary
//! object store, commit uses exact snapshot+branch CAS and no implicit add.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use tempfile::TempDir;

use super::{
    complete, execute, failed, input_error, local_path, parse, run, secrets, CommandSpec, GitPath,
    GitRepo,
};

const MAX_INDEX_BYTES: usize = 8 * 1024 * 1024;
const MAX_CHANGES: usize = 256;
const MAX_SCAN_BLOB: usize = 1024 * 1024;
const MAX_SCAN_TOTAL: usize = 3 * 1024 * 1024;
pub(super) const MAX_MESSAGE: usize = 8192;
const TOKEN_PREFIX: &str = "forma-commit-v1-";

#[derive(Clone, Debug)]
pub struct CommitPreview {
    pub branch: String,
    pub head: Option<String>,
    pub tree: String,
    pub changed_paths: Vec<GitPath>,
    /// Copy this token exactly. It is not secret; it binds all preview
    /// context and is valid only while HEAD and the index are unchanged.
    pub confirmation: String,
}

#[derive(Clone, Debug)]
pub struct CommitReceipt {
    pub branch: String,
    pub oid: String,
    pub tree: String,
}

#[derive(Clone, Eq, PartialEq)]
pub(super) struct Head {
    pub(super) branch: String,
    pub(super) oid: Option<String>,
}

pub(super) struct Snapshot {
    _temp: TempDir,
    pub(super) index: PathBuf,
    objects: PathBuf,
    empty_hooks: PathBuf,
    alternates: OsString,
}

impl Snapshot {
    pub(super) fn new(repo: &GitRepo, bytes: &[u8]) -> io::Result<Self> {
        let parent = std::env::temp_dir().canonicalize()?;
        local_path(&parent)?;
        if parent.starts_with(&repo.root) {
            return Err(input_error(
                "commit snapshot temporary directory must be outside the selected repository",
            ));
        }
        let temp = tempfile::Builder::new()
            .prefix("forma-commit-")
            .tempdir_in(parent)?;
        #[cfg(windows)]
        let directory = super::git_windows_directory(&temp.path().canonicalize()?)?;
        #[cfg(not(windows))]
        let directory = temp.path().to_path_buf();
        let index = directory.join("index");
        let objects = directory.join("objects");
        let empty_hooks = directory.join("disabled-hooks");
        fs::create_dir(&objects)?;
        fs::create_dir(&empty_hooks)?;
        fs::write(&index, bytes)?;
        let repo_objects = repo.command_dir.join(".git").join("objects");
        if !fs::symlink_metadata(&repo_objects)?.file_type().is_dir() {
            return Err(input_error(
                "commit requires a direct local Git object directory",
            ));
        }
        let alternates = std::env::join_paths([repo_objects])
            .map_err(|_| input_error("repository object path cannot be isolated safely"))?;
        Ok(Self {
            _temp: temp,
            index,
            objects,
            empty_hooks,
            alternates,
        })
    }

    pub(super) fn directory(&self) -> &Path {
        self.index.parent().expect("private index has a parent")
    }

    pub(super) fn temporary(&self, command: CommandSpec) -> CommandSpec {
        command
            .env("GIT_INDEX_FILE", &self.index)
            .env("GIT_OBJECT_DIRECTORY", &self.objects)
            .env("GIT_ALTERNATE_OBJECT_DIRECTORIES", &self.alternates)
    }

    pub(super) fn command(&self, command: CommandSpec) -> CommandSpec {
        let mut hooks = OsString::from("core.hooksPath=");
        hooks.push(&self.empty_hooks);
        command.arg("-c").arg(hooks).args([
            "-c",
            "commit.gpgSign=false",
            "-c",
            "gc.auto=0",
            "-c",
            "maintenance.auto=false",
            "-c",
            "core.splitIndex=false",
        ])
    }
}

pub(super) struct Lock {
    path: PathBuf,
    file: Option<File>,
    owns_path: bool,
}

impl Lock {
    pub(super) fn index(repo: &GitRepo) -> io::Result<Self> {
        let path = repo.git_dir.join("index.lock");
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(&path).map_err(|e| {
            if e.kind() == io::ErrorKind::AlreadyExists {
                io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "repository index is locked; finish the other Git operation first",
                )
            } else {
                e
            }
        })?;
        Ok(Self {
            path,
            file: Some(file),
            owns_path: true,
        })
    }

    pub(super) fn prepare_replace(
        &mut self,
        data: &[u8],
        permissions: fs::Permissions,
    ) -> io::Result<()> {
        let lock = self.file.as_mut().expect("owned open index lock");
        lock.write_all(data)?;
        lock.set_permissions(permissions)?;
        lock.sync_all()
    }

    pub(super) fn replace(mut self, index: &Path) -> io::Result<()> {
        self.file.take();
        fs::rename(&self.path, index)?;
        // After the atomic rename another Git operation can own a fresh lock.
        self.owns_path = false;
        Ok(())
    }
}
impl Drop for Lock {
    fn drop(&mut self) {
        self.file.take();
        if self.owns_path {
            let _ = fs::remove_file(&self.path);
        }
    }
}

#[derive(Debug)]
struct Changes {
    paths: Vec<GitPath>,
    blobs: BTreeSet<String>,
}

struct Plan {
    head: Head,
    tree: String,
    token: String,
    changes: Changes,
    snapshot: Snapshot,
}

impl GitRepo {
    /// Build and inspect the exact staged tree without writing into the
    /// repository. Refuse configured hooks rather than silently bypassing
    /// active local or global project policy.
    pub fn preview_commit(&self) -> io::Result<CommitPreview> {
        self.commit_preflight()?;
        let initial = self.read_index()?;
        let plan = self.prepare_commit(&initial)?;
        self.scan_commit(&plan)?;
        self.verify_unchanged(&plan.head, &initial)?;
        Ok(CommitPreview {
            branch: plan.head.branch,
            head: plan.head.oid,
            tree: plan.tree,
            changed_paths: plan.changes.paths,
            confirmation: plan.token,
        })
    }

    /// The caller explicitly supplies the exact preview token and message.
    /// No implicit staging, hooks or editor. Ordinary branch commits only.
    pub fn commit_confirmed(&self, confirmed: &str, message: &str) -> io::Result<CommitReceipt> {
        validate_token(confirmed)?;
        validate_message(message)?;
        self.commit_preflight()?;
        let _lock = Lock::index(self)?;
        let initial = self.read_index()?;
        let plan = self.prepare_commit(&initial)?;
        if plan.token != confirmed {
            return Err(stale());
        }
        self.scan_commit(&plan)?;
        self.check_commit_hooks()?;
        let (name, email) = self.commit_identity()?;
        self.verify_unchanged(&plan.head, &initial)?;

        // Materialize the verified tree in the real object database using
        // the private index. Neither the worktree nor the real index is written.
        let tree = oid_line(&execute(
            &plan
                .snapshot
                .command(self.base())
                .env("GIT_INDEX_FILE", &plan.snapshot.index)
                .arg("write-tree"),
            "materialize confirmed tree",
        )?)?;
        if tree != plan.tree {
            return Err(stale());
        }
        self.verify_unchanged(&plan.head, &initial)?;
        let author = plan
            .snapshot
            .command(self.base())
            .env("GIT_AUTHOR_NAME", &name)
            .env("GIT_AUTHOR_EMAIL", &email)
            .env("GIT_COMMITTER_NAME", &name)
            .env("GIT_COMMITTER_EMAIL", &email);
        let mut create = author.arg("commit-tree").arg(&tree).arg("--no-gpg-sign");
        if let Some(parent) = &plan.head.oid {
            create = create.arg("-p").arg(parent);
        }
        let oid = oid_line(&execute(
            &create.args(["-F", "-"]).stdin_bytes(message)?,
            "create confirmed commit object",
        )?)?;
        // Git's real index lock blocks concurrent cooperating writers. The
        // additional snapshot/branch check catches other changes before the
        // reference CAS. On failure a Git object may be unreachable, but
        // no branch or worktree is changed by this transaction.
        self.verify_unchanged(&plan.head, &initial)?;
        let old = plan
            .head
            .oid
            .clone()
            .unwrap_or_else(|| "0".repeat(oid.len()));
        let update = plan
            .snapshot
            .command(self.base())
            .args([
                "update-ref",
                "--no-deref",
                "-m",
                "Forma: explicit confirmed commit",
            ])
            .arg(&plan.head.branch)
            .arg(&oid)
            .arg(old);
        execute(&update, "update confirmed branch")?;
        Ok(CommitReceipt {
            branch: plan.head.branch,
            oid,
            tree,
        })
    }

    fn commit_preflight(&self) -> io::Result<()> {
        self.require_modern_git()?;
        self.require_ordinary_layout()?;
        self.check_commit_hooks()
    }

    pub(super) fn require_ordinary_layout(&self) -> io::Result<()> {
        for entry in [
            "commondir",
            "MERGE_HEAD",
            "REBASE_HEAD",
            "CHERRY_PICK_HEAD",
            "REVERT_HEAD",
            "rebase-apply",
            "rebase-merge",
            "sequencer",
        ] {
            match fs::symlink_metadata(self.git_dir.join(entry)) {
                Ok(_) => {
                    return Err(input_error(
                        "use regular Git for a merge, rebase or non-ordinary commit layout",
                    ))
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    fn check_commit_hooks(&self) -> io::Result<()> {
        self.require_no_hooks(&[
            "pre-commit",
            "prepare-commit-msg",
            "commit-msg",
            "post-commit",
            "post-rewrite",
            "reference-transaction",
            "pre-auto-gc",
        ])
    }

    pub(super) fn require_no_hooks(&self, hooks_to_check: &[&str]) -> io::Result<()> {
        // Detect effective hooks configuration without loading it into the
        // subsequent commit commands. Ask for the key name only, not values.
        let mut probe = self.base_config(false).args([
            "config",
            "--includes",
            "--null",
            "--name-only",
            "--get-regexp",
            r"^core\.hookspath$",
        ]);
        if [
            "GIT_CONFIG_GLOBAL",
            "GIT_CONFIG_SYSTEM",
            "GIT_CONFIG_COUNT",
            "GIT_CONFIG_PARAMETERS",
        ]
        .iter()
        .any(|name| std::env::var_os(name).is_some())
        {
            return Err(input_error("custom Git configuration environment is present; use regular Git to honor project checks"));
        }
        if let Some(directory) = std::env::var_os("XDG_CONFIG_HOME") {
            let directory = Path::new(&directory);
            if !directory.is_absolute() || local_path(directory).is_err() {
                return Err(input_error(
                    "custom Git config directory is not a local absolute path",
                ));
            }
            probe = probe.env("XDG_CONFIG_HOME", directory);
        }
        let configured = complete(run(&probe)?)?;
        if configured.success() {
            return Err(input_error(
                "a Git hooks directory is configured; use regular Git to honor project checks",
            ));
        }
        if configured.exit_code != Some(1)
            || !configured.stderr.is_empty()
            || !configured.stdout.is_empty()
        {
            return Err(failed("verify configured commit hooks", &configured));
        }
        let hooks = self.git_dir.join("hooks");
        match fs::symlink_metadata(&hooks) {
            Ok(meta) if !meta.file_type().is_dir() => {
                return Err(input_error(
                    "Git hooks directory is not a direct local directory; use regular Git",
                ));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
            Ok(_) => {}
        }
        for name in hooks_to_check {
            let meta = match fs::symlink_metadata(hooks.join(name)) {
                Ok(meta) => meta,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            #[cfg(unix)]
            let active = {
                use std::os::unix::fs::PermissionsExt;
                !meta.file_type().is_file() || meta.permissions().mode() & 0o111 != 0
            };
            #[cfg(not(unix))]
            let active = {
                let _ = meta;
                true
            };
            if active {
                return Err(input_error("active Git commit/reference or index hook found; use regular Git to honor project checks"));
            }
        }
        Ok(())
    }

    fn commit_identity(&self) -> io::Result<(String, String)> {
        let value = |key| -> io::Result<String> {
            let command = self
                .base()
                .args(["config", "--includes", "--null", "--get", key]);
            let found = complete(run(&command)?)?;
            let invalid = || {
                input_error(
                    "configure a valid local Git user.name and user.email before committing",
                )
            };
            if !found.success() {
                return Err(invalid());
            }
            let mut fields = parse::fields(&found.stdout)?;
            let raw = fields.next().ok_or_else(invalid)?;
            let val = std::str::from_utf8(raw).map_err(|_| invalid())?;
            if val.trim().is_empty()
                || val.len() > 512
                || fields.next().is_some()
                || val
                    .chars()
                    .any(|c| c.is_control() || matches!(c, '<' | '>'))
                || secrets::credential_bytes(raw)
            {
                return Err(invalid());
            }
            Ok(val.to_string())
        };
        let name = value("user.name")?;
        let email = value("user.email")?;
        if email.chars().any(char::is_whitespace)
            || !email
                .split_once('@')
                .is_some_and(|(a, b)| !a.is_empty() && !b.is_empty() && !b.contains('@'))
        {
            return Err(input_error(
                "configure a valid local Git user.email before committing",
            ));
        }
        Ok((name, email))
    }

    pub(super) fn read_index(&self) -> io::Result<Vec<u8>> {
        read_index_file(&self.git_dir.join("index"))
    }

    pub(super) fn commit_head(&self) -> io::Result<Head> {
        let command = self.base().args(["symbolic-ref", "--quiet", "HEAD"]);
        let result = complete(run(&command)?)?;
        if !result.success() {
            return Err(input_error(
                "select an ordinary local branch, not detached HEAD",
            ));
        }
        let branch = std::str::from_utf8(line(&result.stdout)).map_err(|_| invalid())?;
        if !branch.starts_with("refs/heads/")
            || branch.len() > 512
            || branch
                .chars()
                .any(|c| c.is_whitespace() || c.is_control() || secrets::bidi_control(c))
        {
            return Err(input_error("Git HEAD is not an ordinary local branch"));
        }
        if secrets::credential_bytes(branch.as_bytes()) {
            return Err(input_error(
                "the selected branch name resembles credential data",
            ));
        }
        let validate = self.base().arg("check-ref-format").arg(branch);
        execute(&validate, "verify local branch name")?;
        Ok(Head {
            branch: branch.to_owned(),
            oid: self.head_oid()?,
        })
    }

    pub(super) fn verify_unchanged(&self, head: &Head, index: &[u8]) -> io::Result<()> {
        if self.commit_head()? != *head || self.read_index()? != index {
            return Err(stale());
        }
        Ok(())
    }

    pub(super) fn require_unsplit_index(&self) -> io::Result<()> {
        // Git refreshes the real shared-index companion's mtime even when
        // reading a private GIT_INDEX_FILE. Refuse this layout without asking
        // Git to open our copied index. Check after reading the primary index:
        // Git installs the companion before publishing a split primary index.
        for (i, entry) in fs::read_dir(&self.git_dir)?.enumerate() {
            if i >= 1024 {
                return Err(input_error(
                    "too many Git metadata entries to verify a local commit safely",
                ));
            }
            let name = entry?.file_name();
            if name
                .to_str()
                .and_then(|name| name.strip_prefix("sharedindex."))
                .is_some_and(|suffix| {
                    matches!(suffix.len(), 40 | 64) && suffix.bytes().all(|b| b.is_ascii_hexdigit())
                })
            {
                return Err(input_error("split-index metadata is present; use regular Git to commit without touching it during preview"));
            }
        }
        Ok(())
    }

    fn prepare_commit(&self, index: &[u8]) -> io::Result<Plan> {
        self.require_unsplit_index()?;
        let head = self.commit_head()?;
        let snapshot = Snapshot::new(self, index)?;
        let local = snapshot.command(self.base());
        let hash = oid_line(&execute(
            &local
                .clone()
                .args(["hash-object", "--no-filters", "--"])
                .arg(&snapshot.index),
            "hash index snapshot",
        )?)?;
        let temp = snapshot.temporary(local.clone());
        let tree = oid_line(&execute(
            &temp.clone().arg("write-tree"),
            "build staged tree in snapshot",
        )?)?;
        let base = match &head.oid {
            Some(commit) => commit.clone(),
            None => oid_line(&execute(
                &temp
                    .clone()
                    .args(["hash-object", "-t", "tree", "-w", "--stdin"]),
                "build empty base tree",
            )?)?,
        };
        let diff = temp
            .clone()
            .args([
                "diff-tree",
                "--raw",
                "--no-abbrev",
                "--no-renames",
                "--no-commit-id",
                "--no-ext-diff",
                "--no-textconv",
                "--ignore-submodules=none",
                "-r",
                "-z",
            ])
            .arg(base)
            .arg(&tree)
            .arg("--");
        let changes = changes(&execute(&diff, "inspect staged changes")?)?;
        if changes.paths.is_empty() {
            return Err(input_error("there are no staged changes to commit"));
        }
        let mut combined = Vec::new();
        for field in [
            TOKEN_PREFIX.as_bytes(),
            self.root.as_os_str().as_encoded_bytes(),
            head.branch.as_bytes(),
            head.oid.as_deref().unwrap_or("unborn").as_bytes(),
            hash.as_bytes(),
            tree.as_bytes(),
        ] {
            combined.extend_from_slice(field);
            combined.push(0);
        }
        let token_hash = oid_line(&execute(
            &temp
                .args(["hash-object", "--stdin"])
                .stdin_bytes(combined)?,
            "bind commit preview",
        )?)?;
        Ok(Plan {
            head,
            tree,
            token: format!("{TOKEN_PREFIX}{token_hash}"),
            changes,
            snapshot,
        })
    }

    fn scan_commit(&self, plan: &Plan) -> io::Result<()> {
        if plan.changes.blobs.is_empty() {
            return Ok(());
        }
        let list = format!(
            "{}\n",
            plan.changes
                .blobs
                .iter()
                .cloned()
                .collect::<Vec<_>>()
                .join("\n")
        );
        let command = plan
            .snapshot
            .temporary(plan.snapshot.command(self.base()))
            .arg("cat-file");
        let format = command
            .clone()
            .arg("--batch-check=%(objectname) %(objecttype) %(objectsize)")
            .stdin_bytes(&list)?;
        let expected = sizes(
            &execute(&format, "bound staged blob sizes")?,
            &plan.changes.blobs,
        )?;
        let batch = command.arg("--batch").stdin_bytes(&list)?;
        scan_blobs(&execute(&batch, "scan staged blob content")?, &expected)
    }
}

pub(super) fn read_index_file(path: &Path) -> io::Result<Vec<u8>> {
    let meta = fs::symlink_metadata(path).map_err(|e| {
        if e.kind() == io::ErrorKind::NotFound {
            input_error("there is no staged Git index")
        } else {
            e
        }
    })?;
    if !meta.file_type().is_file() || meta.len() > MAX_INDEX_BYTES as u64 {
        return Err(input_error(
            "commit preview requires a direct Git index no larger than 8 MiB",
        ));
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(input_error("Git index is no longer a direct file"));
    }
    let mut bytes = Vec::new();
    file.take(MAX_INDEX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_INDEX_BYTES {
        return Err(input_error("Git index grew beyond its preview limit"));
    }
    Ok(bytes)
}

fn changes(raw: &[u8]) -> io::Result<Changes> {
    let mut fields = parse::fields(raw)?;
    let mut changes = Changes {
        paths: Vec::new(),
        blobs: BTreeSet::new(),
    };
    while let Some(header) = fields.next() {
        let path = fields.next().ok_or_else(invalid)?;
        let items: Vec<_> = header.split(|&b| b == b' ').collect();
        let [_, mode, _, oid, kind] = items.as_slice() else {
            return Err(invalid());
        };
        if path.is_empty() || path.len() > super::MAX_PATH || changes.paths.len() >= MAX_CHANGES {
            return Err(input_error(
                "commit exceeds its bounded staged change limit",
            ));
        }
        if secrets::credential_bytes(path) || (*kind != b"D" && secrets::sensitive_path(path)) {
            return Err(input_error(
                "commit blocked: staged path resembles a private credential",
            ));
        }
        match *kind{
            b"D" if *mode==b"000000"=>{},
            b"A"|b"M"|b"T" if matches!(*mode,b"100644"|b"100755")=>{
                changes.blobs.insert(parse::object_id(oid)?);
            }
            _=>return Err(input_error("commit preview accepts only regular-file changes; use regular Git for other entries")),
        }
        changes.paths.push(GitPath(path.to_vec()));
    }
    Ok(changes)
}

fn line(bytes: &[u8]) -> &[u8] {
    let bytes = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    bytes.strip_suffix(b"\r").unwrap_or(bytes)
}
pub(super) fn oid_line(bytes: &[u8]) -> io::Result<String> {
    parse::object_id(line(bytes))
}
fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid staged Git snapshot or machine output",
    )
}
fn stale() -> io::Error {
    input_error("commit preview no longer matches branch, HEAD or index; preview again")
}

fn validate_token(token: &str) -> io::Result<()> {
    let Some(hash) = token.strip_prefix(TOKEN_PREFIX) else {
        return Err(input_error(
            "supply the exact commit-preview confirmation token",
        ));
    };
    parse::object_id(hash.as_bytes())
        .map(|_| ())
        .map_err(|_| input_error("invalid commit-preview confirmation token"))
}

fn validate_message(message: &str) -> io::Result<()> {
    if message.len() > MAX_MESSAGE
        || message
            .lines()
            .next()
            .is_none_or(|line| line.trim().is_empty())
        || message
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\t') || secrets::bidi_control(c))
    {
        return Err(input_error(
            "commit message must start with text, contain no raw controls, and fit in 8 KiB UTF-8",
        ));
    }
    if secrets::credential_bytes(message.as_bytes()) {
        return Err(input_error(
            "commit blocked: message resembles a private credential",
        ));
    }
    Ok(())
}

fn blob_header(line: &[u8]) -> io::Result<(String, usize)> {
    let t: Vec<_> = line.split(|&b| b == b' ').collect();
    let [oid, b"blob", size] = t.as_slice() else {
        return Err(invalid());
    };
    let size = std::str::from_utf8(size)
        .ok()
        .and_then(|s| s.parse().ok())
        .ok_or_else(invalid)?;
    Ok((parse::object_id(oid)?, size))
}

fn sizes(output: &[u8], expected: &BTreeSet<String>) -> io::Result<BTreeMap<String, usize>> {
    let mut result = BTreeMap::new();
    let mut total = 0usize;
    for row in output.split(|&b| b == b'\n').filter(|row| !row.is_empty()) {
        let (oid, size) = blob_header(row)?;
        if !expected.contains(&oid) || result.insert(oid, size).is_some() {
            return Err(invalid());
        }
        total = total.saturating_add(size);
        if size > MAX_SCAN_BLOB || total > MAX_SCAN_TOTAL {
            return Err(input_error(
                "commit blocked: staged content exceeds the bounded secret scan",
            ));
        }
    }
    if result.len() != expected.len() {
        return Err(invalid());
    }
    Ok(result)
}

fn scan_blobs(mut output: &[u8], expected: &BTreeMap<String, usize>) -> io::Result<()> {
    for (wanted, &size) in expected {
        let at = output
            .iter()
            .position(|&b| b == b'\n')
            .ok_or_else(invalid)?;
        let (oid, actual) = blob_header(&output[..at])?;
        if &oid != wanted || actual != size {
            return Err(invalid());
        }
        output = &output[at + 1..];
        if output.get(size) != Some(&b'\n') {
            return Err(invalid());
        }
        let data = &output[..size];
        if std::str::from_utf8(data).is_err() || data.contains(&0) {
            return Err(input_error("commit blocked: opaque staged content cannot be checked by the text-only secret scan"));
        }
        if secrets::credential_bytes(data) {
            return Err(input_error(
                "commit blocked: staged content resembles a private credential",
            ));
        }
        output = &output[size + 1..];
    }
    if !output.is_empty() {
        return Err(invalid());
    }
    Ok(())
}
