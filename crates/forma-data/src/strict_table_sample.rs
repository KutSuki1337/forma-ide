//! Explicit bounded first rows from one structurally confirmed regular SQLite
//! rowid table. No SQL input, write operation, sidecar or catalog fallback.
use crate::policy::Mode;
use crate::strict_catalog;
use crate::strict_read_only::{self as strict, Reader};
use crate::table_inspector::{self as inspector, Budget, CatalogColumn, CHECKS};
use crate::typed_csv::quote;
use crate::{read_statement, SqliteSession};
use rusqlite::{config::DbConfig, limits::Limit, types::ValueRef, Connection, PrepFlags};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::fmt;
use std::io::{self, Read, Write};
use std::path::Path;
use std::time::{Duration, Instant};

pub const MAX_DRAFT_BYTES: usize = 32 * 1024;
pub const MAX_OUTPUT_BYTES: usize = 64 * 1024;
pub const MAX_COLUMNS: usize = 32;
pub const MAX_ROWS: usize = 16;
pub const MAX_TEXT_BYTES: usize = 256;
const MAX_FIELD_BYTES: usize = 1024;
const DEADLINE: Duration = Duration::from_secs(3);
const LIMIT: &str = "SQLite strict table sample limit exceeded";
const MISMATCH: &str = "SQLite strict table sample catalog selection no longer matches";
const UNSUPPORTED_TABLE: &str =
    "SQLite strict table sample requires an ordinary rowid table with physical columns";
const UNSUPPORTED_ENCODING: &str = "SQLite strict table sample requires UTF-8 storage";
const BAD_FRAME: crate::Error =
    crate::Error::Invalid("unexpected SQLite strict table sample result");

