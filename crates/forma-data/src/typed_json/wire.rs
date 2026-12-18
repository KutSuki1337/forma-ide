//! The outer array is streamed one record at a time; serde_json validates
//! each record. The framing pass only identifies complete array records and
//! bounds nesting and token counts before handing bytes to the JSON decoder.
use super::Budget;
use crate::{Error, Result, MAX_COLUMNS, MAX_RESULT_BYTES};
use rusqlite::types::{Assign, ToSql, ValueRef};
use serde_json::{json, Value};
use sha2::{Digest as Hash, Sha256};
use std::borrow::Cow;
use std::io::{self, BufRead, BufReader, BufWriter, Read, Take, Write};

// A SQLite string can expand up to 6x when JSON escapes a control byte.
const MAX_RECORD_BYTES: usize = 6 * MAX_RESULT_BYTES + 64 * MAX_COLUMNS;
const MAX_SEPARATORS: usize = 2 * MAX_COLUMNS + 16;
const BUFFER_BYTES: usize = 16 * 1024;
const BYTE_ERROR: Error = Error::Invalid("typed JSON byte limit exceeded");
const FRAMING_ERROR: Error = Error::Invalid("invalid or incomplete typed JSON document");

pub(super) struct Input<'b, R: Read> {
    reader: BufReader<Take<R>>,
    buffer: Vec<u8>,
    budget: &'b Budget,
    bytes: usize,
    need_separator: bool,
    ended: bool,
}

impl<'b, R: Read> Input<'b, R> {
    pub fn new(read: R, budget: &'b Budget) -> Result<Self> {
        let mut input = Self {
            reader: BufReader::with_capacity(BUFFER_BYTES, read.take(budget.max_bytes as u64 + 1)),
            buffer: Vec::new(),
            budget,
            bytes: 0,
            need_separator: false,
            ended: false,
        };
        if input.non_space()? != Some(b'[') {
            return Err(FRAMING_ERROR);
        }
        Ok(input)
    }

    pub fn next(&mut self) -> Result<Option<Value>> {
        if self.ended {
            return Ok(None);
        }
        let mut first = self.non_space()?;
        if first == Some(b']') {
            self.ended = true;
            if self.non_space()?.is_some() {
                return Err(Error::Invalid("unexpected data after typed JSON document"));
            }
            return Ok(None);
        }
        if self.need_separator && first == Some(b',') {
            first = self.non_space()?;
        } else if self.need_separator {
            return Err(FRAMING_ERROR);
        }
        if first != Some(b'[') {
            return Err(FRAMING_ERROR);
        }
        self.need_separator = true;
        self.record().map(Some)
    }

    fn non_space(&mut self) -> Result<Option<u8>> {
        loop {
            self.budget.check()?;
            let buf = self.reader.fill_buf()?;
            self.budget.check()?;
            if buf.is_empty() {
                return Ok(None);
            }
            let found = buf
                .iter()
                .position(|byte| !matches!(byte, b' ' | b'\n' | b'\r' | b'\t'));
            let used = found.map_or(buf.len(), |i| i + 1);
            let first = found.map(|i| buf[i]);
            self.bytes += used;
            if self.bytes > self.budget.max_bytes {
                return Err(BYTE_ERROR);
            }
            self.reader.consume(used);
            if first.is_some() {
                return Ok(first);
            }
        }
    }

    fn record(&mut self) -> Result<Value> {
        self.buffer.clear();
        self.buffer.push(b'[');
        let mut scanner = Frame {
            depth: 1,
            quoted: false,
            escaped: false,
            separators: 0,
            arrays: 0,
        };
        while scanner.depth != 0 {
            self.budget.check()?;
            let buf = self.reader.fill_buf()?;
            self.budget.check()?;
            if buf.is_empty() {
                return Err(FRAMING_ERROR);
            }
            let used = scanner.scan(buf)?;
            self.bytes += used;
            if self.bytes > self.budget.max_bytes {
                return Err(BYTE_ERROR);
            }
            if used > MAX_RECORD_BYTES - self.buffer.len() {
                return Err(Error::Invalid("typed JSON record exceeds the size limit"));
            }
            self.buffer.extend_from_slice(&buf[..used]);
            self.reader.consume(used);
        }
        let value = serde_json::from_slice(&self.buffer)
            .map_err(|_| Error::Invalid("invalid typed JSON record syntax"))?;
        self.budget.check()?;
        Ok(value)
    }
}

