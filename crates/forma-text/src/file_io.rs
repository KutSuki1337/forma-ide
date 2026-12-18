#[cfg(any(target_os = "linux", target_os = "macos"))]
mod metadata;
use crate::{Error, Revision, MAX_DOCUMENT_BYTES};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

/// A preview must not block opening a FIFO swapped in for a checked path.
/// The path is canonicalized by callers or is a previously bound filename.
pub(crate) fn read_handle(path: &Path) -> Result<File, Error> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let file = {
        use rustix::fs::{open, Mode, OFlags};
        File::from(
            open(
                path,
                OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
                Mode::empty(),
            )
            .map_err(io::Error::from)?,
        )
    };
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let file = {
        if !fs::metadata(path)?.is_file() {
            return Err(Error::NotRegular(path.to_owned()));
        }
        File::open(path)?
    };
    if !file.metadata()?.is_file() {
        return Err(Error::NotRegular(path.to_owned()));
    }
    Ok(file)
}

/// Read only regular files; do not allocate more than the stated bound even
/// if a different process extends the file after the initial metadata check.
pub(crate) fn read_normal(path: &Path) -> Result<(PathBuf, Vec<u8>), Error> {
    let path = path.canonicalize()?;
    let file = read_handle(&path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(Error::NotRegular(path));
    }
    crate::check_size(meta.len())?;
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(MAX_DOCUMENT_BYTES + 1).read_to_end(&mut bytes)?;
    crate::check_size(bytes.len() as u64)?;
    Ok((path, bytes))
}

/// Verify bytes, not just timestamps. Keep RAM bounded when comparing the
/// saved revision to the live file; even a same-length external edit is found.
pub(crate) fn unchanged(path: &Path, baseline: &Revision) -> Result<(), Error> {
    let conflict = || Error::ExternallyChanged(path.to_owned());
    let meta = fs::symlink_metadata(path).map_err(|e| {
        if e.kind() == io::ErrorKind::NotFound {
            conflict()
        } else {
            e.into()
        }
    })?;
    if !meta.is_file() || meta.len() != baseline.encoded_len() {
        return Err(conflict());
    }

    struct Compare<R: BufRead> {
        reader: R,
        different: bool,
    }
    impl<R: BufRead> Write for Compare<R> {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            if data.is_empty() {
                return Ok(0);
            }
            let block = self.reader.fill_buf()?;
            let n = block.len().min(data.len());
            if n == 0 || block[..n] != data[..n] {
                self.different = true;
                return Err(io::Error::other("file differs from saved revision"));
            }
            self.reader.consume(n);
            Ok(n)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut cmp = Compare {
        reader: BufReader::new(read_handle(path)?),
        different: false,
    };
    let result = baseline.write(&mut cmp);
    if cmp.different {
        return Err(conflict());
    }
    result?;
    if !cmp.reader.fill_buf()?.is_empty() {
        return Err(conflict());
    }
    Ok(())
}

pub(crate) fn new_path(path: &Path) -> Result<PathBuf, Error> {
    let name = path
        .file_name()
        .ok_or_else(|| Error::NotRegular(path.to_owned()))?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    Ok(parent.canonicalize()?.join(name))
}

struct Temp(PathBuf, bool);
impl Drop for Temp {
    fn drop(&mut self) {
        if self.1 {
            let _ = fs::remove_file(&self.0);
        }
    }
}

fn temp_file(parent: &Path, destination: &Path) -> io::Result<(Temp, File)> {
    for _ in 0..128 {
        let path = parent.join(format!(
            ".forma-save-{}-{}.tmp",
            std::process::id(),
            NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
        ));
        if path == destination {
            continue;
        }
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&path) {
            Ok(f) => return Ok((Temp(path, true), f)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "cannot reserve a unique temporary file",
    ))
}

/// A directory flush error *after* a successful rename is returned separately:
/// the new revision is visible on disk, but its crash durability is uncertain.
pub(crate) fn publish(
    path: &Path,
    rev: &Revision,
    baseline: Option<&Revision>,
) -> Result<Option<io::Error>, Error> {
    atomic_file(
        path,
        baseline.is_some(),
        rev.encoded_len(),
        |file| {
            let mut out = BufWriter::with_capacity(64 * 1024, file);
            rev.write(&mut out)?;
            Ok(out.flush()?)
        },
        || {
            if let Some(base) = baseline {
                unchanged(path, base)?;
            }
            Ok(())
        },
    )
    .map(|done| done.sync_error)
}

pub(crate) struct Published {
    pub sync_error: Option<io::Error>,
    #[cfg(not(windows))]
    pub temp_meta: fs::Metadata,
    #[cfg(windows)]
    pub witness: File,
}

#[cfg(windows)]
fn publication_witness(path: &Path) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    use winx::file::ShareMode;
    // Open only after the final write handle closes. Pin the actual object,
    // permit rename/delete, and deny new writers until post-commit validation.
    OpenOptions::new()
        .read(true)
        .share_mode((ShareMode::FILE_SHARE_READ | ShareMode::FILE_SHARE_DELETE).bits())
        .open(path)
}

