//! Opt-in reader for an existing, stable standalone SQLite snapshot. Ordinary
//! SQLite READONLY can create WAL companions. This path refuses WAL and other
//! journal companions before opening a native SQLite connection.
use crate::select_builder::{Draft, Preview};
use crate::{ResultPage, SqliteSession};
use cap_fs_ext::{FollowSymlinks, MetadataExt, OpenOptionsFollowExt};
use rusqlite::{config::DbConfig, Connection, OpenFlags};
use std::fmt;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

const SNAPSHOT_HINT: &str = "Select a consistent, already exported standalone SQLite snapshot in rollback-journal mode. Do not remove the live database’s sidecar files.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    InvalidSource,
    UnsupportedHeader,
    WalMissingCompanions,
    WalWithCompanions,
    JournalCompanions,
    Changed,
    Query(&'static str),
    Sqlite(Option<i32>),
}
impl fmt::Display for Error {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        let reason = match self {
            Self::InvalidSource => "strict read-only requires a readable existing regular SQLite file",
            Self::UnsupportedHeader => "strict read-only could not verify a supported SQLite file header",
            Self::WalMissingCompanions => "strict read-only refused the WAL database before opening SQLite: regular -wal/-shm companions are missing",
            Self::WalWithCompanions => "strict read-only refused the WAL database before opening SQLite: existing companions still require WAL coordination",
            Self::JournalCompanions => "strict read-only refused the database before opening SQLite: journal companions exist or could not be ruled out",
            Self::Changed => "strict read-only detected that the selected file or companion state changed",
            Self::Query(reason) => return out.write_str(reason),
            Self::Sqlite(Some(code)) => return write!(out,"SQLite could not read the selected snapshot (code {code}). {SNAPSHOT_HINT}"),
            Self::Sqlite(None) => "SQLite could not read the selected snapshot",
        };
        write!(out, "{reason}. {SNAPSHOT_HINT}")
    }
}
impl std::error::Error for Error {}

/// Separate API for a user-selected standalone rollback-journal snapshot.
/// No WAL recovery, sidecar management, mode conversion, snapshot generation,
/// URI options, or automatic fallback. Detection of concurrent replacement is
/// best-effort; do not use it to inspect a file a writer may change or replace.
/// Use a dedicated process or ensure no other SQLite handle in this process
/// is using the same snapshot during the ordinary file-header preflight.
pub struct Reader {
    // Close SQLite before releasing the held read-only preflight descriptor.
    session: SqliteSession,
    source: Source,
}
impl Reader {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, Error> {
        Self::open_with(path.as_ref(), |conn| {
            SqliteSession::initialize_connection(conn, false)
        })
    }

