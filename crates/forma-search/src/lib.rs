//! Explicit, read-only literal search of a bounded local project. No child
//! process, script, extension, config loader, follow-links or persisted index.
#![forbid(unsafe_code)]
use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::{
    ambient_authority,
    fs::{Dir, DirEntry, File, OpenOptions},
};
use serde::Serialize;
use std::ffi::OsStr;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

const MAX_DEPTH: usize = 16;
const MAX_ENTRIES: usize = 4096;
const MAX_FILE: u64 = 4 * 1024 * 1024;
const MAX_BYTES: u64 = 32 * 1024 * 1024;
const MAX_MATCHES: usize = 1024;
pub const MAX_LITERAL_BYTES: usize = 1024;
const MAX_ROOT_BYTES: usize = 4096;
const MAX_ROOT_COMPONENTS: usize = 128;
const DEADLINE: Duration = Duration::from_secs(8);

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct Match {
    pub file: String,
    /// 1-based logical line. LF and CRLF are accepted.
    pub line: usize,
    /// 1-based Unicode-scalar position, not a byte column.
    pub column: usize,
    /// Byte offset in the original UTF-8 bytes.
    pub byte_offset: usize,
    pub byte_len: usize,
}

#[derive(Debug, Default, Serialize)]
pub struct Search {
    pub matches: Vec<Match>,
    pub read_files: u32,
    pub read_bytes: u64,
    pub skipped: u32,
    pub limited: bool,
}

struct Scan<'a> {
    needle: &'a str,
    until: Instant,
    left_entries: usize,
    result: Search,
}

fn skip(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    name.len() > 200
        || name.starts_with('.')
        || name
            .chars()
            .any(|c| c.is_control() || matches!(c, '/' | '\\' | ':'))
        || matches!(
            n.as_str(),
            "target"
                | "node_modules"
                | "vendor"
                | "build"
                | "dist"
                | "__pycache__"
                | "credentials.json"
                | "secrets.json"
                | "id_rsa"
                | "id_ed25519"
        )
        || [".pem", ".key", ".pfx", ".p12"]
            .iter()
            .any(|suffix| n.ends_with(suffix))
}

fn read_local(dir: &Dir, name: &str) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt as _;
        // Avoid blocking on a FIFO swapped in after enumerating a regular file.
        options.custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32);
    }
    dir.open_with(name, &options)
}

impl Scan<'_> {
    fn can_collect(&mut self) -> bool {
        let ok = Instant::now() < self.until && self.result.matches.len() < MAX_MATCHES;
        if !ok {
            self.result.limited = true;
        }
        ok
    }

    fn has_budget(&mut self) -> bool {
        if self.result.read_bytes >= MAX_BYTES {
            self.result.limited = true;
            return false;
        }
        self.can_collect()
    }

    fn keep(&mut self, file: &str, text: &str) {
        let mut line_start = 0;
        for (row, line) in text.split('\n').enumerate() {
            if !self.can_collect() {
                return;
            }
            let (mut previous, mut column) = (0, 1);
            for (offset, m) in line.match_indices(self.needle) {
                if !self.can_collect() {
                    return;
                }
                column += line[previous..offset].chars().count();
                previous = offset;
                self.result.matches.push(Match {
                    file: file.into(),
                    line: row + 1,
                    column,
                    byte_offset: line_start + offset,
                    byte_len: m.len(),
                });
            }
            line_start += line.len() + 1;
        }
    }

    fn entries(&mut self, dir: &Dir) -> io::Result<Vec<(String, DirEntry)>> {
        let mut entries = vec![];
        for item in dir.entries()? {
            if self.left_entries == 0 || !self.has_budget() {
                self.result.limited = true;
                break;
            }
            self.left_entries -= 1;
            let item = item?;
            let os_name = item.file_name();
            if let Some(name) = os_name.to_str().filter(|n| !skip(n)) {
                entries.push((name.to_owned(), item));
            } else {
                self.result.skipped += 1;
            }
        }
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(entries)
    }

    fn visit(&mut self, dir: &Dir, folder: &str, depth: usize) -> io::Result<()> {
        for (name, entry) in self.entries(dir)? {
            if !self.has_budget() {
                break;
            }
            let relative = if folder.is_empty() {
                name.clone()
            } else {
                format!("{folder}/{name}")
            };
            if relative.len() > 1024 {
                self.result.skipped += 1;
                continue;
            }
            let kind = entry.file_type()?;
            if kind.is_dir() {
                if depth == MAX_DEPTH {
                    self.result.limited = true;
                    self.result.skipped += 1;
                    continue;
                }
                match dir.open_dir_nofollow(&name) {
                    Ok(subdir) => self.visit(&subdir, &relative, depth + 1)?,
                    Err(_) => self.result.skipped += 1,
                }
            } else if kind.is_file() {
                self.file(dir, &name, &relative)?;
            } else {
                self.result.skipped += 1;
            }
        }
        Ok(())
    }

    fn file(&mut self, dir: &Dir, name: &str, relative: &str) -> io::Result<()> {
        let Ok(file) = read_local(dir, name) else {
            self.result.skipped += 1;
            return Ok(());
        };
        let before = file.metadata()?;
        let limit = MAX_FILE.min(MAX_BYTES - self.result.read_bytes);
        if !before.is_file() || before.len() > limit {
            if before.len() > MAX_BYTES - self.result.read_bytes {
                self.result.limited = true;
            }
            self.result.skipped += 1;
            return Ok(());
        }
        let mut input = Vec::new();
        (&file).take(limit).read_to_end(&mut input)?;
        self.result.read_bytes += input.len() as u64;
        let after = file.metadata()?;
        if input.len() as u64 != before.len()
            || before.len() != after.len()
            || before.modified()? != after.modified()?
            || input.contains(&0)
        {
            self.result.skipped += 1;
            return Ok(());
        }
        if let Ok(text) = std::str::from_utf8(&input) {
            self.result.read_files += 1;
            self.keep(relative, text);
        } else {
            self.result.skipped += 1;
        }
        Ok(())
    }
}

