//! Explicit Linux scratch-copy apply. Not available on a normal `Review`.
//! No writer is opened on the user's existing source. Publication is new-file
//! only after the stage's single SQLite transaction and exact verification.
mod files;

use super::{snapshot, Draft, Preview, Review};
use crate::strict_read_only::{self as strict, Reader, Source};
use crate::table_inspector;
use files::Stage;
use rusqlite::{
    backup::{Backup, StepResult},
    Connection, OpenFlags, Transaction, TransactionBehavior,
};
use std::fmt::{self, Write as _};
use std::path::Path;
use std::time::{Duration, Instant};

pub const MAX_COPY_BYTES: u64 = 16 * 1024 * 1024;
const APPLY_WINDOW: Duration = Duration::from_secs(300);
const COPY_DEADLINE: Duration = Duration::from_secs(5);

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum Error {
    InvalidSource,
    InvalidDestination,
    DestinationExists,
    UnsupportedFilesystem,
    Changed,
    PublishRefused,
    Confirmation,
    Deadline,
    TooLarge,
    RollbackFailed,
    Io,
    Snapshot(strict::Error),
    Policy(&'static str),
    Sqlite(Option<i32>),
}
impl fmt::Display for Error {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSource => {
                out.write_str("scratch edit requires a single-link standalone source file")
            }
            Self::InvalidDestination => out.write_str(
                "choose a new scratch directory inside an existing owner-only directory",
            ),
            Self::DestinationExists => {
                out.write_str("scratch destination already exists; nothing overwritten")
            }
            Self::UnsupportedFilesystem => {
                out.write_str("scratch edit requires a supported local Linux filesystem")
            }
            Self::Changed => {
                out.write_str("scratch file, directory or companions changed; no copy published")
            }
            Self::PublishRefused => {
                out.write_str("atomic no-replace scratch publication was refused")
            }
            Self::Confirmation => {
                out.write_str("scratch edit confirmation did not match; no copy published")
            }
            Self::Deadline => out.write_str("scratch edit deadline expired; no copy published"),
            Self::TooLarge => out.write_str("scratch edit database exceeds 16 MiB"),
            Self::RollbackFailed => {
                out.write_str("SQLite could not confirm scratch rollback; no copy published")
            }
            Self::Io => out.write_str("private scratch I/O failed; no copy published"),
            Self::Snapshot(error) => error.fmt(out),
            Self::Policy(reason) => out.write_str(reason),
            Self::Sqlite(Some(code)) => write!(
                out,
                "SQLite refused scratch edit (code {code}); no copy published"
            ),
            Self::Sqlite(None) => out.write_str("SQLite refused scratch edit; no copy published"),
        }
    }
}
impl std::error::Error for Error {}
impl From<strict::Error> for Error {
    fn from(error: strict::Error) -> Self {
        Self::Snapshot(error)
    }
}
impl From<rusqlite::Error> for Error {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sqlite(error.sqlite_extended_error_code())
    }
}
impl From<crate::Error> for Error {
    fn from(error: crate::Error) -> Self {
        match error {
            crate::Error::Invalid(reason) => Self::Policy(reason),
            crate::Error::Sqlite(error) => error.into(),
            _ => Self::Io,
        }
    }
}

/// Private capability to edit only the fresh copy this process staged. It is
/// intentionally not constructed from a caller-selected existing `Review`, or
/// from any serialized token. Ordinary cell previews cannot become writable.
pub struct ScratchReview {
    review: Review,
    stage: Stage,
    phrase: String,
    expires: Instant,
}
impl fmt::Debug for ScratchReview {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.debug_struct("ScratchCellReview")
            .finish_non_exhaustive()
    }
}
impl ScratchReview {
    /// Duplicate an explicitly selected existing rollback snapshot through
    /// SQLite's read-only backup API. The desired new output directory is not
    /// reserved or populated; initial writes are only to a private staging DB.
    /// Run on a dedicated worker with no other native connections in this
    /// process to the source or staging file.
    pub fn stage(
        source: impl AsRef<Path>,
        new_copy: impl AsRef<Path>,
        draft: Draft,
    ) -> Result<Self, Error> {
        let source = source.as_ref();
        let preflight = Source::check(source)?;
        files::verify_source(preflight.file())?;
        if preflight.len() > MAX_COPY_BYTES {
            return Err(Error::TooLarge);
        }
        let stage = Stage::new(new_copy.as_ref())?;
        duplicate(source, &preflight, &stage)?;
        let review = Review::inspect_on(&stage.path(), draft, true)?;
        let phrase = confirmation_phrase()?;
        Ok(Self {
            review,
            stage,
            phrase,
            expires: Instant::now() + APPLY_WINDOW,
        })
    }

