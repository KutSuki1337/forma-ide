//! Private byte-exact evidence from one SQLite read snapshot. The contents
//! must never be serialized or exposed through diagnostics.
use super::{Draft, Exact, MAX_KEY_PARTS};
use crate::policy::{Gate, Mode};
use crate::table_inspector::{
    self as inspector, Budget, CatalogColumn, Index, IndexOrigin, IndexTarget,
};
use crate::typed_csv::quote;
use crate::{read_statement, Error, Result, SqliteSession};
use rusqlite::{config::DbConfig, limits::Limit, params_from_iter, Connection, PrepFlags, Row};
use std::time::{Duration, Instant};

pub(super) const DEADLINE: Duration = Duration::from_secs(3);
const BUSY: Duration = Duration::from_millis(250);
const MAX_SCHEMA_ROWS: usize = 1_024;
const MAX_SCHEMA_BYTES: usize = 256 * 1_024;
const MAX_ROW_BYTES: usize = 64 * 1_024;
const MAX_SQL_BYTES: usize = 64 * 1_024;
const COMPILED_OPS: i32 = 25_000;
const CHECKS: u32 = 250;
const BAD_CATALOG: Error = Error::Invalid("unsupported SQLite cell-edit catalog");
const SCHEMA_CHANGED: Error = Error::Invalid("SQLite cell-edit schema changed since preview");
const ROW_CHANGED: Error = Error::Invalid("SQLite cell-edit row changed since preview");
const KEY_UNSUPPORTED: Error =
    Error::Invalid("SQLite cell-edit key must be the full declared primary key in order");
const KEY_NOT_FOUND: Error = Error::Invalid("no row matches the exact typed SQLite primary key");
const SCHEMA_BYTES: Error = Error::Invalid("SQLite cell-edit schema byte limit exceeded");
const ROW_BYTES: Error = Error::Invalid("SQLite cell-edit row byte limit exceeded");

// A fresh strict native READONLY connection. Install caps and the gate before
// opening a SQLite read snapshot or forcing schema initialization.
pub(super) fn configure(mut conn: Connection) -> Result<SqliteSession> {
    configure_limits(&conn, MAX_KEY_PARTS)?;
    let gate = Gate::install(&mut conn)?;
    Ok(SqliteSession {
        conn,
        gate,
        writable: false,
    })
}

#[cfg(target_os = "linux")]
pub(super) fn configure_scratch(mut conn: Connection, draft: &Draft) -> Result<SqliteSession> {
    configure_limits(&conn, MAX_KEY_PARTS + 1)?;
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
    let gate = Gate::install_for_scratch_cell(&mut conn, &draft.table, &draft.column)?;
    // Even on this native handle the generic user-script transaction API is
    // disallowed. Only the private single-cell statement is allowed to write.
    Ok(SqliteSession {
        conn,
        gate,
        writable: false,
    })
}

fn configure_limits(conn: &Connection, slots: usize) -> Result<()> {
    SqliteSession::configure_connection(conn)?;
    conn.busy_timeout(BUSY)?;
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_DQS_DML, false)?;
    conn.set_limit(Limit::SQLITE_LIMIT_SCHEMA, MAX_SCHEMA_ROWS as i32)?;
    conn.set_limit(Limit::SQLITE_LIMIT_LENGTH, MAX_SCHEMA_BYTES as i32)?;
    conn.set_limit(Limit::SQLITE_LIMIT_SQL_LENGTH, MAX_SQL_BYTES as i32)?;
    conn.set_limit(Limit::SQLITE_LIMIT_VDBE_OP, COMPILED_OPS)?;
    conn.set_limit(Limit::SQLITE_LIMIT_VARIABLE_NUMBER, slots as i32)?;
    Ok(())
}

/// The exact SQLite catalog and one row in declared column order. No digests
/// with dictionary-guessable row data and no approximate cell equality.
pub(super) struct ExactState {
    schema: Schema,
    row: Vec<Exact>,
}
#[derive(PartialEq, Eq)]
struct Schema {
    version: i64,
    records: Vec<Vec<Exact>>,
}

pub(super) fn capture(
    session: &SqliteSession,
    draft: &Draft,
    before: Option<&ExactState>,
    deadline: Instant,
    for_scratch: bool,
) -> Result<ExactState> {
    inspector::with_snapshot(session, deadline, |db| {
        Ok(inspect_current(session, db, draft, before, deadline, for_scratch)?.state)
    })
}