fn check_literal(needle: &str) -> io::Result<()> {
    if needle.is_empty() || needle.len() > MAX_LITERAL_BYTES || needle.contains(['\n', '\r', '\0'])
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a bounded single-line literal",
        ));
    }
    Ok(())
}

fn find(dir: &Dir, needle: &str) -> io::Result<Search> {
    let mut scan = Scan {
        needle,
        until: Instant::now() + DEADLINE,
        left_entries: MAX_ENTRIES,
        result: Search::default(),
    };
    scan.visit(dir, "", 0)?;
    Ok(scan.result)
}

fn private_root_name(component: Component<'_>) -> Option<&OsStr> {
    match component {
        // Verbatim paths may retain navigation spellings as normal names.
        // Never pass these to the directory opener as ordinary child names.
        Component::Normal(name) if name != "." && name != ".." => Some(name),
        _ => None,
    }
}

/// Private literal mode: take a stable capability to the explicitly selected
/// absolute local directory. Reject symlinks in the selection itself (including
/// ancestors), UNC/device paths, a whole filesystem, and ambiguous navigation.
/// No result in this preview grants authority to open a matching file later.
pub fn search_absolute_nofollow(root: impl AsRef<Path>, needle: &str) -> io::Result<Search> {
    check_literal(needle)?;
    let root = root.as_ref();
    let invalid = || io::Error::from(io::ErrorKind::InvalidInput);
    if !root.is_absolute() || root.as_os_str().as_encoded_bytes().len() > MAX_ROOT_BYTES {
        return Err(invalid());
    }
    #[cfg(windows)]
    {
        use std::path::Prefix;
        if !matches!(root.components().next(), Some(Component::Prefix(p))
            if matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
        {
            return Err(invalid());
        }
    }
    let mut anchor = PathBuf::new();
    let mut relative = Vec::new();
    for component in root.components() {
        match component {
            Component::Prefix(_) | Component::RootDir if relative.is_empty() => {
                anchor.push(component.as_os_str());
            }
            part if relative.len() < MAX_ROOT_COMPONENTS => {
                relative.push(private_root_name(part).ok_or_else(invalid)?);
            }
            _ => return Err(invalid()),
        }
    }
    if !anchor.is_absolute() || relative.is_empty() {
        return Err(invalid());
    }
    // The preview has one stable folder-refusal category even where the
    // platform reports a symlink as NotADirectory, ELOOP or a reparse error.
    let mut dir = Dir::open_ambient_dir(anchor, ambient_authority()).map_err(|_| invalid())?;
    for name in relative {
        dir = dir.open_dir_nofollow(name).map_err(|_| invalid())?;
    }
    find(&dir, needle)
}

pub fn search(root: impl AsRef<Path>, needle: &str) -> io::Result<Search> {
    check_literal(needle)?;
    if !root.as_ref().symlink_metadata()?.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected an explicitly selected local project directory",
        ));
    }
    let root = root.as_ref();
    let dir = match (root.parent(), root.file_name()) {
        (Some(parent), Some(leaf)) => {
            let parent = if parent.as_os_str().is_empty() {
                Path::new(".")
            } else {
                parent
            };
            Dir::open_ambient_dir(parent, ambient_authority())?.open_dir_nofollow(leaf)?
        }
        _ => Dir::open_ambient_dir(root, ambient_authority())?,
    };
    find(&dir, needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_root_rejects_navigation_even_when_it_is_a_normal_component() {
        for component in [
            Component::CurDir,
            Component::ParentDir,
            Component::Normal(OsStr::new(".")),
            Component::Normal(OsStr::new("..")),
        ] {
            assert!(private_root_name(component).is_none());
        }
        for name in ["project", "project.with.dots", "project..backup", "проект"] {
            let name = OsStr::new(name);
            assert_eq!(private_root_name(Component::Normal(name)), Some(name));
        }
    }
}
