//! Read-only review of a proposed change to one explicitly selected SQLite
//! cell. No data definition, user SQL, execution or durable confirmation token.
#[cfg(target_os = "linux")]
pub mod scratch;
mod snapshot;

use crate::strict_read_only::{self as strict, Reader, Source};
use crate::table_inspector;
use crate::{typed_json, Cell, Error, Result};
use rusqlite::types::{Assign, ToSql, ValueRef};
use serde_json::{json, Value};
use std::fmt;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

pub const MAX_DRAFT_BYTES: usize = 32 * 1024;
const MAX_PREVIEW_BYTES: usize = 128 * 1024;
const MAX_INPUT_PAYLOAD: usize = 16 * 1024;
const MAX_VALUE_BYTES: usize = 8 * 1024;
const MAX_NAME_BYTES: usize = 1_024;
const MAX_KEY_PARTS: usize = 16;
const BAD_DRAFT: Error = Error::Invalid("invalid SQLite cell-edit draft shape");
const BAD_NAME: Error = Error::Invalid("expected an exact SQLite cell-edit identifier");

/// The explicitly supplied change, not SQLite output. Values are private and
/// this type's `Debug` does not expose them.
pub struct Draft {
    table: String,
    column: String,
    key: Vec<KeyPart>,
    expected: Exact,
    proposed: Exact,
}
struct KeyPart {
    column: String,
    value: Exact,
}
impl fmt::Debug for Draft {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.debug_struct("CellEditDraft")
            .field("key_parts", &self.key.len())
            .finish_non_exhaustive()
    }
}
impl Draft {
    /// A v1 draft is exactly one array:
    /// `["FORMA-SQLITE-CELL-EDIT",1,table,column,[[pk,value],...],expected,replacement]`.
    /// Names use their exact SQLite spelling; key parts must follow the
    /// declaration's PRIMARY KEY order. Values use the typed JSON cell tags.
    pub fn from_json(bytes: &[u8]) -> Result<Self> {
        if bytes.len() > MAX_DRAFT_BYTES {
            return Err(Error::Invalid("SQLite cell-edit draft exceeds 32 KiB"));
        }
        let parsed: Value = serde_json::from_slice(bytes)
            .map_err(|_| Error::Invalid("invalid SQLite cell-edit draft JSON"))?;
        let [tag, version, table, column, keys, expected, proposed] = array(&parsed)? else {
            return Err(BAD_DRAFT);
        };
        if tag.as_str() != Some("FORMA-SQLITE-CELL-EDIT") || version.as_u64() != Some(1) {
            return Err(Error::Invalid(
                "unsupported SQLite cell-edit format/version",
            ));
        }
        let keys = array(keys)?;
        validate_key_width(keys.len())?;
        let key = keys
            .iter()
            .map(|pair| {
                let [name, value] = array(pair)? else {
                    return Err(BAD_DRAFT);
                };
                Ok((name_from_json(name)?, typed_json::parse_query_value(value)?))
            })
            .collect::<Result<Vec<_>>>()?;
        Self::new(
            name_from_json(table)?,
            name_from_json(column)?,
            key,
            typed_json::parse_query_value(expected)?,
            typed_json::parse_query_value(proposed)?,
        )
    }

    /// Programmatic equivalent for the visual editor. Does not read anything.
    pub fn new(
        table: String,
        column: String,
        key: Vec<(String, Cell)>,
        expected: Cell,
        proposed: Cell,
    ) -> Result<Self> {
        if !table_inspector::valid_table_name(&table) {
            return Err(BAD_NAME);
        }
        validate_name(&column)?;
        validate_key_width(key.len())?;
        let mut budget = MAX_INPUT_PAYLOAD;
        let key = key
            .into_iter()
            .try_fold(Vec::<KeyPart>::new(), |mut parts, (name, value)| {
                validate_name(&name)?;
                if parts.iter().any(|part| part.column == name) {
                    return Err(Error::Invalid(
                        "duplicate SQLite cell-edit primary key part",
                    ));
                }
                let value = Exact::input(value, &mut budget)?;
                if value == Exact::Null {
                    return Err(Error::Invalid("SQLite cell-edit key parts cannot be NULL"));
                }
                parts.push(KeyPart {
                    column: name,
                    value,
                });
                Ok(parts)
            })?;
        let expected = Exact::input(expected, &mut budget)?;
        let proposed = Exact::input(proposed, &mut budget)?;
        if expected == proposed {
            return Err(Error::Invalid(
                "SQLite cell-edit replacement is already the expected value",
            ));
        }
        Ok(Self {
            table,
            column,
            key,
            expected,
            proposed,
        })
    }
}

