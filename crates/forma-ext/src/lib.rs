//! Local extension package validation and staging. Staged payloads are inert:
//! this module never executes, grants capabilities to, or downloads an extension.
#![forbid(unsafe_code)]
use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::{
    ambient_authority,
    fs::{Dir, File, OpenOptions},
};
use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::path::{Component, Path};

const MANIFEST: &str = "forma-extension.json";
const MANIFEST_LIMIT: usize = 128 * 1024;
const MAX_FILES: usize = 1024;
const FILE_LIMIT: u64 = 32 * 1024 * 1024;
const BUNDLE_LIMIT: u64 = 128 * 1024 * 1024;

#[derive(Debug, Copy, Clone, Deserialize, Serialize, PartialOrd, Ord, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum Permission {
    WorkspaceRead,
    WorkspaceWrite,
    Network,
    Process,
    UiCommands,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    schema: u32,
    id: String,
    version: String,
    api: u32,
    entry: String,
    permissions: Vec<Permission>,
    #[serde(deserialize_with = "payloads")]
    files: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct PackageInfo {
    pub id: String,
    pub version: String,
    pub entry: String,
    pub requested_permissions: Vec<Permission>,
    pub manifest_sha256: String,
    pub files: usize,
    pub total_bytes: u64,
}

fn payloads<'de, D>(deserializer: D) -> Result<BTreeMap<String, String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::{Error as _, MapAccess, Visitor};
    struct Distinct;
    impl<'de> Visitor<'de> for Distinct {
        type Value = BTreeMap<String, String>;
        fn expecting(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            out.write_str("a bounded map with unique payload paths")
        }
        fn visit_map<A: MapAccess<'de>>(self, mut values: A) -> Result<Self::Value, A::Error> {
            let mut files = BTreeMap::new();
            while let Some((path, digest)) = values.next_entry::<String, String>()? {
                if files.len() == MAX_FILES || files.insert(path, digest).is_some() {
                    return Err(A::Error::custom("duplicate or excessive payload paths"));
                }
            }
            Ok(files)
        }
    }
    deserializer.deserialize_map(Distinct)
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

fn value(component: &str) -> bool {
    !component.is_empty()
        && component.len() <= 63
        && component
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
        && !component.starts_with('-')
        && !component.ends_with('-')
}

fn payload_path(name: &str) -> bool {
    if name.is_empty() || name.len() > 200 || name == MANIFEST {
        return false;
    }
    let parts: Vec<_> = name.split('/').collect();
    if parts.len() > 10 {
        return false;
    }
    parts.into_iter().all(|part| {
        if part.is_empty() || part.len() > 90 || !part.as_bytes()[0].is_ascii_alphanumeric() {
            return false;
        }
        let lower = part.to_ascii_lowercase();
        let base = lower.split('.').next().unwrap_or_default();
        !matches!(
            base,
            "con"
                | "prn"
                | "aux"
                | "nul"
                | "com1"
                | "com2"
                | "com3"
                | "com4"
                | "com5"
                | "com6"
                | "com7"
                | "com8"
                | "com9"
                | "lpt1"
                | "lpt2"
                | "lpt3"
                | "lpt4"
                | "lpt5"
                | "lpt6"
                | "lpt7"
                | "lpt8"
                | "lpt9"
        ) && !matches!(
            base,
            "secret" | "secrets" | "credentials" | "id_rsa" | "id_ed25519"
        ) && ![".pem", ".key", ".pfx", ".p12"]
            .iter()
            .any(|suffix| lower.ends_with(suffix))
            && !part.ends_with('.')
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    })
}

/// Open an explicit directory without following directory symlinks. Windows
/// prefixes come from std::path; paths rooted at a drive-relative prefix fail.
fn root_dir(path: &Path) -> io::Result<Dir> {
    let path = std::path::absolute(path)?;
    let mut prefix = std::path::PathBuf::new();
    let mut parts = path.components().peekable();
    while matches!(
        parts.peek(),
        Some(Component::Prefix(_) | Component::RootDir)
    ) {
        prefix.push(parts.next().unwrap().as_os_str());
    }
    if !prefix.is_absolute() {
        return Err(invalid("package directory must be absolute"));
    }
    let mut dir = Dir::open_ambient_dir(prefix, ambient_authority())?;
    for part in parts {
        match part {
            Component::Normal(name) => dir = dir.open_dir_nofollow(name)?,
            _ => return Err(invalid("invalid package directory component")),
        }
    }
    Ok(dir)
}