/// Shared bounded/no-clobber publication for resident and paged documents.
/// A cancelled/failed writer never publishes its temporary file.
pub(crate) fn atomic_file(
    path: &Path,
    replace: bool,
    expected_len: u64,
    write: impl FnOnce(&mut File) -> Result<(), Error>,
    verify: impl FnOnce() -> Result<(), Error>,
) -> Result<Published, Error> {
    if !replace {
        match fs::symlink_metadata(path) {
            Ok(_) => return Err(Error::WouldOverwrite(path.to_owned())),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    let parent = path
        .parent()
        .ok_or_else(|| Error::NotRegular(path.to_owned()))?;
    let (mut temp, mut file) = temp_file(parent, path)?;
    write(&mut file)?;
    let temp_meta = file.metadata()?;
    if temp_meta.len() != expected_len {
        return Err(io::Error::new(
            io::ErrorKind::WriteZero,
            "temporary file is shorter than expected",
        )
        .into());
    }
    #[cfg(windows)]
    let witness: File;
    if replace {
        // Preserve the usual filesystem permissions. Do not silently detach a
        // hard link or replace a special/privileged file with an ordinary one.
        let meta = fs::symlink_metadata(path).map_err(|e| {
            if e.kind() == io::ErrorKind::NotFound {
                Error::ExternallyChanged(path.to_owned())
            } else {
                Error::Io(e)
            }
        })?;
        if !meta.is_file() {
            return Err(Error::ExternallyChanged(path.to_owned()));
        }
        if meta.permissions().readonly() {
            return Err(Error::ReadOnly(path.to_owned()));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if meta.nlink() != 1 || meta.mode() & 0o7000 != 0 {
                return Err(Error::SpecialFile(path.to_owned()));
            }
        }
        file.set_permissions(meta.permissions())?;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let metadata_guard = metadata::carry(path, &file, &meta)?;
        file.sync_all()?;
        drop(file);
        #[cfg(windows)]
        {
            witness = publication_witness(&temp.0)?;
        }
        verify()?;
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        metadata_guard.recheck(path)?;
        // Atomic where the local filesystem supports rename-and-replace.
        // No "remove old file and try again" fallback. POSIX does not offer a
        // compare-and-swap by content; an uncooperative concurrent writer may
        // still race *between* this last verification and the rename.
        fs::rename(&temp.0, path)?;
        temp.1 = false;
    } else {
        file.sync_all()?;
        drop(file);
        #[cfg(windows)]
        {
            witness = publication_witness(&temp.0)?;
        }
        verify()?;
        // Link publication is atomic and refuses an existing destination.
        // On filesystems that cannot link, fail and leave the destination alone.
        fs::hard_link(&temp.0, path).map_err(|e| {
            if e.kind() == io::ErrorKind::AlreadyExists {
                Error::WouldOverwrite(path.to_owned())
            } else {
                Error::Io(e)
            }
        })?;
    }
    drop(temp);
    #[cfg(unix)]
    let sync_error = File::open(parent).and_then(|d| d.sync_all()).err();
    #[cfg(not(unix))]
    let sync_error = None;
    Ok(Published {
        sync_error,
        #[cfg(not(windows))]
        temp_meta,
        #[cfg(windows)]
        witness,
    })
}

#[cfg(test)]
mod fault_tests {
    use super::*;
    #[test]
    fn injected_storage_full_and_last_moment_cancel_preserve_original() {
        let root = loop {
            let candidate = std::env::temp_dir().join(format!(
                "forma-io-fault-{}-{}",
                std::process::id(),
                NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::create_dir(&candidate) {
                Ok(()) => break candidate,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("temporary test folder: {e}"),
            }
        };
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let root = Cleanup(root);
        let target = root.0.join("only-source");
        fs::write(&target, "old").unwrap();
        let failed = atomic_file(
            &target,
            true,
            3,
            |f| {
                f.write_all(b"n")?;
                Err(io::Error::from(io::ErrorKind::StorageFull).into())
            },
            || Ok(()),
        );
        assert!(matches!(failed,Err(Error::Io(e)) if e.kind()==io::ErrorKind::StorageFull));
        let cancelled = atomic_file(
            &target,
            true,
            3,
            |f| {
                f.write_all(b"new")?;
                Ok(())
            },
            || Err(Error::Cancelled),
        );
        assert!(matches!(cancelled, Err(Error::Cancelled)));
        assert_eq!(fs::read(target).unwrap(), b"old");
        assert_eq!(fs::read_dir(&root.0).unwrap().count(), 1);
    }
}
