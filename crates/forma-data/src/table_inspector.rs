//! Read-only catalog information for one explicitly selected ordinary SQLite
//! table. No schema SQL, default values or table row data is returned.
use crate::policy::{CatalogPragma, Mode};
use crate::typed_csv::ColumnInfo;
use crate::{read_statement, Error, Result, SqliteSession, MAX_COLUMNS};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OptionalExtension, PrepFlags, Row, Statement};
use serde_json::{json, Value};
use std::io::{self, Write};
use std::time::{Duration, Instant};

pub const MAX_INSPECTION_ROWS: usize = 1_024;
pub const MAX_INSPECTION_BYTES: usize = 256 * 1_024;
pub const MAX_INSPECTION_DURATION: Duration = Duration::from_secs(3);
const MAX_NAME: usize = 1_024;
const MIN_BYTES: usize = 128;
pub(crate) const CHECKS: u32 = 1_000;

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Total metadata rows examined: table, indexes, index terms and FK parts.
    pub max_rows: usize,
    /// Upper bound for the complete JSON document, including a CLI newline.
    pub max_bytes: usize,
    pub timeout: Duration,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            max_rows: MAX_INSPECTION_ROWS,
            max_bytes: MAX_INSPECTION_BYTES,
            timeout: MAX_INSPECTION_DURATION,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexOrigin {
    CreateIndex,
    UniqueConstraint,
    PrimaryKey,
}
impl IndexOrigin {
    fn parse(value: &str) -> Result<Self> {
        match value {
            "c" => Ok(Self::CreateIndex),
            "u" => Ok(Self::UniqueConstraint),
            "pk" => Ok(Self::PrimaryKey),
            _ => Err(Error::Invalid("unsupported SQLite index origin metadata")),
        }
    }
    fn as_str(self) -> &'static str {
        match self {
            Self::CreateIndex => "create_index",
            Self::UniqueConstraint => "unique_constraint",
            Self::PrimaryKey => "primary_key",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IndexTarget {
    Column { id: u32, name: String },
    Rowid,
    Expression,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexTerm {
    pub position: u32,
    pub target: IndexTarget,
    pub is_key: bool,
    pub descending: bool,
    pub collation: Option<String>,
}
impl IndexTerm {
    fn json(&self) -> Value {
        let (kind, column_id, name) = match &self.target {
            IndexTarget::Column { id, name } => ("column", i64::from(*id), Some(name)),
            IndexTarget::Rowid => ("rowid", -1, None),
            IndexTarget::Expression => ("expression", -2, None),
        };
        json!({
            "position": self.position, "kind": kind, "column_id": column_id, "name": name,
            "key": self.is_key, "descending": self.descending, "collation": self.collation
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Index {
    pub name: String,
    pub unique: bool,
    pub partial: bool,
    pub origin: IndexOrigin,
    /// Includes SQLite's auxiliary storage terms; `is_key` identifies logical keys.
    pub terms: Vec<IndexTerm>,
}
impl Index {
    pub(crate) fn json(&self) -> Value {
        json!({
            "name": self.name, "unique": self.unique, "partial": self.partial,
            "origin": self.origin.as_str(), "terms": self.terms.iter().map(IndexTerm::json).collect::<Vec<_>>()
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForeignKeyColumn {
    pub position: u32,
    pub from: String,
    /// None means the declaration names the referenced table without a column
    /// list (SQLite uses its primary key). No unrelated table is opened to guess it.
    pub to: Option<String>,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForeignKey {
    pub id: u32,
    pub references_table: String,
    pub on_update: String,
    pub on_delete: String,
    pub match_mode: String,
    pub columns: Vec<ForeignKeyColumn>,
}
impl ForeignKey {
    pub(crate) fn json(&self) -> Value {
        json!({
            "id": self.id, "references_table": self.references_table, "on_update": self.on_update,
            "on_delete": self.on_delete, "match": self.match_mode, "columns": self.columns.iter().map(|column| json!({
                "position": column.position, "from": column.from, "to": column.to
            })).collect::<Vec<_>>()
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Inspection {
    table: String,
    strict: bool,
    without_rowid: bool,
    indexes: Vec<Index>,
    foreign_keys: Vec<ForeignKey>,
}
impl Inspection {
    pub fn table(&self) -> &str {
        &self.table
    }
    pub fn is_strict(&self) -> bool {
        self.strict
    }
    pub fn without_rowid(&self) -> bool {
        self.without_rowid
    }
    pub fn indexes(&self) -> &[Index] {
        &self.indexes
    }
    pub fn foreign_keys(&self) -> &[ForeignKey] {
        &self.foreign_keys
    }

    fn json(&self) -> Value {
        json!({
            "format": "forma-sqlite-table-relationships", "version": 1,
            "schema": "main", "table": self.table, "strict": self.strict,
            "without_rowid": self.without_rowid,
            "indexes": self.indexes.iter().map(Index::json).collect::<Vec<_>>(),
            "foreign_keys": self.foreign_keys.iter().map(ForeignKey::json).collect::<Vec<_>>()
        })
    }
    pub fn write_json(&self, out: impl Write) -> io::Result<()> {
        serde_json::to_writer(out, &self.json()).map_err(io::Error::from)
    }
}

impl SqliteSession {
    /// Inspect all index and outgoing foreign-key metadata for one exact table
    /// name in main, from a single read snapshot. Incomplete metadata is an
    /// error, never a partial list that could conceal links or key terms.
    pub fn inspect_table(&self, name: &str, limits: Limits) -> Result<Inspection> {
        if !valid_table_name(name) {
            return Err(Error::Invalid("expected an ordinary SQLite table name"));
        }
        let mut budget = Budget::new(limits)?;
        self.inspect_table_inner(name, &mut budget)
            .map_err(safe_error)
    }

    fn inspect_table_inner(&self, name: &str, budget: &mut Budget) -> Result<Inspection> {
        let inspection = with_snapshot(self, budget.deadline, |db| {
            let _scope = self
                .gate
                .enter_with_checks(Mode::Catalog, Some(budget.deadline), CHECKS);
            let class = table_class(db, name, budget)?;
            Ok(Inspection {
                table: name.to_owned(),
                strict: class.strict,
                without_rowid: class.without_rowid,
                indexes: indexes(db, name, budget)?,
                foreign_keys: foreign_keys(db, name, budget)?,
            })
        })?;
        budget.check()?;
        let size = serde_json::to_vec(&inspection.json())
            .map_err(|_| Error::Invalid("could not encode SQLite table metadata"))?
            .len();
        if size + 1 > budget.max_bytes {
            return Err(BYTE_LIMIT);
        }
        budget.check()?;
        Ok(inspection)
    }
}

/// Pins a single-catalog read snapshot; caller must select a read-only scope
/// for the fixed statements it issues. No transaction is shared across files.
pub(crate) fn with_snapshot<T>(
    session: &SqliteSession,
    deadline: Instant,
    read: impl FnOnce(&Connection) -> Result<T>,
) -> Result<T> {
    let tx = session.conn.unchecked_transaction()?;
    {
        let _scope = session
            .gate
            .enter_with_checks(Mode::Read, Some(deadline), CHECKS);
        tx.query_row("SELECT 1 FROM main.sqlite_schema LIMIT 1", [], |_| Ok(()))
            .optional()?;
    }
    let report = read(&tx)?;
    tx.rollback()?;
    Ok(report)
}

const BYTE_LIMIT: Error = Error::Invalid("SQLite table inspection byte limit exceeded");
const BAD_METADATA: Error = Error::Invalid("unexpected SQLite table metadata");
const BAD_TABLE: Error = Error::Invalid("exact ordinary table not found in main");

pub(crate) struct Budget {
    rows_left: usize,
    bytes_left: usize,
    max_bytes: usize,
    pub(crate) deadline: Instant,
}
impl Budget {
    fn new(limits: Limits) -> Result<Self> {
        if !(1..=MAX_INSPECTION_ROWS).contains(&limits.max_rows)
            || !(MIN_BYTES..=MAX_INSPECTION_BYTES).contains(&limits.max_bytes)
            || limits.timeout.is_zero()
            || limits.timeout > MAX_INSPECTION_DURATION
        {
            return Err(Error::Invalid(
                "SQLite table inspection limits outside supported bounds",
            ));
        }
        Ok(Self::bounded(
            limits.max_rows,
            limits.max_bytes,
            Instant::now() + limits.timeout,
        ))
    }
    pub(crate) fn bounded(max_rows: usize, max_bytes: usize, deadline: Instant) -> Self {
        Self {
            rows_left: max_rows,
            bytes_left: max_bytes,
            max_bytes,
            deadline,
        }
    }
    pub(crate) fn check(&self) -> Result<()> {
        if Instant::now() >= self.deadline {
            return Err(Error::Invalid("SQLite table inspection deadline exceeded"));
        }
        Ok(())
    }
    pub(crate) fn row(&mut self) -> Result<()> {
        self.check()?;
        self.rows_left = self
            .rows_left
            .checked_sub(1)
            .ok_or(Error::Invalid("SQLite table inspection row limit exceeded"))?;
        Ok(())
    }
    fn maybe_text(&mut self, row: &Row<'_>, column: &str) -> Result<Option<String>> {
        match row.get_ref(column)? {
            ValueRef::Null => Ok(None),
            ValueRef::Text(data) if data.len() <= MAX_NAME && !data.contains(&0) => {
                let value = std::str::from_utf8(data).map_err(|_| BAD_METADATA)?;
                self.bytes_left = self.bytes_left.checked_sub(data.len()).ok_or(BYTE_LIMIT)?;
                Ok(Some(value.to_owned()))
            }
            _ => Err(BAD_METADATA),
        }
    }
    pub(crate) fn text(&mut self, row: &Row<'_>, column: &str) -> Result<String> {
        self.maybe_text(row, column)?.ok_or(BAD_METADATA)
    }
}

pub(crate) fn pragma<'db>(
    db: &'db Connection,
    kind: CatalogPragma,
    arg: &str,
) -> Result<Statement<'db>> {
    // SQLite does not accept a bound parameter in direct PRAGMA syntax. Use a
    // SQL string literal (doubled apostrophes, not an identifier) and `main`.
    // Direct PRAGMAs also avoid names being shadowed by tables/virtual tables.
    read_statement(db, &pragma_with_argument(kind, arg))
}

fn pragma_with_argument(kind: CatalogPragma, arg: &str) -> String {
    format!("PRAGMA main.{}('{}')", kind.name(), arg.replace('\'', "''"))
}

pub(crate) fn system_name(name: &str) -> bool {
    name.get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("sqlite_"))
}

pub(crate) fn valid_table_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= MAX_NAME && !name.contains('\0') && !system_name(name)
}

pub(crate) struct TableClass {
    pub(crate) width: usize,
    pub(crate) strict: bool,
    pub(crate) without_rowid: bool,
}

pub(crate) fn table_class(db: &Connection, table: &str, budget: &mut Budget) -> Result<TableClass> {
    let mut statement = pragma(db, CatalogPragma::TableList, table)?;
    let mut rows = statement.query([])?;
    let row = rows.next()?.ok_or(BAD_TABLE)?;
    budget.row()?;
    let width: u32 = row.get("ncol")?;
    if budget.text(row, "schema")? != "main"
        || budget.text(row, "name")? != table
        || budget.text(row, "type")? != "table"
        || !(1..=MAX_COLUMNS as u32).contains(&width)
    {
        return Err(BAD_TABLE);
    }
    let result = TableClass {
        width: width as usize,
        strict: row.get("strict")?,
        without_rowid: row.get("wr")?,
    };
    if rows.next()?.is_some() {
        return Err(BAD_METADATA);
    }
    Ok(result)
}

pub(crate) struct CatalogTable {
    pub(crate) name: String,
    pub(crate) kind: &'static str,
    pub(crate) class: Option<TableClass>,
}

/// The caller enters the narrow catalog scope first. Unlike selecting an
/// eponymous pragma table, this cannot be shadowed by a user table or view.
pub(crate) fn table_inventory(db: &Connection, budget: &mut Budget) -> Result<Vec<CatalogTable>> {
    let mut statement = read_statement(db, "PRAGMA main.table_list")?;
    let mut rows = statement.query([])?;
    let mut entries = Vec::new();
    while let Some(row) = rows.next()? {
        budget.row()?;
        if budget.text(row, "schema")? != "main" {
            return Err(BAD_METADATA);
        }
        let name = budget.text(row, "name")?;
        if system_name(&name) {
            continue;
        }
        let (kind, class) = match budget.text(row, "type")?.as_str() {
            "table" => {
                let width: u32 = row.get("ncol")?;
                if !(1..=MAX_COLUMNS as u32).contains(&width) {
                    return Err(BAD_METADATA);
                }
                (
                    "table",
                    Some(TableClass {
                        width: width as usize,
                        strict: row.get("strict")?,
                        without_rowid: row.get("wr")?,
                    }),
                )
            }
            "view" => ("view", None),
            "virtual" => ("virtual_table", None),
            "shadow" => ("shadow_table", None),
            _ => ("unknown_table_class", None),
        };
        entries.push(CatalogTable { name, kind, class });
    }
    Ok(entries)
}

pub(crate) struct CatalogColumn {
    pub(crate) info: ColumnInfo,
    pub(crate) position: u32,
    pub(crate) kind: &'static str,
}

pub(crate) fn columns(
    db: &Connection,
    table: &str,
    width: usize,
    budget: &mut Budget,
) -> Result<Vec<CatalogColumn>> {
    read_columns(db, table, Some(width), budget, true)
}

/// Structural projection for graphs: do not access the default-value field
/// of the SQLite metadata row at all, even to determine presence.
pub(crate) fn column_structure(
    db: &Connection,
    table: &str,
    width: usize,
    budget: &mut Budget,
) -> Result<Vec<CatalogColumn>> {
    read_columns(db, table, Some(width), budget, false)
}

// Only for callers that already verified an exact physical ordinary table.
// This avoids table_list, whose implementation may initialize unrelated
// virtual tables or views while finding their metadata widths.
pub(crate) fn physical_column_structure(
    db: &Connection,
    table: &str,
    budget: &mut Budget,
) -> Result<Vec<CatalogColumn>> {
    read_columns(db, table, None, budget, false)
}

fn read_columns(
    db: &Connection,
    table: &str,
    width: Option<usize>,
    budget: &mut Budget,
    default_presence: bool,
) -> Result<Vec<CatalogColumn>> {
    let mut stmt = if width.is_some() {
        pragma(db, CatalogPragma::TableColumns, table)?
    } else {
        // Direct prepare with NO_VTAB prevents an eponymous or declared
        // module from connecting even if the caller's catalog entry is invalid.
        let sql = pragma_with_argument(CatalogPragma::TableColumns, table);
        let statement = db.prepare_with_flags(&sql, PrepFlags::SQLITE_PREPARE_NO_VTAB)?;
        if !statement.readonly()
            || statement.parameter_count() != 0
            || statement.column_count() != 7
        {
            return Err(BAD_METADATA);
        }
        statement
    };
    let mut rows = stmt.query([])?;
    let mut result = Vec::with_capacity(width.unwrap_or(0));
    let mut names = std::collections::BTreeSet::new();
    while let Some(row) = rows.next()? {
        budget.row()?;
        let position: u32 = row.get("cid")?;
        if position as usize >= width.unwrap_or(MAX_COLUMNS) {
            return Err(BAD_METADATA);
        }
        let kind = match row.get::<_, i64>("hidden")? {
            0 => "ordinary",
            2 => "virtual_generated",
            3 => "stored_generated",
            _ => "unsupported_column_kind",
        };
        if width.is_none() {
            for field in ["name", "type"] {
                if matches!(row.get_ref(field)?, ValueRef::Text(text) if text.len() > MAX_NAME) {
                    return Err(BYTE_LIMIT);
                }
            }
        }
        let info = ColumnInfo {
            name: budget.text(row, "name")?,
            declared_type: budget.text(row, "type")?,
            not_null: row.get("notnull")?,
            primary_key_position: row.get("pk")?,
            // Presence only, not the actual value/expression.
            has_default: default_presence && !matches!(row.get_ref("dflt_value")?, ValueRef::Null),
        };
        if !names.insert(info.name.clone()) {
            return Err(BAD_METADATA);
        }
        result.push(CatalogColumn {
            info,
            position,
            kind,
        });
    }
    result.sort_unstable_by_key(|column| column.position);
    if width.map_or_else(|| result.is_empty(), |expected| result.len() != expected)
        || result
            .iter()
            .enumerate()
            .any(|(i, column)| column.position as usize != i)
    {
        return Err(BAD_METADATA);
    }
    Ok(result)
}

/// Strict callers have already proved exact physical table membership in
/// `main`, and keep this lookup in that same read transaction. No `table_list`,
/// virtual-module connection, predicate, expression, or FK-target lookup.
pub(crate) fn physical_relationships(
    db: &Connection,
    table: &str,
    budget: &mut Budget,
) -> Result<(Vec<Index>, Vec<ForeignKey>)> {
    Ok((
        read_indexes(db, table, budget, physical_relationship_pragma)?,
        read_foreign_keys(db, table, budget, physical_relationship_pragma)?,
    ))
}

type PreparePragma = for<'db> fn(&'db Connection, CatalogPragma, &str) -> Result<Statement<'db>>;

fn physical_relationship_pragma<'db>(
    db: &'db Connection,
    kind: CatalogPragma,
    name: &str,
) -> Result<Statement<'db>> {
    let fields: &[&str] = match kind {
        CatalogPragma::IndexList => &["seq", "name", "unique", "origin", "partial"],
        CatalogPragma::IndexColumns => &["seqno", "cid", "name", "desc", "coll", "key"],
        CatalogPragma::ForeignKeys => &[
            "id",
            "seq",
            "table",
            "from",
            "to",
            "on_update",
            "on_delete",
            "match",
        ],
        _ => return Err(BAD_METADATA),
    };
    let sql = pragma_with_argument(kind, name);
    let statement = db.prepare_with_flags(&sql, PrepFlags::SQLITE_PREPARE_NO_VTAB)?;
    if !statement.readonly()
        || statement.is_explain() != 0
        || statement.parameter_count() != 0
        || !statement.column_names().eq(fields.iter().copied())
    {
        return Err(BAD_METADATA);
    }
    Ok(statement)
}

pub(crate) fn indexes(db: &Connection, table: &str, budget: &mut Budget) -> Result<Vec<Index>> {
    read_indexes(db, table, budget, pragma)
}

fn read_indexes(
    db: &Connection,
    table: &str,
    budget: &mut Budget,
    prepare: PreparePragma,
) -> Result<Vec<Index>> {
    let mut items = {
        let mut statement = prepare(db, CatalogPragma::IndexList, table)?;
        let mut rows = statement.query([])?;
        let mut items = Vec::new();
        while let Some(row) = rows.next()? {
            budget.row()?;
            items.push(Index {
                name: budget.text(row, "name")?,
                origin: IndexOrigin::parse(&budget.text(row, "origin")?)?,
                unique: row.get("unique")?,
                partial: row.get("partial")?,
                terms: Vec::new(),
            });
        }
        items
    };
    items.sort_unstable_by(|a, b| a.name.cmp(&b.name));
    for item in &mut items {
        let mut statement = prepare(db, CatalogPragma::IndexColumns, &item.name)?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            budget.row()?;
            let target = match (row.get::<_, i64>("cid")?, budget.maybe_text(row, "name")?) {
                (-1, None) => IndexTarget::Rowid,
                (-2, None) => IndexTarget::Expression,
                (id, Some(name)) => IndexTarget::Column {
                    id: id.try_into().map_err(|_| BAD_METADATA)?,
                    name,
                },
                _ => return Err(BAD_METADATA),
            };
            item.terms.push(IndexTerm {
                position: row.get("seqno")?,
                target,
                is_key: row.get("key")?,
                descending: row.get("desc")?,
                collation: budget.maybe_text(row, "coll")?,
            });
        }
        item.terms.sort_unstable_by_key(|term| term.position);
        if !item.terms.iter().any(|term| term.is_key)
            || item
                .terms
                .iter()
                .enumerate()
                .any(|(i, term)| term.position as usize != i)
        {
            return Err(BAD_METADATA);
        }
    }
    Ok(items)
}

pub(crate) fn foreign_keys(
    db: &Connection,
    table: &str,
    budget: &mut Budget,
) -> Result<Vec<ForeignKey>> {
    read_foreign_keys(db, table, budget, pragma)
}

fn read_foreign_keys(
    db: &Connection,
    table: &str,
    budget: &mut Budget,
    prepare: PreparePragma,
) -> Result<Vec<ForeignKey>> {
    let mut statement = prepare(db, CatalogPragma::ForeignKeys, table)?;
    let mut rows = statement.query([])?;
    let mut entries = Vec::new();
    while let Some(row) = rows.next()? {
        budget.row()?;
        let columns = vec![ForeignKeyColumn {
            position: row.get("seq")?,
            from: budget.text(row, "from")?,
            to: budget.maybe_text(row, "to")?,
        }];
        entries.push(ForeignKey {
            id: row.get("id")?,
            references_table: budget.text(row, "table")?,
            on_update: budget.text(row, "on_update")?,
            on_delete: budget.text(row, "on_delete")?,
            match_mode: budget.text(row, "match")?,
            columns,
        });
    }
    entries.sort_unstable_by_key(|entry| (entry.id, entry.columns[0].position));
    let mut grouped: Vec<ForeignKey> = Vec::new();
    for mut entry in entries {
        if let Some(last) = grouped.last_mut().filter(|last| last.id == entry.id) {
            if last.references_table != entry.references_table
                || last.on_update != entry.on_update
                || last.on_delete != entry.on_delete
                || last.match_mode != entry.match_mode
                || last.columns.len() != entry.columns[0].position as usize
            {
                return Err(BAD_METADATA);
            }
            last.columns.append(&mut entry.columns);
        } else {
            if entry.columns[0].position != 0 {
                return Err(BAD_METADATA);
            }
            grouped.push(entry);
        }
    }
    Ok(grouped)
}

pub(crate) fn safe_error(error: Error) -> Error {
    match error {
        Error::Sqlite(
            rusqlite::Error::SqliteFailure(code, _)
            | rusqlite::Error::SqlInputError { error: code, .. },
        ) => Error::Sqlite(rusqlite::Error::SqliteFailure(code, None)),
        Error::Sqlite(_) => BAD_METADATA,
        other => other,
    }
}