fn file_at(dir: &Dir, name: &str) -> io::Result<File> {
    let mut parts = name.split('/').peekable();
    let mut dir = dir.try_clone()?;
    while let Some(part) = parts.next() {
        if parts.peek().is_none() {
            if !dir.symlink_metadata(part)?.is_file() {
                return Err(invalid("package entry is not a regular file"));
            }
            let mut opts = OpenOptions::new();
            opts.read(true).follow(FollowSymlinks::No);
            #[cfg(unix)]
            {
                use cap_std::fs::OpenOptionsExt as _;
                // O_NONBLOCK prevents waiting on a FIFO swapped in after lstat.
                // Obtain the flag via the platform wrapper rather than a value
                // hard-coded for one OS.
                opts.custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32);
            }
            let file = dir.open_with(part, &opts)?;
            if !file.metadata()?.is_file() {
                return Err(invalid("package entry changed type"));
            }
            return Ok(file);
        }
        dir = dir.open_dir_nofollow(part)?;
    }
    Err(invalid("empty package path"))
}

fn manifest(dir: &Dir) -> io::Result<(Vec<u8>, Manifest)> {
    let mut raw = Vec::new();
    file_at(dir, MANIFEST)?
        .take(MANIFEST_LIMIT as u64 + 1)
        .read_to_end(&mut raw)?;
    if raw.len() > MANIFEST_LIMIT {
        return Err(invalid("extension manifest exceeds size limit"));
    }
    let mut m: Manifest =
        serde_json::from_slice(&raw).map_err(|_| invalid("invalid extension manifest JSON"))?;
    if m.schema != 1 || m.api != 1 {
        return Err(invalid("unsupported extension schema or API"));
    }
    // A dotted publisher.name ID is required; no Unicode confusables.
    if m.id.len() > 96 || !m.id.contains('.') || !m.id.split('.').all(value) {
        return Err(invalid("invalid extension ID"));
    }
    if m.version.len() > 64 || Version::parse(&m.version).is_err() {
        return Err(invalid("invalid extension version"));
    }
    m.permissions.sort_unstable();
    if m.permissions.windows(2).any(|p| p[0] == p[1]) {
        return Err(invalid("duplicate extension permission"));
    }
    let mut folded = std::collections::BTreeSet::new();
    if m.files.is_empty()
        || m.files.len() > MAX_FILES
        || !m.files.contains_key(&m.entry)
        || !m.files.iter().all(|(name, hash)| {
            payload_path(name)
                && folded.insert(name.to_ascii_lowercase())
                && hash.len() == 64
                && hash
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
    {
        return Err(invalid(
            "invalid, ambiguous, or excessive package file list",
        ));
    }
    Ok((raw, m))
}

fn checked_copy(
    mut input: File,
    mut output: impl Write,
    expected: &str,
    limit: u64,
) -> io::Result<u64> {
    let mut hash = Sha256::new();
    let mut buf = [0; 32 * 1024];
    let mut n = 0u64;
    let limit = limit.min(FILE_LIMIT);
    loop {
        let read = input.read(&mut buf)?;
        if read == 0 {
            break;
        }
        n += read as u64;
        if n > limit {
            return Err(invalid("extension payload exceeds byte budget"));
        }
        hash.update(&buf[..read]);
        output.write_all(&buf[..read])?;
    }
    if format!("{:x}", hash.finalize()) != expected {
        return Err(invalid("extension payload checksum mismatch"));
    }
    output.flush()?;
    Ok(n)
}

fn info(raw: &[u8], m: &Manifest, bytes: u64) -> PackageInfo {
    PackageInfo {
        id: m.id.clone(),
        version: m.version.clone(),
        entry: m.entry.clone(),
        requested_permissions: m.permissions.clone(),
        manifest_sha256: format!("{:x}", Sha256::digest(raw)),
        files: m.files.len(),
        total_bytes: bytes,
    }
}

/// Validate manifest and hash every declared file. Unlisted files will not be
/// copied by `stage`. The digest is integrity evidence, not a publisher signature.
pub fn verify(package: impl AsRef<Path>) -> io::Result<PackageInfo> {
    let dir = root_dir(package.as_ref())?;
    let (raw, m) = manifest(&dir)?;
    let mut bytes = 0;
    for (name, hash) in &m.files {
        bytes += checked_copy(file_at(&dir, name)?, io::sink(), hash, BUNDLE_LIMIT - bytes)?;
    }
    Ok(info(&raw, &m, bytes))
}

fn child_dir(dir: &Dir, name: &str) -> io::Result<Dir> {
    match dir.create_dir(name) {
        Ok(()) => (),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
        Err(e) => return Err(e),
    }
    dir.open_dir_nofollow(name)
}

fn new_file(dir: &Dir, name: &str) -> io::Result<File> {
    let (parents, leaf) = name.rsplit_once('/').unwrap_or(("", name));
    let mut dir = dir.try_clone()?;
    for part in parents.split('/').filter(|s| !s.is_empty()) {
        dir = child_dir(&dir, part)?;
    }
    let mut opts = OpenOptions::new();
    opts.create_new(true).write(true).follow(FollowSymlinks::No);
    dir.open_with(leaf, &opts)
}

/// Copy the exact verified payload to a new inert registry slot. The manifest
/// is written last and is the completeness marker. No preexisting version is
/// overwritten. The caller must select an owner-controlled registry directory.
pub fn stage(package: impl AsRef<Path>, registry: impl AsRef<Path>) -> io::Result<PackageInfo> {
    // Pre-validate before creating any slot; check hashes again while copying.
    let verified = verify(package.as_ref())?;
    let source = root_dir(package.as_ref())?;
    let (raw, m) = manifest(&source)?;
    if info(&raw, &m, verified.total_bytes) != verified {
        return Err(invalid("package manifest changed after verification"));
    }
    let registry = root_dir(registry.as_ref())?;
    let project = child_dir(&registry, &m.id)?;
    project.create_dir(&m.version)?; // Exclusive mkdir; version is never replaced.
    let target = project.open_dir_nofollow(&m.version)?;
    let mut bytes = 0;
    for (name, hash) in &m.files {
        let mut output = new_file(&target, name)?;
        bytes += checked_copy(
            file_at(&source, name)?,
            &mut output,
            hash,
            BUNDLE_LIMIT - bytes,
        )?;
        output.sync_all()?;
    }
    const TEMP_MARKER: &str = ".manifest-incomplete";
    let mut marker = new_file(&target, TEMP_MARKER)?;
    marker.write_all(&raw)?;
    marker.sync_all()?;
    drop(marker);
    // Link publication is no-clobber; a reader never sees a partial manifest.
    target.hard_link(TEMP_MARKER, &target, MANIFEST)?;
    target.remove_file(TEMP_MARKER)?;
    Ok(info(&raw, &m, bytes))
}

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum CatalogState {
    StagedManifestOnly,
    Incomplete,
    Invalid,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct CatalogItem {
    pub id: String,
    pub version: String,
    pub state: CatalogState,
    pub requested_permissions: Vec<Permission>,
}

/// Inspect the selected local registry's manifests. Lists only explicit slots,
/// never grants permissions, and does not attest staged payload integrity.
pub fn catalog(registry: impl AsRef<Path>) -> io::Result<Vec<CatalogItem>> {
    let dir = root_dir(registry.as_ref())?;
    let mut out = Vec::new();
    let mut remaining = 2048_usize;
    for id in dir.entries()? {
        remaining = remaining
            .checked_sub(1)
            .ok_or_else(|| invalid("catalog scan limit reached"))?;
        let id = id?;
        let Some(id) = id.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if id.len() > 96 || !id.contains('.') || !id.split('.').all(value) {
            continue;
        }
        let Ok(project) = dir.open_dir_nofollow(&id) else {
            continue;
        };
        for version in project.entries()? {
            remaining = remaining
                .checked_sub(1)
                .ok_or_else(|| invalid("catalog scan limit reached"))?;
            let version = version?;
            let Some(version) = version.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if version.len() > 64 || Version::parse(&version).is_err() {
                continue;
            }
            let (state, permissions) = match project.open_dir_nofollow(&version) {
                Ok(slot) => match manifest(&slot) {
                    Ok((_, m)) if m.id == id && m.version == version => {
                        (CatalogState::StagedManifestOnly, m.permissions)
                    }
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {
                        (CatalogState::Incomplete, vec![])
                    }
                    _ => (CatalogState::Invalid, vec![]),
                },
                Err(_) => (CatalogState::Invalid, vec![]),
            };
            out.push(CatalogItem {
                id: id.clone(),
                version,
                state,
                requested_permissions: permissions,
            });
        }
    }
    out.sort_by(|a, b| (&a.id, &a.version).cmp(&(&b.id, &b.version)));
    Ok(out)
}
