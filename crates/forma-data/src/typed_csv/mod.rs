//! Lossless, reciprocal typed CSV for ordinary SQLite tables. This is data-only
//! transfer, not untyped spreadsheet import, a database backup, or stored SQL.
mod wire;
use crate::policy::Mode;
use crate::{Error, Result, SqliteSession, MAX_COLUMNS};
use rusqlite::{params_from_iter, Connection, OptionalExtension, Transaction, TransactionBehavior};
use std::io::{Read, Write};
use std::time::{Duration, Instant};
use wire::{footer, format_cell, Cell, DigestRows, Input, Output, Record};

pub const MAX_CSV_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_CSV_ROWS: usize = 50_000;
pub const MAX_CSV_DURATION: Duration = Duration::from_secs(30);
const MAX_NAME: usize = 1024;

#[derive(Debug, Clone, Copy)]
pub struct TransferLimits {
    pub max_bytes: usize,
    pub max_rows: usize,
    pub timeout: Duration,
}
impl Default for TransferLimits {
    fn default() -> Self {
        Self {
            max_bytes: MAX_CSV_BYTES,
            max_rows: MAX_CSV_ROWS,
            timeout: MAX_CSV_DURATION,
        }
    }
}
struct Budget {
    max_bytes: usize,
    max_rows: usize,
    deadline: Instant,
}
impl Budget {
    fn new(limits: TransferLimits) -> Result<Self> {
        if limits.max_bytes == 0
            || limits.max_bytes > MAX_CSV_BYTES
            || limits.max_rows > MAX_CSV_ROWS
            || limits.timeout.is_zero()
            || limits.timeout > MAX_CSV_DURATION
        {
            return Err(Error::Invalid("typed CSV limits outside supported bounds"));
        }
        Ok(Self {
            max_bytes: limits.max_bytes,
            max_rows: limits.max_rows,
            deadline: Instant::now() + limits.timeout,
        })
    }
    fn check(&self) -> Result<()> {
        if Instant::now() >= self.deadline {
            return Err(Error::Invalid("typed CSV deadline exceeded"));
        }
        Ok(())
    }
    fn row(&self, already: usize) -> Result<()> {
        self.check()?;
        if already == self.max_rows {
            return Err(Error::Invalid("typed CSV row limit exceeded"));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnInfo {
    pub name: String,
    pub declared_type: String,
    pub not_null: bool,
    /// Zero if not in the primary key; otherwise the one-based position in it.
    pub primary_key_position: u32,
    pub has_default: bool,
}
impl ColumnInfo {
    /// SQLite affinity calculated from the declared storage type and STRICT mode.
    pub fn affinity(&self, strict: bool) -> &'static str {
        let declared = self.declared_type.to_ascii_uppercase();
        if strict && declared == "ANY" {
            "ANY"
        } else if declared.contains("INT") {
            "INTEGER"
        } else if ["CHAR", "CLOB", "TEXT"]
            .iter()
            .any(|x| declared.contains(x))
        {
            "TEXT"
        } else if declared.is_empty() || declared.contains("BLOB") {
            "BLOB"
        } else if ["REAL", "FLOA", "DOUB"]
            .iter()
            .any(|x| declared.contains(x))
        {
            "REAL"
        } else {
            "NUMERIC"
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableInfo {
    pub strict: bool,
    pub has_triggers: bool,
    pub columns: Vec<ColumnInfo>,
}
pub(crate) struct TableSpec {
    pub(crate) info: TableInfo,
    pub(crate) table: String,
    pub(crate) columns: String,
    pub(crate) locator: &'static str,
}

impl SqliteSession {
    /// Gets the actual ordered column shape of an eligible ordinary main table.
    pub fn typed_table_info(&self, table: &str) -> Result<TableInfo> {
        let tx = self.conn.unchecked_transaction()?;
        let info = TableSpec::load(&tx, table)?.info;
        tx.commit()?;
        Ok(info)
    }

    /// Writes a typed data stream from a single SQLite read snapshot. If `write`
    /// fails or a limit is hit, the stream may be incomplete. Discard its bytes
    /// on any error; callers publishing a file should stage it privately.
    pub fn export_typed_csv(
        &mut self,
        table: &str,
        write: impl Write,
        limits: TransferLimits,
    ) -> Result<usize> {
        let budget = Budget::new(limits)?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Deferred)?;
        let spec = TableSpec::load(&tx, table)?;
        let rows = {
            let _scope = self.gate.enter_until(Mode::Read, Some(budget.deadline));
            export(&tx, &spec, write, &budget)?
        };
        budget.check()?;
        tx.commit()?;
        Ok(rows)
    }

    /// Appends rows to an existing matching table in one immediate transaction.
    /// No row can survive a failed record, checksum, value verification or commit.
    pub fn import_typed_csv(
        &mut self,
        table: &str,
        read: impl Read,
        limits: TransferLimits,
    ) -> Result<usize> {
        if !self.writable {
            return Err(Error::Invalid("read-only database session"));
        }
        let budget = Budget::new(limits)?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let spec = TableSpec::load(&tx, table)?;
        if spec.info.has_triggers {
            return Err(Error::Invalid(
                "typed import requires a table without triggers",
            ));
        }
        let imported = {
            let _scope = self.gate.enter_until(Mode::Write, Some(budget.deadline));
            import(&tx, &spec, read, &budget).and_then(|rows| {
                budget.check()?;
                Ok(rows)
            })
        };
        let rows = match imported {
            Ok(rows) => rows,
            Err(cause) => return Err(rollback(tx, cause)),
        };
        tx.commit()?;
        Ok(rows)
    }
}
fn rollback(tx: Transaction<'_>, cause: Error) -> Error {
    if !tx.is_autocommit() {
        if let Err(cleanup) = tx.rollback() {
            return Error::Rollback {
                cause: Box::new(cause),
                cleanup,
            };
        }
    }
    cause
}

impl TableSpec {
    pub(crate) fn load(db: &Connection, name: &str) -> Result<Self> {
        if name.is_empty()
            || name.len() > MAX_NAME
            || name.as_bytes().contains(&0)
            || name
                .get(..7)
                .is_some_and(|s| s.eq_ignore_ascii_case("sqlite_"))
        {
            return Err(Error::Invalid("invalid ordinary table name"));
        }
        let encoding: String = db.pragma_query_value(None, "encoding", |r| r.get(0))?;
        if encoding != "UTF-8" {
            return Err(Error::Invalid(
                "typed transfer requires a UTF-8 SQLite database",
            ));
        }
        // Metadata SQL is host-authored and fixed, while table names here are bound.
        let meta=db.query_row("SELECT ncol, wr, strict FROM pragma_table_list(?1) WHERE schema='main' AND name=?1 COLLATE BINARY AND type='table'",[name],|r|Ok((r.get::<_,u32>(0)?,r.get::<_,bool>(1)?,r.get::<_,bool>(2)?))).optional()?;
        let (width, without_rowid, strict) = meta.ok_or(Error::Invalid(
            "ordinary table not found in main (exact name required)",
        ))?;
        let width = width as usize;
        if !(1..=MAX_COLUMNS).contains(&width) || without_rowid {
            return Err(Error::Invalid(
                "typed transfer requires an ordinary rowid table within column limits",
            ));
        }
        let has_triggers=db.query_row("SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE type='trigger' AND tbl_name=?1 COLLATE NOCASE)",[name],|r|r.get(0))?;
        let mut stmt=db.prepare("SELECT name,type,\"notnull\",pk,hidden,dflt_value IS NOT NULL FROM pragma_table_xinfo(?1,'main') ORDER BY cid")?;
        let mut rows = stmt.query([name])?;
        let mut columns = Vec::with_capacity(width);
        while let Some(row) = rows.next()? {
            if row.get::<_, i64>(4)? != 0 {
                return Err(Error::Invalid(
                    "typed transfer does not include generated or hidden columns",
                ));
            }
            let col = ColumnInfo {
                name: row.get(0)?,
                declared_type: row.get(1)?,
                not_null: row.get(2)?,
                primary_key_position: row.get(3)?,
                has_default: row.get(5)?,
            };
            if col.name.len() > MAX_NAME
                || col.declared_type.len() > MAX_NAME
                || col.name.contains('\0')
                || columns.len() == width
            {
                return Err(Error::Invalid("table shape exceeds metadata limits"));
            }
            columns.push(col);
        }
        if columns.len() != width {
            return Err(Error::Invalid("table shape changed; retry"));
        }
        let locator = ["rowid", "_rowid_", "oid"]
            .into_iter()
            .find(|alias| !columns.iter().any(|c| c.name.eq_ignore_ascii_case(alias)))
            .ok_or(Error::Invalid(
                "rowid is hidden by columns; cannot verify exact stored values",
            ))?;
        let select = columns
            .iter()
            .map(|c| quote(&c.name))
            .collect::<Vec<_>>()
            .join(", ");
        Ok(Self {
            info: TableInfo {
                strict,
                has_triggers,
                columns,
            },
            table: format!("main.{}", quote(name)),
            columns: select,
            locator,
        })
    }
    fn header(&self) -> impl Iterator<Item = Vec<Vec<u8>>> + '_ {
        std::iter::once(vec![
            b"FORMA-SQLITE-CSV".to_vec(),
            b"1".to_vec(),
            self.info.columns.len().to_string().into_bytes(),
            if self.info.strict {
                b"strict".to_vec()
            } else {
                b"ordinary".to_vec()
            },
        ])
        .chain(self.info.columns.iter().map(|c| {
            vec![
                b"C".to_vec(),
                format!("name:{}", c.name).into_bytes(),
                format!("type:{}", c.declared_type).into_bytes(),
                if c.not_null {
                    b"notnull:1".to_vec()
                } else {
                    b"notnull:0".to_vec()
                },
                format!("pk:{}", c.primary_key_position).into_bytes(),
                if c.has_default {
                    b"default:1".to_vec()
                } else {
                    b"default:0".to_vec()
                },
            ]
        }))
    }
}
pub(crate) fn quote(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

fn export(db: &Connection, spec: &TableSpec, write: impl Write, budget: &Budget) -> Result<usize> {
    let mut output = Output::new(write, budget);
    for fields in spec.header() {
        output.put(&fields)?;
    }
    let mut stmt = db.prepare(&format!(
        "SELECT {} FROM {} ORDER BY {}",
        spec.columns,
        spec.table,
        quote(spec.locator)
    ))?;
    let mut rows = stmt.query([])?;
    let mut count = 0;
    while let Some(row) = rows.next()? {
        budget.row(count)?;
        let mut fields = Vec::with_capacity(spec.info.columns.len() + 1);
        fields.push(b"R".to_vec());
        for i in 0..spec.info.columns.len() {
            fields.push(format_cell(row.get_ref(i)?));
        }
        output.put(&fields)?;
        count += 1;
    }
    budget.check()?;
    output.finish(count)?;
    Ok(count)
}

fn import(db: &Connection, spec: &TableSpec, read: impl Read, budget: &Budget) -> Result<usize> {
    let mut input = Input::new(read, budget);
    let mut digest = DigestRows::new();
    for fields in spec.header() {
        let got = input
            .next()?
            .ok_or(Error::Invalid("typed CSV header is missing or incomplete"))?;
        if !got.is(&fields) {
            return Err(Error::Invalid(
                "typed CSV version or column schema does not match the selected table",
            ));
        }
        digest.add(got.fields());
    }
    let params = vec!["?"; spec.info.columns.len()].join(", ");
    let mut insert = db.prepare(&format!(
        "INSERT OR ABORT INTO {} ({}) VALUES ({params}) RETURNING {}",
        spec.table,
        spec.columns,
        quote(spec.locator)
    ))?;
    let mut verify = db.prepare(&format!(
        "SELECT {} FROM {} WHERE {}=?1",
        spec.columns,
        spec.table,
        quote(spec.locator)
    ))?;
    let mut count = 0;
    while let Some(record) = input.next()? {
        let kind = record.fields().next();
        match kind {
            Some(b"R") => {
                budget.row(count)?;
                insert_checked(&mut insert, &mut verify, &record, spec.info.columns.len())?;
                digest.add(record.fields());
                count += 1;
            }
            Some(b"END") => {
                if !record.is(&footer(count, digest.to_hex())) {
                    return Err(Error::Invalid("typed CSV count or checksum mismatch"));
                }
                if input.next()?.is_some() {
                    return Err(Error::Invalid("unexpected records after typed CSV footer"));
                }
                return Ok(count);
            }
            _ => return Err(Error::Invalid("invalid typed CSV record kind")),
        }
    }
    Err(Error::Invalid("typed CSV footer missing; no rows imported"))
}
fn insert_checked(
    insert: &mut rusqlite::Statement<'_>,
    verify: &mut rusqlite::Statement<'_>,
    record: &Record<'_>,
    width: usize,
) -> Result<()> {
    if record.len() != width + 1 {
        return Err(Error::Invalid("typed CSV row column count does not match"));
    }
    let cells = record
        .fields()
        .skip(1)
        .map(Cell::parse)
        .collect::<Result<Vec<_>>>()?;
    let rowid = insert.query_one(params_from_iter(cells.iter()), |r| r.get::<_, i64>(0))?;
    // Read the b-tree row back, not only RETURNING's pre-write values. This
    // detects affinity, canonicalization, and any loss of invalid text bytes.
    let exact = verify.query_one([rowid], |row| {
        for (i, c) in cells.iter().enumerate() {
            if !c.exact(row.get_ref(i)?) {
                return Ok(false);
            }
        }
        Ok(true)
    })?;
    if !exact {
        return Err(Error::Invalid(
            "destination SQLite would change a value or its storage class; all rows rolled back",
        ));
    }
    Ok(())
}
