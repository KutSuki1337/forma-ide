//! Read-only evidence of Rust std components in one explicitly selected
//! ordinary Rustup toolchain. This never runs a compiler, linker, or Rustup.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::fs::{Dir, Metadata, OpenOptions};

use super::paths::{local_absolute, LocalPaths};

const TARGETS: &[&str] = &[
    "aarch64-apple-darwin",
    "aarch64-pc-windows-msvc",
    "aarch64-unknown-linux-gnu",
    "wasm32-unknown-unknown",
    "x86_64-apple-darwin",
    "x86_64-pc-windows-gnu",
    "x86_64-pc-windows-msvc",
    "x86_64-unknown-linux-gnu",
];
const MAX_DEPTH: usize = 64;
const COMPONENT_BYTES: usize = 32 * 1024;
const COMPONENT_ROWS: usize = 256;
const MANIFEST_BYTES: usize = 128 * 1024;
const MANIFEST_ROWS: usize = 1024;
const DEADLINE: Duration = Duration::from_secs(3);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RustTargetStatus {
    Present,
    Absent,
    NotVerified,
}

impl RustTargetStatus {
    pub fn code(self) -> &'static str {
        match self {
            Self::Present => "present",
            Self::Absent => "absent",
            Self::NotVerified => "not_verified",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RustTargetRow {
    pub triple: &'static str,
    pub status: RustTargetStatus,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RustTargetInventory {
    Observed {
        targets: Vec<RustTargetRow>,
        other_declared_targets: usize,
    },
    NotVerified(RustTargetProblem),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RustTargetProblem {
    UnsupportedTarget,
    PathUnverified,
    MetadataMissing,
    MetadataUnsupported,
    InspectionLimit,
    Changed,
}

impl RustTargetProblem {
    pub fn code(self) -> &'static str {
        match self {
            Self::UnsupportedTarget => "unsupported_target",
            Self::PathUnverified => "path_not_verified",
            Self::MetadataMissing => "metadata_missing",
            Self::MetadataUnsupported => "metadata_not_supported",
            Self::InspectionLimit => "inspection_limit",
            Self::Changed => "changed_during_check",
        }
    }
}

use RustTargetProblem as Problem;
type Check<T> = Result<T, Problem>;

/// Report bounded Rustup metadata and the presence of the declared std/core/alloc
/// archives for supported targets. This is not package authenticity, linker
/// readiness, target execution, or a lease on the observed files.
pub fn rust_targets(
    toolchain: impl AsRef<Path>,
    requested: Option<&str>,
) -> io::Result<RustTargetInventory> {
    let path = toolchain.as_ref();
    if !local_absolute(path) || path.components().count() > MAX_DEPTH {
        return Err(super::input(
            "select one absolute local Rustup toolchain directory",
        ));
    }
    let one;
    let selected = match requested {
        Some(name) => {
            let Some(name) = TARGETS.iter().copied().find(|&target| target == name) else {
                return Ok(RustTargetInventory::NotVerified(Problem::UnsupportedTarget));
            };
            one = [name];
            &one[..]
        }
        None => TARGETS,
    };
    let start = Instant::now();
    Ok(match observe(path, selected, start) {
        Ok(first) => verify_again(first, observe(path, selected, start)),
        Err(problem) => RustTargetInventory::NotVerified(problem),
    })
}

fn verify_again(first: Observation, second: Check<Observation>) -> RustTargetInventory {
    match second {
        Ok(second) if second == first => first.report,
        Err(Problem::InspectionLimit) => RustTargetInventory::NotVerified(Problem::InspectionLimit),
        _ => RustTargetInventory::NotVerified(Problem::Changed),
    }
}

#[derive(Default, Eq, PartialEq)]
struct Evidence {
    nodes: Vec<Option<Stamp>>,
    documents: Vec<Vec<u8>>,
}

#[derive(Eq, PartialEq)]
struct Observation {
    evidence: Evidence,
    report: RustTargetInventory,
}

fn observe(path: &Path, targets: &[&'static str], start: Instant) -> Check<Observation> {
    let mut probe = Probe {
        local: LocalPaths::new().map_err(|_| Problem::PathUnverified)?,
        start,
        evidence: Evidence::default(),
    };
    let root = probe.root(path)?;
    let lib = probe
        .directory(&root, OsStr::new("lib"))?
        .ok_or(Problem::MetadataMissing)?;
    let rustlib = probe
        .directory(&lib, OsStr::new("rustlib"))?
        .ok_or(Problem::MetadataMissing)?;
    let raw = probe
        .read(&rustlib, "components", COMPONENT_BYTES)?
        .ok_or(Problem::MetadataMissing)?;
    let components = component_names(&raw)?;
    let other_declared_targets = components
        .iter()
        .filter_map(|name| name.strip_prefix("rust-std-"))
        .filter(|target| !TARGETS.contains(target))
        .count();
    let mut rows = Vec::with_capacity(targets.len());
    for &triple in targets {
        let declared = components.contains(format!("rust-std-{triple}").as_str());
        let manifest = probe.read(
            &rustlib,
            &format!("manifest-rust-std-{triple}"),
            MANIFEST_BYTES,
        )?;
        let directory = probe.directory(&rustlib, OsStr::new(triple))?;
        let status = match (declared, manifest, directory) {
            (false, None, None) => RustTargetStatus::Absent,
            (true, Some(manifest), Some(directory)) => {
                let archives = required_archives(&manifest, triple)?;
                if probe.archives(&directory, &archives)? {
                    RustTargetStatus::Present
                } else {
                    RustTargetStatus::NotVerified
                }
            }
            _ => RustTargetStatus::NotVerified,
        };
        rows.push(RustTargetRow { triple, status });
    }
    probe.check_bound()?;
    Ok(Observation {
        evidence: probe.evidence,
        report: RustTargetInventory::Observed {
            targets: rows,
            other_declared_targets,
        },
    })
}

fn lines(bytes: &[u8], limit: usize) -> Check<impl Iterator<Item = &str>> {
    let text = std::str::from_utf8(bytes).map_err(|_| Problem::MetadataUnsupported)?;
    let body = text
        .strip_suffix('\n')
        .ok_or(Problem::MetadataUnsupported)?;
    if body.bytes().filter(|&b| b == b'\n').count() >= limit {
        return Err(Problem::InspectionLimit);
    }
    // Two supported Rustup line endings, never bare CR or embedded controls.
    Ok(body
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line)))
}

fn component_names(bytes: &[u8]) -> Check<BTreeSet<&str>> {
    let mut names = BTreeSet::new();
    for name in lines(bytes, COMPONENT_ROWS)? {
        if !label(name)
            || ["rust-std-", "rustc-"]
                .into_iter()
                .filter_map(|prefix| name.strip_prefix(prefix))
                .any(|target| !label(target))
            || !names.insert(name)
        {
            return Err(Problem::MetadataUnsupported);
        }
    }
    if !names
        .iter()
        .any(|name| name.strip_prefix("rustc-").is_some_and(label))
    {
        return Err(Problem::MetadataUnsupported);
    }
    Ok(names)
}

fn label(name: &str) -> bool {
    name.len() <= 128
        && name
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

fn required_archives(bytes: &[u8], triple: &str) -> Check<[String; 3]> {
    let prefix = format!("lib/rustlib/{triple}/");
    let mut seen = BTreeSet::new();
    let mut archives: [Option<String>; 3] = [None, None, None];
    for line in lines(bytes, MANIFEST_ROWS)? {
        if line.len() > 1024 {
            return Err(Problem::InspectionLimit);
        }
        let (kind, path) = line.split_once(':').ok_or(Problem::MetadataUnsupported)?;
        let local = path
            .strip_prefix(&prefix)
            .ok_or(Problem::MetadataUnsupported)?;
        if !matches!(kind, "file" | "dir") || !local.split('/').all(label) || !seen.insert(path) {
            return Err(Problem::MetadataUnsupported);
        }
        if kind != "file" {
            continue;
        }
        let Some(file) = local.strip_prefix("lib/") else {
            continue;
        };
        for (prefix, slot) in ["libstd-", "libcore-", "liballoc-"]
            .into_iter()
            .zip(&mut archives)
        {
            let Some(digest) = file
                .strip_prefix(prefix)
                .and_then(|i| i.strip_suffix(".rlib"))
            else {
                continue;
            };
            if digest.len() != 16
                || !digest
                    .bytes()
                    .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
                || slot.is_some()
            {
                return Err(Problem::MetadataUnsupported);
            }
            // Only synthesize this single, constrained filesystem component,
            // never pass a document string or path to a directory operation.
            *slot = Some(format!("{prefix}{digest}.rlib"));
        }
    }
    match archives {
        [Some(std), Some(core), Some(alloc)] => Ok([std, core, alloc]),
        _ => Err(Problem::MetadataUnsupported),
    }
}

struct Directory {
    path: PathBuf,
    dir: Dir,
}

#[derive(Clone, Copy)]
enum DirectoryRole {
    TraversalAncestor,
    Inspected,
}

struct Child {
    path: PathBuf,
    meta: Metadata,
    stamp: Stamp,
}

struct Probe {
    local: LocalPaths,
    start: Instant,
    evidence: Evidence,
}

impl Probe {
    fn check_bound(&self) -> Check<()> {
        if self.start.elapsed() >= DEADLINE {
            return Err(Problem::InspectionLimit);
        }
        Ok(())
    }

    fn root(&mut self, path: &Path) -> Check<Directory> {
        self.check_bound()?;
        let absolute = self
            .local
            .direct_local(path)
            .map_err(|_| Problem::PathUnverified)?;
        let mut prefix = PathBuf::new();
        let mut parts = absolute.components().peekable();
        while let Some(Component::Prefix(_) | Component::RootDir) = parts.peek() {
            prefix.push(parts.next().expect("peeked root component").as_os_str());
        }
        if !prefix.is_absolute() || parts.peek().is_none() {
            return Err(Problem::PathUnverified);
        }
        // Open only the OS root ambiently. From that anchor, each component
        // is independently checked local and opened relative, without following
        // a symbolic link. Never enter a project or a Rustup launcher.
        let mut at = Directory {
            dir: Dir::open_ambient_dir(&prefix, cap_std::ambient_authority())
                .map_err(|_| Problem::PathUnverified)?,
            path: prefix,
        };
        while let Some(part) = parts.next() {
            let Component::Normal(name) = part else {
                return Err(Problem::PathUnverified);
            };
            let role = if parts.peek().is_some() {
                DirectoryRole::TraversalAncestor
            } else {
                DirectoryRole::Inspected
            };
            at = self
                .open_directory(&at, name, role)?
                .ok_or(Problem::Changed)?;
        }
        // Unrelated changes in ancestors (e.g. /tmp) need not invalidate the
        // toolchain. Root and all metadata below it are checked twice.
        let stamp = at.dir.dir_metadata().map_err(|_| Problem::Changed)?;
        self.evidence.nodes.clear();
        self.evidence.nodes.push(Some(Stamp::new(&stamp)?));
        Ok(at)
    }

    fn child(&mut self, parent: &Directory, name: &OsStr) -> Check<Option<Child>> {
        self.check_bound()?;
        let path = parent.path.join(name);
        let exists = match self.local.direct_local(&path) {
            Ok(actual) if actual == path => true,
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            _ => return Err(Problem::PathUnverified),
        };
        match (exists, parent.dir.symlink_metadata(name)) {
            (false, Err(error)) if error.kind() == io::ErrorKind::NotFound => {
                self.evidence.nodes.push(None);
                Ok(None)
            }
            (true, Ok(meta)) => {
                if reparse(&meta) || !(meta.is_dir() || meta.is_file()) {
                    return Err(Problem::PathUnverified);
                }
                let stamp = Stamp::new(&meta)?;
                self.evidence.nodes.push(Some(stamp));
                Ok(Some(Child { path, meta, stamp }))
            }
            _ => Err(Problem::Changed),
        }
    }

    fn directory(&mut self, parent: &Directory, name: &OsStr) -> Check<Option<Directory>> {
        self.open_directory(parent, name, DirectoryRole::Inspected)
    }

    fn open_directory(
        &mut self,
        parent: &Directory,
        name: &OsStr,
        role: DirectoryRole,
    ) -> Check<Option<Directory>> {
        let Some(child) = self.child(parent, name)? else {
            return Ok(None);
        };
        if !child.meta.is_dir() {
            return Err(Problem::PathUnverified);
        }
        let dir = parent
            .dir
            .open_dir_nofollow(name)
            .map_err(|_| Problem::Changed)?;
        let actual = dir.dir_metadata().map_err(|_| Problem::Changed)?;
        if !actual.is_dir()
            || reparse(&actual)
            || !child.stamp.matches_directory(Stamp::new(&actual)?, role)
        {
            return Err(Problem::Changed);
        }
        Ok(Some(Directory {
            path: child.path,
            dir,
        }))
    }

    fn read(&mut self, parent: &Directory, name: &str, limit: usize) -> Check<Option<Vec<u8>>> {
        let Some(child) = self.child(parent, OsStr::new(name))? else {
            return Ok(None);
        };
        if !child.meta.is_file() {
            return Err(Problem::PathUnverified);
        }
        if child.stamp.len > limit as u64 {
            return Err(Problem::InspectionLimit);
        }
        #[cfg(unix)]
        if cap_fs_ext::MetadataExt::nlink(&child.meta) != 1 {
            return Err(Problem::PathUnverified);
        }
        let mut options = OpenOptions::new();
        options.read(true).follow(FollowSymlinks::No);
        #[cfg(unix)]
        {
            use cap_fs_ext::OpenOptionsExt;
            options.custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32);
        }
        let file = parent
            .dir
            .open_with(name, &options)
            .map_err(|_| Problem::Changed)?;
        let actual = file.metadata().map_err(|_| Problem::Changed)?;
        if !actual.is_file() || reparse(&actual) || Stamp::new(&actual)? != child.stamp {
            return Err(Problem::Changed);
        }
        // On Windows this is metadata from an actual File handle. Alias
        // metadata is refused before any bytes are read on either platform.
        if cap_fs_ext::MetadataExt::nlink(&actual) != 1 {
            return Err(Problem::PathUnverified);
        }
        let mut bytes = Vec::new();
        (&file)
            .take(limit as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| Problem::Changed)?;
        if bytes.len() > limit {
            return Err(Problem::InspectionLimit);
        }
        if bytes.len() as u64 != child.stamp.len
            || Stamp::new(&file.metadata().map_err(|_| Problem::Changed)?)? != child.stamp
        {
            return Err(Problem::Changed);
        }
        self.evidence.documents.push(bytes.clone());
        Ok(Some(bytes))
    }

    fn archives(&mut self, target: &Directory, archives: &[String; 3]) -> Check<bool> {
        let Some(lib) = self.directory(target, OsStr::new("lib"))? else {
            return Ok(false);
        };
        // Keep checking all three metadata entries even if one is absent.
        let mut all = true;
        for archive in archives {
            all &= self
                .child(&lib, OsStr::new(archive))?
                .is_some_and(|child| child.meta.is_file() && child.stamp.len != 0);
        }
        Ok(all)
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct Stamp {
    len: u64,
    modified: SystemTime,
    #[cfg(unix)]
    locator: [u64; 2],
    #[cfg(unix)]
    changed: [i64; 2],
    #[cfg(windows)]
    locator: [u64; 2],
}

impl Stamp {
    fn matches_directory(self, opened: Self, role: DirectoryRole) -> bool {
        // Sibling entries outside the observed toolchain can change an
        // ancestor's size/mtime/ctime between lookup and no-follow open.
        // On Unix, prove that the opened directory is still the same device
        // and inode. Keep full stamps for the selected root and its subtree.
        #[cfg(unix)]
        if matches!(role, DirectoryRole::TraversalAncestor) {
            return self.locator == opened.locator;
        }
        // Do not relax equality where locator is a metadata fallback.
        #[cfg(not(unix))]
        let _ = role;
        self == opened
    }

    fn new(meta: &Metadata) -> Check<Self> {
        #[cfg(any(unix, windows))]
        use cap_std::fs::MetadataExt;
        Ok(Self {
            len: meta.len(),
            modified: meta
                .modified()
                .map_err(|_| Problem::PathUnverified)?
                .into_std(),
            #[cfg(unix)]
            locator: [meta.dev(), meta.ino()],
            #[cfg(unix)]
            changed: [meta.ctime(), meta.ctime_nsec()],
            // Stable metadata fields on this host. Windows cannot use the
            // same inode/ctime comparison as the Unix implementation here.
            #[cfg(windows)]
            locator: [meta.creation_time(), u64::from(meta.file_attributes())],
        })
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[cfg(unix)]
    #[test]
    fn only_a_stable_traversal_ancestor_can_ignore_sibling_entry_changes() {
        let temp = tempfile::tempdir().unwrap();
        let anchor = temp.path().join("ancestor");
        fs::create_dir(&anchor).unwrap();
        fs::create_dir(anchor.join("selected")).unwrap();
        fs::File::open(&anchor)
            .unwrap()
            .set_times(
                fs::FileTimes::new().set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(60)),
            )
            .unwrap();
        let parent = Dir::open_ambient_dir(temp.path(), cap_std::ambient_authority()).unwrap();
        let before = Stamp::new(&parent.symlink_metadata("ancestor").unwrap()).unwrap();

        // Deterministically place an unrelated sibling change between the
        // initial directory metadata and the capability-relative open.
        fs::create_dir(anchor.join("unrelated")).unwrap();
        let opened = parent.open_dir_nofollow("ancestor").unwrap();
        let after = Stamp::new(&opened.dir_metadata().unwrap()).unwrap();
        assert_ne!(before.modified, after.modified);
        assert!(before.matches_directory(after, DirectoryRole::TraversalAncestor));
        assert!(!before.matches_directory(after, DirectoryRole::Inspected));

        fs::create_dir(temp.path().join("different")).unwrap();
        let different = parent.open_dir_nofollow("different").unwrap();
        let different = Stamp::new(&different.dir_metadata().unwrap()).unwrap();
        assert!(!before.matches_directory(different, DirectoryRole::TraversalAncestor));
    }

    #[test]
    fn refuses_changed_evidence_even_when_present_rows_would_match() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let target = "x86_64-unknown-linux-gnu";
        let dir = root.join("lib/rustlib");
        let archive_dir = dir.join(target).join("lib");
        fs::create_dir_all(&archive_dir).unwrap();
        fs::write(
            dir.join("components"),
            format!("rustc-{target}\nrust-std-{target}\n"),
        )
        .unwrap();
        let manifest = dir.join(format!("manifest-rust-std-{target}"));
        let mut body = String::new();
        for part in ["std", "core", "alloc"] {
            let name = format!("lib{part}-0123456789abcdef.rlib");
            fs::write(archive_dir.join(&name), b"opaque fixture bytes").unwrap();
            body.push_str(&format!("file:lib/rustlib/{target}/lib/{name}\n"));
        }
        let first = format!("{body}file:lib/rustlib/{target}/lib/fixture-a\n");
        let second = format!("{body}file:lib/rustlib/{target}/lib/fixture-b\n");
        fs::write(&manifest, first).unwrap();
        let before = observe(&root, &[target], Instant::now()).unwrap();
        let old_mtime = fs::metadata(&manifest).unwrap().modified().unwrap();
        fs::write(&manifest, second).unwrap();
        fs::File::options()
            .write(true)
            .open(&manifest)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(old_mtime))
            .unwrap();
        let after = observe(&root, &[target], Instant::now()).unwrap();
        assert_eq!(before.report, after.report);
        assert!(matches!(
            verify_again(before, Ok(after)),
            RustTargetInventory::NotVerified(Problem::Changed)
        ));
    }
}