struct Frame {
    depth: usize,
    quoted: bool,
    escaped: bool,
    separators: usize,
    arrays: usize,
}
impl Frame {
    fn scan(&mut self, buf: &[u8]) -> Result<usize> {
        for (i, &byte) in buf.iter().enumerate() {
            if self.quoted {
                if self.escaped {
                    self.escaped = false;
                } else if byte == b'\\' {
                    self.escaped = true;
                } else if byte == b'"' {
                    self.quoted = false;
                }
                continue;
            }
            match byte {
                b'"' => self.quoted = true,
                b'[' => {
                    self.depth += 1;
                    self.arrays += 1;
                    if self.depth > 2 || self.arrays > MAX_COLUMNS {
                        return Err(Error::Invalid("typed JSON record exceeds the array limit"));
                    }
                }
                b']' => {
                    self.depth -= 1;
                    if self.depth == 0 {
                        return Ok(i + 1);
                    }
                }
                b',' => {
                    self.separators += 1;
                    if self.separators > MAX_SEPARATORS {
                        return Err(Error::Invalid("typed JSON record exceeds the field limit"));
                    }
                }
                b'{' | b'}' => return Err(FRAMING_ERROR),
                // String/number syntax and malformed separators are checked by
                // serde_json, not accepted by this lightweight structural scan.
                _ => {}
            }
        }
        Ok(buf.len())
    }
}

pub(super) struct Output<'b, W: Write> {
    writer: BoundedWriter<'b, W>,
    digest: Digest,
    has_records: bool,
}
impl<'b, W: Write> Output<'b, W> {
    pub fn new(write: W, budget: &'b Budget) -> Result<Self> {
        let mut writer = BoundedWriter {
            writer: BufWriter::with_capacity(BUFFER_BYTES, write),
            budget,
            bytes: 0,
        };
        writer.write_all(b"[\n")?;
        Ok(Self {
            writer,
            digest: Digest::new(),
            has_records: false,
        })
    }

    pub fn put(&mut self, record: &Value) -> Result<()> {
        self.digest.add(record)?;
        self.raw(record)
    }

    fn raw(&mut self, record: &Value) -> Result<()> {
        if self.has_records {
            self.writer.write_all(b",\n")?;
        }
        self.has_records = true;
        serde_json::to_writer(&mut self.writer, record).map_err(io::Error::from)?;
        Ok(())
    }

    pub fn finish(mut self, count: usize) -> Result<()> {
        self.raw(&finish_record(count, self.digest.seal()))?;
        self.writer.write_all(b"\n]\n")?;
        self.writer.flush()?;
        self.writer.budget.check()
    }
}

struct BoundedWriter<'b, W: Write> {
    writer: BufWriter<W>,
    budget: &'b Budget,
    bytes: usize,
}
impl<W: Write> Write for BoundedWriter<'_, W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if data.len() > self.budget.max_bytes - self.bytes {
            return Err(io::Error::other("typed JSON byte limit exceeded"));
        }
        self.check_deadline()?;
        let n = self.writer.write(data)?;
        self.bytes += n;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.check_deadline()?;
        self.writer.flush()
    }
}
impl<W: Write> BoundedWriter<'_, W> {
    fn check_deadline(&self) -> io::Result<()> {
        self.budget
            .check()
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "typed JSON deadline exceeded"))
    }
}

pub(super) struct Digest(Sha256);
impl Digest {
    pub fn new() -> Self {
        Self(Sha256::new_with_prefix(b"Forma SQLite typed JSON v1\0"))
    }

    /// Hash the typed JSON tree, not whitespace/escaping. One-byte kinds and
    /// little-endian lengths/integers make the transcript unambiguous.
    pub fn add(&mut self, v: &Value) -> Result<()> {
        match v {
            Value::Array(children) => {
                self.0.update([b'[']);
                self.0.update((children.len() as u64).to_le_bytes());
                for child in children {
                    self.add(child)?;
                }
            }
            Value::String(s) => {
                self.0.update([b's']);
                self.0.update((s.len() as u64).to_le_bytes());
                self.0.update(s.as_bytes());
            }
            Value::Bool(v) => self.0.update([if *v { b't' } else { b'f' }]),
            Value::Number(n) => {
                let unsigned = n.as_u64().ok_or(FRAMING_ERROR)?;
                self.0.update([b'u']);
                self.0.update(unsigned.to_le_bytes());
            }
            _ => return Err(FRAMING_ERROR),
        }
        Ok(())
    }

    pub fn seal(&self) -> String {
        hex(&self.0.clone().finalize())
    }
}

pub(super) fn finish_record(count: usize, digest: String) -> Value {
    json!(["end", count, digest])
}

