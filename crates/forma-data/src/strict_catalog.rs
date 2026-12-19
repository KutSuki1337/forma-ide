//! Bounded metadata-only catalog for explicitly selected standalone SQLite
//! snapshots. The catalog query does not request DDL, defaults or data rows.
use crate::policy::{Gate, Mode};
use crate::strict_read_only::{self as strict, Reader};
use crate::table_inspector::{self as inspector, Budget, CHECKS};
use crate::{read_statement, SqliteSession};
use rusqlite::{ffi, limits::Limit, types::ValueRef, Connection};
use serde_json::json;
use std::fmt;
use std::io::{self, Write};
use std::path::Path;
use std::time::{Duration, Instant};

pub const MAX_OUTPUT_BYTES: usize = 256 * 1_024;
pub const MAX_TABLES: usize = 128;
pub const MAX_CATALOG_ROWS: usize = 1_024;
const MAX_FIELD_BYTES: usize = 1_024;
const DEADLINE: Duration = Duration::from_secs(3);
const BUSY: Duration = Duration::from_millis(250);
const LIMIT: &str = "SQLite strict catalog limit exceeded";
const VIRTUAL: &str = "SQLite strict catalog does not accept virtual or shadow tables";
const BAD_CATALOG: crate::Error =
    crate::Error::Invalid("unexpected SQLite strict catalog metadata");

/// Stable sanitized states for the desktop worker. None contain a filename,
/// SQLite message, SQL text, type contents, or row values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    InvalidSource,
    UnsupportedHeader,
    WalMissingCompanions,
    WalWithCompanions,
    JournalCompanions,
    SourceChanged,
    UnsupportedVirtualDatabase,
    LimitsExceeded,
    Busy,
    SqliteError,
    InvalidArguments,
}
impl Error {
    pub fn code(self) -> &'static str {
        match self {
            Self::InvalidSource => "invalid_source",
            Self::UnsupportedHeader => "unsupported_header",
            Self::WalMissingCompanions => "wal_missing_companions",
            Self::WalWithCompanions => "wal_with_companions",
            Self::JournalCompanions => "journal_companions",
            Self::SourceChanged => "source_changed",
            Self::UnsupportedVirtualDatabase => "unsupported_virtual_database",
            Self::LimitsExceeded => "limits_exceeded",
            Self::Busy => "busy",
            Self::SqliteError => "sqlite_error",
            Self::InvalidArguments => "invalid_arguments",
        }
    }

    pub fn write_json(self, out: impl Write) -> io::Result<()> {
        serde_json::to_writer(
            out,
            &json!({
                "format":"forma-sqlite-catalog-error", "version":1, "code":self.code()
            }),
        )
        .map_err(io::Error::from)
    }
}
impl fmt::Display for Error {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(self.code())
    }
}
impl std::error::Error for Error {}

impl From<strict::Error> for Error {
    fn from(error: strict::Error) -> Self {
        match error {
            strict::Error::InvalidSource => Self::InvalidSource,
            strict::Error::UnsupportedHeader => Self::UnsupportedHeader,
            strict::Error::WalMissingCompanions => Self::WalMissingCompanions,
            strict::Error::WalWithCompanions => Self::WalWithCompanions,
            strict::Error::JournalCompanions => Self::JournalCompanions,
            strict::Error::Changed => Self::SourceChanged,
            strict::Error::Query(VIRTUAL) => Self::UnsupportedVirtualDatabase,
            strict::Error::Query(
                LIMIT
                | "SQLite table inspection byte limit exceeded"
                | "SQLite table inspection row limit exceeded"
                | "SQLite table inspection deadline exceeded",
            ) => Self::LimitsExceeded,
            strict::Error::Sqlite(Some(code)) => match code & 0xff {
                ffi::SQLITE_BUSY | ffi::SQLITE_LOCKED => Self::Busy,
                ffi::SQLITE_INTERRUPT | ffi::SQLITE_NOMEM | ffi::SQLITE_TOOBIG => {
                    Self::LimitsExceeded
                }
                _ => Self::SqliteError,
            },
            _ => Self::SqliteError,
        }
    }
}

/// Complete validated wire document; bounds account for a CLI final newline.
pub struct Catalog(Vec<u8>);
impl Catalog {
    /// A native SQLite read snapshot of the `main` catalog. Reject any
    /// virtual schema before column collection: a shadow table otherwise
    /// looks like a physical table in sqlite_schema. Not for live WAL files.
    pub fn read_snapshot(path: impl AsRef<Path>) -> Result<Self, Error> {
        let deadline = Instant::now() + DEADLINE;
        let reader = Reader::open_with(path.as_ref(), configure)?;
        let catalog =
            reader.read(|session| read_catalog(session, deadline).map_err(map_schema_limit))?;
        Ok(catalog)
    }
    pub fn as_json(&self) -> &[u8] {
        &self.0
    }
    pub fn write_json(&self, mut out: impl Write) -> io::Result<()> {
        out.write_all(self.as_json())
    }
}

