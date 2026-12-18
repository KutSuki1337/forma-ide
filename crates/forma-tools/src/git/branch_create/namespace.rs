//! Bounded inspection of the files backend. Read HEAD and packed refs, plus
//! the exact current loose ref if needed. Scan names (not bodies) in the
//! remaining heads and reflogs. Refuse linked, symbolic or ambiguous storage.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::fs::{Dir, Metadata, OpenOptions};

use super::{
    alias_key, hex, line, portable_component, reference, Budget, Check, LocalPaths, Refusal,
    TOKEN_PREFIX,
};

const MAX_REF_FILE: usize = 2048;
const MAX_PACKED_REFS: usize = 512 * 1024;
const MAX_NAMESPACE_ENTRIES: usize = 4096;
const MAX_DEPTH: usize = 32;
const MAX_REF_PATH: usize = 1024;
const MAX_TOKEN_INPUT: usize = 768 * 1024;

pub(super) struct Repository<'a> {
    local: &'a LocalPaths,
    git: Dir,
    path: PathBuf,
}

#[derive(Eq, PartialEq)]
pub(super) struct Observation {
    pub(super) head: Head,
    raw_head: Vec<u8>,
    git_dir: Stamp,
    refs: BTreeMap<String, Node>,
    reflogs: BTreeMap<String, Node>,
}

#[derive(Eq, PartialEq)]
pub(super) enum Head {
    Detached(String),
    Attached(String),
    Unborn(String),
}