    pub(crate) fn open_with(
        path: &Path,
        configure: impl FnOnce(Connection) -> crate::Result<SqliteSession>,
    ) -> Result<Self, Error> {
        let source = Source::check(path)?;
        let conn = Connection::open_with_flags(
            &source.path,
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(as_sqlite)?;
        if !conn.is_readonly("main").map_err(as_sqlite)? {
            return Err(Error::InvalidSource);
        }
        // Defensive only: this is not what prevents sidecar creation. The
        // pre-open policy excludes WAL, before native schema validation.
        conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
            .map_err(as_sqlite)?;
        source.confirm()?;
        let session = configure(conn).map_err(as_query)?;
        source.confirm()?;
        Ok(Self { session, source })
    }

    pub fn schema(&self) -> Result<ResultPage, Error> {
        self.read(SqliteSession::schema)
    }
    pub fn query(&self, sql: &str) -> Result<ResultPage, Error> {
        self.read(|session| session.query(sql))
    }
    pub fn preview_select(&self, draft: &Draft) -> Result<Preview, Error> {
        self.read(|session| session.preview_select(draft))
    }
    pub(crate) fn read<T>(
        &self,
        read: impl FnOnce(&SqliteSession) -> crate::Result<T>,
    ) -> Result<T, Error> {
        self.source.confirm()?;
        let output = read(&self.session);
        self.source.confirm()?;
        output.map_err(as_query)
    }

    pub(crate) fn source(&self) -> &Source {
        &self.source
    }

    pub(crate) fn retain_source(self) -> Source {
        let Self { session, source } = self;
        drop(session);
        source
    }
}

fn as_sqlite(error: rusqlite::Error) -> Error {
    Error::Sqlite(error.sqlite_extended_error_code())
}
fn as_query(error: crate::Error) -> Error {
    match error {
        crate::Error::Sqlite(e) => as_sqlite(e),
        crate::Error::Invalid(reason) => Error::Query(reason),
        _ => Error::Sqlite(None),
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Stamp {
    identity: (u64, u64),
    length: u64,
    modified: SystemTime,
    #[cfg(unix)]
    changed: (i64, i64),
}
impl Stamp {
    fn handle(file: &cap_std::fs::File) -> io::Result<Self> {
        let m = file.metadata()?;
        if !m.is_file() {
            return Err(io::Error::other("not a regular file"));
        }
        Ok(Self {
            identity: (m.dev(), m.ino()),
            length: m.len(),
            modified: m.modified()?.into_std(),
            #[cfg(unix)]
            changed: {
                use cap_std::fs::MetadataExt as UnixMetadata;
                (UnixMetadata::ctime(&m), UnixMetadata::ctime_nsec(&m))
            },
        })
    }
    #[cfg(unix)]
    fn path(path: &Path) -> io::Result<Self> {
        // Stat without opening/closing another database fd: POSIX process
        // locks can be released by closing a descriptor to the same inode.
        use std::os::unix::fs::MetadataExt as UnixMetadata;
        let m = fs::symlink_metadata(path)?;
        if !m.is_file() {
            return Err(io::Error::other("not a regular file"));
        }
        Ok(Self {
            identity: (UnixMetadata::dev(&m), UnixMetadata::ino(&m)),
            length: m.len(),
            modified: m.modified()?,
            changed: (UnixMetadata::ctime(&m), UnixMetadata::ctime_nsec(&m)),
        })
    }
    #[cfg(not(unix))]
    fn path(path: &Path) -> io::Result<Self> {
        // On Windows a handle is needed for the volume/file identity; native
        // byte-range locks are tied to the handle that obtained them.
        Self::handle(&open_probe(path)?)
    }
}

pub(crate) struct Source {
    path: PathBuf,
    file: cap_std::fs::File,
    stamp: Stamp,
}
impl Source {
    pub(crate) fn check(selected: &Path) -> Result<Self, Error> {
        let selected_meta = fs::symlink_metadata(selected).map_err(|_| Error::InvalidSource)?;
        if !selected_meta.is_file() {
            return Err(Error::InvalidSource);
        }
        let path = selected.canonicalize().map_err(|_| Error::InvalidSource)?;
        let mut file = open_probe(&path).map_err(|_| Error::InvalidSource)?;
        let stamp = Stamp::handle(&file).map_err(|_| Error::InvalidSource)?;
        let mut header = [0; 20];
        file.read_exact(&mut header)
            .map_err(|_| Error::UnsupportedHeader)?;
        if &header[..16] != b"SQLite format 3\0" {
            return Err(Error::UnsupportedHeader);
        }
        match (header[18], header[19]) {
            (1, 1) => (),
            (2, 2) => {
                let complete = ["-wal", "-shm"].into_iter().all(|suffix| {
                    fs::symlink_metadata(companion(&path, suffix)).is_ok_and(|m| m.is_file())
                });
                return Err(if complete {
                    Error::WalWithCompanions
                } else {
                    Error::WalMissingCompanions
                });
            }
            _ => return Err(Error::UnsupportedHeader),
        }
        let source = Self { path, file, stamp };
        source.no_companions()?;
        source.confirm()?;
        Ok(source)
    }
    #[cfg(target_os = "linux")]
    pub(crate) fn file(&self) -> &cap_std::fs::File {
        &self.file
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn len(&self) -> u64 {
        self.stamp.length
    }

    pub(crate) fn still_selected(&self, selected: &Path) -> bool {
        // Check the user-selected spelling as well as the resolved path.
        Stamp::path(selected).ok().as_ref() == Some(&self.stamp)
            && selected.canonicalize().ok().as_ref() == Some(&self.path)
    }

    pub(crate) fn same_origin(&self, other: &Self) -> bool {
        self.path == other.path && self.stamp.identity == other.stamp.identity
    }

    fn no_companions(&self) -> Result<(), Error> {
        for suffix in ["-wal", "-shm", "-journal"] {
            match fs::symlink_metadata(companion(&self.path, suffix)) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                _ => return Err(Error::JournalCompanions),
            }
        }
        Ok(())
    }
    pub(crate) fn confirm(&self) -> Result<(), Error> {
        if Stamp::handle(&self.file).ok().as_ref() != Some(&self.stamp)
            || Stamp::path(&self.path).ok().as_ref() != Some(&self.stamp)
            || self.no_companions().is_err()
        {
            return Err(Error::Changed);
        }
        Ok(())
    }
}
fn companion(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}
fn open_probe(path: &Path) -> io::Result<cap_std::fs::File> {
    let mut opts = cap_std::fs::OpenOptions::new();
    opts.read(true).follow(FollowSymlinks::No);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        opts.custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32);
    }
    cap_std::fs::File::open_ambient_with(path, &opts, cap_std::ambient_authority())
}