pub(crate) fn configure(mut conn: Connection) -> crate::Result<SqliteSession> {
    // Install native caps before any schema read, rather than doing the
    // default session's eager count before this operation's limits apply.
    SqliteSession::configure_connection(&conn)?;
    conn.busy_timeout(BUSY)?;
    conn.set_limit(Limit::SQLITE_LIMIT_SCHEMA, MAX_CATALOG_ROWS as i32)?;
    conn.set_limit(Limit::SQLITE_LIMIT_LENGTH, MAX_OUTPUT_BYTES as i32)?;
    conn.set_limit(Limit::SQLITE_LIMIT_SQL_LENGTH, MAX_OUTPUT_BYTES as i32)?;
    conn.set_limit(Limit::SQLITE_LIMIT_VDBE_OP, 25_000)?;
    let gate = Gate::install(&mut conn)?;
    Ok(SqliteSession {
        conn,
        gate,
        writable: false,
    })
}

// Inspect only sqlite_schema metadata. Refuse an entire virtual/shadow
// database before any table-specific PRAGMA or row statement is prepared.
pub(crate) fn physical_table_names(
    session: &SqliteSession,
    db: &Connection,
    budget: &mut Budget,
    deadline: Instant,
) -> crate::Result<Vec<String>> {
    let _scope = session
        .gate
        .enter_with_checks(Mode::Read, Some(deadline), CHECKS);
    let mut statement = read_statement(db, "SELECT type, name, rootpage FROM main.sqlite_schema")?;
    let mut rows = statement.query([])?;
    let mut names = Vec::new();
    while let Some(row) = rows.next()? {
        budget.row()?;
        match row.get_ref("type")? {
            ValueRef::Text(b"table") => (),
            ValueRef::Text(b"view" | b"index" | b"trigger") => continue,
            _ => return Err(BAD_CATALOG),
        }
        match row.get_ref("rootpage")? {
            ValueRef::Integer(page) if page >= 2 => (),
            ValueRef::Integer(0) | ValueRef::Null => return Err(crate::Error::Invalid(VIRTUAL)),
            _ => return Err(BAD_CATALOG),
        }
        if matches!(row.get_ref("name")?, ValueRef::Text(text) if text.len() > MAX_FIELD_BYTES) {
            return Err(crate::Error::Invalid(LIMIT));
        }
        let name = budget.text(row, "name")?;
        if inspector::system_name(&name) {
            continue;
        }
        if !inspector::valid_table_name(&name) {
            return Err(BAD_CATALOG);
        }
        if names.len() == MAX_TABLES {
            return Err(crate::Error::Invalid(LIMIT));
        }
        names.push(name);
    }
    names.sort_unstable();
    if names.windows(2).any(|p| p[0] == p[1]) {
        return Err(BAD_CATALOG);
    }
    Ok(names)
}

fn read_catalog(session: &SqliteSession, deadline: Instant) -> crate::Result<Catalog> {
    let mut budget = Budget::bounded(MAX_CATALOG_ROWS, MAX_OUTPUT_BYTES, deadline);
    budget.check()?;
    inspector::with_snapshot(session, deadline, |db| {
        let names = physical_table_names(session, db, &mut budget, deadline)?;
        let mut tables = Vec::with_capacity(names.len());
        {
            let _scope = session
                .gate
                .enter_with_checks(Mode::Catalog, Some(deadline), CHECKS);
            for table in names {
                budget.check()?;
                let columns = inspector::physical_column_structure(db, &table, &mut budget)?;
                if columns.iter().any(|c| c.kind == "unsupported_column_kind") {
                    return Err(BAD_CATALOG);
                }
                let columns = columns
                    .into_iter()
                    .map(|column| {
                        json!({
                            "name":column.info.name,
                            "declared_type":column.info.declared_type,
                        })
                    })
                    .collect::<Vec<_>>();
                tables.push(json!({"name":table,"columns":columns}));
            }
        }
        let document = serde_json::to_vec(&json!({
            "format":"forma-sqlite-catalog", "version":1, "schema":"main", "tables":tables,
        }))
        .map_err(|_| BAD_CATALOG)?;
        if document.len() + 1 > MAX_OUTPUT_BYTES {
            return Err(crate::Error::Invalid(LIMIT));
        }
        budget.check()?;
        Ok(Catalog(document))
    })
}

pub(crate) fn map_schema_limit(error: crate::Error) -> crate::Error {
    // Bundled SQLite uses primary SQLITE_ERROR for this specific limit.
    // Classify only the exact engine constant; no SQLite message is emitted.
    match &error {
        crate::Error::Sqlite(
            rusqlite::Error::SqliteFailure(_, Some(message))
            | rusqlite::Error::SqlInputError { msg: message, .. },
        ) if message == "too many schema objects" => crate::Error::Invalid(LIMIT),
        _ => error,
    }
}
