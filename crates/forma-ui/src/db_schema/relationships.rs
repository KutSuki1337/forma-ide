//! Exact metadata protocol; no free-form SQL, raw definitions or user rows.
use super::{
    frame, run_state, write_selection, Column, Failure, Object, RejectionCode, Table, LIMIT,
    MAX_COLUMNS, MAX_ERROR, MAX_FIELD,
};
use forma_tools::{CommandSpec, RunResult};
use serde::{Deserialize, Deserializer};
use std::{ffi::OsStr, io::Write, path::Path};

const MAX_FRAME: usize = 64 * 1024;
const MAX_ENTRIES: usize = 1024;
const FORMAT: &str = "forma-sqlite-strict-table-relationships";
const ERROR_FORMAT: &str = "forma-sqlite-strict-table-relationships-error";

pub(super) fn write_draft(table: &Table, out: impl Write) -> Option<()> {
    write_selection(table, out, "FORMA-SQLITE-TABLE-RELATIONSHIPS", MAX_COLUMNS)
}

pub(super) struct Request {
    table: Table,
    bytes: Vec<u8>,
}
impl Request {
    pub(super) fn new(table: &Table) -> Option<Self> {
        let mut bytes = Vec::new();
        write_draft(table, &mut bytes)?;
        Some(Self {
            table: table.clone(),
            bytes,
        })
    }
    pub(super) fn command(&self, worker: &Path, snapshot: &Path) -> Option<CommandSpec> {
        CommandSpec::new(worker)
            .args([
                OsStr::new("--strict-read-only"),
                snapshot.as_os_str(),
                OsStr::new("table-relationships"),
                OsStr::new("-"),
            ])
            .cwd(worker.parent()?)
            .capture_limit(MAX_FRAME)
            .timeout(LIMIT)
            .stdin_bytes(&self.bytes)
            .ok()
    }
    pub(super) fn response(&self, raw: RunResult) -> Result<Report, Failure> {
        run_state(&raw, self.bytes.len())?;
        match raw.exit_code {
            Some(0) if raw.stderr.is_empty() => decode(&raw.stdout, &self.table),
            Some(1) if raw.stdout.is_empty() => Err(reject(&raw.stderr)?),
            _ => Err(Failure::InvalidReply),
        }
    }
}

