//! Lossless, reciprocal JSON for eligible ordinary SQLite tables. This is data-only
//! transfer. It never imports SQL, creates a database, or rewrites existing rows.
mod wire;

use crate::policy::Mode;
use crate::typed_csv::TableSpec;
use crate::{Error, Result, SqliteSession, DEFAULT_BUSY_TIMEOUT, MAX_RESULT_BYTES};
use rusqlite::{params_from_iter, Connection, TransactionBehavior};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::time::{Duration, Instant};
use wire::{finish_record, value_record, Cell, Digest, Input, Output};

/// Reuse the versioned SQLite value tags for non-file consumers.
pub(crate) fn parse_query_value(value: &serde_json::Value) -> Result<crate::Cell> {
    Ok(match Cell::parse(value)? {
        Cell::Null => crate::Cell::Null,
        Cell::Integer(value) => crate::Cell::Integer(value),
        Cell::Real(value) => crate::Cell::Real(value),
        Cell::Text(value) => match std::str::from_utf8(&value) {
            Ok(text) => crate::Cell::Text(text.to_owned()),
            Err(_) => crate::Cell::InvalidText(value.into_owned()),
        },
        Cell::Blob(value) => crate::Cell::Blob(value),
    })
}

pub const MAX_JSON_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_JSON_ROWS: usize = 50_000;
pub const MAX_JSON_DURATION: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub max_bytes: usize,
    pub max_rows: usize,
    pub timeout: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_bytes: MAX_JSON_BYTES,
            max_rows: MAX_JSON_ROWS,
            timeout: MAX_JSON_DURATION,
        }
    }
}

struct Budget {
    max_bytes: usize,
    max_rows: usize,
    deadline: Instant,
}

impl Budget {
    fn new(limits: Limits) -> Result<Self> {
        if limits.max_bytes == 0
            || limits.max_bytes > MAX_JSON_BYTES
            || limits.max_rows > MAX_JSON_ROWS
            || limits.timeout.is_zero()
            || limits.timeout > MAX_JSON_DURATION
        {
            return Err(Error::Invalid("typed JSON limits outside supported bounds"));
        }
        Ok(Self {
            max_bytes: limits.max_bytes,
            max_rows: limits.max_rows,
            deadline: Instant::now() + limits.timeout,
        })
    }

    fn check(&self) -> Result<()> {
        if Instant::now() >= self.deadline {
            return Err(Error::Invalid("typed JSON deadline exceeded"));
        }
        Ok(())
    }

    fn row(&self, count: usize) -> Result<()> {
        self.check()?;
        if count >= self.max_rows {
            return Err(Error::Invalid("typed JSON row limit exceeded"));
        }
        Ok(())
    }
}

struct ScopedBusy<'a>(&'a mut SqliteSession);
impl Drop for ScopedBusy<'_> {
    fn drop(&mut self) {
        // Restore the ordinary session behavior for subsequent calls. Never turn
        // an already committed import into a reported failure during cleanup.
        let _ = self.0.conn.busy_timeout(DEFAULT_BUSY_TIMEOUT);
    }
}

impl SqliteSession {
    /// Writes one versioned JSON document from a single read snapshot. If any
    /// error occurs, `write` may contain an incomplete document. Only publish
    /// after success, using a private staging file for durable destinations.
    /// The deadline is cooperative around blocking input/output operations.
    pub fn export_typed_json(
        &mut self,
        table: &str,
        write: impl Write,
        limits: Limits,
    ) -> Result<usize> {
        self.with_json_budget(limits, |session, budget| {
            let tx = session
                .conn
                .transaction_with_behavior(TransactionBehavior::Deferred)?;
            let spec = TableSpec::load(&tx, table)?;
            let count = {
                let _scope = session.gate.enter_until(Mode::Read, Some(budget.deadline));
                export(&tx, &spec, write, budget)?
            };
            budget.check()?;
            tx.commit()?;
            Ok(count)
        })
    }

