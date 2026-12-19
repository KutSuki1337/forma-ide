//! A local-only SQLite session. Own a session on a worker, not the UI thread.
//! No project scripts, extension loading, network transports or model execution.
#![forbid(unsafe_code)]

pub mod cell_edit;
pub mod database_backup;
pub mod er_graph;
mod fixture_input;
mod fixture_json;
pub mod local_http;
pub mod ollama_ask;
pub mod openapi_fixture;
mod policy;
pub mod postman_fixture;
pub mod provider_fixture;
pub mod query_plan;
pub mod reviewed_edit;
pub mod schema_compare;
pub mod schema_migration;
pub mod select_builder;
pub mod sql_completion;
pub mod sse_fixture;
pub mod strict_catalog;
pub mod strict_read_only;
pub mod strict_table_relationships;
pub mod strict_table_sample;
pub mod table_inspector;
pub mod table_viewer;
pub mod typed_csv;
pub mod typed_json;

use policy::{Gate, Mode};
use rusqlite::config::DbConfig;
use rusqlite::fallible_iterator::FallibleIterator;
use rusqlite::limits::Limit;
use rusqlite::types::ValueRef;
use rusqlite::{Batch, Connection, OpenFlags, TransactionBehavior};
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

pub const MAX_SQL_BYTES: usize = 1 << 20;
pub const MAX_RESULT_ROWS: usize = 256;
pub const MAX_RESULT_BYTES: usize = 2 << 20;
const MAX_COLUMNS: usize = 256;
const DEFAULT_BUSY_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    Sqlite(rusqlite::Error),
    Invalid(&'static str),
    Rollback {
        cause: Box<Error>,
        cleanup: rusqlite::Error,
    },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => e.fmt(f),
            // Some SQLite errors contain a copy of the input SQL. Diagnostics are
            // local; the CLI sanitizes control characters and never logs queries.
            Self::Sqlite(e) => e.fmt(f),
            Self::Invalid(reason) => f.write_str(reason),
            Self::Rollback { cause, cleanup } => write!(f, "{cause}; rollback failed: {cleanup}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            Self::Sqlite(e) => Some(e),
            Self::Rollback { cause, .. } => Some(cause.as_ref()),
            Self::Invalid(_) => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}
impl From<rusqlite::Error> for Error {
    fn from(e: rusqlite::Error) -> Self {
        Self::Sqlite(e)
    }
}
pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Clone, PartialEq)]
pub enum Cell {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
    /// SQLite permits invalid UTF-8 in a TEXT value. Preserve its bytes and storage class.
    InvalidText(Vec<u8>),
    Blob(Vec<u8>),
}
impl Cell {
    fn from_ref(value: ValueRef<'_>) -> Self {
        match value {
            ValueRef::Null => Self::Null,
            ValueRef::Integer(n) => Self::Integer(n),
            ValueRef::Real(n) => Self::Real(n),
            ValueRef::Text(s) => match std::str::from_utf8(s) {
                Ok(text) => Self::Text(text.to_owned()),
                Err(_) => Self::InvalidText(s.to_owned()),
            },
            ValueRef::Blob(b) => Self::Blob(b.to_owned()),
        }
    }
}

#[derive(Debug, PartialEq)]
pub struct ResultPage {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Cell>>,
    /// True only if another actual row exists and was not copied into this page.
    pub truncated: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransactionEnd {
    Commit,
    Rollback,
}

#[derive(Debug, PartialEq, Eq)]
pub struct TransactionReport {
    pub end: TransactionEnd,
    pub statements: usize,
    /// SQLite's total_changes delta, including trigger writes. For rollback these
    /// are tentative writes, not persisted rows. DDL can have zero row changes.
    pub changed_rows: u64,
}

pub struct SqliteSession {
    conn: Connection,
    gate: Arc<Gate>,
    writable: bool,
}

impl SqliteSession {
    /// Opens an existing regular file, not a URI. SQLite can still create WAL
    /// coordination files. For an explicit standalone-snapshot policy, use
    /// [`strict_read_only::Reader`].
    pub fn open_read_only(path: impl AsRef<Path>) -> Result<Self> {
        Self::open(path.as_ref(), false)
    }

    /// Enables explicit transactions. Never creates a missing database.
    pub fn open_existing(path: impl AsRef<Path>) -> Result<Self> {
        Self::open(path.as_ref(), true)
    }

    /// Refuses to truncate or replace any existing file. Initializes an actual SQLite header.
    pub fn create_new(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let reserved = options.open(path)?;
        let session = Self::open(path, true)?;
        session.conn.pragma_update(None, "user_version", 0)?;
        drop(reserved);
        Ok(session)
    }

    fn open(path: &Path, writable: bool) -> Result<Self> {
        let path = fs::canonicalize(path)?;
        if !fs::metadata(&path)?.is_file() {
            return Err(Error::Invalid("expected a regular database file"));
        }
        let mode = if writable {
            OpenFlags::SQLITE_OPEN_READ_WRITE
        } else {
            OpenFlags::SQLITE_OPEN_READ_ONLY
        };
        let conn = Connection::open_with_flags(
            path,
            mode | OpenFlags::SQLITE_OPEN_NO_MUTEX | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        Self::initialize_connection(conn, writable)
    }

    fn configure_connection(conn: &Connection) -> Result<()> {
        conn.busy_timeout(DEFAULT_BUSY_TIMEOUT)?;
        conn.set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)?;
        conn.set_db_config(DbConfig::SQLITE_DBCONFIG_TRUSTED_SCHEMA, false)?;
        conn.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_FKEY, true)?;
        conn.set_limit(Limit::SQLITE_LIMIT_ATTACHED, 0)?;
        conn.set_limit(Limit::SQLITE_LIMIT_LENGTH, MAX_RESULT_BYTES as i32)?;
        conn.set_limit(Limit::SQLITE_LIMIT_SQL_LENGTH, MAX_SQL_BYTES as i32)?;
        conn.set_limit(Limit::SQLITE_LIMIT_COLUMN, MAX_COLUMNS as i32)?;
        Ok(())
    }