struct Shape {
    columns: Vec<CatalogColumn>,
    key: Vec<KeyColumn>,
    target: usize,
}
struct Observed {
    state: ExactState,
    #[cfg(target_os = "linux")]
    shape: Shape,
}

fn inspect_current(
    session: &SqliteSession,
    db: &Connection,
    draft: &Draft,
    before: Option<&ExactState>,
    deadline: Instant,
    for_scratch: bool,
) -> Result<Observed> {
    let mut budget = Budget::bounded(MAX_SCHEMA_ROWS, MAX_SCHEMA_BYTES, deadline);
    budget.check()?;
    let schema = read_schema(session, db, deadline)?;
    if before.is_some_and(|prior| prior.schema != schema) {
        return Err(SCHEMA_CHANGED);
    }
    schema.require_physical_table(&draft.table)?;
    let (columns, key) = {
        let _scope = session
            .gate
            .enter_with_checks(Mode::Catalog, Some(deadline), CHECKS);
        let columns = inspector::physical_column_structure(db, &draft.table, &mut budget)?;
        if columns.iter().any(|column| column.kind != "ordinary") {
            return Err(Error::Invalid(
                "SQLite cell-edit does not accept tables with generated or hidden columns",
            ));
        }
        let (key, indexes) = declared_key(db, draft, &columns, &mut budget)?;
        if for_scratch {
            schema.require_isolated_target(db, &draft.table, &indexes, &mut budget)?;
        }
        (columns, key)
    };
    let selected = columns
        .iter()
        .find(|c| c.info.name == draft.column)
        .ok_or(Error::Invalid(
            "exact SQLite cell-edit target column not found",
        ))?;
    if selected.info.primary_key_position != 0 {
        return Err(Error::Invalid(
            "SQLite cell-edit cannot propose a primary key change",
        ));
    }
    if selected.info.not_null && draft.proposed == Exact::Null {
        return Err(Error::Invalid(
            "SQLite cell-edit cannot propose NULL for a NOT NULL column",
        ));
    }
    let target = selected.position as usize;
    let shape = Shape {
        columns,
        key,
        target,
    };
    let row = match read_row(session, db, draft, &shape, &draft.expected, deadline)? {
        RowRead::Exact(row) => row,
        _ if before.is_some() => return Err(ROW_CHANGED),
        RowRead::Missing => return Err(KEY_NOT_FOUND),
        RowRead::Unexpected => {
            return Err(Error::Invalid(
                "SQLite cell-edit expected value does not exactly match the selected cell",
            ))
        }
    };
    if before.is_some_and(|prior| prior.row != row) {
        return Err(ROW_CHANGED);
    }
    budget.check()?;
    Ok(Observed {
        state: ExactState { schema, row },
        #[cfg(target_os = "linux")]
        shape,
    })
}

#[cfg(target_os = "linux")]
pub(super) fn apply_locked(
    session: &SqliteSession,
    db: &Connection,
    draft: &Draft,
    before: &ExactState,
    deadline: Instant,
) -> Result<()> {
    if db.is_autocommit() {
        return Err(Error::Invalid(
            "scratch edit requires an active write transaction",
        ));
    }
    let observed = inspect_current(session, db, draft, Some(before), deadline, true)?;
    let shape = observed.shape;
    let keys = key_terms(&shape, 2);
    let sql = format!(
        "UPDATE OR ABORT main.{} AS \"t\" SET {} = ?1 WHERE {}",
        quote(&draft.table),
        quote(&draft.column),
        keys.join(" AND ")
    );
    if sql.len() > MAX_SQL_BYTES || Instant::now() >= deadline {
        return Err(Error::Invalid(
            "scratch edit UPDATE preparation limit exceeded",
        ));
    }
    let changes_before = db.total_changes();
    let changes = {
        let _scope = session
            .gate
            .enter_with_checks(Mode::SingleCell, Some(deadline), CHECKS);
        let mut stmt = db.prepare_with_flags(&sql, PrepFlags::SQLITE_PREPARE_NO_VTAB)?;
        if stmt.readonly()
            || stmt.is_explain() != 0
            || stmt.column_count() != 0
            || stmt.parameter_count() != shape.key.len() + 1
        {
            return Err(Error::Invalid(
                "scratch edit UPDATE statement verification failed",
            ));
        }
        stmt.execute(params_from_iter(
            std::iter::once(&draft.proposed).chain(draft.key.iter().map(|part| &part.value)),
        ))?
    };
    if changes != 1
        || db.changes() != 1
        || db.total_changes().checked_sub(changes_before) != Some(1)
    {
        return Err(Error::Invalid(
            "scratch edit did not change exactly one row",
        ));
    }
    let verified = read_row(session, db, draft, &shape, &draft.proposed, deadline)?;
    match verified {
        RowRead::Exact(row)
            if row.len() == before.row.len()
                && row
                    .iter()
                    .zip(&before.row)
                    .enumerate()
                    .all(|(i, (new, old))| i == shape.target || new == old) => {}
        _ => {
            return Err(Error::Invalid(
                "scratch edit failed exact typed read-back; no copy published",
            ))
        }
    }
    if read_schema(session, db, deadline)? != before.schema || Instant::now() >= deadline {
        return Err(Error::Invalid(
            "scratch edit final schema or deadline check failed",
        ));
    }
    Ok(())
}

