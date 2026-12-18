//! Shared read-only, no-follow input for offline API inspectors. A pinned
//! ordinary file and its original metadata stay alive through verification.
use cap_fs_ext::{DirExt, FollowSymlinks, MetadataExt, OpenOptionsFollowExt};
use cap_std::fs::{Dir, File, Metadata, OpenOptions};
use std::ffi::OsString;
use std::io::{Read, Take};
use std::path::{Component, Path};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Error {
    InvalidPath,
    NotRegularFile,
    InputChanged,
    ReadFailed,
    TooLarge,
}

pub(crate) struct Fixture {
    parent: Dir,
    name: OsString,
    file: File,
    opened: Metadata,
    limit: usize,
}
impl Fixture {
    pub(crate) fn open(path: &Path, limit: usize) -> Result<Self, Error> {
        let (parent, name) = open_parent(path)?;
        let selected = parent
            .symlink_metadata(&name)
            .map_err(|_| Error::InvalidPath)?;
        require_regular(&selected, limit)?;
        let mut options = OpenOptions::new();
        options.read(true).follow(FollowSymlinks::No);
        #[cfg(unix)]
        {
            use cap_std::fs::OpenOptionsExt;
            options.custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32);
        }
        let file = parent
            .open_with(&name, &options)
            .map_err(|_| Error::InvalidPath)?;
        let opened = file.metadata().map_err(|_| Error::ReadFailed)?;
        require_regular(&opened, limit)?;
        if !same_input(&selected, &opened) {
            return Err(Error::InputChanged);
        }
        Ok(Self {
            parent,
            name,
            file,
            opened,
            limit,
        })
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.opened.len() == 0
    }

    /// At most one byte beyond the limit is readable, preserving an explicit
    /// overflow signal rather than silently presenting a truncated document.
    pub(crate) fn reader(&mut self) -> Take<&mut File> {
        (&mut self.file).take(self.limit as u64 + 1)
    }

    pub(crate) fn verify_consumed(&self, bytes: usize) -> Result<(), Error> {
        let after = self.file.metadata().map_err(|_| Error::ReadFailed)?;
        let at_name = self
            .parent
            .symlink_metadata(&self.name)
            .map_err(|_| Error::InputChanged)?;
        if !same_input(&self.opened, &after)
            || !same_input(&self.opened, &at_name)
            || self.opened.len() != bytes as u64
        {
            return Err(Error::InputChanged);
        }
        Ok(())
    }
}

// Same capability-walk pattern as reviewed file edits, without importing
// the edit policy. The ambient open is limited to the filesystem root.
fn open_parent(path: &Path) -> Result<(Dir, std::ffi::OsString), Error> {
    let raw = path.to_str().ok_or(Error::InvalidPath)?;
    if raw.is_empty()
        || raw.len() > 4096
        || raw == "-"
        || looks_like_uri(raw)
        || raw.ends_with('/')
        || (cfg!(windows) && raw.ends_with('\\'))
        || raw.starts_with("//")
        || raw.starts_with("\\\\")
        || path.components().any(|c| matches!(c, Component::ParentDir))
    {
        return Err(Error::InvalidPath);
    }
    let absolute = std::path::absolute(path).map_err(|_| Error::InvalidPath)?;
    let name = absolute.file_name().ok_or(Error::InvalidPath)?.to_owned();
    let parent = absolute.parent().ok_or(Error::InvalidPath)?;
    #[cfg(windows)]
    {
        use std::path::Prefix;
        if !matches!(parent.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
            || name
                .to_str()
                .is_none_or(|value| value.contains(':') || value.ends_with(['.', ' ']))
        {
            return Err(Error::InvalidPath);
        }
    }
    let anchor = parent.ancestors().last().ok_or(Error::InvalidPath)?;
    let mut dir = Dir::open_ambient_dir(anchor, cap_std::ambient_authority())
        .map_err(|_| Error::InvalidPath)?;
    for component in parent.components() {
        match component {
            Component::Normal(name) => {
                #[cfg(windows)]
                if name
                    .to_str()
                    .is_none_or(|part| part.contains(':') || part.ends_with(['.', ' ']))
                {
                    return Err(Error::InvalidPath);
                }
                dir = dir
                    .open_dir_nofollow(name)
                    .map_err(|_| Error::InvalidPath)?;
            }
            Component::ParentDir => return Err(Error::InvalidPath),
            _ => (),
        }
    }
    Ok((dir, name))
}

fn looks_like_uri(path: &str) -> bool {
    let Some((head, rest)) = path.split_once(':') else {
        return false;
    };
    if cfg!(windows) && head.len() == 1 && rest.starts_with(['/', '\\']) {
        return false;
    }
    let mut scheme = head.bytes();
    scheme.next().is_some_and(|b| b.is_ascii_alphabetic())
        && scheme.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'.' | b'-'))
}

fn require_regular(meta: &Metadata, limit: usize) -> Result<(), Error> {
    if !meta.is_file() || meta.nlink() != 1 {
        return Err(Error::NotRegularFile);
    }
    if meta.len() > limit as u64 {
        return Err(Error::TooLarge);
    }
    Ok(())
}
fn same_input(before: &Metadata, after: &Metadata) -> bool {
    before.is_file()
        && after.is_file()
        && before.nlink() == 1
        && after.nlink() == 1
        && before.dev() == after.dev()
        && before.ino() == after.ino()
        && before.len() == after.len()
        && before
            .modified()
            .is_ok_and(|modified| after.modified().is_ok_and(|now| now == modified))
}