/// Static refusal only. No path, input string, value, SQL, or native message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    InvalidArguments,
    SelectionMismatch,
    UnsupportedTable,
    UnsupportedEncoding,
    Snapshot(strict_catalog::Error),
}
impl Error {
    pub fn code(self) -> &'static str {
        match self {
            Self::InvalidArguments => "invalid_arguments",
            Self::SelectionMismatch => "selection_mismatch",
            Self::UnsupportedTable => "unsupported_table",
            Self::UnsupportedEncoding => "unsupported_encoding",
            Self::Snapshot(error) => error.code(),
        }
    }

    pub fn write_json(self, out: impl Write) -> io::Result<()> {
        serde_json::to_writer(
            out,
            &json!({
                "format":"forma-sqlite-table-sample-error", "version":1, "code":self.code(),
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
            strict::Error::Query(MISMATCH) => Self::SelectionMismatch,
            strict::Error::Query(UNSUPPORTED_TABLE) => Self::UnsupportedTable,
            strict::Error::Query(UNSUPPORTED_ENCODING) => Self::UnsupportedEncoding,
            strict::Error::Query(LIMIT) => Self::Snapshot(strict_catalog::Error::LimitsExceeded),
            other => Self::Snapshot(other.into()),
        }
    }
}

/// Exact v1 input: `["FORMA-SQLITE-TABLE-SAMPLE",1,"table",[["name","type"],...]]`.
/// The entire ordered name/type catalog projection is required, not a caller
/// column subset or a SQL expression. Input values never enter diagnostics.
pub struct Draft {
    table: String,
    columns: Vec<(String, String)>,
}
impl Draft {
    pub fn read_json(input: impl Read) -> Result<Self, Error> {
        let mut bytes = Vec::new();
        input
            .take((MAX_DRAFT_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(|_| Error::InvalidArguments)?;
        Self::from_json(&bytes)
    }

    pub fn from_json(bytes: &[u8]) -> Result<Self, Error> {
        let limit = Error::Snapshot(strict_catalog::Error::LimitsExceeded);
        if bytes.len() > MAX_DRAFT_BYTES {
            return Err(limit);
        }
        let invalid = Error::InvalidArguments;
        let value: Value = serde_json::from_slice(bytes).map_err(|_| invalid)?;
        let Some([tag, version, table, columns]) = value.as_array().map(Vec::as_slice) else {
            return Err(invalid);
        };
        if tag.as_str() != Some("FORMA-SQLITE-TABLE-SAMPLE") || version.as_u64() != Some(1) {
            return Err(invalid);
        }
        let table = table
            .as_str()
            .filter(|table| inspector::valid_table_name(table))
            .ok_or(invalid)?;
        let columns = columns.as_array().ok_or(invalid)?;
        if columns.len() > MAX_COLUMNS {
            return Err(limit);
        }
        if columns.is_empty() {
            return Err(invalid);
        }
        let mut names = BTreeSet::new();
        let mut shape = Vec::with_capacity(columns.len());
        for column in columns {
            let Some([name, ty]) = column.as_array().map(Vec::as_slice) else {
                return Err(invalid);
            };
            let (name, ty) = (name.as_str().ok_or(invalid)?, ty.as_str().ok_or(invalid)?);
            if name.len() > MAX_FIELD_BYTES || ty.len() > MAX_FIELD_BYTES {
                return Err(limit);
            }
            if name.contains('\0') || ty.contains('\0') || !names.insert(name.to_ascii_lowercase())
            {
                return Err(invalid);
            }
            shape.push((name.to_owned(), ty.to_owned()));
        }
        Ok(Self {
            table: table.to_owned(),
            columns: shape,
        })
    }
}

/// A complete frame from one strict read transaction. File identity is
/// checked for this operation, not a durable lock or cross-worker snapshot.
pub struct Sample(Vec<u8>);
impl Sample {
    pub fn read_snapshot(path: impl AsRef<Path>, draft: &Draft) -> Result<Self, Error> {
        let path = path.as_ref();
        let deadline = Instant::now() + DEADLINE;
        let reader = Reader::open_with(path, |conn| {
            // No fallback from an absent quoted column to a string literal.
            conn.set_db_config(DbConfig::SQLITE_DBCONFIG_DQS_DML, false)?;
            // Connection-local only; this read cannot spill results to a temp file.
            conn.pragma_update(None, "temp_store", "MEMORY")?;
            conn.set_limit(Limit::SQLITE_LIMIT_VARIABLE_NUMBER, 1)?;
            strict_catalog::configure(conn)
        })?;
        Self::read_open_snapshot(&reader, path, draft, deadline)
    }

    fn read_open_snapshot(
        reader: &Reader,
        path: &Path,
        draft: &Draft,
        deadline: Instant,
    ) -> Result<Self, Error> {
        if !reader.source().still_selected(path) {
            return Err(strict::Error::Changed.into());
        }
        let output = reader.read(|session| {
            sample(session, draft, deadline).map_err(strict_catalog::map_schema_limit)
        });
        if !reader.source().still_selected(path) {
            return Err(strict::Error::Changed.into());
        }
        if Instant::now() >= deadline && output.is_ok() {
            return Err(Error::Snapshot(strict_catalog::Error::LimitsExceeded));
        }
        output.map_err(Error::from)
    }

    pub fn write_json(&self, mut out: impl Write) -> io::Result<()> {
        out.write_all(&self.0)
    }
}

fn sample(session: &SqliteSession, draft: &Draft, deadline: Instant) -> crate::Result<Sample> {
    let mut budget = Budget::bounded(
        strict_catalog::MAX_CATALOG_ROWS,
        strict_catalog::MAX_OUTPUT_BYTES,
        deadline,
    );
    budget.check()?;
    inspector::with_snapshot(session, deadline, |db| {
        let names = strict_catalog::physical_table_names(session, db, &mut budget, deadline)?;
        if !names.iter().any(|name| name == &draft.table) {
            return Err(crate::Error::Invalid(UNSUPPORTED_TABLE));
        }
        let columns = {
            let _scope = session
                .gate
                .enter_with_checks(Mode::Catalog, Some(deadline), CHECKS);
            if read_statement(db, "PRAGMA main.encoding")?
                .query_row([], |row| row.get::<_, String>(0))?
                != "UTF-8"
            {
                return Err(crate::Error::Invalid(UNSUPPORTED_ENCODING));
            }
            require_rowid_table(db, &draft.table)?;
            inspector::physical_column_structure(db, &draft.table, &mut budget)?
        };
        if columns.len() > MAX_COLUMNS {
            return Err(crate::Error::Invalid(LIMIT));
        }
        if columns.iter().any(|column| column.kind != "ordinary") {
            return Err(crate::Error::Invalid(UNSUPPORTED_TABLE));
        }
        if !columns
            .iter()
            .map(|column| (&column.info.name, &column.info.declared_type))
            .eq(draft.columns.iter().map(|(name, ty)| (name, ty)))
        {
            return Err(crate::Error::Invalid(MISMATCH));
        }
        let rowid = ["_rowid_", "rowid", "oid"]
            .into_iter()
            .find(|alias| {
                columns
                    .iter()
                    .all(|c| !c.info.name.eq_ignore_ascii_case(alias))
            })
            .ok_or(crate::Error::Invalid(UNSUPPORTED_TABLE))?;
        let mut frame = json!({
            "format":"forma-sqlite-table-sample", "version":1, "schema":"main",
            "table":draft.table,"columns":columns.iter().map(|c| json!({
                "name":c.info.name,"declared_type":c.info.declared_type,
            })).collect::<Vec<_>>(),
            "rows":[],"truncated":false,
        });
        let overhead = encode(&frame)?.len() + 1;
        let remaining = MAX_OUTPUT_BYTES
            .checked_sub(overhead)
            .ok_or(crate::Error::Invalid(LIMIT))?;
        let (rows, truncated) = read_rows(
            session,
            db,
            &draft.table,
            &columns,
            rowid,
            remaining,
            &budget,
        )?;
        frame["rows"] = Value::Array(rows);
        frame["truncated"] = Value::Bool(truncated);
        let wire = encode(&frame)?;
        if wire.len() + 1 > MAX_OUTPUT_BYTES {
            return Err(crate::Error::Invalid(LIMIT));
        }
        budget.check()?;
        Ok(Sample(wire))
    })
}

fn require_rowid_table(db: &Connection, table: &str) -> crate::Result<()> {
    // The caller already proved an exact physical main table. Table and
    // index names share a namespace. SQLite's direct index_xinfo fallback
    // returns that table's primary-key layout only if it is WITHOUT ROWID;
    // an ordinary table name gives no rows, even if it has separate indexes.
    // Unlike table_list this does not initialize unrelated views or modules.
    let sql = format!("PRAGMA main.index_xinfo('{}')", table.replace('\'', "''"));
    let mut stmt = db.prepare_with_flags(&sql, PrepFlags::SQLITE_PREPARE_NO_VTAB)?;
    if !stmt.readonly()
        || stmt.is_explain() != 0
        || stmt.parameter_count() != 0
        || stmt
            .column_names()
            .ne(["seqno", "cid", "name", "desc", "coll", "key"])
    {
        return Err(BAD_FRAME);
    }
    let mut rows = stmt.query([])?;
    if let Some(first) = rows.next()? {
        if first.get::<_, i64>("seqno")? != 0
            || first.get::<_, i64>("cid")? < 0
            || first.get::<_, i64>("key")? != 1
        {
            return Err(BAD_FRAME);
        }
        return Err(crate::Error::Invalid(UNSUPPORTED_TABLE));
    }
    Ok(())
}

fn encode(value: &Value) -> crate::Result<Vec<u8>> {
    serde_json::to_vec(value).map_err(|_| BAD_FRAME)
}

// The fixed CASE projection does not materialize BLOB or oversized TEXT
// payloads. Negative markers are -(BLOB byte length + 1), including zero.
// A positive marker counts oversized TEXT bytes, not its UTF-8 validity.
fn projection(column: &CatalogColumn) -> String {
    let q = format!("sample_row.{}", quote(&column.info.name));
    format!("CASE WHEN typeof({q})='blob' THEN -(octet_length({q})+1) WHEN typeof({q})='text' AND octet_length({q})>{MAX_TEXT_BYTES} THEN octet_length({q}) ELSE 0 END, CASE WHEN typeof({q})='blob' OR (typeof({q})='text' AND octet_length({q})>{MAX_TEXT_BYTES}) THEN NULL ELSE {q} END")
}

fn read_rows(
    session: &SqliteSession,
    db: &Connection,
    table: &str,
    columns: &[CatalogColumn],
    rowid: &'static str,
    mut remaining: usize,
    budget: &Budget,
) -> crate::Result<(Vec<Value>, bool)> {
    budget.check()?;
    let projected = columns
        .iter()
        .map(projection)
        .collect::<Vec<_>>()
        .join(", ");
    // The rowid token comes only from the fixed alias list, never the draft.
    // Keep it qualified and unquoted as a second check that it cannot
    // resolve as a string or sort on a caller column.
    let sql = format!(
        "SELECT {projected} FROM main.{} AS sample_row NOT INDEXED ORDER BY sample_row.{rowid} LIMIT ?1",
        quote(table),
    );
    if sql.len() > strict_catalog::MAX_OUTPUT_BYTES {
        return Err(crate::Error::Invalid(LIMIT));
    }
    let _scope = session
        .gate
        .enter_with_checks(Mode::Read, Some(budget.deadline), CHECKS);
    let mut stmt = db.prepare_with_flags(&sql, PrepFlags::SQLITE_PREPARE_NO_VTAB)?;
    if !stmt.readonly()
        || stmt.is_explain() != 0
        || stmt.parameter_count() != 1
        || stmt.column_count() != columns.len() * 2
    {
        return Err(BAD_FRAME);
    }
    let mut result = Vec::with_capacity(MAX_ROWS);
    let mut cursor = stmt.query([MAX_ROWS as i64 + 1])?;
    while let Some(row) = cursor.next()? {
        budget.check()?;
        if result.len() == MAX_ROWS {
            return Ok((result, true));
        }
        let cells = (0..columns.len())
            .map(|index| cell(row.get(2 * index)?, row.get_ref(2 * index + 1)?))
            .collect::<crate::Result<Vec<_>>>()?;
        let row = Value::Array(cells);
        remaining = remaining
            .checked_sub(encode(&row)?.len() + 1)
            .ok_or(crate::Error::Invalid(LIMIT))?;
        result.push(row);
    }
    Ok((result, false))
}

fn omitted(tag: &'static str, bytes: usize) -> Value {
    json!({"type":tag,"bytes":bytes,"omitted":true})
}

fn cell(marker: i64, value: ValueRef<'_>) -> crate::Result<Value> {
    if marker != 0 {
        if !matches!(value, ValueRef::Null) {
            return Err(BAD_FRAME);
        }
        return if marker < 0 {
            Ok(omitted(
                "blob",
                usize::try_from(marker.unsigned_abs() - 1).map_err(|_| BAD_FRAME)?,
            ))
        } else {
            let size = usize::try_from(marker).map_err(|_| BAD_FRAME)?;
            if size <= MAX_TEXT_BYTES {
                return Err(BAD_FRAME);
            }
            Ok(omitted("text", size))
        };
    }
    Ok(match value {
        ValueRef::Null => json!({"type":"null"}),
        ValueRef::Integer(number) => json!({"type":"integer","decimal":number.to_string()}),
        ValueRef::Real(number) => {
            json!({"type":"real","ieee754":format!("{:016x}", number.to_bits())})
        }
        ValueRef::Text(bytes) if bytes.len() <= MAX_TEXT_BYTES => {
            match std::str::from_utf8(bytes) {
                Ok(text) => json!({"type":"text","text":text}),
                Err(_) => omitted("invalid_utf8_text", bytes.len()),
            }
        }
        _ => return Err(BAD_FRAME),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn draft_is_exact_ordered_metadata_not_sql_or_a_column_subset_shape() {
        let valid = br#"["FORMA-SQLITE-TABLE-SAMPLE",1,"table",[["Name","TEXT"],["other",""]]]"#;
        let draft = Draft::from_json(valid).unwrap();
        assert_eq!(draft.table, "table");
        assert_eq!(
            draft.columns,
            [
                ("Name".to_owned(), "TEXT".to_owned()),
                ("other".to_owned(), String::new())
            ]
        );
        for bad in [
            br#"["FORMA-SQLITE-TABLE-SAMPLE",1,"table",[]]"#.as_slice(),
            br#"["FORMA-SQLITE-TABLE-SAMPLE",2,"table",[["Name","TEXT"]]]"#,
            br#"["FORMA-SQLITE-TABLE-SAMPLE",1,"sqlite_schema",[["name","TEXT"]]]"#,
            br#"["FORMA-SQLITE-TABLE-SAMPLE",1,"table",[["Name","TEXT"],["name",""]]]"#,
            br#"["FORMA-SQLITE-TABLE-SAMPLE",1,"table",[{"sql":"ignored"}]]"#,
            br#"["FORMA-SQLITE-TABLE-SAMPLE",1,"table",[["x\u0000y","TEXT"]]]"#,
        ] {
            assert!(matches!(
                Draft::from_json(bad),
                Err(Error::InvalidArguments)
            ));
        }
        assert!(matches!(
            Draft::from_json(&vec![b' '; MAX_DRAFT_BYTES + 1]),
            Err(Error::Snapshot(strict_catalog::Error::LimitsExceeded))
        ));
    }

    #[test]
    fn stable_cell_tags_do_not_capture_raw_blob_or_invalid_text() {
        assert_eq!(cell(0, ValueRef::Null).unwrap(), json!({"type":"null"}));
        assert_eq!(
            cell(0, ValueRef::Integer(i64::MAX)).unwrap(),
            json!({"type":"integer","decimal":"9223372036854775807"})
        );
        assert_eq!(
            cell(0, ValueRef::Real(-0.0)).unwrap(),
            json!({"type":"real","ieee754":"8000000000000000"})
        );
        assert_eq!(
            cell(-1, ValueRef::Null).unwrap(),
            json!({"type":"blob","bytes":0,"omitted":true})
        );
        assert_eq!(
            cell(0, ValueRef::Text(b"\xff")).unwrap(),
            json!({"type":"invalid_utf8_text","bytes":1,"omitted":true})
        );
        assert!(cell(0, ValueRef::Blob(b"opaque-binary-fixture")).is_err());
        assert!(cell(1, ValueRef::Null).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn replaced_held_file_is_refused_before_sampling_even_if_byte_identical() {
        let sandbox = tempfile::tempdir().unwrap();
        let root = sandbox.path().canonicalize().unwrap();
        let source = root.join("selected.db");
        let replacement = root.join("replacement.db");
        let conn = Connection::open(&source).unwrap();
        conn.execute_batch(
            "CREATE TABLE fixture(value TEXT); INSERT INTO fixture VALUES('synthetic');",
        )
        .unwrap();
        drop(conn);
        std::fs::copy(&source, &replacement).unwrap();
        let reader = Reader::open_with(&source, strict_catalog::configure).unwrap();
        let draft =
            Draft::from_json(br#"["FORMA-SQLITE-TABLE-SAMPLE",1,"fixture",[["value","TEXT"]]]"#)
                .unwrap();
        std::fs::rename(replacement, &source).unwrap();
        assert!(matches!(
            Sample::read_open_snapshot(&reader, &source, &draft, Instant::now() + DEADLINE),
            Err(Error::Snapshot(strict_catalog::Error::SourceChanged))
        ));
    }
}