impl Head {
    pub(super) fn oid(&self) -> Option<&str> {
        match self {
            Self::Detached(oid) | Self::Attached(oid) => Some(oid),
            Self::Unborn(_) => None,
        }
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Node {
    Directory,
    File,
}

type Names = BTreeMap<String, Node>;

impl<'a> Repository<'a> {
    pub(super) fn open(local: &'a LocalPaths, root: &Path) -> Check<Self> {
        let parent = Dir::open_ambient_dir(root, cap_std::ambient_authority())
            .map_err(|_| Refusal::RepositoryUnverified)?;
        let path = root.join(".git");
        let git = open_optional(local, &parent, &path)
            .map_err(|_| Refusal::ExternalWorktree)?
            .ok_or(Refusal::RepositoryUnverified)?;
        Ok(Self { local, git, path })
    }

    pub(super) fn observe(&self, width: usize, budget: &Budget) -> Check<Observation> {
        self.check_layout(budget)?;
        let git_dir = Stamp::new(
            &self
                .git
                .dir_metadata()
                .map_err(|_| Refusal::RepositoryUnverified)?,
        )?;
        let raw_head = read_regular(self.local, &self.git, &self.path.join("HEAD"), MAX_REF_FILE)?
            .ok_or(Refusal::HeadUnverified)?;
        let packed = read_regular(
            self.local,
            &self.git,
            &self.path.join("packed-refs"),
            MAX_PACKED_REFS,
        )?
        .unwrap_or_default();
        let packed = parse_packed(&packed, width, budget)?;
        let loose = self.scan(&["refs", "heads"], budget)?;
        let reflogs = self.scan(&["logs", "refs", "heads"], budget)?;
        let head = self.head(&raw_head, width, &loose, &packed)?;
        let mut refs = loose;
        for (name, _) in packed {
            budget.remaining()?;
            if refs.insert(name, Node::File) == Some(Node::Directory) {
                // A loose directory cannot also be a valid packed leaf.
                return Err(Refusal::NamespaceUnverified);
            }
        }
        if refs.len() + reflogs.len() > MAX_NAMESPACE_ENTRIES {
            return Err(Refusal::ResourceLimit);
        }
        Ok(Observation {
            head,
            raw_head,
            git_dir,
            refs,
            reflogs,
        })
    }

    pub(super) fn check_candidate(
        &self,
        observation: &Observation,
        name: &str,
        budget: &Budget,
    ) -> Check<()> {
        if observation.refs.get(name) == Some(&Node::File) {
            return Err(Refusal::NameExists);
        }
        let selected = Components::new(name);
        for (name, &kind) in &observation.refs {
            budget.remaining()?;
            if let Some(conflict) = conflicts(&selected, name, kind) {
                return Err(conflict);
            }
        }
        if let Head::Unborn(current) = &observation.head {
            if conflicts(&selected, current, Node::File).is_some() {
                return Err(Refusal::UnbornHeadConflict);
            }
        }
        for (name, &kind) in &observation.reflogs {
            budget.remaining()?;
            if conflicts(&selected, name, kind).is_some() {
                return Err(Refusal::ReflogConflict);
            }
        }
        // NFC/caseless detection is tested natively on Linux. Do not issue a
        // permission-like checkpoint for unchecked filesystem Unicode rules
        // on other platforms even though exact known conflicts still refuse.
        #[cfg(not(target_os = "linux"))]
        if !name.is_ascii()
            || matches!(&observation.head, Head::Unborn(current) if !current.is_ascii())
            || observation
                .refs
                .keys()
                .chain(observation.reflogs.keys())
                .any(|name| !name.is_ascii())
        {
            return Err(Refusal::UnicodePlatformUnverified);
        }
        Ok(())
    }

    fn check_layout(&self, budget: &Budget) -> Check<()> {
        let names = names(&self.git, budget)?;
        if ["commondir", "config.worktree"]
            .iter()
            .any(|name| contains_fixed(&names, name))
        {
            return Err(Refusal::ExternalWorktree);
        }
        if contains_fixed(&names, "reftable") {
            return Err(Refusal::NamespaceUnverified);
        }
        if let Some((dir, _)) = self
            .dir(&["worktrees"])
            .map_err(|_| Refusal::ExternalWorktree)?
        {
            let mut entries = dir.entries().map_err(|_| Refusal::ExternalWorktree)?;
            if entries.next().is_some() {
                return Err(Refusal::ExternalWorktree);
            }
        }
        for marker in [
            "HEAD.lock",
            "index.lock",
            "config.lock",
            "packed-refs.lock",
            "MERGE_HEAD",
            "MERGE_AUTOSTASH",
            "CHERRY_PICK_HEAD",
            "REVERT_HEAD",
            "REBASE_HEAD",
            "rebase-apply",
            "rebase-merge",
            "sequencer",
            "BISECT_LOG",
        ] {
            if contains_fixed(&names, marker) {
                return Err(Refusal::RepositoryBusy);
            }
        }
        if contains_fixed(&names, "hooks") {
            let (hooks, _) = self
                .dir(&["hooks"])
                .map_err(|_| Refusal::HookPolicyUnverified)?
                .ok_or(Refusal::HookPolicyUnverified)?;
            let markers = self::names(&hooks, budget).map_err(|_| Refusal::HookPolicyUnverified)?;
            for hook in ["reference-transaction", "post-index-change", "pre-auto-gc"] {
                if markers.iter().any(|entry| entry.eq_ignore_ascii_case(hook)) {
                    return Err(Refusal::HookPolicyUnverified);
                }
            }
        }
        Ok(())
    }

    fn dir(&self, segments: &[&str]) -> Check<Option<(Dir, PathBuf)>> {
        let mut folder = self
            .git
            .try_clone()
            .map_err(|_| Refusal::NamespaceUnverified)?;
        let mut path = self.path.clone();
        for part in segments {
            path.push(part);
            let Some(next) = open_optional(self.local, &folder, &path)? else {
                return Ok(None);
            };
            folder = next;
        }
        Ok(Some((folder, path)))
    }

    fn scan(&self, start: &[&str], budget: &Budget) -> Check<Names> {
        let mut map = BTreeMap::new();
        if let Some((dir, path)) = self.dir(start)? {
            scan_dir(self.local, &dir, &path, "", 0, budget, &mut map)?;
        }
        Ok(map)
    }

    fn head(
        &self,
        raw: &[u8],
        width: usize,
        loose: &Names,
        packed: &BTreeMap<String, String>,
    ) -> Check<Head> {
        let value = line(raw);
        let Some(symbol) = value.strip_prefix(b"ref: ") else {
            return read_oid(value, width)
                .map(Head::Detached)
                .ok_or(Refusal::HeadUnverified);
        };
        reference(symbol).map_err(|_| Refusal::HeadUnverified)?;
        let short = symbol
            .strip_prefix(b"refs/heads/")
            .ok_or(Refusal::HeadUnverified)?;
        let name = std::str::from_utf8(short).map_err(|_| Refusal::HeadUnverified)?;
        validate_observed_name(name).map_err(|_| Refusal::HeadUnverified)?;
        match loose.get(name) {
            Some(Node::File) => {
                let mut parts = vec!["refs", "heads"];
                let mut segments: Vec<_> = name.split('/').collect();
                let last = segments.pop().ok_or(Refusal::HeadUnverified)?;
                parts.extend(segments);
                let (parent, path) = self.dir(&parts)?.ok_or(Refusal::HeadUnverified)?;
                let value = read_regular(self.local, &parent, &path.join(last), MAX_REF_FILE)?
                    .ok_or(Refusal::ChangedDuringPreview)?;
                read_oid(line(&value), width)
                    .map(Head::Attached)
                    .ok_or(Refusal::HeadUnverified)
            }
            Some(Node::Directory) => Err(Refusal::HeadUnverified),
            None => {
                if let Some(oid) = packed.get(name) {
                    return Ok(Head::Attached(oid.clone()));
                }
                let selected = Components::new(name);
                if loose
                    .iter()
                    .any(|(name, &kind)| conflicts(&selected, name, kind).is_some())
                    || packed
                        .keys()
                        .any(|name| conflicts(&selected, name, Node::File).is_some())
                {
                    return Err(Refusal::HeadUnverified);
                }
                Ok(Head::Unborn(name.to_owned()))
            }
        }
    }
}

impl Observation {
    pub(super) fn bind(&self, root: &Path, name: &str, oid: &str) -> Check<Vec<u8>> {
        let mut input = Vec::new();
        for field in [
            TOKEN_PREFIX.as_bytes(),
            root.as_os_str().as_encoded_bytes(),
            name.as_bytes(),
            oid.as_bytes(),
            &self.raw_head,
        ] {
            frame(&mut input, field)?;
        }
        frame(&mut input, self.head.oid().unwrap_or_default().as_bytes())?;
        self.git_dir.bind(&mut input)?;
        for (tag, space) in [
            (b"local-heads", &self.refs),
            (b"reflog-path", &self.reflogs),
        ] {
            frame(&mut input, tag)?;
            frame(&mut input, &(space.len() as u64).to_le_bytes())?;
            for (name, kind) in space {
                frame(&mut input, name.as_bytes())?;
                frame(
                    &mut input,
                    if *kind == Node::Directory { b"d" } else { b"f" },
                )?;
            }
        }
        Ok(input)
    }
}

fn frame(output: &mut Vec<u8>, bytes: &[u8]) -> Check<()> {
    if output.len() + 8 + bytes.len() > MAX_TOKEN_INPUT {
        return Err(Refusal::ResourceLimit);
    }
    output.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
    output.extend_from_slice(bytes);
    Ok(())
}

struct Components<'a> {
    path: Vec<(&'a str, String)>,
}

impl<'a> Components<'a> {
    fn new(name: &'a str) -> Self {
        Self {
            path: name
                .split('/')
                .map(|part| (part, alias_key(part)))
                .collect(),
        }
    }
}

fn conflicts(candidate: &Components<'_>, other: &str, kind: Node) -> Option<Refusal> {
    let mut existing = other.split('/');
    for (wanted, alias) in &candidate.path {
        let Some(old) = existing.next() else {
            return (kind == Node::File).then_some(Refusal::RefPrefixConflict);
        };
        if old != *wanted {
            if alias_key(old) == *alias {
                return Some(Refusal::CaseOrUnicodeConflict);
            }
            return None;
        }
    }
    if existing.next().is_some() || kind == Node::Directory {
        Some(Refusal::RefPrefixConflict)
    } else {
        Some(Refusal::NameExists)
    }
}

fn contains_fixed(names: &BTreeSet<std::ffi::OsString>, name: &str) -> bool {
    names.iter().any(|entry| entry.eq_ignore_ascii_case(name))
}

fn names(dir: &Dir, budget: &Budget) -> Check<BTreeSet<std::ffi::OsString>> {
    let mut found = BTreeSet::new();
    for entry in dir.entries().map_err(|_| Refusal::NamespaceUnverified)? {
        budget.remaining()?;
        if found.len() >= MAX_NAMESPACE_ENTRIES {
            return Err(Refusal::ResourceLimit);
        }
        let name = entry.map_err(|_| Refusal::NamespaceUnverified)?.file_name();
        found.insert(name);
    }
    Ok(found)
}

fn scan_dir(
    local: &LocalPaths,
    dir: &Dir,
    absolute: &Path,
    prefix: &str,
    depth: usize,
    budget: &Budget,
    nodes: &mut Names,
) -> Check<()> {
    if depth > MAX_DEPTH {
        return Err(Refusal::ResourceLimit);
    }
    for entry in dir.entries().map_err(|_| Refusal::NamespaceUnverified)? {
        budget.remaining()?;
        if nodes.len() >= MAX_NAMESPACE_ENTRIES {
            return Err(Refusal::ResourceLimit);
        }
        let entry = entry.map_err(|_| Refusal::NamespaceUnverified)?;
        let file_name = entry.file_name();
        let name = file_name.to_str().ok_or(Refusal::NamespaceUnverified)?;
        if name.to_ascii_lowercase().ends_with(".lock") {
            return Err(Refusal::RepositoryBusy);
        }
        let path = if prefix.is_empty() {
            name.to_owned()
        } else {
            format!("{prefix}/{name}")
        };
        validate_observed_name(&path)?;
        let kind = entry
            .file_type()
            .map_err(|_| Refusal::NamespaceUnverified)?;
        if kind.is_dir() {
            let at = absolute.join(name);
            let next = open_optional(local, dir, &at)?.ok_or(Refusal::ChangedDuringPreview)?;
            nodes.insert(path.clone(), Node::Directory);
            scan_dir(local, &next, &at, &path, depth + 1, budget, nodes)?;
        } else if kind.is_file() {
            // Names suffice for collisions. In particular never open a reflog
            // body, an unrelated loose ref, or a symbolic target.
            nodes.insert(path, Node::File);
        } else {
            return Err(Refusal::NamespaceUnverified);
        }
    }
    Ok(())
}

fn validate_observed_name(name: &str) -> Check<()> {
    if name.len() > MAX_REF_PATH || name.split('/').count() > MAX_DEPTH {
        return Err(Refusal::ResourceLimit);
    }
    if !name.split('/').all(portable_component) {
        return Err(Refusal::NamespaceUnverified);
    }
    reference(format!("refs/heads/{name}").as_bytes()).map_err(|_| Refusal::NamespaceUnverified)?;
    Ok(())
}

fn parse_packed(bytes: &[u8], width: usize, budget: &Budget) -> Check<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    if bytes.is_empty() {
        return Ok(out);
    }
    let body = bytes
        .strip_suffix(b"\n")
        .ok_or(Refusal::NamespaceUnverified)?;
    let mut previous = false;
    for (i, row) in body.split(|&byte| byte == b'\n').map(line).enumerate() {
        if i >= MAX_NAMESPACE_ENTRIES * 2 {
            return Err(Refusal::ResourceLimit);
        }
        budget.remaining()?;
        if row.starts_with(b"#") && i == 0 {
            continue;
        }
        if let Some(peeled) = row.strip_prefix(b"^") {
            if !previous || read_oid(peeled, width).is_none() {
                return Err(Refusal::NamespaceUnverified);
            }
            previous = false;
            continue;
        }
        let space = row
            .iter()
            .position(|&b| b == b' ')
            .ok_or(Refusal::NamespaceUnverified)?;
        let oid = read_oid(&row[..space], width).ok_or(Refusal::NamespaceUnverified)?;
        let full = &row[space + 1..];
        reference(full).map_err(|_| Refusal::NamespaceUnverified)?;
        previous = true;
        let Some(short) = full.strip_prefix(b"refs/heads/") else {
            continue;
        };
        let name = std::str::from_utf8(short).map_err(|_| Refusal::NamespaceUnverified)?;
        validate_observed_name(name)?;
        if out.len() >= MAX_NAMESPACE_ENTRIES {
            return Err(Refusal::ResourceLimit);
        }
        if out.insert(name.to_owned(), oid).is_some() {
            return Err(Refusal::NamespaceUnverified);
        }
    }
    Ok(out)
}

fn read_oid(raw: &[u8], width: usize) -> Option<String> {
    if !hex(raw, width) || raw.iter().all(|&b| b == b'0') {
        return None;
    }
    std::str::from_utf8(raw).ok().map(str::to_owned)
}

fn open_optional(local: &LocalPaths, parent: &Dir, full: &Path) -> Check<Option<Dir>> {
    let name = full.file_name().ok_or(Refusal::NamespaceUnverified)?;
    if !checked(local, parent, full, name)? {
        return Ok(None);
    }
    let open = parent
        .open_dir_nofollow(name)
        .map_err(|_| Refusal::NamespaceUnverified)?;
    if reparse(
        &open
            .dir_metadata()
            .map_err(|_| Refusal::NamespaceUnverified)?,
    ) {
        return Err(Refusal::NamespaceUnverified);
    }
    Ok(Some(open))
}

fn checked(local: &LocalPaths, parent: &Dir, path: &Path, name: &OsStr) -> Check<bool> {
    match local.canonical_local(path) {
        Ok(actual) if actual == path => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            match parent.symlink_metadata(name) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
                _ => Err(Refusal::NamespaceUnverified),
            }
        }
        _ => Err(Refusal::NamespaceUnverified),
    }
}