    pub fn preview(&self) -> &Preview {
        self.review.preview()
    }
    /// A one-use, process-local explicit confirmation phrase. The interactive
    /// frontend must present it only after presenting the redacted review.
    pub fn confirmation_phrase(&self) -> &str {
        &self.phrase
    }

    /// Compare and write the private staged copy in one immediate transaction,
    /// then publish its directory via anchored no-replace rename. This is not a crash or
    /// power-loss durability guarantee. Dropping, failing or declining never
    /// publishes a stage; unknown stage contents are left alone.
    pub fn apply(self, confirmation: &str) -> Result<(), Error> {
        if confirmation != self.phrase {
            return Err(Error::Confirmation);
        }
        check_deadline(self.expires)?;
        let deadline = Instant::now() + snapshot::DEADLINE;
        self.stage.verify_clean()?;
        let path = self.stage.path();
        // Fresh native preflight (including absent companions and rollback
        // header) before opening even the staged writer. Hold this descriptor
        // until after SQLite closes and compare identity to the opaque review.
        let current = Source::check(&path)?;
        if !current.same_origin(&self.review.origin) {
            return Err(Error::Changed);
        }
        {
            let conn = open_staged(&path)?;
            current.confirm()?;
            let session = snapshot::configure_scratch(conn, &self.review.draft)?;
            let mode = session
                .conn
                .pragma_query_value(Some("main"), "journal_mode", |row| row.get::<_, String>(0))?;
            if mode != "delete" {
                return Err(Error::Changed);
            }
            let tx = Transaction::new_unchecked(&session.conn, TransactionBehavior::Immediate)?;
            let result = (|| {
                self.stage.verify_clean()?;
                current.confirm()?;
                snapshot::apply_locked(
                    &session,
                    &tx,
                    &self.review.draft,
                    &self.review.before,
                    deadline,
                )?;
                check_deadline(deadline)?;
                // The native rollback journal can exist at this point. It is
                // handled only by SQLite, never by stage cleanup code.
                Ok(())
            })();
            // On COMMIT error, explicitly roll back any still-active transaction.
            let result = result.and_then(|()| tx.execute_batch("COMMIT").map_err(Error::from));
            if let Err(error) = result {
                if !tx.is_autocommit() && tx.rollback().is_err() {
                    return Err(Error::RollbackFailed);
                }
                return Err(error);
            }
            drop(tx);
            session
                .conn
                .close()
                .map_err(|(_, error)| Error::from(error))?;
        }
        check_deadline(deadline)?;
        self.stage.publish(deadline)
    }
}