fn read_schema(session: &SqliteSession, db: &Connection, deadline: Instant) -> Result<Schema> {
    let version = {
        let _scope = session
            .gate
            .enter_with_checks(Mode::Catalog, Some(deadline), CHECKS);
        let mut encoding = read_statement(db, "PRAGMA main.encoding")?;
        if encoding.query_row([], |row| row.get::<_, String>(0))? != "UTF-8" {
            return Err(Error::Invalid(
                "SQLite cell-edit requires a UTF-8 database for byte-exact TEXT",
            ));
        }
        read_statement(db, "PRAGMA main.schema_version")?
            .query_row([], |row| row.get::<_, i64>(0))?
    };
    let _scope = session
        .gate
        .enter_with_checks(Mode::Read, Some(deadline), CHECKS);
    let mut statement = plain_select(
        db,
        "SELECT rowid, type, name, tbl_name, rootpage, sql FROM main.sqlite_schema ORDER BY rowid",
        6,
        0,
    )?;
    let mut rows = statement.query([])?;
    let mut remaining = MAX_SCHEMA_BYTES;
    let mut records = Vec::new();
    while let Some(row) = rows.next()? {
        if Instant::now() >= deadline || records.len() >= MAX_SCHEMA_ROWS {
            return Err(Error::Invalid(
                "SQLite cell-edit schema row or deadline limit exceeded",
            ));
        }
        records.push(copy_row(row, 6, &mut remaining, SCHEMA_BYTES)?);
    }
    Ok(Schema { version, records })
}

impl Schema {
    fn require_isolated_target(
        &self,
        db: &Connection,
        target: &str,
        indexes: &[Index],
        budget: &mut Budget,
    ) -> Result<()> {
        if indexes.iter().any(|index| {
            index.partial
                || index
                    .terms
                    .iter()
                    .any(|term| matches!(&term.target, IndexTarget::Expression))
        }) {
            return Err(Error::Invalid(
                "scratch cell edit does not accept partial or expression indexes on the target",
            ));
        }
        // require_physical_table has checked the whole schema for virtual
        // definitions and the selected table for triggers before this scan.
        for entry in &self.records {
            let [_, Exact::Text(kind), Exact::Text(name), ..] = entry.as_slice() else {
                return Err(BAD_CATALOG);
            };
            if kind != b"table" {
                continue;
            }
            let name = std::str::from_utf8(name).map_err(|_| BAD_CATALOG)?;
            if inspector::system_name(name) {
                continue;
            }
            if !inspector::valid_table_name(name) {
                return Err(BAD_CATALOG);
            }
            budget.row()?;
            let outgoing = inspector::foreign_keys(db, name, budget)?;
            if (name == target && !outgoing.is_empty())
                || outgoing
                    .iter()
                    .any(|key| key.references_table.eq_ignore_ascii_case(target))
            {
                return Err(Error::Invalid("scratch cell edit does not accept incoming or outgoing foreign keys on the target"));
            }
        }
        Ok(())
    }

