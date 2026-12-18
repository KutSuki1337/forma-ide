//! A typed, preview-only SELECT builder for one exact ordinary main table.
//! No user SQL, execution, joins, custom expressions, grouping or mutation.
use crate::policy::Mode;
use crate::table_inspector::{self as inspector, Budget, CatalogColumn, TableClass, CHECKS};
use crate::typed_csv::quote;
use crate::{read_statement, typed_json, Cell, Error, Result, SqliteSession, MAX_COLUMNS};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::fmt;
use std::io::{self, Write};
use std::time::{Duration, Instant};

pub const MAX_DRAFT_BYTES: usize = 32 * 1024;
pub const MAX_BINDING_BYTES: usize = 16 * 1024;
pub const MAX_PROJECTION: usize = 48;
pub const MAX_FILTERS: usize = 16;
pub const MAX_SORT_TERMS: usize = 16;
pub const MAX_SELECT_ROWS: u32 = 128;
const MAX_NAME_BYTES: usize = 1024;
const MAX_SQL_BYTES: usize = 64 * 1024;
const MAX_PREVIEW_BYTES: usize = 64 * 1024;
const DEADLINE: Duration = Duration::from_secs(3);
const MAX_METADATA_BYTES: usize = 512 * 1024;

pub struct Draft {
    pub table: String,
    pub columns: Vec<String>,
    pub filters: Vec<Filter>,
    pub order: Vec<Sort>,
    pub limit: u32,
}

impl Draft {
    /// A v1 draft is exactly one JSON array:
    /// `["FORMA-SQLITE-SELECT",1,table,columns,filters,order,limit]`.
    /// Filters are `[operator,column,value]` or `[null-test,column]`; sort
    /// terms are `[column,"asc"|"desc"]`. There are no free-form object keys.
    pub fn from_json(bytes: &[u8]) -> Result<Self> {
        if bytes.len() > MAX_DRAFT_BYTES {
            return Err(Error::Invalid("SQLite SELECT draft exceeds 32 KiB"));
        }
        let parsed: Value = serde_json::from_slice(bytes)
            .map_err(|_| Error::Invalid("invalid SQLite SELECT draft JSON"))?;
        let [tag, version, table, columns, filters, order, limit] = array(&parsed)? else {
            return Err(BAD_DRAFT);
        };
        if tag.as_str() != Some("FORMA-SQLITE-SELECT") || version.as_u64() != Some(1) {
            return Err(Error::Invalid(
                "unsupported SQLite SELECT draft format/version",
            ));
        }
        let columns = array(columns)?;
        let filters = array(filters)?;
        let order = array(order)?;
        validate_counts(columns.len(), filters.len(), order.len())?;
        let limit = limit
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .ok_or(BAD_LIMIT)?;
        let draft = Self {
            table: string(table)?.to_owned(),
            columns: columns
                .iter()
                .map(|name| Ok(string(name)?.to_owned()))
                .collect::<Result<_>>()?,
            filters: filters.iter().map(Filter::parse).collect::<Result<_>>()?,
            order: order.iter().map(Sort::parse).collect::<Result<_>>()?,
            limit,
        };
        draft.validate()?;
        Ok(draft)
    }

