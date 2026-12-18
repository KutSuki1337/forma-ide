//! Linux-only private scratch files. The process owns the staging inode and
//! uses an anchored no-replace rename. Never recurse, recover, or remove a
//! sidecar: normal SQLite transaction close owns its journal cleanup.
use super::{check_deadline, Error, MAX_COPY_BYTES};
use rustix::fs::{self, AtFlags, FileType, Mode, OFlags, RenameFlags, Stat};
use rustix::io::Errno;
use std::ffi::{OsStr, OsString};
use std::fs::{File, Permissions};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Instant;

const STAGED: &str = "scratch.sqlite";
const SIDE_SUFFIXES: [&str; 3] = ["-wal", "-shm", "-journal"];

struct Destination {
    selected_parent: PathBuf,
    canonical_parent: PathBuf,
    parent: OwnedFd,
    id: Stat,
    name: OsString,
}
impl Destination {
    fn new(path: &Path) -> Result<Self, Error> {
        let path = std::path::absolute(path).map_err(|_| Error::InvalidDestination)?;
        let name = path
            .file_name()
            .ok_or(Error::InvalidDestination)?
            .to_owned();
        let selected_parent = path.parent().ok_or(Error::InvalidDestination)?.to_owned();
        let canonical_parent = selected_parent
            .canonicalize()
            .map_err(|_| Error::InvalidDestination)?;
        let parent = open_directory(&canonical_parent)?;
        let id = fs::fstat(&parent).map_err(|_| Error::InvalidDestination)?;
        if !owned_private(&id, FileType::Directory) {
            return Err(Error::InvalidDestination);
        }
        require_local(&parent)?;
        let dest = Self {
            selected_parent,
            canonical_parent,
            parent,
            id,
            name,
        };
        dest.verify_new()?;
        Ok(dest)
    }

    fn verify_new(&self) -> Result<(), Error> {
        if self.selected_parent.canonicalize().ok().as_ref() != Some(&self.canonical_parent)
            || !fs::lstat(&self.canonical_parent)
                .is_ok_and(|s| same(&s, &self.id) && owned_private(&s, FileType::Directory))
        {
            return Err(Error::Changed);
        }
        require_local(&self.parent)?;
        if !absent(&self.parent, &self.name)? {
            return Err(Error::DestinationExists);
        }
        Ok(())
    }
}

struct Place {
    destination: Destination,
    path: PathBuf,
    name: OsString,
    dir: OwnedFd,
    id: Stat,
}
impl Place {
    fn matches_directory(&self) -> bool {
        fs::statat(
            &self.destination.parent,
            &self.name,
            AtFlags::SYMLINK_NOFOLLOW,
        )
        .is_ok_and(|s| same(&s, &self.id) && owned_private(&s, FileType::Directory))
    }
}
impl Drop for Place {
    fn drop(&mut self) {
        // rmdir only, never TempDir's recursive destructor. Unknown items
        // remain untouched, including a retargeted/replaced directory.
        if self.matches_directory() {
            let _ = fs::unlinkat(&self.destination.parent, &self.name, AtFlags::REMOVEDIR);
        }
    }
}

pub(super) struct Stage {
    place: Place,
    // Keep this descriptor open across SQLite use, so closing a raw handle
    // cannot release its process-wide POSIX locks, and the inode cannot recycle.
    body: File,
    original_id: Stat,
}
impl Stage {
    pub(super) fn new(destination: &Path) -> Result<Self, Error> {
        let destination = Destination::new(destination)?;
        let dir = tempfile::Builder::new()
            .prefix(".forma-cell-scratch-")
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in(&destination.canonical_parent)
            .map_err(|_| Error::Io)?;
        let path = dir.keep();
        let name = path.file_name().ok_or(Error::Io)?.to_owned();
        let dir = open_directory(&path)?;
        let id = fs::fstat(&dir).map_err(|_| Error::Io)?;
        let place = Place {
            destination,
            path,
            name,
            dir,
            id,
        };
        if !owned_private(&place.id, FileType::Directory) || !place.matches_directory() {
            return Err(Error::Changed);
        }
        require_local(&place.dir)?;
        let body = fs::openat(
            &place.dir,
            STAGED,
            OFlags::CREATE | OFlags::EXCL | OFlags::RDWR | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )
        .map_err(|_| Error::Io)?;
        let original_id = fs::fstat(&body).map_err(|_| Error::Io)?;
        let result = Self {
            place,
            body: body.into(),
            original_id,
        };
        result.verify_clean()?;
        Ok(result)
    }

