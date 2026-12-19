//! Offline metadata from one explicitly selected table in a strict snapshot.
//! No user rows, DDL/default/predicate text, FK target lookup or SQL input.
use crate::policy::Mode;
use crate::strict_catalog;
use crate::strict_read_only::{self as strict, Reader};
use crate::table_inspector::{self as inspector, Budget, CHECKS};
use crate::SqliteSession;
use serde_json::json;
use std::collections::BTreeSet;
use std::fmt;
use std::io::{self, Read, Write};
use std::path::Path;
use std::time::{Duration, Instant};

const MAX_DRAFT_BYTES: usize = 32 * 1024;
const MAX_OUTPUT_BYTES: usize = 64 * 1024;
const MAX_COLUMNS: usize = 256;
const MAX_FIELD_BYTES: usize = 1024;
const DEADLINE: Duration = Duration::from_secs(3);
const LIMIT: &str = "SQLite strict table relationships limit exceeded";
const MISMATCH: &str = "SQLite strict table relationships selection no longer matches";
const BAD_METADATA: crate::Error = crate::Error::Invalid("unexpected SQLite relationship metadata");

/// Static refusal only. No path, input string, value, SQL, or native message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    SelectionMismatch,
    Snapshot(strict_catalog::Error),
}
impl Error {
    pub fn code(self) -> &'static str {
        match self {
            Self::SelectionMismatch => "selection_mismatch",
            Self::Snapshot(error) => error.code(),
        }
    }
    pub fn write_json(self, out: impl Write) -> io::Result<()> {
        serde_json::to_writer(out, &json!({
            "format":"forma-sqlite-strict-table-relationships-error", "version":1, "code":self.code(),
        }))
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
            strict::Error::Query(LIMIT) => Self::Snapshot(strict_catalog::Error::LimitsExceeded),
            other => Self::Snapshot(other.into()),
        }
    }
}

/// Exact v1 input: `["FORMA-SQLITE-TABLE-RELATIONSHIPS",1,"table",[["column","type"],...]]`.
/// Full ordered catalog shape only, with no free-form SQL or options.
pub struct Draft {
    table: String,
    columns: Vec<(String, String)>,
}
impl Draft {
    pub fn read_json(input: impl Read) -> Result<Self, Error> {
        let invalid = Error::Snapshot(strict_catalog::Error::InvalidArguments);
        let limit = Error::Snapshot(strict_catalog::Error::LimitsExceeded);
        let mut bytes = Vec::new();
        input
            .take((MAX_DRAFT_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(|_| invalid)?;
        if bytes.len() > MAX_DRAFT_BYTES {
            return Err(limit);
        }
        let (tag, version, table, columns): (String, u64, String, Vec<(String, String)>) =
            serde_json::from_slice(&bytes).map_err(|_| invalid)?;
        if tag != "FORMA-SQLITE-TABLE-RELATIONSHIPS"
            || version != 1
            || !inspector::valid_table_name(&table)
            || columns.is_empty()
        {
            return Err(invalid);
        }
        if columns.len() > MAX_COLUMNS {
            return Err(limit);
        }
        let mut names = BTreeSet::new();
        for (name, ty) in &columns {
            if name.len() > MAX_FIELD_BYTES || ty.len() > MAX_FIELD_BYTES {
                return Err(limit);
            }
            if name.contains('\0') || ty.contains('\0') || !names.insert(name.to_ascii_lowercase())
            {
                return Err(invalid);
            }
        }
        Ok(Self { table, columns })
    }
}

/// One complete frame, only after the standalone source was rechecked.
pub struct Relationships(Vec<u8>);
impl Relationships {
    pub fn read_snapshot(path: impl AsRef<Path>, draft: &Draft) -> Result<Self, Error> {
        let deadline = Instant::now() + DEADLINE;
        let path = path.as_ref();
        let reader = Reader::open_with(path, strict_catalog::configure)?;
        if !reader.source().still_selected(path) {
            return Err(strict::Error::Changed.into());
        }
        let result = reader.read(|session| {
            inspect(session, draft, deadline).map_err(strict_catalog::map_schema_limit)
        });
        if !reader.source().still_selected(path) {
            return Err(strict::Error::Changed.into());
        }
        result.map_err(Error::from)
    }

    pub fn write_json(&self, mut out: impl Write) -> io::Result<()> {
        out.write_all(&self.0)
    }
}

fn inspect(
    session: &SqliteSession,
    draft: &Draft,
    deadline: Instant,
) -> crate::Result<Relationships> {
    let mut budget = Budget::bounded(strict_catalog::MAX_CATALOG_ROWS, MAX_OUTPUT_BYTES, deadline);
    budget.check()?;
    let (indexes, foreign_keys) = inspector::with_snapshot(session, deadline, |db| {
        let names = strict_catalog::physical_table_names(session, db, &mut budget, deadline)?;
        if names.binary_search(&draft.table).is_err() {
            return Err(crate::Error::Invalid(MISMATCH));
        }
        let _scope = session
            .gate
            .enter_with_checks(Mode::Catalog, Some(deadline), CHECKS);
        let columns = inspector::physical_column_structure(db, &draft.table, &mut budget)?;
        if columns.iter().any(|c| c.kind == "unsupported_column_kind") {
            return Err(BAD_METADATA);
        }
        if !columns
            .iter()
            .map(|c| (&c.info.name, &c.info.declared_type))
            .eq(draft.columns.iter().map(|(name, ty)| (name, ty)))
        {
            return Err(crate::Error::Invalid(MISMATCH));
        }
        inspector::physical_relationships(db, &draft.table, &mut budget)
    })?;
    let wire = serde_json::to_vec(&json!({
        "format":"forma-sqlite-strict-table-relationships", "version":1, "schema":"main",
        "table":draft.table,
        "columns":draft.columns.iter().map(|(name, ty)| json!({"name":name,"declared_type":ty})).collect::<Vec<_>>(),
        "indexes":indexes.iter().map(inspector::Index::json).collect::<Vec<_>>(),
        "foreign_keys":foreign_keys.iter().map(inspector::ForeignKey::json).collect::<Vec<_>>(),
    })).map_err(|_| BAD_METADATA)?;
    if wire.len() + 1 > MAX_OUTPUT_BYTES {
        return Err(crate::Error::Invalid(LIMIT));
    }
    budget.check()?;
    Ok(Relationships(wire))
}
