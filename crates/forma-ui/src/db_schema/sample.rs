//! Strict v1 wire for one explicit, bounded snapshot read. No free-form SQL,
//! path in either response, raw binary, or partially trusted rows.
use super::{frame, run_state, Column, Failure, RejectionCode, Table, LIMIT, MAX_ERROR};
use crate::model::Lang;
use forma_tools::{CommandSpec, RunResult};
use serde::{
    de::{value::MapAccessDeserializer, MapAccess, Visitor},
    Deserialize, Deserializer,
};
use std::{
    ffi::OsStr,
    fmt,
    io::{self, Write},
    marker::PhantomData,
    path::Path,
};

const MAX_DRAFT: usize = 32 * 1024;
const MAX_FRAME: usize = 64 * 1024;
const MAX_COLUMNS: usize = 32;
const MAX_ROWS: usize = 16;
const MAX_FIELD: usize = 1024;
const MAX_TEXT: usize = 256;
const TAG: &str = "FORMA-SQLITE-TABLE-SAMPLE";

struct Bounded<W> {
    target: W,
    bytes: usize,
}
impl<W: Write> Write for Bounded<W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if data.len() > MAX_DRAFT.saturating_sub(self.bytes) {
            return Err(io::Error::other("SQLite sample request limit"));
        }
        let count = self.target.write(data)?;
        self.bytes += count;
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.target.flush()
    }
}

// Use the same exact encoding for the capability flag and the eventual
// selection, including JSON escapes from legal identifier/type characters.
pub(super) fn write_draft(table: &Table, target: impl Write) -> Option<()> {
    let name = &table.name;
    if name.is_empty()
        || name.len() > MAX_FIELD
        || name.contains('\0')
        || name
            .get(..7)
            .is_some_and(|p| p.eq_ignore_ascii_case("sqlite_"))
        || !(1..=MAX_COLUMNS).contains(&table.columns.len())
    {
        return None;
    }
    let columns = table
        .columns
        .iter()
        .map(|column| {
            let (n, t) = (column.name.as_str(), column.declared_type.as_str());
            (n.len() <= MAX_FIELD && t.len() <= MAX_FIELD && !n.contains('\0') && !t.contains('\0'))
                .then_some((n, t))
        })
        .collect::<Option<Vec<_>>>()?;
    serde_json::to_writer(Bounded { target, bytes: 0 }, &(TAG, 1, name, columns)).ok()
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
                OsStr::new("table-sample"),
                OsStr::new("-"),
            ])
            .cwd(worker.parent()?)
            .capture_limit(MAX_FRAME)
            .timeout(LIMIT)
            .stdin_bytes(&self.bytes)
            .ok()
    }
    pub(super) fn response(&self, raw: RunResult) -> Result<Sample, Failure> {
        run_state(&raw, self.bytes.len())?;
        match raw.exit_code {
            Some(0) if raw.stderr.is_empty() => decode(&raw.stdout, &self.table),
            Some(1) if raw.stdout.is_empty() => Err(reject(&raw.stderr)?),
            _ => Err(Failure::InvalidReply),
        }
    }
}

pub struct Sample {
    pub rows: Vec<Vec<Cell>>,
    pub truncated: bool,
}
pub enum Cell {
    Null,
    Integer(i64),
    Real(u64),
    Text(String),
    Omitted(Omitted, u64),
}
pub enum Omitted {
    Blob,
    Text,
    InvalidText,
}
impl Cell {
    pub fn display(&self, l: Lang) -> String {
        match self {
            Self::Null => "NULL".to_owned(),
            Self::Integer(n) => format!("INTEGER {n}"),
            Self::Real(bits) => format!("REAL {:?}", f64::from_bits(*bits)),
            Self::Text(text) => {
                let mut out = String::from("TEXT \"");
                for c in text.chars() {
                    if c.is_control()
                        || matches!(
                            c, '\\' | '"' | '\u{061c}' | '\u{200e}' | '\u{200f}'
                                | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
                        )
                    {
                        out.extend(c.escape_debug());
                    } else {
                        out.push(c);
                    }
                }
                out.push('"');
                out
            }
            Self::Omitted(kind, bytes) => {
                let label = match kind {
                    Omitted::Blob => "BLOB",
                    Omitted::Text => "TEXT",
                    Omitted::InvalidText => l.t("Invalid UTF-8", "Неверный UTF-8", "无效 UTF-8"),
                };
                let hidden = l.t("omitted", "скрыто", "已省略");
                format!("{label} · {bytes} B · {hidden}")
            }
        }
    }
}

