//! Detached byte transactions for a caller that owns publication of its view.
//! Neither staging, validation nor abandoning a candidate writes a file.
use super::{Error, PagedDocument};
use std::{fs::File, io, sync::Arc};

/// An optimistic comparison and one-byte transaction on the paged revision.
/// A changed result contains a detached candidate; the input keeps its exact
/// overlay and history. Nothing is written to either the source or a copy.
#[derive(Debug)]
pub enum StagedByteEdit {
    Changed(Arc<PagedDocument>),
    Unchanged,
    ExpectedMismatch { actual: u8 },
}
enum ByteTrial {
    Changed,
    Unchanged,
    Mismatch(u8),
}

impl PagedDocument {
    /// Replace one existing physical byte if the verified old byte matches.
    /// A mismatch, a same-byte replacement, and an error create no history
    /// entry and do not clear redo. Coordinates refer to the current binary
    /// revision; this method cannot insert a byte or extend the file.
    pub fn stage_replace_byte(
        &self,
        address: u64,
        expected: u8,
        replacement: u8,
    ) -> Result<StagedByteEdit, Error> {
        require_positional_staging()?;
        if address >= self.len_bytes() {
            return Err(Error::InvalidByteRange {
                start: address,
                end: address.saturating_add(1),
            });
        }
        let (candidate, outcome) = self.staged_candidate(|candidate| {
            let prior = candidate.read_window(address, 1)?;
            let [actual] = prior.as_slice() else {
                return Err(Error::ExternallyChanged(candidate.path.clone()));
            };
            if *actual != expected {
                return Ok(ByteTrial::Mismatch(*actual));
            }
            if *actual == replacement {
                return Ok(ByteTrial::Unchanged);
            }
            candidate.replace(address..address + 1, &[replacement])?;
            // Validate the new byte on the reopened or duplicated handle
            // before a caller can install this branch.
            if candidate.read_window(address, 1)? != [replacement] {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "staged byte did not verify",
                )
                .into());
            }
            Ok(ByteTrial::Changed)
        })?;
        Ok(match outcome {
            ByteTrial::Changed => StagedByteEdit::Changed(Arc::new(candidate)),
            ByteTrial::Unchanged => StagedByteEdit::Unchanged,
            ByteTrial::Mismatch(actual) => StagedByteEdit::ExpectedMismatch { actual },
        })
    }

    /// Take one existing undo step on a detached, revalidated branch.
    /// An empty history returns None; a stale source is still an error.
    pub fn stage_undo(&self) -> Result<Option<Arc<Self>>, Error> {
        self.stage_history(false)
    }

    /// Take one existing redo step on a detached, revalidated branch.
    /// Undo/redo use the existing bounded history and do not modify the source.
    pub fn stage_redo(&self) -> Result<Option<Arc<Self>>, Error> {
        self.stage_history(true)
    }

    fn stage_history(&self, redo: bool) -> Result<Option<Arc<Self>>, Error> {
        require_positional_staging()?;
        if (redo && self.future.is_empty()) || (!redo && self.past.is_empty()) {
            self.verify()?;
            return Ok(None);
        }
        self.staged_candidate(|candidate| {
            // The chosen history is nonempty and the private fork preserves
            // both lists; doing the replay doesn't add a transaction.
            let moved = if redo {
                candidate.redo()
            } else {
                candidate.undo()
            };
            debug_assert!(moved);
            Ok(())
        })
        .map(|(candidate, ())| Some(Arc::new(candidate)))
    }

    fn staged_candidate<T>(
        &self,
        apply: impl FnOnce(&mut Self) -> Result<T, Error>,
    ) -> Result<(Self, T), Error> {
        let mut candidate = self.fork_for_stage()?;
        let result = apply(&mut candidate)?;
        candidate.verify()?;
        Ok((candidate, result))
    }

    fn fork_for_stage(&self) -> Result<Self, Error> {
        self.verify()?;
        let base = staging_handle(&self.base)?;
        let branch = Self {
            path: self.path.clone(),
            base,
            base_stamp: self.base_stamp.clone(),
            disk_stamp: self.disk_stamp.clone(),
            current: Arc::clone(&self.current),
            saved: Arc::clone(&self.saved),
            past: self.past.clone(),
            future: self.future.clone(),
            allocated: self.allocated,
        };
        branch.verify()?;
        Ok(branch)
    }
}

fn require_positional_staging() -> Result<(), Error> {
    if cfg!(any(unix, windows)) {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "staging requires a verified positioned file handle",
        )
        .into())
    }
}

#[cfg(unix)]
fn staging_handle(base: &File) -> io::Result<File> {
    // dup shares a file cursor, but ordinary byte reads use read_at with an
    // explicit offset and do not observe or change that cursor.
    base.try_clone()
}

#[cfg(windows)]
fn staging_handle(base: &File) -> io::Result<File> {
    use std::os::windows::io::AsHandle;
    use winx::file::{reopen_file, AccessMode, Flags, ShareMode};
    // seek_read can advance a Windows cursor. Use a distinct read-only file
    // object addressed via the existing handle, never a shared-position
    // duplicate or a fresh lookup of a possibly rebound path.
    reopen_file(
        base.as_handle(),
        AccessMode::GENERIC_READ,
        ShareMode::FILE_SHARE_READ | ShareMode::FILE_SHARE_WRITE | ShareMode::FILE_SHARE_DELETE,
        Flags::empty(),
    )
}

#[cfg(not(any(unix, windows)))]
fn staging_handle(_: &File) -> io::Result<File> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "staging requires a verified positioned file handle",
    ))
}

#[cfg(all(test, any(unix, windows)))]
mod tests;