const DIGITS: &[u8; 16] = b"0123456789abcdef";
fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(char::from(DIGITS[usize::from(byte >> 4)]));
        out.push(char::from(DIGITS[usize::from(byte & 15)]));
    }
    out
}
fn digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        _ => None,
    }
}
fn unhex(bytes: &[u8]) -> Result<Vec<u8>> {
    if bytes.len() > 2 * MAX_RESULT_BYTES || !bytes.len().is_multiple_of(2) {
        return Err(CELL_ERROR);
    }
    bytes
        .chunks_exact(2)
        .map(
            |pair| Ok((digit(pair[0]).ok_or(CELL_ERROR)? << 4) | digit(pair[1]).ok_or(CELL_ERROR)?),
        )
        .collect()
}

pub(super) fn value_record(v: ValueRef<'_>) -> Value {
    // Use strings for every SQLite number. Native JSON consumers need not
    // round i64 values or turn non-finite REALs into nulls.
    let (tag, data) = match v {
        ValueRef::Null => return json!(["null"]),
        ValueRef::Integer(n) => ("integer", n.to_string()),
        ValueRef::Real(n) => ("real", format!("{:016x}", n.to_bits())),
        ValueRef::Text(s) => match std::str::from_utf8(s) {
            Ok(text) => ("text", text.to_owned()),
            Err(_) => ("text-bytes", hex(s)),
        },
        ValueRef::Blob(b) => ("blob", hex(b)),
    };
    Value::Array(vec![Value::from(tag), Value::from(data)])
}

const CELL_ERROR: Error = Error::Invalid("typed JSON cell has invalid storage-class tag or value");
pub(super) enum Cell<'a> {
    Null,
    Integer(i64),
    Real(f64),
    Text(Cow<'a, [u8]>),
    Blob(Vec<u8>),
}
impl<'a> Cell<'a> {
    pub fn parse(value: &'a Value) -> Result<Self> {
        let array = value.as_array().ok_or(CELL_ERROR)?;
        match array.as_slice() {
            [Value::String(tag)] if tag == "null" => Ok(Self::Null),
            [Value::String(tag), Value::String(data)] => match tag.as_str() {
                "integer" if data.len() <= 20 => {
                    let n = data.parse::<i64>().map_err(|_| CELL_ERROR)?;
                    if n.to_string() != *data {
                        return Err(CELL_ERROR);
                    }
                    Ok(Self::Integer(n))
                }
                "real" if data.len() == 16 => {
                    let bits = data
                        .as_bytes()
                        .iter()
                        .try_fold(0u64, |n, b| Some((n << 4) | u64::from(digit(*b)?)))
                        .ok_or(CELL_ERROR)?;
                    let n = f64::from_bits(bits);
                    if n.is_nan() {
                        return Err(CELL_ERROR); // SQLite binds NaN as NULL.
                    }
                    Ok(Self::Real(n))
                }
                "text" if data.len() <= MAX_RESULT_BYTES => {
                    Ok(Self::Text(Cow::Borrowed(data.as_bytes())))
                }
                "text-bytes" => {
                    let raw = unhex(data.as_bytes())?;
                    if std::str::from_utf8(&raw).is_ok() {
                        return Err(CELL_ERROR);
                    }
                    Ok(Self::Text(Cow::Owned(raw)))
                }
                "blob" => Ok(Self::Blob(unhex(data.as_bytes())?)),
                _ => Err(CELL_ERROR),
            },
            _ => Err(CELL_ERROR),
        }
    }

    pub fn byte_len(&self) -> usize {
        match self {
            Self::Text(v) => v.len(),
            Self::Blob(v) => v.len(),
            _ => 0,
        }
    }

    fn value(&self) -> ValueRef<'_> {
        match self {
            Self::Null => ValueRef::Null,
            Self::Integer(v) => ValueRef::Integer(*v),
            Self::Real(v) => ValueRef::Real(*v),
            Self::Text(v) => ValueRef::Text(v),
            Self::Blob(v) => ValueRef::Blob(v),
        }
    }

    pub fn exact(&self, observed: ValueRef<'_>) -> bool {
        match (self.value(), observed) {
            (ValueRef::Null, ValueRef::Null) => true,
            (ValueRef::Integer(a), ValueRef::Integer(b)) => a == b,
            (ValueRef::Real(a), ValueRef::Real(b)) => a.to_bits() == b.to_bits(),
            (ValueRef::Text(a), ValueRef::Text(b)) | (ValueRef::Blob(a), ValueRef::Blob(b)) => {
                a == b
            }
            _ => false,
        }
    }
}
impl ToSql for Cell<'_> {
    fn to_sql(&self, out: Assign<'_>) -> rusqlite::Result<()> {
        self.value().to_sql(out)
    }
}