/// Redacted, shareable metadata about a preview. No values, schema SQL, raw
/// statements, paths, digests, or reusable token are exposed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Preview {
    table: String,
    column: String,
    primary_key: Vec<KeyInfo>,
    current_storage_class: &'static str,
    replacement_storage_class: &'static str,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyInfo {
    pub column: String,
    pub position: usize,
    pub storage_class: &'static str,
}
impl Preview {
    pub fn table(&self) -> &str {
        &self.table
    }
    pub fn column(&self) -> &str {
        &self.column
    }
    pub fn primary_key(&self) -> &[KeyInfo] {
        &self.primary_key
    }
    pub fn current_storage_class(&self) -> &'static str {
        self.current_storage_class
    }
    pub fn replacement_storage_class(&self) -> &'static str {
        self.replacement_storage_class
    }

    pub fn write_json(&self, mut out: impl Write) -> io::Result<()> {
        let encoded = serde_json::to_vec(&json!({
                "format":"forma-sqlite-cell-edit-preview", "version":1,
                "schema":"main", "table":self.table, "column":self.column,
                "primary_key":self.primary_key.iter().map(|part| json!({
                    "column":part.column, "position":part.position,
                    "storage_class":part.storage_class
                })).collect::<Vec<_>>(),
                "current_storage_class":self.current_storage_class,
                "replacement_storage_class":self.replacement_storage_class,
                "exact_expected_value_matched":true,
                "values_included":false, "constraints_evaluated":false,
                "update_available":false, "updated":false,
        }))?;
        if encoded.len() + 1 > MAX_PREVIEW_BYTES {
            return Err(io::Error::other("SQLite cell-edit preview exceeds 128 KiB"));
        }
        out.write_all(&encoded)
    }
}

/// One-use, process-local evidence for a read-only compare step. While it
/// lives, the file identity is held open, not its SQLite transaction. Neither
/// `Debug` nor `Preview` prints evidence. Drop this when the UI closes review.
/// As for the strict reader, use on a dedicated worker with no other SQLite
/// handle in this process holding locks on the same file when this is dropped.
pub struct Review {
    selected: PathBuf,
    origin: Source,
    draft: Draft,
    before: snapshot::ExactState,
    preview: Preview,
}
impl fmt::Debug for Review {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.debug_struct("CellEditReview").finish_non_exhaustive()
    }
}
impl Review {
    /// Opens an existing UTF-8, standalone rollback-journal SQLite file with
    /// the opt-in strict policy. Reads one bounded exact row and the schema in
    /// one snapshot. Cannot execute the proposal or test update constraints.
    pub fn preview_on(
        path: impl AsRef<Path>,
        draft: Draft,
    ) -> std::result::Result<Self, strict::Error> {
        Self::inspect_on(path.as_ref(), draft, false)
    }

    fn inspect_on(
        path: &Path,
        draft: Draft,
        for_scratch: bool,
    ) -> std::result::Result<Self, strict::Error> {
        let deadline = Instant::now() + snapshot::DEADLINE;
        let selected = std::path::absolute(path).map_err(|_| strict::Error::InvalidSource)?;
        let reader = open_selected(&selected)?;
        let before =
            reader.read(|db| snapshot::capture(db, &draft, None, deadline, for_scratch))?;
        if !reader.source().still_selected(&selected) {
            return Err(strict::Error::Changed);
        }
        let preview = Preview {
            table: draft.table.clone(),
            column: draft.column.clone(),
            primary_key: draft
                .key
                .iter()
                .enumerate()
                .map(|(i, part)| KeyInfo {
                    column: part.column.clone(),
                    position: i + 1,
                    storage_class: part.value.storage_class(),
                })
                .collect(),
            current_storage_class: draft.expected.storage_class(),
            replacement_storage_class: draft.proposed.storage_class(),
        };
        Ok(Self {
            selected,
            origin: reader.retain_source(),
            draft,
            before,
            preview,
        })
    }

    pub fn preview(&self) -> &Preview {
        &self.preview
    }

