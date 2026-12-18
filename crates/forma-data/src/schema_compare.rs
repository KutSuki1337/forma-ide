//! Bounded comparison of supported SQLite catalog metadata. Separate read
//! snapshots, no SQL execution supplied by a caller, no attached database,
//! and no claim of equivalence for uninspected definitions.
use crate::policy::Mode;
use crate::table_inspector::{self as inspector, Budget, IndexTarget, CHECKS};
use crate::{read_statement, Error, Result, SqliteSession};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write};
use std::time::{Duration, Instant};

pub const MAX_COMPARE_ROWS: usize = 4_096;
pub const MAX_COMPARE_BYTES: usize = 512 * 1_024;
pub const MAX_COMPARE_DURATION: Duration = Duration::from_secs(5);
const MAX_TABLES_PER_SIDE: usize = 128;
const MIN_REPORT_BYTES: usize = 256;

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Total catalog rows across both files, including terms and FK parts.
    pub max_rows: usize,
    /// Limit for collected catalog text and for the complete JSON plus CLI LF.
    pub max_bytes: usize,
    pub timeout: Duration,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            max_rows: MAX_COMPARE_ROWS,
            max_bytes: MAX_COMPARE_BYTES,
            timeout: MAX_COMPARE_DURATION,
        }
    }
}

/// The format is versioned. An empty `tables` delta means only that the
/// supported metadata matched; `unsupported` and `not_compared` still apply.
#[derive(Debug)]
pub struct Report(Vec<u8>);
impl Report {
    pub fn json(&self) -> &[u8] {
        &self.0
    }
    pub fn write_json(&self, mut out: impl Write) -> io::Result<()> {
        out.write_all(self.json())
    }
}

/// Before → after, each from its own read snapshot. The databases are never
/// attached to one another; the snapshots are not a cross-file atomic capture.
/// Failure never returns a truncated diff.
pub fn compare(before: &SqliteSession, after: &SqliteSession, limits: Limits) -> Result<Report> {
    if !(1..=MAX_COMPARE_ROWS).contains(&limits.max_rows)
        || !(MIN_REPORT_BYTES..=MAX_COMPARE_BYTES).contains(&limits.max_bytes)
        || limits.timeout.is_zero()
        || limits.timeout > MAX_COMPARE_DURATION
    {
        return Err(Error::Invalid(
            "SQLite schema comparison limits outside supported bounds",
        ));
    }
    let mut budget = Budget::bounded(
        limits.max_rows,
        limits.max_bytes,
        Instant::now() + limits.timeout,
    );
    let before = read_catalog(before, &mut budget).map_err(inspector::safe_error)?;
    let after = read_catalog(after, &mut budget).map_err(inspector::safe_error)?;
    budget.check()?;
    let doc = diff(&before, &after);
    let bytes = serde_json::to_vec(&doc)
        .map_err(|_| Error::Invalid("could not encode SQLite schema comparison"))?;
    if bytes.len() + 1 > limits.max_bytes {
        return Err(Error::Invalid(
            "SQLite schema comparison byte limit exceeded",
        ));
    }
    budget.check()?;
    Ok(Report(bytes))
}

const BAD_CATALOG: Error = Error::Invalid("unexpected SQLite schema comparison metadata");
type Named = BTreeMap<String, Value>;

