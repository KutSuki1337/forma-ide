//! Bounded CSV decoding and reciprocal value tags. The digest covers fields,
//! independent of CSV quoting, and detects truncation/accidental alteration.
use super::{Budget, MAX_COLUMNS};
use crate::{Error, Result, MAX_RESULT_BYTES};
use csv_core::ReadRecordResult;
use rusqlite::types::{Assign, ToSql, ValueRef};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::io::{self, BufRead, BufReader, Read, Write};

// A maximum SQLite row may contain BLOBs stored as hex. Extra slots allow a
// valid max-sized record to finish before the parser reports a filled buffer.
const MAX_DECODED_RECORD: usize = 2 * MAX_RESULT_BYTES + 32 * MAX_COLUMNS;
const MAX_FIELDS: usize = MAX_COLUMNS + 2;

pub(super) struct Input<'b, R> {
    parser: csv_core::Reader,
    reader: BufReader<R>,
    fields: [usize; MAX_FIELDS],
    bytes: Vec<u8>,
    consumed: usize,
    budget: &'b Budget,
}
impl<'b, R: Read> Input<'b, R> {
    pub fn new(reader: R, budget: &'b Budget) -> Self {
        Self {
            parser: csv_core::Reader::new(),
            reader: BufReader::with_capacity(16 * 1024, reader),
            fields: [0; MAX_FIELDS],
            bytes: vec![0; MAX_DECODED_RECORD],
            consumed: 0,
            budget,
        }
    }
    pub fn next(&mut self) -> Result<Option<Record<'_>>> {
        let mut bytes = 0;
        let mut fields = 0;
        loop {
            self.budget.check()?;
            let buf = self.reader.fill_buf()?;
            let available = (self.budget.max_bytes + 1 - self.consumed).min(buf.len());
            let (step, n_input, n_bytes, n_fields) = self.parser.read_record(
                &buf[..available],
                &mut self.bytes[bytes..],
                &mut self.fields[fields..],
            );
            self.reader.consume(n_input);
            self.consumed += n_input;
            if self.consumed > self.budget.max_bytes {
                return Err(Error::Invalid("typed CSV byte limit exceeded"));
            }
            bytes += n_bytes;
            fields += n_fields;
            self.budget.check()?;
            match step {
                ReadRecordResult::End => return Ok(None),
                ReadRecordResult::Record => {
                    return Ok(Some(self::Record {
                        bytes: &self.bytes[..bytes],
                        ends: &self.fields[..fields],
                    }))
                }
                ReadRecordResult::OutputFull | ReadRecordResult::OutputEndsFull => {
                    return Err(Error::Invalid(
                        "typed CSV record exceeds size or field limit",
                    ))
                }
                ReadRecordResult::InputEmpty => {}
            }
        }
    }
}

pub(super) struct Record<'a> {
    bytes: &'a [u8],
    ends: &'a [usize],
}
impl<'a> Record<'a> {
    pub fn fields(&self) -> impl Iterator<Item = &'a [u8]> + '_ {
        let mut start = 0;
        self.ends.iter().map(move |end| {
            let b = &self.bytes[start..*end];
            start = *end;
            b
        })
    }
    pub fn len(&self) -> usize {
        self.ends.len()
    }
    pub fn is(&self, expected: &[Vec<u8>]) -> bool {
        self.fields().eq(expected.iter().map(Vec::as_slice))
    }
}

pub(super) struct Output<'b, W: Write> {
    writer: csv::Writer<LimitedWrite<'b, W>>,
    digest: DigestRows,
}
impl<'b, W: Write> Output<'b, W> {
    pub fn new(writer: W, budget: &'b Budget) -> Self {
        Self {
            writer: csv::WriterBuilder::new()
                .flexible(true)
                .terminator(csv::Terminator::CRLF)
                .from_writer(LimitedWrite {
                    writer,
                    budget,
                    written: 0,
                }),
            digest: DigestRows::new(),
        }
    }
    pub fn put(&mut self, fields: &[Vec<u8>]) -> Result<()> {
        self.digest.add(fields.iter().map(Vec::as_slice));
        self.raw(fields)
    }
    fn raw(&mut self, fields: &[Vec<u8>]) -> Result<()> {
        self.writer.get_ref().budget.check()?;
        self.writer
            .write_record(fields)
            .map_err(|e| match e.into_kind() {
                csv::ErrorKind::Io(e) => Error::Io(e),
                _ => Error::Invalid("could not encode typed CSV record"),
            })
    }
    pub fn finish(mut self, count: usize) -> Result<()> {
        self.raw(&footer(count, self.digest.to_hex()))?;
        self.writer.flush()?;
        Ok(())
    }
}
struct LimitedWrite<'b, W> {
    writer: W,
    budget: &'b Budget,
    written: usize,
}
impl<W: Write> Write for LimitedWrite<'_, W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if data.len() > self.budget.max_bytes - self.written {
            return Err(io::Error::other("typed CSV byte limit exceeded"));
        }
        if self.budget.check().is_err() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "typed CSV deadline exceeded",
            ));
        }
        let n = self.writer.write(data)?;
        self.written += n;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()
    }
}