    /// Consumes the opaque review and compares the same file, schema and
    /// exact complete row, including expected cell, in one fresh read-only
    /// snapshot. No SQL change occurs. Equality is of the observed states,
    /// not history (for example changing a value and restoring it), and a
    /// successful read does not authorize or reserve a subsequent update.
    pub fn revalidate(self) -> std::result::Result<(), strict::Error> {
        let deadline = Instant::now() + snapshot::DEADLINE;
        let reader = open_selected(&self.selected)?;
        if !reader.source().same_origin(&self.origin)
            || !reader.source().still_selected(&self.selected)
        {
            return Err(strict::Error::Changed);
        }
        reader
            .read(|db| snapshot::capture(db, &self.draft, Some(&self.before), deadline, false))?;
        if !reader.source().still_selected(&self.selected) {
            return Err(strict::Error::Changed);
        }
        Ok(())
    }
}
fn open_selected(path: &Path) -> std::result::Result<Reader, strict::Error> {
    Reader::open_with(path, snapshot::configure)
}

fn array(value: &Value) -> Result<&[Value]> {
    value.as_array().map(Vec::as_slice).ok_or(BAD_DRAFT)
}
fn name_from_json(value: &Value) -> Result<String> {
    let name = value.as_str().ok_or(BAD_NAME)?;
    validate_name(name)?;
    Ok(name.to_owned())
}
fn validate_name(value: &str) -> Result<()> {
    if value.is_empty() || value.len() > MAX_NAME_BYTES || value.contains('\0') {
        return Err(BAD_NAME);
    }
    Ok(())
}
fn validate_key_width(parts: usize) -> Result<()> {
    if !(1..=MAX_KEY_PARTS).contains(&parts) {
        return Err(Error::Invalid(
            "SQLite cell-edit needs 1–16 explicit primary key parts",
        ));
    }
    Ok(())
}

#[derive(PartialEq, Eq)]
enum Exact {
    Null,
    Integer(i64),
    Real(u64),
    Text(Vec<u8>),
    Blob(Vec<u8>),
}
impl Exact {
    fn input(cell: Cell, remaining: &mut usize) -> Result<Self> {
        let len = match &cell {
            Cell::Null => 0,
            Cell::Integer(_) | Cell::Real(_) => 8,
            Cell::Text(value) => value.len(),
            Cell::InvalidText(value) | Cell::Blob(value) => value.len(),
        };
        let error = Error::Invalid("SQLite cell-edit input exceeds value byte limits");
        if len > MAX_VALUE_BYTES {
            return Err(error);
        }
        *remaining = remaining.checked_sub(len).ok_or(error)?;
        let exact = match cell {
            Cell::Null => Self::Null,
            Cell::Integer(value) => Self::Integer(value),
            Cell::Real(value) if !value.is_nan() => Self::Real(value.to_bits()),
            Cell::Text(value) => Self::Text(value.into_bytes()),
            Cell::InvalidText(value) if std::str::from_utf8(&value).is_err() => Self::Text(value),
            Cell::Blob(value) => Self::Blob(value),
            _ => return Err(Error::Invalid("invalid typed SQLite cell-edit value")),
        };
        Ok(exact)
    }
    fn copy(value: ValueRef<'_>) -> Self {
        match value {
            ValueRef::Null => Self::Null,
            ValueRef::Integer(value) => Self::Integer(value),
            ValueRef::Real(value) => Self::Real(value.to_bits()),
            ValueRef::Text(value) => Self::Text(value.to_owned()),
            ValueRef::Blob(value) => Self::Blob(value.to_owned()),
        }
    }
    fn as_ref(&self) -> ValueRef<'_> {
        match self {
            Self::Null => ValueRef::Null,
            Self::Integer(value) => ValueRef::Integer(*value),
            Self::Real(value) => ValueRef::Real(f64::from_bits(*value)),
            Self::Text(value) => ValueRef::Text(value),
            Self::Blob(value) => ValueRef::Blob(value),
        }
    }
    fn payload(value: ValueRef<'_>) -> usize {
        match value {
            ValueRef::Null => 0,
            ValueRef::Integer(_) | ValueRef::Real(_) => 8,
            ValueRef::Text(value) | ValueRef::Blob(value) => value.len(),
        }
    }
    fn storage_class(&self) -> &'static str {
        match self {
            Self::Null => "null",
            Self::Integer(_) => "integer",
            Self::Real(_) => "real",
            Self::Text(_) => "text",
            Self::Blob(_) => "blob",
        }
    }
}
impl ToSql for Exact {
    fn to_sql(&self, out: Assign<'_>) -> rusqlite::Result<()> {
        self.as_ref().to_sql(out)
    }
}