    fn require_physical_table(&self, selected: &str) -> Result<()> {
        let selected = selected.as_bytes();
        let mut found = false;
        for object in &self.records {
            let [Exact::Integer(_), Exact::Text(kind), Exact::Text(name), Exact::Text(table), root, definition] =
                object.as_slice()
            else {
                return Err(BAD_CATALOG);
            };
            match kind.as_slice() {
                b"table" => {
                    // A normal virtual entry has no root page; a shadow table
                    // looks ordinary in sqlite_schema. Refusing the whole
                    // database if a virtual module is declared avoids both
                    // cases without preparing or connecting any vtable (even
                    // unrelated ones, as PRAGMA table_list can do).
                    if !matches!(root, Exact::Integer(page) if *page > 0)
                        || !matches!(definition, Exact::Text(sql) if sql.starts_with(b"CREATE TABLE "))
                    {
                        return Err(Error::Invalid("SQLite cell-edit does not accept databases with virtual or shadow tables"));
                    }
                    if name == selected {
                        if found || name != table {
                            return Err(BAD_CATALOG);
                        }
                        found = true;
                    }
                }
                b"trigger" if table.eq_ignore_ascii_case(selected) => {
                    return Err(Error::Invalid(
                        "SQLite cell-edit does not accept a table with triggers",
                    ))
                }
                b"trigger" | b"index" | b"view" => (),
                _ => return Err(BAD_CATALOG),
            }
        }
        if !found {
            return Err(Error::Invalid(
                "exact ordinary SQLite cell-edit table not found",
            ));
        }
        Ok(())
    }
}

struct KeyColumn {
    column: usize,
    collate: &'static str,
}
fn declared_key(
    db: &Connection,
    draft: &Draft,
    columns: &[CatalogColumn],
    budget: &mut Budget,
) -> Result<(Vec<KeyColumn>, Vec<Index>)> {
    let mut declared: Vec<_> = columns
        .iter()
        .filter(|c| c.info.primary_key_position != 0)
        .collect();
    declared.sort_unstable_by_key(|column| column.info.primary_key_position);
    if declared.len() != draft.key.len()
        || declared
            .iter()
            .zip(&draft.key)
            .enumerate()
            .any(|(i, (column, requested))| {
                column.info.primary_key_position as usize != i + 1
                    || column.info.name != requested.column
            })
    {
        return Err(KEY_UNSUPPORTED);
    }
    let indexes = inspector::indexes(db, &draft.table, budget)?;
    let mut primary = indexes
        .iter()
        .filter(|idx| idx.origin == IndexOrigin::PrimaryKey);
    let Some(index) = primary.next() else {
        // A declared INTEGER PRIMARY KEY rowid alias has no separate PK
        // index. INTEGER PRIMARY KEY DESC has one and takes the other path.
        let [column] = declared.as_slice() else {
            return Err(KEY_UNSUPPORTED);
        };
        if !column.info.declared_type.eq_ignore_ascii_case("INTEGER")
            || !matches!(draft.key[0].value, Exact::Integer(_))
        {
            return Err(KEY_UNSUPPORTED);
        }
        return Ok((
            vec![KeyColumn {
                column: column.position as usize,
                collate: "BINARY",
            }],
            indexes,
        ));
    };
    if !index.unique || index.partial || primary.next().is_some() {
        return Err(KEY_UNSUPPORTED);
    }
    let terms = index.terms.iter().filter(|term| term.is_key);
    let mut keys = Vec::with_capacity(declared.len());
    for (i, term) in terms.enumerate() {
        let column = declared.get(i).ok_or(KEY_UNSUPPORTED)?;
        match &term.target {
            IndexTarget::Column { id, name }
                if *id == column.position && *name == column.info.name => {}
            _ => return Err(KEY_UNSUPPORTED),
        }
        let collation = term.collation.as_deref().ok_or(KEY_UNSUPPORTED)?;
        let collate = ["BINARY", "NOCASE", "RTRIM"]
            .into_iter()
            .find(|name| collation.eq_ignore_ascii_case(name))
            .ok_or(KEY_UNSUPPORTED)?;
        keys.push(KeyColumn {
            column: column.position as usize,
            collate,
        });
    }
    if keys.len() != declared.len() {
        return Err(KEY_UNSUPPORTED);
    }
    Ok((keys, indexes))
}

enum RowRead {
    Missing,
    Unexpected,
    Exact(Vec<Exact>),
}