    /// Append to a selected table in one immediate transaction. The document's
    /// column shape, data types, count, checksum and end of input must all match.
    /// Destination constraints still apply. The verified row must already be
    /// stored with precisely the given SQLite type and value before committing.
    /// The deadline is cooperative around blocking input/output operations.
    pub fn import_typed_json(
        &mut self,
        table: &str,
        read: impl Read,
        limits: Limits,
    ) -> Result<usize> {
        if !self.writable {
            return Err(Error::Invalid("read-only database session"));
        }
        self.with_json_budget(limits, |session, budget| {
            let tx = session
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            let imported = (|| {
                let spec = TableSpec::load(&tx, table)?;
                if spec.info.has_triggers {
                    return Err(Error::Invalid(
                        "typed JSON import requires a table without triggers",
                    ));
                }
                let count = {
                    let _scope = session.gate.enter_until(Mode::Write, Some(budget.deadline));
                    import(&tx, &spec, read, budget)?
                };
                budget.check()?;
                // Leave SQLite's authorizer mode before the host-controlled
                // transaction boundary. Explicitly handle failed COMMIT too.
                tx.execute_batch("COMMIT").map_err(safe_write_error)?;
                Ok(count)
            })();
            match imported {
                Ok(count) => Ok(count),
                Err(cause) => match tx.finish() {
                    Ok(()) => Err(cause),
                    Err(cleanup) => Err(Error::Rollback {
                        cause: Box::new(cause),
                        cleanup,
                    }),
                },
            }
        })
    }

    fn with_json_budget<T>(
        &mut self,
        limits: Limits,
        run: impl FnOnce(&mut Self, &Budget) -> Result<T>,
    ) -> Result<T> {
        let budget = Budget::new(limits)?;
        let deadline = budget.deadline;
        // SQLite's normal busy_timeout has no knowledge of the operation's
        // remaining time. Do not retry a lock after this deadline.
        const STEP: Duration = Duration::from_millis(10);
        self.conn.busy_handler(Some(move |prior: i32| {
            let now = Instant::now();
            let wait = deadline.saturating_duration_since(now).min(STEP);
            if wait.is_zero()
                || u32::try_from(prior).is_ok_and(|prior| STEP * prior >= DEFAULT_BUSY_TIMEOUT)
            {
                return false;
            }
            std::thread::sleep(wait);
            Instant::now() < deadline
        }))?;
        let session = ScopedBusy(self);
        run(session.0, &budget)
    }
}

fn header(spec: &TableSpec) -> impl Iterator<Item = Value> + '_ {
    std::iter::once(json!([
        "FORMA-SQLITE-JSON",
        1,
        spec.info.columns.len(),
        spec.info.strict
    ]))
    .chain(spec.info.columns.iter().map(|column| {
        json!([
            "column",
            column.name,
            column.declared_type,
            column.not_null,
            column.primary_key_position,
            column.has_default
        ])
    }))
}

fn export(db: &Connection, spec: &TableSpec, write: impl Write, budget: &Budget) -> Result<usize> {
    let mut output = Output::new(write, budget)?;
    for record in header(spec) {
        output.put(&record)?;
    }
    // TableSpec validated the escaped identifiers and the rowid alias is a
    // fixed internal literal. Private physical rowids are not transferred.
    let mut stmt = db.prepare(&format!(
        "SELECT {} FROM {} ORDER BY \"{}\"",
        spec.columns, spec.table, spec.locator
    ))?;
    let mut rows = stmt.query([])?;
    let mut count = 0;
    while let Some(row) = rows.next()? {
        budget.row(count)?;
        let mut record = Vec::with_capacity(spec.info.columns.len() + 1);
        record.push(Value::from("row"));
        for i in 0..spec.info.columns.len() {
            record.push(value_record(row.get_ref(i)?));
        }
        output.put(&Value::Array(record))?;
        count += 1;
    }
    output.finish(count)?;
    Ok(count)
}