    pub(super) fn path(&self) -> PathBuf {
        self.place.path.join(STAGED)
    }

    pub(super) fn verify_clean(&self) -> Result<(), Error> {
        self.place.destination.verify_new()?;
        if !self.place.matches_directory()
            || !self.matches_file()
            || !fs::lstat(self.path()).is_ok_and(|s| same(&s, &self.original_id))
            || !self.has_exact_contents()?
        {
            return Err(Error::Changed);
        }
        let length = self.body.metadata().map_err(|_| Error::Io)?.len();
        if length > MAX_COPY_BYTES {
            return Err(Error::TooLarge);
        }
        Ok(())
    }

    fn has_exact_contents(&self) -> Result<bool, Error> {
        let mut found = false;
        let entries = fs::Dir::read_from(&self.place.dir).map_err(|_| Error::Io)?;
        for entry in entries {
            let entry = entry.map_err(|_| Error::Io)?;
            match entry.file_name().to_bytes() {
                b"." | b".." => (),
                name if name == STAGED.as_bytes() && !found => found = true,
                _ => return Ok(false),
            }
        }
        Ok(found)
    }

    fn matches_file(&self) -> bool {
        fs::statat(&self.place.dir, STAGED, AtFlags::SYMLINK_NOFOLLOW).is_ok_and(|s| {
            same(&s, &self.original_id)
                && owned_private(&s, FileType::RegularFile)
                && s.st_nlink == 1
        })
    }

    pub(super) fn publish(self, deadline: Instant) -> Result<(), Error> {
        self.verify_clean()?;
        self.body.sync_all().map_err(|_| Error::Io)?;
        self.verify_clean()?;
        check_deadline(deadline)?;
        self.rename_noclobber()
    }

    fn rename_noclobber(&self) -> Result<(), Error> {
        // Publish the whole closed private directory atomically. No one can
        // preplant a final SQLite companion inside an absent output directory.
        // Never fall back to ordinary rename, even when this flag is unsupported.
        fs::renameat_with(
            &self.place.destination.parent,
            &self.place.name,
            &self.place.destination.parent,
            &self.place.destination.name,
            RenameFlags::NOREPLACE,
        )
        .map_err(|error| match error {
            Errno::EXIST | Errno::NOTEMPTY => Error::DestinationExists,
            _ => Error::PublishRefused,
        })
    }
}
impl Drop for Stage {
    fn drop(&mut self) {
        // A suspicious leftover journal may protect the staging DB or belong
        // to an external process. Preserve both in that case, without touching
        // the intended output. Likewise never unlink a substituted inode.
        if self.place.matches_directory()
            && self.matches_file()
            && no_companions(&self.place.dir, STAGED.as_ref()).unwrap_or(false)
        {
            let _ = fs::unlinkat(&self.place.dir, STAGED, AtFlags::empty());
        }
    }
}