fn duplicate(source: &Path, preflight: &Source, stage: &Stage) -> Result<(), Error> {
    let deadline = Instant::now() + COPY_DEADLINE;
    let reader = Reader::open_with(source, snapshot::configure)?;
    if !reader.source().same_origin(preflight) || !preflight.still_selected(source) {
        return Err(Error::Changed);
    }
    let mut copy = open_staged(&stage.path())?;
    copy.busy_timeout(Duration::ZERO)?;
    reader.read(|session| {
        table_inspector::with_snapshot(session, deadline, |source| {
            let page_size =
                source.pragma_query_value(Some("main"), "page_size", |row| row.get::<_, i64>(0))?;
            let page_count = source
                .pragma_query_value(Some("main"), "page_count", |row| row.get::<_, i64>(0))?;
            if !(512..=65_536).contains(&page_size)
                || !(page_size as u64).is_power_of_two()
                || page_count <= 0
            {
                return Err(crate::Error::Invalid(
                    "unsupported scratch copy page geometry",
                ));
            }
            if page_count
                .checked_mul(page_size)
                .is_none_or(|bytes| bytes > MAX_COPY_BYTES as i64)
            {
                return Err(crate::Error::Invalid(
                    "scratch edit database exceeds 16 MiB",
                ));
            }
            copy.pragma_update(None, "page_size", page_size)?;
            let backup = Backup::new(source, &mut copy)?;
            loop {
                if Instant::now() >= deadline {
                    return Err(crate::Error::Invalid("scratch copy deadline expired"));
                }
                let step = backup.step(64)?;
                let progress = backup.progress();
                match step {
                    StepResult::More | StepResult::Done
                        if i64::from(progress.pagecount) == page_count
                            && (0..=progress.pagecount).contains(&progress.remaining) =>
                    {
                        if matches!(step, StepResult::Done) {
                            break;
                        }
                    }
                    _ => {
                        return Err(crate::Error::Invalid(
                            "scratch SQLite snapshot changed or copy was busy",
                        ))
                    }
                }
            }
            Ok(())
        })
    })?;
    copy.close().map_err(|(_, error)| Error::from(error))?;
    preflight.confirm()?;
    check_deadline(deadline)?;
    stage.verify_clean()
}
fn open_staged(path: &Path) -> Result<Connection, Error> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_NOFOLLOW
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    if conn.is_readonly("main")? {
        return Err(Error::Changed);
    }
    conn.set_db_config(rusqlite::config::DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)?;
    conn.set_db_config(
        rusqlite::config::DbConfig::SQLITE_DBCONFIG_TRUSTED_SCHEMA,
        false,
    )?;
    conn.set_db_config(
        rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
        true,
    )?;
    Ok(conn)
}
fn check_deadline(deadline: Instant) -> Result<(), Error> {
    if Instant::now() < deadline {
        Ok(())
    } else {
        Err(Error::Deadline)
    }
}
fn confirmation_phrase() -> Result<String, Error> {
    let mut nonce = [0; 16];
    getrandom::fill(&mut nonce).map_err(|_| Error::Io)?;
    let mut phrase = String::from("APPLY-SCRATCH-");
    for byte in nonce {
        write!(&mut phrase, "{byte:02x}").map_err(|_| Error::Io)?;
    }
    Ok(phrase)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Cell;
    use std::fs::{self, Permissions};
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn changed_storage_class_is_detected_after_update_and_rollback_restores_the_stage() {
        let root = tempfile::Builder::new()
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in("/tmp")
            .unwrap();
        let source = root.path().join("source.sqlite");
        Connection::open(&source).unwrap().execute_batch(
            "CREATE TABLE t(id INTEGER PRIMARY KEY, target INTEGER, memo); INSERT INTO t VALUES(1,7,9);",
        ).unwrap();
        let source_before = fs::read(&source).unwrap();
        let output = root.path().join("new-folder");
        let draft = Draft::new(
            "t".into(),
            "target".into(),
            vec![("id".into(), Cell::Integer(1))],
            Cell::Integer(7),
            Cell::Text("42".into()),
        )
        .unwrap();
        let staged = ScratchReview::stage(&source, &output, draft).unwrap();
        let stage_path = staged.stage.path();
        let before = fs::read(&stage_path).unwrap();
        {
            let conn = open_staged(&stage_path).unwrap();
            let session = snapshot::configure_scratch(conn, &staged.review.draft).unwrap();
            let tx =
                Transaction::new_unchecked(&session.conn, TransactionBehavior::Immediate).unwrap();
            let deadline = Instant::now() + snapshot::DEADLINE;
            let error = snapshot::apply_locked(
                &session,
                &tx,
                &staged.review.draft,
                &staged.review.before,
                deadline,
            )
            .unwrap_err();
            assert!(error.to_string().contains("exact typed read-back"));
            // UPDATE actually ran, but SQLite converted TEXT to INTEGER.
            let (kind, draft_value) = tx
                .query_row("SELECT typeof(target),target FROM t", [], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
                })
                .unwrap();
            assert_eq!((kind.as_str(), draft_value), ("integer", 42));
            tx.rollback().unwrap();
        }
        assert_eq!(fs::read(&stage_path).unwrap(), before);
        let confirm = staged.confirmation_phrase().to_owned();
        let error = staged.apply(&confirm).unwrap_err();
        assert!(error.to_string().contains("exact typed read-back"));
        assert!(!output.exists() && !stage_path.exists());
        assert_eq!(fs::read(source).unwrap(), source_before);
    }
}