// A nullable value still requires an explicitly present field.
fn nullable<'de, T: Deserialize<'de>, D: Deserializer<'de>>(d: D) -> Result<Option<T>, D::Error> {
    Option::<T>::deserialize(d)
}
fn field(s: &str) -> bool {
    s.len() <= MAX_FIELD && !s.contains('\0')
}
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Origin {
    CreateIndex,
    UniqueConstraint,
    PrimaryKey,
}
impl Origin {
    pub(crate) fn label(&self) -> &'static str {
        match self {
            Self::CreateIndex => "CREATE INDEX",
            Self::UniqueConstraint => "UNIQUE",
            Self::PrimaryKey => "PRIMARY KEY",
        }
    }
}
#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TermKind {
    Column,
    Rowid,
    Expression,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Term {
    pub(crate) position: usize,
    pub(crate) kind: TermKind,
    column_id: i32,
    #[serde(deserialize_with = "nullable")]
    pub(crate) name: Option<String>,
    pub(crate) key: bool,
    pub(crate) descending: bool,
    #[serde(deserialize_with = "nullable")]
    pub(crate) collation: Option<String>,
}
impl Term {
    fn valid(&self, pos: usize, selected: &Table) -> bool {
        if self.position != pos || self.collation.as_deref().is_some_and(|s| !field(s)) {
            return false;
        }
        match (self.kind, self.column_id, self.name.as_deref()) {
            (TermKind::Column, id, Some(name)) => usize::try_from(id)
                .ok()
                .and_then(|id| selected.columns.get(id))
                .is_some_and(|c| c.name == name),
            (TermKind::Rowid, -1, None) | (TermKind::Expression, -2, None) => true,
            _ => false,
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Index {
    pub(crate) name: String,
    pub(crate) unique: bool,
    pub(crate) partial: bool,
    pub(crate) origin: Origin,
    terms: Vec<Object<Term>>,
}
#[derive(Deserialize)]
pub(crate) enum KeyAction {
    #[serde(rename = "NO ACTION")]
    NoAction,
    #[serde(rename = "RESTRICT")]
    Restrict,
    #[serde(rename = "CASCADE")]
    Cascade,
    #[serde(rename = "SET NULL")]
    SetNull,
    #[serde(rename = "SET DEFAULT")]
    SetDefault,
}
impl KeyAction {
    pub(crate) fn label(&self) -> &'static str {
        match self {
            Self::NoAction => "NO ACTION",
            Self::Restrict => "RESTRICT",
            Self::Cascade => "CASCADE",
            Self::SetNull => "SET NULL",
            Self::SetDefault => "SET DEFAULT",
        }
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct KeyColumn {
    pub(crate) position: usize,
    pub(crate) from: String,
    #[serde(deserialize_with = "nullable")]
    pub(crate) to: Option<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ForeignKey {
    id: u32,
    pub(crate) references_table: String,
    pub(crate) on_update: KeyAction,
    pub(crate) on_delete: KeyAction,
    #[serde(rename = "match")]
    match_mode: String,
    columns: Vec<Object<KeyColumn>>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Body {
    format: String,
    version: u16,
    schema: String,
    table: String,
    columns: Vec<Object<Column>>,
    indexes: Vec<Object<Index>>,
    foreign_keys: Vec<Object<ForeignKey>>,
}

pub struct Report {
    indexes: Vec<Object<Index>>,
    foreign_keys: Vec<Object<ForeignKey>>,
    entries: usize,
}
pub(crate) enum Entry<'a> {
    Indexes(usize),
    Index(&'a Index),
    Term(&'a Term),
    ForeignKeys(usize),
    ForeignKey(&'a ForeignKey),
    Update(&'a KeyAction),
    Delete(&'a KeyAction),
    KeyColumn(&'a KeyColumn),
}
impl Report {
    pub(super) fn len(&self) -> usize {
        self.entries
    }
    pub(crate) fn lines(&self) -> impl Iterator<Item = Entry<'_>> {
        use std::iter::once;
        once(Entry::Indexes(self.indexes.len()))
            .chain(self.indexes.iter().flat_map(|Object(i)| {
                once(Entry::Index(i)).chain(i.terms.iter().map(|Object(t)| Entry::Term(t)))
            }))
            .chain(once(Entry::ForeignKeys(self.foreign_keys.len())))
            .chain(self.foreign_keys.iter().flat_map(|Object(k)| {
                [
                    Entry::ForeignKey(k),
                    Entry::Update(&k.on_update),
                    Entry::Delete(&k.on_delete),
                ]
                .into_iter()
                .chain(k.columns.iter().map(|Object(c)| Entry::KeyColumn(c)))
            }))
    }
}
fn decode(raw: &[u8], table: &Table) -> Result<Report, Failure> {
    let Object(b): Object<Body> =
        serde_json::from_slice(frame(raw, MAX_FRAME)?).map_err(|_| Failure::InvalidReply)?;
    if b.version != 1
        || b.format != FORMAT
        || b.schema != "main"
        || b.table != table.name
        || !b.columns.iter().map(|c| &c.0).eq(&table.columns)
        || b.indexes.windows(2).any(|p| p[0].0.name >= p[1].0.name)
        || b.foreign_keys.windows(2).any(|p| p[0].0.id >= p[1].0.id)
    {
        return Err(Failure::InvalidReply);
    }
    let mut consumed = 0;
    for Object(i) in &b.indexes {
        consumed += 1 + i.terms.len();
        if !field(&i.name)
            || !i.terms.iter().any(|t| t.0.key)
            || i.terms
                .iter()
                .enumerate()
                .any(|(pos, t)| !t.0.valid(pos, table))
        {
            return Err(Failure::InvalidReply);
        }
    }
    for Object(k) in &b.foreign_keys {
        consumed += k.columns.len();
        if !field(&k.references_table)
            || k.match_mode != "NONE"
            || k.columns.is_empty()
            || k.columns.iter().enumerate().any(|(pos, Object(c))| {
                c.position != pos
                    || !table
                        .columns
                        .iter()
                        .any(|col| col.name.eq_ignore_ascii_case(&c.from))
                    || c.to.as_deref().is_some_and(|s| !field(s))
            })
        {
            return Err(Failure::InvalidReply);
        }
    }
    if consumed > MAX_ENTRIES {
        return Err(Failure::LimitsExceeded);
    }
    let entries = 2 + consumed + b.foreign_keys.len() * 3;
    Ok(Report {
        indexes: b.indexes,
        foreign_keys: b.foreign_keys,
        entries,
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reject {
    format: String,
    version: u16,
    code: Code,
}
#[derive(Deserialize)]
#[serde(untagged)]
enum Code {
    SelectionMismatch(Problem),
    Snapshot(RejectionCode),
}
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Problem {
    SelectionMismatch,
}
fn reject(bytes: &[u8]) -> Result<Failure, Failure> {
    let Object(reject): Object<Reject> =
        serde_json::from_slice(frame(bytes, MAX_ERROR)?).map_err(|_| Failure::InvalidReply)?;
    if reject.version != 1 || reject.format != ERROR_FORMAT {
        return Err(Failure::InvalidReply);
    }
    Ok(match reject.code {
        Code::SelectionMismatch(Problem::SelectionMismatch) => Failure::SelectionMismatch,
        Code::Snapshot(code) => code.into(),
    })
}

#[cfg(test)]
mod tests;