pub(super) fn verify_source(fd: impl AsFd) -> Result<(), Error> {
    // Use the already-held strict probe descriptor; never open/close a
    // separate handle on the source inode to check its filesystem.
    let info = fs::fstat(&fd).map_err(|_| Error::InvalidSource)?;
    if FileType::from_raw_mode(info.st_mode) != FileType::RegularFile || info.st_nlink != 1 {
        return Err(Error::InvalidSource);
    }
    require_local(&fd)
}
fn require_local(fd: impl AsFd) -> Result<(), Error> {
    // Linux local filesystems admitted in this first scratch-only slice. Do
    // not assume a generic overlay, unknown FUSE, or a network mount has safe
    // locking/rename semantics. A type is a guard, not a crash-durability claim.
    let fs_type = fs::fstatfs(fd)
        .map_err(|_| Error::UnsupportedFilesystem)?
        .f_type as u32;
    match fs_type {
        0x0102_1994 | 0x0000_ef53 | 0x5846_5342 | 0x9123_683e => Ok(()), // tmpfs, ext, XFS, Btrfs
        _ => Err(Error::UnsupportedFilesystem),
    }
}
fn open_directory(path: &Path) -> Result<OwnedFd, Error> {
    fs::open(
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|_| Error::InvalidDestination)
}
fn same(a: &Stat, b: &Stat) -> bool {
    a.st_dev == b.st_dev && a.st_ino == b.st_ino
}
fn owned_private(stat: &Stat, kind: FileType) -> bool {
    FileType::from_raw_mode(stat.st_mode) == kind
        && stat.st_uid == rustix::process::geteuid().as_raw()
        && stat.st_mode & 0o077 == 0
}
fn absent(fd: &OwnedFd, name: &OsStr) -> Result<bool, Error> {
    match fs::statat(fd, name, AtFlags::SYMLINK_NOFOLLOW) {
        Err(Errno::NOENT) => Ok(true),
        Ok(_) => Ok(false),
        Err(_) => Err(Error::Io),
    }
}
fn no_companions(fd: &OwnedFd, name: &OsStr) -> Result<bool, Error> {
    for suffix in SIDE_SUFFIXES {
        let mut companion = name.to_owned();
        companion.push(suffix);
        if !absent(fd, &companion)? {
            return Ok(false);
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::Write,
        sync::{Arc, Barrier},
    };

    fn root() -> tempfile::TempDir {
        tempfile::Builder::new()
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in("/tmp")
            .unwrap()
    }

    #[test]
    fn competing_directories_pass_precheck_but_kernel_publishes_only_one() {
        let root = root();
        let output = root.path().join("approved-new-folder");
        let stages = [Stage::new(&output).unwrap(), Stage::new(&output).unwrap()];
        let barrier = Arc::new(Barrier::new(2));
        let results = std::thread::scope(|scope| {
            let threads = stages
                .into_iter()
                .zip([b"one", b"two"])
                .map(|(stage, text)| {
                    let barrier = Arc::clone(&barrier);
                    scope.spawn(move || {
                        (&stage.body).write_all(text).unwrap();
                        stage.verify_clean().unwrap();
                        // Both passed every preflight before either calls rename.
                        barrier.wait();
                        stage.rename_noclobber()
                    })
                })
                .collect::<Vec<_>>();
            threads
                .into_iter()
                .map(|thread| thread.join().unwrap())
                .collect::<Vec<_>>()
        });
        let winner = match results.as_slice() {
            [Ok(()), Err(Error::DestinationExists)] => b"one",
            [Err(Error::DestinationExists), Ok(())] => b"two",
            _ => panic!("expected a single winning rename"),
        };
        assert_eq!(std::fs::read(output.join(STAGED)).unwrap(), winner);
        assert_eq!(std::fs::read_dir(&output).unwrap().count(), 1);
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
    }

    #[test]
    fn cleanup_preserves_unknown_contents_companions_and_substituted_inode() {
        let root = root();
        let out = root.path().join("future");
        let stage = Stage::new(&out).unwrap();
        let path = stage.path();
        let unknown = path.with_file_name("unowned-note");
        std::fs::write(&unknown, b"unowned fixture").unwrap();
        assert_eq!(stage.verify_clean(), Err(Error::Changed));
        drop(stage);
        assert!(!path.exists());
        assert_eq!(std::fs::read(unknown).unwrap(), b"unowned fixture");

        let stage = Stage::new(&out).unwrap();
        let path = stage.path();
        let unexpected_journal = path.with_file_name("scratch.sqlite-journal");
        std::fs::write(&unexpected_journal, b"unowned companion fixture").unwrap();
        assert_eq!(stage.verify_clean(), Err(Error::Changed));
        drop(stage);
        assert!(path.exists());
        assert_eq!(
            std::fs::read(unexpected_journal).unwrap(),
            b"unowned companion fixture"
        );

        let stage = Stage::new(&out).unwrap();
        let path = stage.path();
        let moved = path.with_file_name("original-inode-fixture");
        std::fs::rename(&path, &moved).unwrap();
        std::fs::write(&path, b"unowned replacement fixture").unwrap();
        assert_eq!(stage.verify_clean(), Err(Error::Changed));
        drop(stage);
        assert!(moved.exists());
        assert_eq!(std::fs::read(path).unwrap(), b"unowned replacement fixture");
        assert!(!out.exists());
    }
}
