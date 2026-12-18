//! Snapshot copy using SQLite's online backup API. The source is always opened
//! read-only. Only a verified standalone database can reach a new final path.
use cap_fs_ext::{FollowSymlinks, OpenOptionsFollowExt};
use rusqlite::backup::{Backup, StepResult};
use rusqlite::config::DbConfig;
use rusqlite::{Connection, ErrorCode, OpenFlags};
use std::fmt;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::{Duration, Instant};

pub const MAX_SNAPSHOT_BYTES: u64 = 128 * 1024 * 1024;
pub const MAX_SNAPSHOT_MS: u64 = 30_000;
const MAX_AUX_BYTES: u64 = 2 * MAX_SNAPSHOT_BYTES;
const CHUNK_BYTES: u64 = 256 * 1024;
const MAGIC: &[u8] = b"SQLite format 3\0";

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum Error {
    InvalidLimits,
    InvalidSource,
    InvalidDestination,
    DestinationExists,
    DestinationChanged,
    TooLarge,
    Deadline,
    Cancelled,
    Integrity,
    PublishedNotSynced,
    Sqlite(Option<i32>),
    Io(io::ErrorKind),
}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidLimits => f.write_str("backup size or deadline outside supported limits"),
            Self::InvalidSource => {
                f.write_str("expected an existing ordinary SQLite file without symlink sidecars")
            }
            Self::InvalidDestination => {
                f.write_str("a new destination filename in an existing local directory is required")
            }
            Self::DestinationExists => {
                f.write_str("backup destination already exists; choose a different filename")
            }
            Self::DestinationChanged => {
                f.write_str("destination directory changed; no file published")
            }
            Self::TooLarge => f.write_str("SQLite snapshot exceeds the selected byte limit"),
            Self::Deadline => f.write_str("SQLite snapshot deadline exceeded; no file published"),
            Self::Cancelled => f.write_str("SQLite snapshot cancelled; no file published"),
            Self::Integrity => {
                f.write_str("SQLite integrity verification failed; no file published")
            }
            Self::PublishedNotSynced => f.write_str(
                "verified database was published; directory durability could not be confirmed",
            ),
            Self::Sqlite(Some(code)) => write!(
                f,
                "SQLite could not complete snapshot (code {code}); no file published"
            ),
            Self::Sqlite(None) => {
                f.write_str("SQLite could not complete snapshot; no file published")
            }
            Self::Io(kind) => write!(f, "local snapshot file operation failed: {kind}"),
        }
    }
}
impl std::error::Error for Error {}
impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Self::Io(e.kind())
    }
}
impl From<rusqlite::Error> for Error {
    fn from(e: rusqlite::Error) -> Self {
        Self::Sqlite(e.sqlite_extended_error_code())
    }
}
pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Copy, Clone)]
pub struct Limits {
    pub max_bytes: u64,
    pub timeout_ms: u64,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            max_bytes: MAX_SNAPSHOT_BYTES,
            timeout_ms: MAX_SNAPSHOT_MS,
        }
    }
}