fn import(db: &Connection, spec: &TableSpec, read: impl Read, budget: &Budget) -> Result<usize> {
    let mut input = Input::new(read, budget)?;
    let mut digest = Digest::new();
    for expected in header(spec) {
        let actual = input.next()?.ok_or(Error::Invalid(
            "typed JSON document header is missing or incomplete",
        ))?;
        if actual != expected {
            return Err(Error::Invalid(
                "typed JSON version or column schema does not match the selected table",
            ));
        }
        digest.add(&actual)?;
    }
    let placeholders = vec!["?"; spec.info.columns.len()].join(", ");
    let mut insert = db
        .prepare(&format!(
            "INSERT OR ABORT INTO {} ({}) VALUES ({placeholders}) RETURNING \"{}\"",
            spec.table, spec.columns, spec.locator
        ))
        .map_err(safe_write_error)?;
    let mut verify = db
        .prepare(&format!(
            "SELECT {} FROM {} WHERE \"{}\"=?1",
            spec.columns, spec.table, spec.locator
        ))
        .map_err(safe_write_error)?;
    let mut count = 0;
    while let Some(record) = input.next()? {
        let row = record
            .as_array()
            .ok_or(Error::Invalid("expected a typed JSON record array"))?;
        match row.first().and_then(Value::as_str) {
            Some("row") => {
                budget.row(count)?;
                insert_checked(&mut insert, &mut verify, row, spec.info.columns.len())?;
                digest.add(&record)?;
                count += 1;
            }
            Some("end") => {
                if record != finish_record(count, digest.seal()) {
                    return Err(Error::Invalid("typed JSON count or checksum mismatch"));
                }
                if input.next()?.is_some() {
                    return Err(Error::Invalid("unexpected records after typed JSON footer"));
                }
                return Ok(count);
            }
            _ => return Err(Error::Invalid("invalid typed JSON record kind")),
        }
    }
    Err(Error::Invalid(
        "typed JSON footer missing; no rows imported",
    ))
}

fn insert_checked(
    insert: &mut rusqlite::Statement<'_>,
    verify: &mut rusqlite::Statement<'_>,
    record: &[Value],
    width: usize,
) -> Result<()> {
    if record.len() != width + 1 {
        return Err(Error::Invalid("typed JSON row column count does not match"));
    }
    let mut cells = Vec::with_capacity(width);
    let mut bytes = 0;
    for item in &record[1..] {
        let cell = Cell::parse(item)?;
        bytes += cell.byte_len();
        if bytes > MAX_RESULT_BYTES {
            return Err(Error::Invalid("typed JSON row exceeds SQLite value limit"));
        }
        cells.push(cell);
    }
    let rowid = insert
        .query_one(params_from_iter(cells.iter()), |r| r.get::<_, i64>(0))
        .map_err(safe_write_error)?;
    // RETURNING alone reports pre-storage values and is not sufficient to catch
    // affinity/encoding conversions. Check the actual B-tree row instead.
    let exact = verify
        .query_one([rowid], |r| {
            for (i, c) in cells.iter().enumerate() {
                if !c.exact(r.get_ref(i)?) {
                    return Ok(false);
                }
            }
            Ok(true)
        })
        .map_err(safe_write_error)?;
    if !exact {
        return Err(Error::Invalid(
            "destination SQLite would change a value or its storage class; all rows rolled back",
        ));
    }
    Ok(())
}

fn safe_write_error(error: rusqlite::Error) -> Error {
    // SQLite's generated diagnostic can include a constraint expression with
    // literals. Keep only the SQLite result code for this data-only entry point.
    match error {
        rusqlite::Error::SqliteFailure(code, _) => {
            Error::Sqlite(rusqlite::Error::SqliteFailure(code, None))
        }
        _ => Error::Invalid("typed JSON destination write or verification failed"),
    }
}
