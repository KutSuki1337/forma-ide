//! Explicit, bounded SELECT-only SQLite row browser. No user-authored SQL,
//! filtering expressions, row edits, model access or persisted result history.
mod cursor;

use crate::{
    policy::Mode,
    typed_csv::{ColumnInfo, TableSpec},
    SqliteSession,
};
use rusqlite::{config::DbConfig, limits::Limit, types::ValueRef, TransactionBehavior};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fmt, fs,
    io::{self, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

pub const MAX_PAGE_ROWS: usize = 128;
pub const MAX_CELL_BYTES: usize = 16 * 1024;
pub const MAX_PAGE_BYTES: usize = 2 * 1024 * 1024;
const WINDOW: Duration = Duration::from_secs(5);
const ENVELOPE: usize = 256; // comfortably above the fixed fields and one cursor
const MAX_SCHEMA_BYTES: usize = 512 * 1024;

type Hash = [u8; 32];
pub type Result<T> = std::result::Result<T, Error>;
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    BadLimit,
    BadCursor,
    Changed,
    NotRegular,
    Unsupported,
    TooWide,
    Deadline,
    Sqlite(Option<i32>),
    Io(io::ErrorKind),
}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::BadLimit=>"browse page limit must be between 1 and 128",
            Self::BadCursor=>"invalid browse cursor",
            Self::Changed=>"cursor belongs to a different file/table or the database may have changed; start without --after",
            Self::NotRegular=>"browse requires an explicitly selected regular local database, without symlink sidecars",
            Self::Unsupported=>"table is not an eligible ordinary UTF-8 SQLite rowid table with ordinary columns and a usable row key",
            Self::TooWide=>"schema or row cannot fit within the browse page budget",
            Self::Deadline=>"database browse deadline exceeded",
            Self::Sqlite(Some(code))=>return write!(f,"SQLite could not browse the selected table (code {code}); raw SQL and row data withheld"),
            Self::Sqlite(None)=>"SQLite could not browse the selected table; raw SQL and row data withheld",
            Self::Io(kind)=>return write!(f,"local browse file operation failed: {kind}"),
        })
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
fn map_db(err: crate::Error) -> Error {
    match err {
        crate::Error::Io(e) => e.into(),
        crate::Error::Sqlite(e) => e.into(),
        _ => Error::Unsupported,
    }
}
fn check(at: Instant) -> Result<()> {
    if Instant::now() >= at {
        Err(Error::Deadline)
    } else {
        Ok(())
    }
}