/// Shared with the user-facing cancel button or Ctrl+C handler. Only checked
/// before publication: a cancellation that arrives after publish is not a failure.
#[derive(Clone, Default)]
pub struct Cancellation(Arc<AtomicBool>);
impl Cancellation {
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Relaxed);
    }
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Progress {
    pub copied_pages: u64,
    pub total_pages: u64,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Report {
    pub pages: u64,
    pub bytes: u64,
}

struct Budget {
    deadline: Instant,
    max_bytes: u64,
    cancel: Cancellation,
}
impl Budget {
    fn new(limits: Limits, cancel: &Cancellation) -> Result<Self> {
        if !(1..=MAX_SNAPSHOT_MS).contains(&limits.timeout_ms)
            || !(1..=MAX_SNAPSHOT_BYTES).contains(&limits.max_bytes)
        {
            return Err(Error::InvalidLimits);
        }
        Ok(Self {
            deadline: Instant::now() + Duration::from_millis(limits.timeout_ms),
            max_bytes: limits.max_bytes,
            cancel: cancel.clone(),
        })
    }
    fn check(&self) -> Result<()> {
        if self.cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        if Instant::now() >= self.deadline {
            return Err(Error::Deadline);
        }
        Ok(())
    }
    fn wait(&self) -> Result<()> {
        self.check()?;
        std::thread::sleep(
            Duration::from_millis(10).min(self.deadline.saturating_duration_since(Instant::now())),
        );
        self.check()
    }
    fn sql<T>(&self, mut op: impl FnMut() -> rusqlite::Result<T>) -> Result<T> {
        loop {
            self.check()?;
            match op() {
                Ok(v) => {
                    self.check()?;
                    return Ok(v);
                }
                Err(e)
                    if matches!(
                        e.sqlite_error_code(),
                        Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
                    ) =>
                {
                    self.wait()?
                }
                Err(e) => {
                    self.check()?;
                    return Err(e.into());
                }
            }
        }
    }
    fn guard(&self, conn: &mut Connection) -> Result<()> {
        let deadline = self.deadline;
        let token = self.cancel.clone();
        conn.progress_handler(
            1_000,
            Some(move || token.is_cancelled() || Instant::now() >= deadline),
        )?;
        Ok(())
    }
}

/// Make a consistent file from the source snapshot. Restore is the same op with
/// a backup as source; it *never* overwrites an existing database or output.
/// `progress` is called between finite SQLite backup steps; keep it nonblocking.
/// On supported local filesystems the verified output is published without
/// clobbering. OS I/O can still block beyond the checked operation deadline.
pub fn copy_snapshot(
    source: &Path,
    destination: &Path,
    limits: Limits,
    cancel: &Cancellation,
    mut progress: impl FnMut(Progress),
) -> Result<Report> {
    let budget = Budget::new(limits, cancel)?;
    budget.check()?;
    let output_name = destination.file_name().ok_or(Error::InvalidDestination)?;
    let selected_parent = destination
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    // SQLite NOFOLLOW reports CANTOPEN_SYMLINK for *any* symlink in a
    // pathname. System temp parents may be aliases (e.g. /var on macOS).
    // Resolve only the user's selected, existing parent. Never resolve
    // a final destination/sidecar, and keep NOFOLLOW on the staged SQLite DB.
    let parent = selected_parent.canonicalize()?;
    if !fs::symlink_metadata(&parent)?.is_dir() {
        return Err(Error::InvalidDestination);
    }
    let output = parent.join(output_name);
    reject_existing(&output)?;
    let source = checked_source(source, &budget)?;
    let mut origin = open_db(&source, false, &budget)?;
    let tx = origin.transaction()?;
    // Real catalog read pins the snapshot before querying page geometry. In WAL
    // mode this holds a reader; committed WAL pages are included, later writes
    // need not wait for the backup, and uncommitted changes are not copied.
    budget.sql(|| {
        tx.query_row("SELECT count(*) FROM main.sqlite_schema", [], |r| {
            r.get::<_, i64>(0)
        })
    })?;
    let page_size =
        budget.sql(|| tx.pragma_query_value(None, "page_size", |r| r.get::<_, i64>(0)))?;
    let pages = budget.sql(|| tx.pragma_query_value(None, "page_count", |r| r.get::<_, i64>(0)))?;
    let page_size = u64::try_from(page_size)
        .ok()
        .filter(|n| (512..=65_536).contains(n) && n.is_power_of_two())
        .ok_or(Error::Integrity)?;
    let pages = u64::try_from(pages)
        .ok()
        .filter(|n| *n > 0)
        .ok_or(Error::Integrity)?;
    let bytes = pages
        .checked_mul(page_size)
        .filter(|n| *n <= budget.max_bytes)
        .ok_or(Error::TooLarge)?;

    let dir = tempfile::Builder::new()
        .prefix(".forma-snapshot-")
        .tempdir_in(&parent)?;
    let staged = tempfile::Builder::new()
        .suffix(".sqlite")
        .tempfile_in(dir.path())?;
    let mut copy = open_db(staged.path(), true, &budget)?;
    // A nonempty destination of a different page size would cause backup API
    // mismatch. The staging file is new and uses the pinned source page size.
    budget.sql(|| copy.pragma_update(None, "page_size", page_size as i64))?;
    {
        let backup = Backup::new(&tx, &mut copy)?;
        let chunk = (CHUNK_BYTES / page_size).clamp(1, 128) as i32;
        loop {
            budget.check()?;
            let step = match backup.step(chunk) {
                Ok(s) => s,
                Err(e) => {
                    budget.check()?;
                    return Err(e.into());
                }
            };
            match step {
                StepResult::Busy | StepResult::Locked => {
                    budget.wait()?;
                    continue;
                }
                StepResult::More | StepResult::Done => {
                    let p = backup.progress();
                    if i64::from(p.pagecount) != pages as i64
                        || p.remaining < 0
                        || p.remaining > p.pagecount
                    {
                        return Err(Error::Integrity);
                    }
                    progress(Progress {
                        copied_pages: (p.pagecount - p.remaining) as u64,
                        total_pages: pages,
                    });
                    budget.check()?;
                    if matches!(step, StepResult::Done) {
                        break;
                    }
                }
                _ => return Err(Error::Integrity),
            }
        }
    }
    tx.rollback()?;
    drop(origin);

    // Standalone result: never publish a database whose committed pages still
    // depend on a staged WAL file. Verify the actual separate destination copy.
    let journal = budget.sql(|| {
        copy.pragma_update_and_check(None, "journal_mode", "DELETE", |r| r.get::<_, String>(0))
    })?;
    if !journal.eq_ignore_ascii_case("delete") {
        return Err(Error::Integrity);
    }
    copy.close().map_err(|(_, e)| Error::from(e))?;
    let verify = open_db(staged.path(), false, &budget)?;
    let verdict = budget.sql(|| {
        verify.query_row("PRAGMA main.integrity_check(1)", [], |r| {
            r.get::<_, String>(0)
        })
    })?;
    if verdict != "ok" {
        return Err(Error::Integrity);
    }
    // No reopen with a different staged connection has modified the byte count.
    verify.close().map_err(|(_, e)| Error::from(e))?;
    if staged.as_file().metadata()?.len() != bytes {
        return Err(Error::Integrity);
    }
    staged.as_file().sync_all()?;
    budget.check()?;
    if selected_parent.canonicalize().ok().as_deref() != Some(parent.as_path())
        || !fs::symlink_metadata(&parent).is_ok_and(|m| m.is_dir())
    {
        return Err(Error::DestinationChanged);
    }
    reject_existing(&output)?;
    staged.persist_noclobber(&output).map_err(|e| {
        if e.error.kind() == io::ErrorKind::AlreadyExists {
            Error::DestinationExists
        } else {
            e.error.into()
        }
    })?;
    #[cfg(unix)]
    fs::File::open(&parent)
        .and_then(|d| d.sync_all())
        .map_err(|_| Error::PublishedNotSynced)?;
    Ok(Report { pages, bytes })
}

fn reject_existing(destination: &Path) -> Result<()> {
    if destination.file_name().is_none() {
        return Err(Error::InvalidDestination);
    }
    for path in std::iter::once(destination.to_owned()).chain(sidecars(destination)) {
        match fs::symlink_metadata(path) {
            Ok(_) => return Err(Error::DestinationExists),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}
fn sidecars(path: &Path) -> impl Iterator<Item = PathBuf> + '_ {
    ["-wal", "-shm", "-journal"].into_iter().map(move |suffix| {
        let mut side = path.as_os_str().to_owned();
        side.push(suffix);
        side.into()
    })
}

fn checked_source(selected: &Path, budget: &Budget) -> Result<PathBuf> {
    let meta = fs::symlink_metadata(selected)?;
    if !meta.is_file() {
        return Err(Error::InvalidSource);
    }
    if meta.len() > budget.max_bytes {
        return Err(Error::TooLarge);
    }
    let path = selected.canonicalize()?;
    let mut opts = cap_std::fs::OpenOptions::new();
    opts.read(true).follow(FollowSymlinks::No);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        opts.custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32);
    }
    let file = cap_std::fs::File::open_ambient_with(&path, &opts, cap_std::ambient_authority())?;
    if !file.metadata()?.is_file() {
        return Err(Error::InvalidSource);
    }
    let mut magic = [0u8; MAGIC.len()];
    if file
        .take(magic.len() as u64)
        .read_exact(&mut magic)
        .is_err()
        || magic != MAGIC
    {
        return Err(Error::InvalidSource);
    }
    for side in sidecars(&path) {
        match fs::symlink_metadata(side) {
            Ok(m) if !m.is_file() => return Err(Error::InvalidSource),
            Ok(m) if m.len() > MAX_AUX_BYTES => return Err(Error::TooLarge),
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    budget.check()?;
    Ok(path)
}
fn open_db(path: &Path, writable: bool, budget: &Budget) -> Result<Connection> {
    let access = if writable {
        OpenFlags::SQLITE_OPEN_READ_WRITE
    } else {
        OpenFlags::SQLITE_OPEN_READ_ONLY
    };
    let mut conn = budget.sql(|| {
        Connection::open_with_flags(
            path,
            access | OpenFlags::SQLITE_OPEN_NO_MUTEX | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
    })?;
    conn.busy_timeout(Duration::ZERO)?;
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)?;
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_TRUSTED_SCHEMA, false)?;
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
    budget.guard(&mut conn)?;
    Ok(conn)
}