// Serde accepts positional arrays for structs; this protocol only permits
// named JSON objects. MapAccess keeps duplicate and unknown fields visible
// to the derived typed decoder instead of flattening them into maps.
struct Object<T>(T);
impl<'de, T: Deserialize<'de>> Deserialize<'de> for Object<T> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Map<T>(PhantomData<T>);
        impl<'de, T: Deserialize<'de>> Visitor<'de> for Map<T> {
            type Value = Object<T>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON object")
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                T::deserialize(MapAccessDeserializer::new(map)).map(Object)
            }
        }

        d.deserialize_map(Map(PhantomData))
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Body {
    format: String,
    version: u16,
    schema: String,
    table: String,
    columns: Vec<Object<Column>>,
    rows: Vec<Vec<Object<WireCell>>>,
    truncated: bool,
}
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum WireCell {
    Null {},
    Integer {
        decimal: String,
    },
    Real {
        ieee754: String,
    },
    Text {
        #[serde(default, deserialize_with = "present")]
        text: Option<String>,
        #[serde(default, deserialize_with = "present")]
        bytes: Option<u64>,
        #[serde(default, deserialize_with = "present")]
        omitted: Option<bool>,
    },
    Blob {
        bytes: u64,
        omitted: bool,
    },
    InvalidUtf8Text {
        bytes: u64,
        omitted: bool,
    },
}
fn present<'de, T: Deserialize<'de>, D: Deserializer<'de>>(d: D) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}
impl WireCell {
    fn validate(self) -> Result<Cell, Failure> {
        match self {
            Self::Null {} => Ok(Cell::Null),
            Self::Integer { decimal } => {
                let n = decimal.parse::<i64>().map_err(|_| Failure::InvalidReply)?;
                if n.to_string() != decimal {
                    return Err(Failure::InvalidReply);
                }
                Ok(Cell::Integer(n))
            }
            Self::Real { ieee754 }
                if ieee754.len() == 16
                    && ieee754
                        .bytes()
                        .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) =>
            {
                u64::from_str_radix(&ieee754, 16)
                    .map(Cell::Real)
                    .map_err(|_| Failure::InvalidReply)
            }
            Self::Text {
                text: Some(text),
                bytes: None,
                omitted: None,
            } if text.len() <= MAX_TEXT => Ok(Cell::Text(text)),
            Self::Text {
                text: None,
                bytes: Some(bytes),
                omitted: Some(true),
            } if bytes > MAX_TEXT as u64 && bytes <= i32::MAX as u64 => {
                Ok(Cell::Omitted(Omitted::Text, bytes))
            }
            Self::Blob {
                bytes,
                omitted: true,
            } if bytes <= i32::MAX as u64 => Ok(Cell::Omitted(Omitted::Blob, bytes)),
            Self::InvalidUtf8Text {
                bytes,
                omitted: true,
            } if (1..=MAX_TEXT as u64).contains(&bytes) => {
                Ok(Cell::Omitted(Omitted::InvalidText, bytes))
            }
            _ => Err(Failure::InvalidReply),
        }
    }
}
fn decode(raw: &[u8], table: &Table) -> Result<Sample, Failure> {
    let Object(b): Object<Body> =
        serde_json::from_slice(frame(raw, MAX_FRAME)?).map_err(|_| Failure::InvalidReply)?;
    if b.version != 1
        || b.format != "forma-sqlite-table-sample"
        || b.schema != "main"
        || b.table != table.name
        || !b.columns.iter().map(|c| &c.0).eq(&table.columns)
        || b.rows.len() > MAX_ROWS
        || b.truncated && b.rows.len() != MAX_ROWS
    {
        return Err(Failure::InvalidReply);
    }
    let rows = b
        .rows
        .into_iter()
        .map(|row| {
            if row.len() != table.columns.len() {
                return Err(Failure::InvalidReply);
            }
            row.into_iter()
                .map(|Object(cell)| cell.validate())
                .collect()
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Sample {
        rows,
        truncated: b.truncated,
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
    Sample(Problem),
    Snapshot(RejectionCode),
}
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Problem {
    SelectionMismatch,
    UnsupportedTable,
    UnsupportedEncoding,
}
fn reject(bytes: &[u8]) -> Result<Failure, Failure> {
    let Object(r): Object<Reject> =
        serde_json::from_slice(frame(bytes, MAX_ERROR)?).map_err(|_| Failure::InvalidReply)?;
    if r.version != 1 || r.format != "forma-sqlite-table-sample-error" {
        return Err(Failure::InvalidReply);
    }
    Ok(match r.code {
        Code::Sample(Problem::SelectionMismatch) => Failure::SelectionMismatch,
        Code::Sample(Problem::UnsupportedTable) => Failure::UnsupportedTable,
        Code::Sample(Problem::UnsupportedEncoding) => Failure::UnsupportedEncoding,
        Code::Snapshot(code) => code.into(),
    })
}

#[cfg(test)]
mod tests;