    fn initialize_connection(mut conn: Connection, writable: bool) -> Result<Self> {
        Self::configure_connection(&conn)?;
        // Force header/schema validation on open rather than reporting success first.
        conn.query_row("SELECT count(*) FROM sqlite_schema", [], |row| {
            row.get::<_, i64>(0)
        })?;
        let gate = Gate::install(&mut conn)?;
        Ok(Self {
            conn,
            gate,
            writable,
        })
    }

    /// Worker cancellation: interrupt an active SQLite statement from another thread.
    pub fn interrupt_handle(&self) -> rusqlite::InterruptHandle {
        self.conn.get_interrupt_handle()
    }

    /// First bounded page of real schema objects, including their original SQL.
    pub fn schema(&self) -> Result<ResultPage> {
        self.query("SELECT type, name, tbl_name, sql FROM main.sqlite_schema WHERE substr(name, 1, 7) <> 'sqlite_' ORDER BY type, name")
    }

    /// Exactly one read-only, parameter-free statement. Never execute a hidden tail.
    pub fn query(&self, sql: &str) -> Result<ResultPage> {
        validate_sql(sql)?;
        let _scope = self.gate.enter(Mode::Read);
        let mut stmt = read_statement(&self.conn, sql)?;
        let columns: Vec<_> = stmt.column_names().map(str::to_owned).collect();
        let mut page = ResultPage {
            columns,
            rows: Vec::new(),
            truncated: false,
        };
        let mut remaining = MAX_RESULT_BYTES;
        let mut cursor = stmt.query([])?;
        while let Some(row) = cursor.next()? {
            if page.rows.len() == MAX_RESULT_ROWS {
                page.truncated = true;
                break;
            }
            // Charge in-memory values as well as payload before cloning cells. A row is
            // either complete or absent; missing values are never presented as NULL.
            let mut size = page.columns.len() * std::mem::size_of::<Cell>();
            for i in 0..page.columns.len() {
                if let ValueRef::Text(b) | ValueRef::Blob(b) = row.get_ref(i)? {
                    size = size.saturating_add(b.len());
                }
            }
            if size > remaining {
                if page.rows.is_empty() {
                    return Err(Error::Invalid(
                        "first row exceeds preview budget; select fewer columns or smaller values",
                    ));
                }
                page.truncated = true;
                break;
            }
            remaining -= size;
            let values = (0..page.columns.len())
                .map(|i| row.get_ref(i).map(Cell::from_ref))
                .collect::<rusqlite::Result<Vec<_>>>()?;
            page.rows.push(values);
        }
        Ok(page)
    }

    /// Execute DDL/DML in a single immediate transaction. The caller, not the script,
    /// controls commit. SQL errors and cancellation roll back prior successful statements.
    /// Result-returning statements are rejected; use `query` to read rows.
    pub fn transaction(&mut self, sql: &str, end: TransactionEnd) -> Result<TransactionReport> {
        if !self.writable {
            return Err(Error::Invalid("read-only database session"));
        }
        validate_sql(sql)?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let before = tx.total_changes();
        let result = {
            let _scope = self.gate.enter(Mode::Write);
            execute_script(&tx, sql)
        };
        let statements = match result {
            Ok(n) => n,
            Err(cause) => {
                // SQLite can already have rolled back on interruption or ON CONFLICT ROLLBACK.
                if !tx.is_autocommit() {
                    if let Err(cleanup) = tx.rollback() {
                        return Err(Error::Rollback {
                            cause: Box::new(cause),
                            cleanup,
                        });
                    }
                }
                return Err(cause);
            }
        };
        let changed_rows = tx.total_changes() - before;
        match end {
            TransactionEnd::Commit => tx.commit()?,
            TransactionEnd::Rollback => tx.rollback()?,
        }
        Ok(TransactionReport {
            end,
            statements,
            changed_rows,
        })
    }
}

fn validate_sql(sql: &str) -> Result<()> {
    if sql.len() > MAX_SQL_BYTES {
        return Err(Error::Invalid("SQL exceeds 1 MiB"));
    }
    if sql.as_bytes().contains(&0) {
        return Err(Error::Invalid("NUL in SQL text"));
    }
    Ok(())
}

// Only prepare under the caller's read authorizer scope. SQLite, not text
// splitting, determines whether there is exactly one executable statement.
fn read_statement<'db>(conn: &'db Connection, sql: &str) -> Result<rusqlite::Statement<'db>> {
    let mut batch = Batch::new(conn, sql);
    let stmt = batch
        .next()?
        .ok_or(Error::Invalid("expected a SQL statement"))?;
    if batch.next()?.is_some() {
        return Err(Error::Invalid("query accepts exactly one statement"));
    }
    if !stmt.readonly() || stmt.column_count() == 0 {
        return Err(Error::Invalid("query requires a read-only result set"));
    }
    Ok(stmt)
}

fn execute_script(conn: &Connection, sql: &str) -> Result<usize> {
    let mut batch = Batch::new(conn, sql);
    let mut statements = 0;
    while let Some(mut stmt) = batch.next()? {
        if stmt.column_count() != 0 {
            return Err(Error::Invalid(
                "result-returning statements are not accepted in transactions",
            ));
        }
        stmt.execute([])?;
        statements += 1;
    }
    if statements == 0 {
        return Err(Error::Invalid("expected at least one SQL statement"));
    }
    Ok(statements)
}