fn key_terms(shape: &Shape, start_slot: usize) -> Vec<String> {
    shape
        .key
        .iter()
        .enumerate()
        .map(|(i, part)| {
            format!(
                "\"t\".{} COLLATE {} = ?{}",
                quote(&shape.columns[part.column].info.name),
                part.collate,
                i + start_slot
            )
        })
        .collect()
}

fn read_row(
    session: &SqliteSession,
    db: &Connection,
    draft: &Draft,
    shape: &Shape,
    expected: &Exact,
    deadline: Instant,
) -> Result<RowRead> {
    let columns = &shape.columns;
    let key = &shape.key;
    let names = columns
        .iter()
        .map(|column| format!("\"t\".{}", quote(&column.info.name)))
        .collect::<Vec<_>>();
    let terms = key_terms(shape, 1);
    let sql = format!(
        "SELECT {} FROM main.{} AS \"t\" WHERE {} LIMIT 2",
        names.join(", "),
        quote(&draft.table),
        terms.join(" AND ")
    );
    if sql.len() > MAX_SQL_BYTES {
        return Err(Error::Invalid(
            "SQLite cell-edit read template exceeds 64 KiB",
        ));
    }
    let _scope = session
        .gate
        .enter_with_checks(Mode::Read, Some(deadline), CHECKS);
    let mut statement = plain_select(db, &sql, columns.len(), key.len())?;
    let mut rows = statement.query(params_from_iter(draft.key.iter().map(|part| &part.value)))?;
    let Some(row) = rows.next()? else {
        return Ok(RowRead::Missing);
    };
    // SQLite's indexed equality may be case-insensitive, trim spaces, or
    // coerce types. The offset values below must still match bytes/bits and
    // type exactly, before copying the rest of the selected row to evidence.
    for (observed, requested) in key.iter().zip(&draft.key) {
        if !exact_match(row.get_ref(observed.column)?, requested.value.as_ref()) {
            return Ok(RowRead::Missing);
        }
    }
    // Do not retain other cells if the expected old value is already stale.
    if !exact_match(row.get_ref(shape.target)?, expected.as_ref()) {
        return Ok(RowRead::Unexpected);
    }
    let mut budget = MAX_ROW_BYTES;
    let observed = copy_row(row, columns.len(), &mut budget, ROW_BYTES)?;
    if rows.next()?.is_some() {
        return Err(Error::Invalid(
            "SQLite cell-edit primary key did not resolve uniquely",
        ));
    }
    Ok(RowRead::Exact(observed))
}

fn plain_select<'db>(
    db: &'db Connection,
    sql: &str,
    width: usize,
    bindings: usize,
) -> Result<rusqlite::Statement<'db>> {
    // The statement is a fixed literal or one generated only from exact quoted
    // catalog names, white-listed collations, and numbered bound parameters.
    let statement = db.prepare_with_flags(sql, PrepFlags::SQLITE_PREPARE_NO_VTAB)?;
    if statement.is_explain() != 0
        || !statement.readonly()
        || statement.column_count() != width
        || statement.parameter_count() != bindings
    {
        return Err(Error::Invalid(
            "SQLite cell-edit read statement verification failed",
        ));
    }
    Ok(statement)
}

fn copy_row(
    row: &Row<'_>,
    width: usize,
    budget: &mut usize,
    exceeded: Error,
) -> Result<Vec<Exact>> {
    // Count heap/vector overhead as well as payload before cloning each cell.
    let mut bytes = width * std::mem::size_of::<Exact>() + std::mem::size_of::<Vec<Exact>>();
    for i in 0..width {
        bytes = bytes.saturating_add(Exact::payload(row.get_ref(i)?));
    }
    *budget = budget.checked_sub(bytes).ok_or(exceeded)?;
    let record = (0..width)
        .map(|pos| row.get_ref(pos).map(Exact::copy))
        .collect::<rusqlite::Result<_>>()?;
    Ok(record)
}

fn exact_match(a: rusqlite::types::ValueRef<'_>, b: rusqlite::types::ValueRef<'_>) -> bool {
    use rusqlite::types::ValueRef::*;
    match (a, b) {
        (Null, Null) => true,
        (Integer(x), Integer(y)) => x == y,
        (Real(x), Real(y)) => x.to_bits() == y.to_bits(),
        (Text(x), Text(y)) | (Blob(x), Blob(y)) => x == y,
        _ => false,
    }
}