    fn validate(&self) -> Result<()> {
        if !inspector::valid_table_name(&self.table) {
            return Err(Error::Invalid(
                "expected an exact ordinary SQLite table name",
            ));
        }
        validate_counts(self.columns.len(), self.filters.len(), self.order.len())?;
        if !(1..=MAX_SELECT_ROWS).contains(&self.limit) {
            return Err(BAD_LIMIT);
        }
        validate_names(self.columns.iter().map(String::as_str))?;
        validate_names(self.order.iter().map(|term| term.column.as_str()))?;
        let mut bytes = 0;
        for filter in &self.filters {
            validate_name(filter.column())?;
            if let Filter::Compare { value, .. } = filter {
                bytes += match value {
                    Cell::Null => {
                        return Err(Error::Invalid(
                            "use an explicit NULL test, not a NULL comparison",
                        ))
                    }
                    Cell::Real(value) if !value.is_finite() => {
                        return Err(Error::Invalid("SELECT filter REAL must be finite"))
                    }
                    Cell::InvalidText(value)
                        if value.len() <= MAX_BINDING_BYTES
                            && std::str::from_utf8(value).is_ok() =>
                    {
                        return Err(Error::Invalid(
                            "text-bytes binding must be non-UTF-8 SQLite TEXT",
                        ));
                    }
                    Cell::Text(value) => value.len().min(MAX_BINDING_BYTES + 1),
                    Cell::InvalidText(value) | Cell::Blob(value) => {
                        value.len().min(MAX_BINDING_BYTES + 1)
                    }
                    Cell::Integer(_) | Cell::Real(_) => 8,
                };
                if bytes > MAX_BINDING_BYTES {
                    return Err(Error::Invalid(
                        "SQLite SELECT binding budget exceeds 16 KiB",
                    ));
                }
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Comparison {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}
impl Comparison {
    fn parse(token: &str) -> Result<Self> {
        match token {
            "eq" => Ok(Self::Eq),
            "ne" => Ok(Self::Ne),
            "lt" => Ok(Self::Lt),
            "le" => Ok(Self::Le),
            "gt" => Ok(Self::Gt),
            "ge" => Ok(Self::Ge),
            _ => Err(Error::Invalid(
                "unsupported SQLite SELECT comparison operator",
            )),
        }
    }
    fn sql(self) -> &'static str {
        match self {
            Self::Eq => "=",
            Self::Ne => "<>",
            Self::Lt => "<",
            Self::Le => "<=",
            Self::Gt => ">",
            Self::Ge => ">=",
        }
    }
}

pub enum Filter {
    Compare {
        column: String,
        op: Comparison,
        value: Cell,
    },
    IsNull(String),
    IsNotNull(String),
}
impl Filter {
    fn parse(value: &Value) -> Result<Self> {
        match array(value)? {
            [op, name] => match string(op)? {
                "is_null" => Ok(Self::IsNull(string(name)?.to_owned())),
                "is_not_null" => Ok(Self::IsNotNull(string(name)?.to_owned())),
                _ => Err(BAD_DRAFT),
            },
            [op, name, value] => Ok(Self::Compare {
                column: string(name)?.to_owned(),
                op: Comparison::parse(string(op)?)?,
                value: typed_json::parse_query_value(value)?,
            }),
            _ => Err(BAD_DRAFT),
        }
    }
    fn column(&self) -> &str {
        match self {
            Self::Compare { column, .. } | Self::IsNull(column) | Self::IsNotNull(column) => column,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Ascending,
    Descending,
}
impl Direction {
    fn sql(self) -> &'static str {
        match self {
            Self::Ascending => "ASC",
            Self::Descending => "DESC",
        }
    }
}

pub struct Sort {
    pub column: String,
    pub direction: Direction,
}
impl Sort {
    fn parse(value: &Value) -> Result<Self> {
        let [column, direction] = array(value)? else {
            return Err(BAD_DRAFT);
        };
        let direction = match string(direction)? {
            "asc" => Direction::Ascending,
            "desc" => Direction::Descending,
            _ => return Err(Error::Invalid("unsupported SQLite SELECT sort direction")),
        };
        Ok(Self {
            column: string(column)?.to_owned(),
            direction,
        })
    }
}

/// The verified template and explicitly retrievable in-memory bindings. It is
/// not an execution token: a future execution path must reverify the selected
/// database/schema and obtain separate authorization.
pub struct Preview {
    sql: String,
    values: Vec<Cell>,
    document: Vec<u8>,
}
impl fmt::Debug for Preview {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.debug_struct("SelectPreview")
            .field("binding_count", &self.values.len())
            .finish_non_exhaustive()
    }
}
impl Preview {
    pub fn sql_template(&self) -> &str {
        &self.sql
    }
    /// Values are private to the caller; neither this type's `Debug` nor the
    /// exported preview JSON includes them or an expanded SQL statement.
    pub fn bindings(&self) -> &[Cell] {
        &self.values
    }
    pub fn write_json(&self, mut out: impl Write) -> io::Result<()> {
        out.write_all(&self.document)
    }
}

impl SqliteSession {
    /// Validate metadata and prepare the generated SELECT under the existing
    /// read-only authorizer. The SELECT is never bound, stepped, or executed.
    pub fn preview_select(&self, draft: &Draft) -> Result<Preview> {
        draft.validate()?;
        let deadline = Instant::now() + DEADLINE;
        let mut budget = Budget::bounded(1 + MAX_COLUMNS, MAX_METADATA_BYTES, deadline);
        inspector::with_snapshot(self, deadline, |db| {
            let (class, columns) = {
                let _scope = self
                    .gate
                    .enter_with_checks(Mode::Catalog, Some(deadline), CHECKS);
                let class = inspector::table_class(db, &draft.table, &mut budget)?;
                let columns = inspector::columns(db, &draft.table, class.width, &mut budget)?;
                (class, columns)
            };
            let preview = render(draft, &class, &columns)?;
            {
                let _scope = self
                    .gate
                    .enter_with_checks(Mode::Read, Some(deadline), CHECKS);
                let stmt = read_statement(db, preview.sql_template())?;
                if stmt.is_explain() != 0
                    || stmt.parameter_count() != preview.values.len()
                    || stmt.column_count() != draft.columns.len()
                {
                    return Err(Error::Invalid("SQLite SELECT preview verification failed"));
                }
            }
            budget.check()?;
            Ok(preview)
        })
        .map_err(inspector::safe_error)
    }
}

const BAD_DRAFT: Error = Error::Invalid("invalid SQLite SELECT draft shape");
const BAD_LIMIT: Error = Error::Invalid("SQLite SELECT row limit must be an integer from 1 to 128");

fn array(value: &Value) -> Result<&[Value]> {
    value.as_array().map(Vec::as_slice).ok_or(BAD_DRAFT)
}
fn string(value: &Value) -> Result<&str> {
    value.as_str().ok_or(BAD_DRAFT)
}
fn validate_counts(projection: usize, filters: usize, order: usize) -> Result<()> {
    if !(1..=MAX_PROJECTION).contains(&projection)
        || filters > MAX_FILTERS
        || order > MAX_SORT_TERMS
    {
        return Err(Error::Invalid(
            "SQLite SELECT needs 1–48 columns, at most 16 filters and 16 sort terms",
        ));
    }
    Ok(())
}
fn validate_name(name: &str) -> Result<()> {
    if name.is_empty() || name.len() > MAX_NAME_BYTES || name.contains('\0') {
        return Err(Error::Invalid("invalid SQLite SELECT column name"));
    }
    Ok(())
}
fn validate_names<'a>(names: impl Iterator<Item = &'a str>) -> Result<()> {
    let mut seen = BTreeSet::new();
    for name in names {
        validate_name(name)?;
        if !seen.insert(name) {
            return Err(Error::Invalid(
                "duplicate SQLite SELECT projection or sort column",
            ));
        }
    }
    Ok(())
}
fn declared_column(columns: &[CatalogColumn], name: &str) -> Result<String> {
    let exact = columns
        .iter()
        .find(|c| c.info.name == name && c.kind == "ordinary")
        .ok_or(Error::Invalid(
            "SELECT column not found or is generated/hidden",
        ))?;
    Ok(qualified_column(&exact.info.name))
}
fn qualified_column(name: &str) -> String {
    format!("\"t\".{}", quote(name))
}

fn tie_break(class: &TableClass, columns: &[CatalogColumn]) -> Result<(&'static str, Vec<String>)> {
    if class.without_rowid {
        let mut keys = columns
            .iter()
            .filter(|c| c.info.primary_key_position != 0)
            .collect::<Vec<_>>();
        keys.sort_unstable_by_key(|c| c.info.primary_key_position);
        if keys.is_empty()
            || keys.iter().enumerate().any(|(i, c)| {
                c.kind != "ordinary"
                    || !c.info.not_null
                    || c.info.primary_key_position as usize != i + 1
            })
        {
            return Err(Error::Invalid(
                "no supported stable SQLite SELECT primary-key order",
            ));
        }
        // BINARY never merges distinct text bytes even if a PK key overrides
        // the column's default collation. Preserve stable tie-breaking when
        // the explicit ordering compares otherwise equal values.
        Ok((
            "primary_key",
            keys.iter()
                .map(|c| format!("{} COLLATE BINARY ASC", qualified_column(&c.info.name)))
                .collect(),
        ))
    } else {
        let key = ["rowid", "_rowid_", "oid"]
            .into_iter()
            .find(|alias| {
                !columns
                    .iter()
                    .any(|c| c.info.name.eq_ignore_ascii_case(alias))
            })
            .ok_or(Error::Invalid(
                "SQLite rowid is hidden; preview needs a stable order",
            ))?;
        Ok(("rowid", vec![format!("{} ASC", qualified_column(key))]))
    }
}

fn render(draft: &Draft, class: &TableClass, columns: &[CatalogColumn]) -> Result<Preview> {
    let projection = draft
        .columns
        .iter()
        .map(|name| declared_column(columns, name))
        .collect::<Result<Vec<_>>>()?;
    let mut sql = format!(
        "SELECT {} FROM main.{} AS \"t\"",
        projection.join(", "),
        quote(&draft.table)
    );
    let mut values = Vec::with_capacity(draft.filters.len() + 1);
    let mut clauses = Vec::with_capacity(draft.filters.len());
    for filter in &draft.filters {
        let column = declared_column(columns, filter.column())?;
        clauses.push(match filter {
            Filter::Compare { op, value, .. } => {
                values.push(value.clone());
                format!("{} {} ?{}", column, op.sql(), values.len())
            }
            Filter::IsNull(_) => format!("{column} IS NULL"),
            Filter::IsNotNull(_) => format!("{column} IS NOT NULL"),
        });
    }
    if !clauses.is_empty() {
        sql.push_str(" WHERE ");
        sql.push_str(&clauses.join(" AND "));
    }
    let mut order = draft
        .order
        .iter()
        .map(|term| {
            Ok(format!(
                "{} {}",
                declared_column(columns, &term.column)?,
                term.direction.sql()
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    let (stable_by, keys) = tie_break(class, columns)?;
    order.extend(keys);
    sql.push_str(" ORDER BY ");
    sql.push_str(&order.join(", "));
    values.push(Cell::Integer(draft.limit.into()));
    sql.push_str(&format!(" LIMIT ?{}", values.len()));
    if sql.len() > MAX_SQL_BYTES {
        return Err(Error::Invalid("SQLite SELECT template exceeds 64 KiB"));
    }
    let descriptors = values
        .iter()
        .enumerate()
        .map(|(i, value)| {
            let role = if i + 1 == values.len() {
                "limit"
            } else {
                "filter"
            };
            json!({"slot":i+1,"type":value_type(value),"role":role})
        })
        .collect::<Vec<_>>();
    let document = serde_json::to_vec(&json!({
        "format":"forma-sqlite-select-preview", "version":1, "sql":sql, "executed":false,
        "bindings":descriptors, "limit":draft.limit, "stable_by":stable_by
    }))
    .map_err(|_| Error::Invalid("could not encode SQLite SELECT preview"))?;
    if document.len() + 1 > MAX_PREVIEW_BYTES {
        return Err(Error::Invalid("SQLite SELECT preview exceeds 64 KiB"));
    }
    Ok(Preview {
        sql,
        values,
        document,
    })
}

fn value_type(value: &Cell) -> &'static str {
    match value {
        Cell::Null => "null",
        Cell::Integer(_) => "integer",
        Cell::Real(_) => "real",
        Cell::Text(_) => "text",
        Cell::InvalidText(_) => "text-bytes",
        Cell::Blob(_) => "blob",
    }
}
