//! An opt-in small-copy publication path. The legacy Save and Export
//! methods retain their existing contract and size limits (if any).
#[cfg(target_os = "linux")]
use super::check_cancel;
use super::{Error, PagedDocument};
use std::{
    io,
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
};

#[cfg(target_os = "linux")]
mod linux;

pub const MAX_BOUNDED_EXPORT_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Debug)]
pub enum BoundedExportDurability {
    /// File and directory sync completed. This is not a power-loss promise.
    Synced,
    /// The new name was linked, but flushing its directory failed.
    CommittedButNotSynced(io::Error),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BoundedExportPath {
    /// At the last check, the requested name still denoted the export.
    Verified,
    /// The link was made in the held directory, but its user-facing path
    /// could not be verified afterwards. No automatic retry is safe.
    Unverified,
}

/// Returned only after a successful no-clobber publication in the held
/// directory. A receipt with a warning is not an uncommitted attempt.
#[derive(Debug)]
pub struct BoundedExportReceipt {
    pub destination: PathBuf,
    pub durability: BoundedExportDurability,
    pub path_status: BoundedExportPath,
    /// Reserved for compatibility. Linux uses unnamed staging; no
    /// staging name needs cleanup, so this is always None.
    pub cleanup_warning: Option<io::Error>,
}

impl PagedDocument {
    /// Publish this binary revision to a new name (Linux, admitted local
    /// filesystems and an existing owner-only absolute parent). The original
    /// is never written or rebound. Up to 64 MiB with a conservative available
    /// space check for the full logical output plus a 16 MiB reserve.
    ///
    /// The directory is used by descriptor; symlink components are refused.
    /// Linux must support unnamed staging in this directory and verification
    /// of its live descriptor through procfs. There is no named fallback.
    /// Source stamps are checked, not locked. Other same-UID processes and
    /// the filesystem must be trusted. Other platforms fail closed.
    pub fn export_new_bounded(
        &self,
        dst: impl AsRef<Path>,
        cancel: &AtomicBool,
    ) -> Result<BoundedExportReceipt, Error> {
        self.export_new_bounded_with_progress(dst, cancel, |_, _| {})
    }

    /// The callback counts logical bytes staged, not committed. A cancel
    /// observed before publication returns `Error::Cancelled`; it cannot
    /// retract a link that already succeeded.
    pub fn export_new_bounded_with_progress(
        &self,
        dst: impl AsRef<Path>,
        cancel: &AtomicBool,
        progress: impl FnMut(u64, u64),
    ) -> Result<BoundedExportReceipt, Error> {
        #[cfg(target_os = "linux")]
        {
            check_cancel(cancel)?;
            let len = self.len_bytes();
            if len > MAX_BOUNDED_EXPORT_BYTES {
                return Err(Error::Limit("bounded byte export supports up to 64 MiB"));
            }
            self.verify()?;
            let mut progress = progress;
            linux::publish(
                dst.as_ref(),
                len,
                cancel,
                |out| self.stream_to(out, cancel, &mut progress),
                || self.verify(),
            )
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (dst, cancel, progress);
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "guarded byte export is only available on Linux",
            )
            .into())
        }
    }
}
