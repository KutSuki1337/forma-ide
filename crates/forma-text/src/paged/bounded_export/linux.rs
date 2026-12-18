//! Owner-private local destination capability for small, no-clobber copies.
use super::{BoundedExportDurability, BoundedExportPath, BoundedExportReceipt};
use crate::{paged::check_cancel, Error};
use rustix::{
    fs::{self, AtFlags, FileType, Mode, OFlags, Stat},
    io::Errno,
    process::geteuid,
};
use std::{
    ffi::{OsStr, OsString},
    fs::File,
    io,
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::ffi::OsStrExt,
    },
    path::{Component, Path, PathBuf},
    sync::atomic::AtomicBool,
};

const RESERVE_BYTES: u64 = 16 * 1024 * 1024;
const DIRECTORY_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

fn bad_destination() -> Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "choose an absolute new filename in an existing owner-only directory without symlinks",
    )
    .into()
}

fn directory(path: &Path) -> Result<OwnedFd, Error> {
    let mut parts = path.components();
    if parts.next() != Some(Component::RootDir) {
        return Err(bad_destination());
    }
    let mut current = fs::open("/", DIRECTORY_FLAGS, Mode::empty()).map_err(io::Error::from)?;
    for part in parts {
        let Component::Normal(name) = part else {
            return Err(bad_destination());
        };
        current =
            fs::openat(&current, name, DIRECTORY_FLAGS, Mode::empty()).map_err(io::Error::from)?;
    }
    Ok(current)
}

fn same(a: &Stat, b: &Stat) -> bool {
    a.st_dev == b.st_dev && a.st_ino == b.st_ino
}

fn private_directory(s: &Stat) -> bool {
    FileType::from_raw_mode(s.st_mode) == FileType::Directory
        && s.st_uid == geteuid().as_raw()
        && s.st_mode & 0o077 == 0
}

fn private_file(s: &Stat) -> bool {
    FileType::from_raw_mode(s.st_mode) == FileType::RegularFile
        && s.st_uid == geteuid().as_raw()
        && s.st_mode & 0o7777 == 0o600
}

fn require_local(fd: &OwnedFd) -> Result<(), Error> {
    // Keep the new receipt's noncommit guarantee off unknown/FUSE/network
    // filesystems. This is a type guard, not a power-loss guarantee.
    match fs::fstatfs(fd).map_err(io::Error::from)?.f_type as u32 {
        0x0102_1994 | 0x0000_ef53 | 0x5846_5342 | 0x9123_683e => Ok(()), // tmpfs, ext, XFS, Btrfs
        _ => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "guarded byte export requires an admitted local destination filesystem",
        )
        .into()),
    }
}

struct Destination {
    requested: PathBuf,
    parent: PathBuf,
    name: OsString,
    dir: OwnedFd,
    id: Stat,
}
impl Destination {
    fn new(path: &Path) -> Result<Self, Error> {
        let leaf = path.as_os_str().as_bytes().rsplit(|b| *b == b'/').next();
        if !path.is_absolute()
            || leaf.is_none_or(|name| {
                name.is_empty() || name == b"." || name == b".." || name.contains(&0)
            })
        {
            return Err(bad_destination());
        }
        let parent = path.parent().ok_or_else(bad_destination)?.to_owned();
        let name = path.file_name().ok_or_else(bad_destination)?.to_owned();
        let dir = directory(&parent)?;
        let id = fs::fstat(&dir).map_err(io::Error::from)?;
        if !private_directory(&id) {
            return Err(bad_destination());
        }
        require_local(&dir)?;
        let destination = Self {
            requested: path.to_owned(),
            parent,
            name,
            dir,
            id,
        };
        destination.verify_new()?;
        Ok(destination)
    }

    fn verify_binding(&self) -> Result<(), Error> {
        let changed = || Error::ExternallyChanged(self.parent.clone());
        let current = directory(&self.parent).map_err(|_| changed())?;
        let named = fs::fstat(&current).map_err(|_| changed())?;
        if !same(&self.id, &named) || !private_directory(&named) {
            return Err(changed());
        }
        Ok(())
    }

    fn verify_new(&self) -> Result<(), Error> {
        self.verify_binding()?;
        match fs::statat(&self.dir, &self.name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(_) => Err(Error::WouldOverwrite(self.requested.clone())),
            Err(Errno::NOENT) => Ok(()),
            Err(error) => Err(io::Error::from(error).into()),
        }
    }

