use super::{digest, err, Id, Result, MAX_FILE};
use cap_fs_ext::{DirExt, FollowSymlinks, MetadataExt, OpenOptionsFollowExt};
use cap_std::fs::{Dir, File, Metadata, OpenOptions, Permissions};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

pub(super) fn id(meta: &Metadata) -> Id {
    (meta.dev(), meta.ino())
}

/// Start at the filesystem root and open each directory without following a link.
/// No ambient path is used for any later file open, temporary, or rename.
fn open_dir(path: &Path) -> Result<(PathBuf, Dir)> {
    let abs = std::path::absolute(path)?;
    if abs.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(err("directory traversal is not supported"));
    }
    let anchor = abs.ancestors().last().ok_or(err("invalid directory"))?;
    #[cfg(windows)]
    {
        use std::path::Prefix;
        if !matches!(abs.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
        {
            return Err(err("directory must be on a local drive"));
        }
    }
    let mut dir = Dir::open_ambient_dir(anchor, cap_std::ambient_authority())?;
    for component in abs.components() {
        if let Component::Normal(name) = component {
            dir = dir.open_dir_nofollow(name)?;
        }
    }
    Ok((abs, dir))
}

fn private_component(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    let normalized: String = lower.chars().filter(char::is_ascii_alphanumeric).collect();
    lower.starts_with('.')
        || [
            "credential",
            "password",
            "passwd",
            "secret",
            "token",
            "keystore",
            "privatekey",
            "apikey",
            "accesskey",
            "id_rsa",
            "id_ed25519",
            "id_ecdsa",
            "id_dsa",
            "service-account",
            "kubeconfig",
        ]
        .iter()
        .any(|s| lower.contains(s))
        || ["privatekey", "apikey", "accesskey", "serviceaccount"]
            .iter()
            .any(|s| normalized.contains(s))
        || matches!(
            lower.split('.').next().unwrap_or(""),
            "keys"
                | "key"
                | "ssh"
                | "gnupg"
                | "gpg"
                | "auth"
                | "wallet"
                | "keychain"
                | "credentials"
                | "certs"
                | "secrets"
                | "netrc"
                | "env"
                | "environment"
        )
        || lower.starts_with("env.")
        || [
            ".key", ".crt", ".cer", ".pem", ".ppk", ".p12", ".pfx", ".jks", ".kdbx", ".env",
        ]
        .iter()
        .any(|s| lower.ends_with(s))
}

fn valid_rel(relative: &Path) -> Result<(&str, Vec<&str>)> {
    // Use one portable subset, regardless of which OS interprets the filename.
    let raw = relative
        .to_str()
        .ok_or(err("file path must be portable UTF-8"))?;
    if raw.len() > 1024 || raw.contains(['\\', ':']) {
        return Err(err("unsafe relative path"));
    }
    let parts: Vec<_> = raw.split('/').collect();
    if parts.len() > 32
        || parts.iter().any(|n| {
            n.is_empty()
                || n.len() > 200
                || private_component(n)
                || n.ends_with(['.', ' '])
                || n.chars()
                    .any(|c| !(c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | ' ')))
        })
    {
        return Err(err("hidden, sensitive, or unsafe path excluded"));
    }
    for part in &parts {
        let stem = part.split('.').next().unwrap_or("").to_ascii_uppercase();
        if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CLOCK$")
            || ((stem.starts_with("LPT") || stem.starts_with("COM"))
                && stem.len() == 4
                && stem.as_bytes()[3].is_ascii_digit())
        {
            return Err(err("reserved path excluded"));
        }
    }
    let name = *parts.last().ok_or(err("missing filename"))?;
    let ext = name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    if !matches!(
        ext.as_str(),
        "txt"
            | "rs"
            | "c"
            | "h"
            | "cpp"
            | "hpp"
            | "cs"
            | "py"
            | "ts"
            | "tsx"
            | "js"
            | "jsx"
            | "go"
            | "java"
            | "kt"
            | "lua"
            | "css"
            | "html"
            | "sql"
            | "md"
            | "json"
    ) {
        return Err(err("file type not in the reviewed-text allowlist"));
    }
    Ok((name, parts))
}