pub(super) struct DigestRows(Sha256);
impl DigestRows {
    pub fn new() -> Self {
        Self(Sha256::new_with_prefix(b"Forma SQLite typed CSV v1\0"))
    }
    pub fn add<'a>(&mut self, fields: impl Iterator<Item = &'a [u8]>) {
        for field in fields {
            self.0.update((field.len() as u64).to_le_bytes());
            self.0.update(field);
        }
        self.0.update(u64::MAX.to_le_bytes());
    }
    pub fn to_hex(&self) -> Vec<u8> {
        hex(&self.0.clone().finalize())
    }
}
pub(super) fn footer(count: usize, digest: Vec<u8>) -> Vec<Vec<u8>> {
    vec![b"END".to_vec(), count.to_string().into_bytes(), digest]
}

const DIGITS: &[u8; 16] = b"0123456789abcdef";
fn hex(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(DIGITS[usize::from(byte >> 4)]);
        out.push(DIGITS[usize::from(byte & 15)]);
    }
    out
}
fn unhex(bytes: &[u8]) -> Result<Vec<u8>> {
    let invalid = || Error::Invalid("invalid hex cell in typed CSV");
    fn digit(b: u8) -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            _ => None,
        }
    }
    if !bytes.len().is_multiple_of(2) {
        return Err(invalid());
    }
    bytes
        .chunks_exact(2)
        .map(|p| Ok((digit(p[0]).ok_or_else(invalid)? << 4) | digit(p[1]).ok_or_else(invalid)?))
        .collect()
}

pub(super) fn format_cell(v: ValueRef<'_>) -> Vec<u8> {
    match v {
        ValueRef::Null => b"n:".to_vec(),
        ValueRef::Integer(n) => format!("i:{n}").into_bytes(),
        ValueRef::Real(n) => format!("r:{:016x}", n.to_bits()).into_bytes(),
        ValueRef::Text(s) if std::str::from_utf8(s).is_ok() && !s.contains(&0) => {
            [b"t:", s].concat()
        }
        ValueRef::Text(s) => [b"x:", hex(s).as_slice()].concat(),
        ValueRef::Blob(b) => [b"b:", hex(b).as_slice()].concat(),
    }
}

pub(super) enum Cell<'a> {
    Null,
    Integer(i64),
    Real(f64),
    Text(Cow<'a, [u8]>),
    Blob(Vec<u8>),
}
impl<'a> Cell<'a> {
    pub fn parse(b: &'a [u8]) -> Result<Self> {
        let invalid = || Error::Invalid("typed CSV cell has invalid storage-class tag or value");
        let tag = b.get(..2).ok_or_else(invalid)?;
        let value = &b[2..];
        if value.len() > 2 * MAX_RESULT_BYTES {
            return Err(Error::Invalid("typed CSV cell exceeds byte limit"));
        }
        let utf8 = |v: &'a [u8]| std::str::from_utf8(v).map_err(|_| invalid());
        match tag {
            b"n:" if value.is_empty() => Ok(Self::Null),
            b"i:" if value.len() <= 20 => {
                let n = utf8(value)?.parse::<i64>().map_err(|_| invalid())?;
                if n.to_string().as_bytes() != value {
                    return Err(invalid());
                }
                Ok(Self::Integer(n))
            }
            b"r:" if value.len() == 16 => {
                let bits = u64::from_str_radix(utf8(value)?, 16).map_err(|_| invalid())?;
                let n = f64::from_bits(bits);
                if n.is_nan() || format!("{bits:016x}").as_bytes() != value {
                    return Err(invalid());
                }
                Ok(Self::Real(n))
            }
            b"t:" => {
                utf8(value)?;
                if value.contains(&0) {
                    return Err(invalid());
                }
                Ok(Self::Text(Cow::Borrowed(value)))
            }
            b"x:" => {
                let raw = unhex(value)?;
                if !raw.contains(&0) && std::str::from_utf8(&raw).is_ok() {
                    return Err(invalid());
                }
                Ok(Self::Text(Cow::Owned(raw)))
            }
            b"b:" => Ok(Self::Blob(unhex(value)?)),
            _ => Err(invalid()),
        }
    }
    fn value(&self) -> ValueRef<'_> {
        match self {
            Self::Null => ValueRef::Null,
            Self::Integer(n) => ValueRef::Integer(*n),
            Self::Real(n) => ValueRef::Real(*n),
            Self::Text(b) => ValueRef::Text(b),
            Self::Blob(b) => ValueRef::Blob(b),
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