#[derive(Default)]
struct Catalog {
    tables: BTreeMap<String, Table>,
    unsupported: Vec<Notice>,
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Notice {
    kind: &'static str,
    table: Option<String>,
    name: String,
}
impl Notice {
    fn json(&self) -> Value {
        json!({"kind": self.kind, "table": self.table, "name": self.name})
    }
}

struct Table {
    strict: bool,
    without_rowid: bool,
    columns: Named,
    indexes: Named,
    foreign: Foreign,
}
impl Table {
    fn json(&self, name: &str) -> Value {
        let mut columns = self.columns.values().collect::<Vec<_>>();
        columns.sort_unstable_by_key(|column| column["position"].as_u64().unwrap_or_default());
        json!({
            "name":name, "strict":self.strict, "without_rowid":self.without_rowid,
            "columns":columns, "indexes":self.indexes.values().collect::<Vec<_>>(),
            "foreign_keys":self.foreign.iter().flat_map(|(key, group)| group.iter().map(|action| key.json(action))).collect::<Vec<_>>()
        })
    }
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Link {
    table: String,
    columns: Vec<(String, Option<String>)>,
}
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct Actions {
    delete: String,
    update: String,
    match_mode: String,
}
impl Link {
    fn json(&self, action: &Actions) -> Value {
        json!({"references_table":self.table, "on_delete":action.delete, "on_update":action.update, "match":action.match_mode,
            "columns":self.columns.iter().enumerate().map(|(i,(from,to))| json!({"position":i,"from":from,"to":to})).collect::<Vec<_>>()})
    }
}
type Foreign = BTreeMap<Link, Vec<Actions>>;

fn read_catalog(session: &SqliteSession, budget: &mut Budget) -> Result<Catalog> {
    inspector::with_snapshot(session, budget.deadline, |db| {
        let mut catalog = Catalog::default();
        {
            let _scope = session
                .gate
                .enter_with_checks(Mode::Read, Some(budget.deadline), CHECKS);
            // Charge the catalog objects before SQLite's direct table_list
            // materializes its result. Do not copy the schema SQL column.
            let mut statement =
                read_statement(db, "SELECT type, name, tbl_name FROM main.sqlite_schema")?;
            let mut rows = statement.query([])?;
            while let Some(row) = rows.next()? {
                budget.row()?;
                if budget.text(row, "type")? == "trigger" {
                    catalog.unsupported.push(Notice {
                        kind: "trigger",
                        table: Some(budget.text(row, "tbl_name")?),
                        name: budget.text(row, "name")?,
                    });
                }
            }
        }
        {
            let _scope =
                session
                    .gate
                    .enter_with_checks(Mode::Catalog, Some(budget.deadline), CHECKS);
            for inspector::CatalogTable { name, kind, class } in
                inspector::table_inventory(db, budget)?
            {
                if let Some(class) = class {
                    if catalog.tables.len() == MAX_TABLES_PER_SIDE {
                        return Err(Error::Invalid(
                            "too many SQLite tables in schema comparison",
                        ));
                    }
                    let detail = table(
                        db,
                        &name,
                        class.width,
                        class.strict,
                        class.without_rowid,
                        &mut catalog.unsupported,
                        budget,
                    )?;
                    if catalog.tables.insert(name, detail).is_some() {
                        return Err(BAD_CATALOG);
                    }
                } else {
                    catalog.unsupported.push(Notice {
                        kind,
                        table: None,
                        name,
                    });
                }
            }
        }
        catalog.unsupported.sort_unstable();
        catalog.unsupported.dedup();
        Ok(catalog)
    })
}

fn table(
    db: &Connection,
    name: &str,
    width: usize,
    strict: bool,
    without_rowid: bool,
    unsupported: &mut Vec<Notice>,
    budget: &mut Budget,
) -> Result<Table> {
    let mut columns = BTreeMap::new();
    for inspector::CatalogColumn {
        info: col,
        position,
        kind,
    } in inspector::columns(db, name, width, budget)?
    {
        if col.has_default {
            note(unsupported, name, &col.name, "column_default_value");
        }
        match kind {
            "ordinary" => (),
            "unsupported_column_kind" => note(unsupported, name, &col.name, kind),
            _ => note(unsupported, name, &col.name, "generated_expression"),
        }
        columns.insert(
            col.name.clone(),
            json!({
                "name":col.name, "position":position, "declared_type":col.declared_type,
                "affinity":col.affinity(strict), "not_null":col.not_null,
                "primary_key_position":col.primary_key_position, "has_default":col.has_default,
                "kind":kind
            }),
        );
    }
    let mut indexes = BTreeMap::new();
    for index in inspector::indexes(db, name, budget)? {
        if index.partial {
            note(unsupported, name, &index.name, "partial_index_predicate");
        }
        if index
            .terms
            .iter()
            .any(|term| term.target == IndexTarget::Expression)
        {
            note(unsupported, name, &index.name, "index_expression");
        }
        let metadata = index.json();
        if indexes.insert(index.name, metadata).is_some() {
            return Err(BAD_CATALOG);
        }
    }
    let mut foreign: Foreign = BTreeMap::new();
    for key in inspector::foreign_keys(db, name, budget)? {
        // PRAGMA IDs reflect declaration order, not identity. Normalize by
        // reference table and ordered link columns, then compare action multisets.
        let link = Link {
            table: key.references_table,
            columns: key
                .columns
                .into_iter()
                .map(|col| (col.from, col.to))
                .collect(),
        };
        foreign.entry(link).or_default().push(Actions {
            delete: key.on_delete,
            update: key.on_update,
            match_mode: key.match_mode,
        });
    }
    for group in foreign.values_mut() {
        group.sort_unstable();
    }
    Ok(Table {
        strict,
        without_rowid,
        columns,
        indexes,
        foreign,
    })
}

fn note(notes: &mut Vec<Notice>, table: &str, name: &str, kind: &'static str) {
    notes.push(Notice {
        kind,
        table: Some(table.to_owned()),
        name: name.to_owned(),
    });
}

#[derive(Default)]
struct Delta {
    added: Vec<Value>,
    removed: Vec<Value>,
    changed: Vec<Value>,
}
impl Delta {
    fn empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty() && self.changed.is_empty()
    }
    fn json(self) -> Value {
        json!({"added":self.added,"removed":self.removed,"changed":self.changed})
    }
}

fn diff(before: &Catalog, after: &Catalog) -> Value {
    let mut tables = Delta::default();
    for name in before
        .tables
        .keys()
        .chain(after.tables.keys())
        .collect::<BTreeSet<_>>()
    {
        match (before.tables.get(name), after.tables.get(name)) {
            (None, Some(b)) => tables.added.push(b.json(name)),
            (Some(a), None) => tables.removed.push(a.json(name)),
            (Some(a), Some(b)) => {
                let columns = named_delta(&a.columns, &b.columns);
                let indexes = named_delta(&a.indexes, &b.indexes);
                let foreign_keys = fk_delta(&a.foreign, &b.foreign);
                let mut properties = serde_json::Map::new();
                for (field, old, new) in [
                    ("strict", a.strict, b.strict),
                    ("without_rowid", a.without_rowid, b.without_rowid),
                ] {
                    if old != new {
                        properties.insert(field.into(), json!({"before":old,"after":new}));
                    }
                }
                if !properties.is_empty()
                    || !columns.empty()
                    || !indexes.empty()
                    || !foreign_keys.empty()
                {
                    tables.changed.push(
                        json!({"name":name,"properties":properties,"columns":columns.json(),
                        "indexes":indexes.json(),"foreign_keys":foreign_keys.json()}),
                    );
                }
            }
            (None, None) => unreachable!("name came from one catalog"),
        }
    }
    // The following does NOT imply database or schema equivalence: arbitrary
    // table/index definitions, CHECKs, defaults, etc. were not compared.
    let status = if tables.empty() {
        "no_supported_differences"
    } else {
        "supported_differences"
    };
    json!({
        "format":"forma-sqlite-schema-diff", "version":1, "schema":"main", "status":status,
        "schema_equivalence":"not_assessed",
        "not_compared":["raw_ddl", "check_constraints", "column_collations", "default_values",
                        "generated_expressions", "index_expressions", "partial_index_predicates",
                        "foreign_key_deferral_or_validation", "table_rows"],
        "unsupported":{
            "before":before.unsupported.iter().map(Notice::json).collect::<Vec<_>>(),
            "after":after.unsupported.iter().map(Notice::json).collect::<Vec<_>>()
        },
        "tables":tables.json()
    })
}

fn fields(before: &Value, after: &Value) -> Vec<String> {
    match (before.as_object(), after.as_object()) {
        (Some(a), Some(b)) => a
            .keys()
            .chain(b.keys())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .filter(|field| a.get(*field) != b.get(*field))
            .cloned()
            .collect(),
        _ => Vec::new(),
    }
}

fn named_delta(before: &Named, after: &Named) -> Delta {
    let mut delta = Delta::default();
    for name in before.keys().chain(after.keys()).collect::<BTreeSet<_>>() {
        match (before.get(name), after.get(name)) {
            (None, Some(b)) => delta.added.push(b.clone()),
            (Some(a), None) => delta.removed.push(a.clone()),
            (Some(a), Some(b)) if a != b => delta
                .changed
                .push(json!({"name":name,"fields":fields(a,b),"before":a,"after":b})),
            _ => (),
        }
    }
    delta
}

fn fk_delta(before: &Foreign, after: &Foreign) -> Delta {
    let mut delta = Delta::default();
    for link in before.keys().chain(after.keys()).collect::<BTreeSet<_>>() {
        let a = before.get(link).map_or([].as_slice(), Vec::as_slice);
        let b = after.get(link).map_or([].as_slice(), Vec::as_slice);
        let (old, new) = unmatched(a, b);
        let changed = old.len().min(new.len());
        for (old, new) in old[..changed].iter().zip(&new[..changed]) {
            let (old, new) = (link.json(old), link.json(new));
            delta
                .changed
                .push(json!({"fields":fields(&old,&new),"before":old,"after":new}));
        }
        delta
            .removed
            .extend(old[changed..].iter().map(|action| link.json(action)));
        delta
            .added
            .extend(new[changed..].iter().map(|action| link.json(action)));
    }
    delta
}

fn unmatched<'a, T: Ord>(a: &'a [T], b: &'a [T]) -> (Vec<&'a T>, Vec<&'a T>) {
    use std::cmp::Ordering::*;
    let (mut i, mut j) = (0, 0);
    let (mut left, mut right) = (Vec::new(), Vec::new());
    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            Less => {
                left.push(&a[i]);
                i += 1;
            }
            Greater => {
                right.push(&b[j]);
                j += 1;
            }
            Equal => {
                i += 1;
                j += 1;
            }
        }
    }
    left.extend(&a[i..]);
    right.extend(&b[j..]);
    (left, right)
}