/// Snapshot per page, never a long-lived reader across page requests. The
/// continuation cursor binds to the same database/table and conservative
/// file+schema stamps; it is not a cross-command repeatable read guarantee.
pub struct Viewer {
    session: SqliteSession,
    path: PathBuf,
    file_id: (u64, u64),
}
#[derive(Clone, Copy)]
pub struct Options<'a> {
    pub limit: usize,
    pub after: Option<&'a str>,
}
impl Default for Options<'_> {
    fn default() -> Self {
        Self {
            limit: 40,
            after: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValueKind {
    Text,
    InvalidText,
    Blob,
}
impl ValueKind {
    fn tag(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::InvalidText => "invalid_utf8_text",
            Self::Blob => "blob",
        }
    }
}
/// Exact representations, or an explicit omitted marker. No lossy UTF-8 or
/// conversion of i64 to JSON's implementation-dependent number precision.
#[derive(PartialEq)]
pub enum Cell {
    Null,
    Integer(i64),
    RealBits(u64),
    Text(String),
    InvalidText(Vec<u8>),
    Blob(Vec<u8>),
    Omitted { kind: ValueKind, bytes: usize },
}
impl Cell {
    fn typed(v: ValueRef<'_>) -> Self {
        let omitted = |kind, bytes| Self::Omitted { kind, bytes };
        match v {
            ValueRef::Null => Self::Null,
            ValueRef::Integer(n) => Self::Integer(n),
            ValueRef::Real(n) => Self::RealBits(n.to_bits()),
            ValueRef::Text(b) => {
                let valid = std::str::from_utf8(b);
                if b.len() > MAX_CELL_BYTES {
                    omitted(
                        if valid.is_ok() {
                            ValueKind::Text
                        } else {
                            ValueKind::InvalidText
                        },
                        b.len(),
                    )
                } else {
                    match valid {
                        Ok(s) => Self::Text(s.to_owned()),
                        Err(_) => Self::InvalidText(b.to_owned()),
                    }
                }
            }
            ValueRef::Blob(b) if b.len() > MAX_CELL_BYTES => omitted(ValueKind::Blob, b.len()),
            ValueRef::Blob(b) => Self::Blob(b.to_owned()),
        }
    }
    fn json(&self) -> Value {
        match self {
            Self::Null => json!({"type":"null"}),
            Self::Integer(n) => json!({"type":"integer","decimal":n.to_string()}),
            Self::RealBits(n) => json!({"type":"real","ieee754":format!("{n:016x}")}),
            Self::Text(s) => json!({"type":"text","text":s}),
            Self::InvalidText(b) => json!({"type":"invalid_utf8_text","hex":cursor::hex(b)}),
            Self::Blob(b) => json!({"type":"blob","hex":cursor::hex(b)}),
            Self::Omitted { kind, bytes } => {
                json!({"type":kind.tag(),"bytes":bytes,"omitted":true})
            }
        }
    }
}

pub struct Row {
    pub rowid: i64,
    pub cells: Vec<Cell>,
}
impl Row {
    fn json(&self) -> Value {
        json!({"rowid":self.rowid.to_string(),"cells":self.cells.iter().map(Cell::json).collect::<Vec<_>>()})
    }
}
#[derive(Clone, PartialEq, Eq)]
pub struct Schema {
    pub table: String,
    pub strict: bool,
    pub rowid_alias: &'static str,
    pub has_triggers: bool,
    pub columns: Vec<ColumnInfo>,
}
impl Schema {
    pub fn affinity(&self, c: &ColumnInfo) -> &'static str {
        let t = c.declared_type.to_ascii_uppercase();
        if self.strict && t == "ANY" {
            "ANY"
        } else if t.contains("INT") {
            "INTEGER"
        } else if ["CHAR", "CLOB", "TEXT"].iter().any(|x| t.contains(x)) {
            "TEXT"
        } else if t.is_empty() || t.contains("BLOB") {
            "BLOB"
        } else if ["REAL", "FLOA", "DOUB"].iter().any(|x| t.contains(x)) {
            "REAL"
        } else {
            "NUMERIC"
        }
    }
    fn json(&self) -> Value {
        json!({"table":self.table,"strict":self.strict,"order_by":self.rowid_alias,"has_triggers":self.has_triggers,"columns":self.columns.iter().map(|c|json!({"name":c.name,"declared_type":c.declared_type,"affinity":self.affinity(c),"not_null":c.not_null,"primary_key_position":c.primary_key_position,"has_default":c.has_default})).collect::<Vec<_>>()})
    }
}
pub struct Page {
    pub schema: Schema,
    pub rows: Vec<Row>,
    pub next_cursor: Option<String>,
}
impl Page {
    pub fn write_json(&self, write: impl Write) -> Result<()> {
        let value = json!({"format":"forma.sqlite.browse/1","schema":self.schema.json(),"rows":self.rows.iter().map(Row::json).collect::<Vec<_>>(),"next_cursor":self.next_cursor});
        serde_json::to_writer(write, &value).map_err(|e| {
            if let Some(kind) = e.io_error_kind() {
                Error::Io(kind)
            } else {
                Error::TooWide
            }
        })
    }
}
impl Viewer {
    pub fn open(path: &Path) -> Result<Self> {
        if !fs::symlink_metadata(path)?.is_file() {
            return Err(Error::NotRegular);
        }
        let path = path.canonicalize()?;
        let initial = cursor::stamp(&path)?;
        let session = SqliteSession::open_read_only(&path).map_err(map_db)?;
        session
            .conn
            .set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
        if initial != cursor::stamp(&path)? {
            return Err(Error::Changed);
        }
        // Each declared field uses a value and a small length/type slot. The
        // visible table column limit is unchanged; only the internal SELECT is wider.
        session.conn.set_limit(
            Limit::SQLITE_LIMIT_COLUMN,
            (2 * crate::MAX_COLUMNS + 1) as i32,
        )?;
        Ok(Self {
            session,
            path,
            file_id: initial.file_id,
        })
    }
    pub fn page(&mut self, table: &str, opts: Options<'_>) -> Result<Page> {
        if !(1..=MAX_PAGE_ROWS).contains(&opts.limit) {
            return Err(Error::BadLimit);
        }
        let deadline = Instant::now() + WINDOW;
        let mark = cursor::stamp(&self.path)?;
        if mark.file_id != self.file_id {
            return Err(Error::Changed);
        }
        let tx = self
            .session
            .conn
            .transaction_with_behavior(TransactionBehavior::Deferred)?;
        let spec = TableSpec::load(&tx, table).map_err(map_db)?;
        let cookie: i64 = tx.pragma_query_value(None, "schema_version", |r| r.get(0))?;
        let schema = Schema {
            table: table.to_owned(),
            strict: spec.info.strict,
            rowid_alias: spec.locator,
            has_triggers: spec.info.has_triggers,
            columns: spec.info.columns,
        };
        let schema_wire = serde_json::to_vec(&schema.json()).map_err(|_| Error::TooWide)?;
        if schema_wire.len() > MAX_SCHEMA_BYTES {
            return Err(Error::TooWide);
        }
        let mut stamp = Sha256::new_with_prefix(b"Forma SQLite table browse scope v1\0");
        stamp.update(mark.combined);
        stamp.update(cookie.to_le_bytes());
        stamp.update(&schema_wire);
        let scope = stamp.finalize().into();
        let after = opts.after.map(|v| cursor::decode(v, scope)).transpose()?;
        let (rows, next_cursor) = {
            let _guard = self.session.gate.enter_until(Mode::Read, Some(deadline));
            let rowid = format!("\"{}\"", spec.locator); // fixed verified SQLite pseudocolumn alias
            let (where_sql, lim) = if after.is_some() {
                (format!("WHERE {rowid}>?1"), "?2")
            } else {
                (String::new(), "?1")
            };
            let sql = format!(
                "SELECT {rowid}, {} FROM {} {where_sql} ORDER BY {rowid} LIMIT {lim}",
                projection(&schema),
                spec.table
            );
            if sql.len() > crate::MAX_SQL_BYTES {
                return Err(Error::TooWide);
            }
            let mut query = tx.prepare(&sql)?;
            let one_extra = opts.limit as i64 + 1;
            let mut cursor = match after {
                Some(key) => query.query([key, one_extra])?,
                None => query.query([one_extra])?,
            };
            let mut rows: Vec<Row> = Vec::new();
            let mut more = false;
            let mut remaining = MAX_PAGE_BYTES - schema_wire.len() - ENVELOPE;
            loop {
                check(deadline)?;
                let Some(row) = cursor.next()? else {
                    break;
                };
                if rows.len() == opts.limit {
                    more = true;
                    break;
                }
                let result = Row {
                    rowid: row.get(0)?,
                    cells: (0..schema.columns.len())
                        .map(|i| {
                            let omitted: i64 = row.get(2 * i + 1)?;
                            if omitted == 0 {
                                return row.get_ref(2 * i + 2).map(Cell::typed);
                            }
                            let kind = if omitted < 0 {
                                ValueKind::Blob
                            } else {
                                ValueKind::Text
                            };
                            Ok(Cell::Omitted {
                                kind,
                                bytes: omitted.unsigned_abs() as usize,
                            })
                        })
                        .collect::<rusqlite::Result<_>>()?,
                };
                // Bound the actual compact wire form, not just SQLite payloads.
                let bytes = serde_json::to_vec(&result.json())
                    .map_err(|_| Error::TooWide)?
                    .len()
                    + 1;
                if bytes > remaining {
                    if rows.is_empty() {
                        return Err(Error::TooWide);
                    }
                    more = true;
                    break;
                }
                remaining -= bytes;
                rows.push(result);
            }
            let next = if more {
                rows.last().map(|r| cursor::encode(scope, r.rowid))
            } else {
                None
            };
            (rows, next)
        };
        tx.commit()?;
        check(deadline)?;
        if mark != cursor::stamp(&self.path)? {
            return Err(Error::Changed);
        }
        Ok(Page {
            schema,
            rows,
            next_cursor,
        })
    }
}

// SQLite computes octet_length directly from column metadata for TEXT/BLOB.
// CASE does not load an oversized payload to see whether it fits. A positive
// marker stores the TEXT byte count (UTF-8 validity unknown when omitted), a
// negative marker stores a BLOB byte count, and zero means use the exact value.
fn projection(schema: &Schema) -> String {
    schema.columns.iter().map(|column|{
        let q=format!("\"{}\"",column.name.replace('"',"\"\""));
        let length=format!("octet_length({q})");
        format!("CASE WHEN {length}>{MAX_CELL_BYTES} THEN CASE WHEN typeof({q})='blob' THEN -{length} ELSE {length} END ELSE 0 END, CASE WHEN {length}>{MAX_CELL_BYTES} THEN NULL ELSE {q} END")
    }).collect::<Vec<_>>().join(", ")
}