fn read_regular(
    local: &LocalPaths,
    parent: &Dir,
    path: &Path,
    limit: usize,
) -> Check<Option<Vec<u8>>> {
    let name = path.file_name().ok_or(Refusal::NamespaceUnverified)?;
    if !checked(local, parent, path, name)? {
        return Ok(None);
    }
    let meta = parent
        .symlink_metadata(name)
        .map_err(|_| Refusal::ChangedDuringPreview)?;
    if !meta.file_type().is_file() || reparse(&meta) {
        return Err(Refusal::NamespaceUnverified);
    }
    if meta.len() > limit as u64 {
        return Err(Refusal::ResourceLimit);
    }
    let initial = Stamp::new(&meta)?;
    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    #[cfg(unix)]
    {
        use cap_fs_ext::OpenOptionsExt;
        options.custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32);
    }
    let file = parent
        .open_with(name, &options)
        .map_err(|_| Refusal::ChangedDuringPreview)?;
    let opened = file.metadata().map_err(|_| Refusal::ChangedDuringPreview)?;
    if !opened.file_type().is_file() || reparse(&opened) || Stamp::new(&opened)? != initial {
        return Err(Refusal::ChangedDuringPreview);
    }
    let mut bytes = Vec::new();
    (&file)
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| Refusal::ChangedDuringPreview)?;
    if bytes.len() as u64 != initial.len
        || Stamp::new(&file.metadata().map_err(|_| Refusal::ChangedDuringPreview)?)? != initial
    {
        return Err(Refusal::ChangedDuringPreview);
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

#[derive(Eq, PartialEq)]
struct Stamp {
    len: u64,
    modified: SystemTime,
    locator: [u64; 2],
}

impl Stamp {
    fn new(meta: &Metadata) -> Check<Self> {
        #[cfg(unix)]
        use cap_std::fs::MetadataExt;
        #[cfg(unix)]
        let locator = [meta.dev(), meta.ino()];
        #[cfg(windows)]
        use cap_std::fs::MetadataExt;
        #[cfg(windows)]
        let locator = [meta.creation_time(), u64::from(meta.file_attributes())];
        Ok(Self {
            len: meta.len(),
            modified: meta
                .modified()
                .map_err(|_| Refusal::NamespaceUnverified)?
                .into_std(),
            locator,
        })
    }

    fn bind(&self, output: &mut Vec<u8>) -> Check<()> {
        for value in self.locator {
            frame(output, &value.to_le_bytes())?;
        }
        let elapsed = self
            .modified
            .duration_since(UNIX_EPOCH)
            .map_err(|_| Refusal::NamespaceUnverified)?;
        frame(output, &elapsed.as_nanos().to_le_bytes())
    }
}