    fn link(&self, source: &ProcLink) -> Result<(), Error> {
        // Only the checked proc descriptor's numeric link is followed.
        // The destination is one leaf against the held private directory.
        fs::linkat(
            &source.directory,
            source.number.as_str(),
            &self.dir,
            &self.name,
            AtFlags::SYMLINK_FOLLOW,
        )
        .map_err(|error| match error {
            Errno::EXIST => Error::WouldOverwrite(self.requested.clone()),
            Errno::NOSYS | Errno::NOTSUP => io::Error::new(
                io::ErrorKind::Unsupported,
                "destination does not support publishing an unnamed file",
            )
            .into(),
            _ => io::Error::from(error).into(),
        })
    }
}

/// A checked kernel procfs capability for the live, unnamed descriptor.
/// Linux can publish via this proc link without CAP_DAC_READ_SEARCH.
struct ProcLink {
    directory: OwnedFd,
    number: String,
}
impl ProcLink {
    fn for_file(file: &File) -> Result<Self, Error> {
        fn proc_dir() -> Option<OwnedFd> {
            // Do not open a user-provided or ambient relative proc path.
            // Read the kernel's own numeric process leaf, then open both
            // remaining components without following links.
            let root = fs::open("/proc", DIRECTORY_FLAGS, Mode::empty()).ok()?;
            if fs::fstatfs(&root).ok()?.f_type != fs::PROC_SUPER_MAGIC {
                return None;
            }
            let device = fs::fstat(&root).ok()?.st_dev;
            let me = fs::readlinkat(&root, "self", Vec::new()).ok()?;
            let digits = me.to_bytes();
            if digits.is_empty() || digits.len() > 10 || !digits.iter().all(u8::is_ascii_digit) {
                return None;
            }
            let process = fs::openat(&root, me.as_c_str(), DIRECTORY_FLAGS, Mode::empty()).ok()?;
            let checked = |dir: &OwnedFd| {
                fs::fstatfs(dir).is_ok_and(|s| s.f_type == fs::PROC_SUPER_MAGIC)
                    && fs::fstat(dir).is_ok_and(|s| s.st_dev == device)
            };
            if !checked(&process) {
                return None;
            }
            let dir = fs::openat(&process, "fd", DIRECTORY_FLAGS, Mode::empty()).ok()?;
            checked(&dir).then_some(dir)
        }
        let directory = proc_dir().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::Unsupported,
                "guarded byte export needs a verified Linux procfs descriptor directory",
            )
        })?;
        Ok(Self {
            directory,
            number: file.as_raw_fd().to_string(),
        })
    }

    fn verify(&self, stage: &Stage, expected_len: u64) -> Result<(), Error> {
        let own = stage.verify(expected_len)?;
        let referent = fs::statat(&self.directory, self.number.as_str(), AtFlags::empty())
            .map_err(io::Error::from)?;
        if !same(&own, &referent)
            || !private_file(&referent)
            || referent.st_nlink != 0
            || u64::try_from(referent.st_size).ok() != Some(expected_len)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unnamed staging reference changed",
            )
            .into());
        }
        Ok(())
    }
}

struct Stage {
    file: File,
}
impl Stage {
    fn create(destination: &Destination) -> Result<Self, Error> {
        // No visible directory entry (including lookup aliases) can exist
        // before publication. Dropping the descriptor handles noncommit
        // cleanup; never substitute a named temporary on unsupported FS.
        // Do not add O_EXCL: that would prohibit linking this inode later.
        let fd = fs::openat(
            &destination.dir,
            ".",
            OFlags::WRONLY | OFlags::TMPFILE | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )
        .map_err(|e| match e {
            Errno::NOTSUP | Errno::NOSYS | Errno::ISDIR | Errno::INVAL => io::Error::new(
                io::ErrorKind::Unsupported,
                "destination does not support unnamed staging",
            ),
            _ => io::Error::from(e),
        })?;
        let stage = Self { file: fd.into() };
        // Apply exactly 0600 independently of umask, to this descriptor only.
        fs::fchmod(&stage.file, Mode::RUSR | Mode::WUSR).map_err(io::Error::from)?;
        stage.verify(0)?;
        Ok(stage)
    }