pub(super) struct Target {
    pub root: PathBuf,
    pub relative: PathBuf,
    pub parent: Dir,
    pub name: String,
    pub key: [u8; 32],
    root_id: Id,
}
impl Target {
    pub fn select(root: &Path, rel: &Path) -> Result<Self> {
        let (name, parts) = valid_rel(rel)?;
        let (root, dir) = open_dir(root)?;
        if root
            .components()
            .any(|c| matches!(c,Component::Normal(n) if n.to_str().is_none_or(private_component)))
        {
            return Err(err("hidden or sensitive workspace excluded"));
        }
        let root_id = id(&dir.dir_metadata()?);
        let mut parent = dir;
        for n in &parts[..parts.len() - 1] {
            parent = parent.open_dir_nofollow(n)?;
        }
        let mut scoped = b"forma/review/path/v1\0".to_vec();
        scoped.extend_from_slice(&root_id.0.to_le_bytes());
        scoped.extend_from_slice(&root_id.1.to_le_bytes());
        scoped.extend_from_slice(root.as_os_str().as_encoded_bytes());
        scoped.push(0);
        scoped.extend_from_slice(rel.as_os_str().as_encoded_bytes());
        Ok(Self {
            root,
            relative: rel.into(),
            parent,
            name: name.into(),
            key: digest(&scoped),
            root_id,
        })
    }
    pub fn check_parent(&self) -> Result<()> {
        let now = Self::select(&self.root, &self.relative)?;
        if now.root_id != self.root_id
            || id(&now.parent.dir_metadata()?) != id(&self.parent.dir_metadata()?)
        {
            return Err(err("workspace or parent directory changed"));
        }
        Ok(())
    }
    pub fn read(&self) -> Result<(Vec<u8>, Id, Permissions)> {
        self.check_parent()?;
        if !self.parent.symlink_metadata(&self.name)?.is_file() {
            return Err(err("selection is not a regular file"));
        }
        let file = open_read(&self.parent, &self.name)?;
        let m = file.metadata()?;
        if !m.is_file() || m.nlink() != 1 || m.permissions().readonly() || m.len() > MAX_FILE as u64
        {
            return Err(err(
                "non-regular, linked, read-only or oversized file excluded",
            ));
        }
        #[cfg(unix)]
        {
            use cap_std::fs::PermissionsExt;
            if m.permissions().mode() & 0o7000 != 0 {
                return Err(err("special-permission file excluded"));
            }
        }
        let bytes = read_bounded(file, MAX_FILE)?;
        Ok((bytes, id(&m), m.permissions()))
    }
}

pub(super) fn open_read(dir: &Dir, name: &str) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        options.custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32);
    }
    dir.open_with(name, &options)
}
pub(super) fn new_file(dir: &Dir, name: &str) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options
        .write(true)
        .read(true)
        .create_new(true)
        .follow(FollowSymlinks::No);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    dir.open_with(name, &options)
}
pub(super) fn read_bounded(file: File, max: usize) -> Result<Vec<u8>> {
    let mut data = Vec::new();
    file.take(max as u64 + 1).read_to_end(&mut data)?;
    if data.len() > max {
        return Err(err("file exceeds the review limit"));
    }
    Ok(data)
}
pub(super) fn state_dir(path: &Path, workspace: &Path) -> Result<Dir> {
    let (abs, dir) = open_dir(path)?;
    if abs.starts_with(workspace) || workspace.starts_with(&abs) {
        return Err(err(
            "choose a separate private state directory outside the workspace",
        ));
    }
    #[cfg(unix)]
    {
        use cap_std::fs::{MetadataExt as UnixMetadata, PermissionsExt};
        let m = dir.dir_metadata()?;
        if m.permissions().mode() & 0o077 != 0
            || UnixMetadata::uid(&m) != rustix::process::geteuid().as_raw()
        {
            return Err(err(
                "checkpoint directory must be owned by you and mode 0700",
            ));
        }
    }
    Ok(dir)
}
pub(super) fn sync_dir(dir: &Dir) -> io::Result<()> {
    #[cfg(unix)]
    {
        // Directory capabilities may use O_PATH on Linux. Open a readable handle for fsync.
        dir.open(".")?.sync_all()
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        Ok(())
    }
}