    fn verify(&self, expected_len: u64) -> Result<Stat, Error> {
        let owned = fs::fstat(&self.file).map_err(io::Error::from)?;
        if !private_file(&owned) || owned.st_nlink != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "staging descriptor is no longer an unnamed private file",
            )
            .into());
        }
        if u64::try_from(owned.st_size).ok() != Some(expected_len) {
            return Err(
                io::Error::new(io::ErrorKind::WriteZero, "unexpected staging length").into(),
            );
        }
        Ok(owned)
    }

    fn is_published_at(&self, parent: &OwnedFd, name: &OsStr, expected_len: u64) -> bool {
        fs::fstat(&self.file).is_ok_and(|owned| {
            fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW).is_ok_and(|named| {
                same(&owned, &named)
                    && private_file(&named)
                    && u64::try_from(named.st_size).ok() == Some(expected_len)
            })
        })
    }
}

fn check_space(file: &File, len: u64) -> Result<(), Error> {
    let stat = fs::fstatvfs(file).map_err(io::Error::from)?;
    if stat.f_frsize == 0 {
        return Err(
            io::Error::new(io::ErrorKind::Unsupported, "filesystem space is unknown").into(),
        );
    }
    check_capacity(u128::from(stat.f_bavail) * u128::from(stat.f_frsize), len)
}

fn check_capacity(available: u128, len: u64) -> Result<(), Error> {
    let required = len
        .checked_add(RESERVE_BYTES)
        .ok_or(Error::Limit("export space overflow"))?;
    if available < u128::from(required) {
        return Err(io::Error::new(
            io::ErrorKind::StorageFull,
            format!("guarded byte export needs {required} bytes available including reserve; {available} available"),
        )
        .into());
    }
    Ok(())
}

struct Checks<Capacity, SyncDirectory> {
    capacity: Capacity,
    sync_dir: SyncDirectory,
}

pub(super) fn publish(
    path: &Path,
    len: u64,
    cancel: &AtomicBool,
    write: impl FnOnce(&mut File) -> Result<(), Error>,
    verify_source: impl FnOnce() -> Result<(), Error>,
) -> Result<BoundedExportReceipt, Error> {
    publish_checked(
        path,
        len,
        cancel,
        write,
        verify_source,
        Checks {
            capacity: check_space,
            sync_dir: |dir: &OwnedFd| fs::fsync(dir).map_err(io::Error::from),
        },
    )
}

fn publish_checked(
    path: &Path,
    len: u64,
    cancel: &AtomicBool,
    write: impl FnOnce(&mut File) -> Result<(), Error>,
    verify_source: impl FnOnce() -> Result<(), Error>,
    checks: Checks<
        impl FnOnce(&File, u64) -> Result<(), Error>,
        impl FnOnce(&OwnedFd) -> io::Result<()>,
    >,
) -> Result<BoundedExportReceipt, Error> {
    check_cancel(cancel)?;
    let dest = Destination::new(path)?;
    let mut stage = Stage::create(&dest)?;
    let link_source = ProcLink::for_file(&stage.file)?;
    link_source.verify(&stage, 0)?;
    (checks.capacity)(&stage.file, len)?;
    check_cancel(cancel)?;
    write(&mut stage.file)?;
    check_cancel(cancel)?;
    stage.verify(len)?;
    stage.file.sync_all()?;
    verify_source()?;
    dest.verify_binding()?;
    link_source.verify(&stage, len)?;
    // The final cancellation point precedes the one no-clobber syscall.
    // Once that link succeeds there is a publication even if cancel is set.
    check_cancel(cancel)?;
    dest.link(&link_source)?;

    // No error return below this point may turn a committed link into an
    // apparently uncommitted attempt.
    let durability = match (checks.sync_dir)(&dest.dir) {
        Ok(()) => BoundedExportDurability::Synced,
        Err(error) => BoundedExportDurability::CommittedButNotSynced(error),
    };
    let path_status =
        if dest.verify_binding().is_ok() && stage.is_published_at(&dest.dir, &dest.name, len) {
            BoundedExportPath::Verified
        } else {
            BoundedExportPath::Unverified
        };
    drop(stage);
    Ok(BoundedExportReceipt {
        destination: dest.requested,
        durability,
        path_status,
        cleanup_warning: None,
    })
}

#[cfg(test)]
mod tests;
