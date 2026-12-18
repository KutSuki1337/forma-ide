use std::io::{self, Read, Write};

use serde_json::Value;

pub const MAX_FRAME: usize = 1024 * 1024;
const MAX_HEADER: usize = 1024;
pub(super) const MAX_REQUEST: usize = 8192;

enum Phase {
    Header,
    Content { start: usize, end: usize },
}

/// Incremental DAP frames, with explicit buffer and body limits. Body size is
/// measured in UTF-8 bytes, not Unicode scalar values. Supports fragmented and
/// coalesced reads without assuming a read boundary equals a message boundary.
pub struct FrameDecoder {
    bytes: Vec<u8>,
    phase: Phase,
}

impl Default for FrameDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameDecoder {
    pub fn new() -> Self {
        Self {
            bytes: Vec::new(),
            phase: Phase::Header,
        }
    }

    pub fn push(&mut self, data: &[u8]) -> io::Result<()> {
        // A transport drains complete frames between reads. Bound the total
        // buffer too, so many plausible headers cannot allocate unboundedly.
        if self.bytes.len().saturating_add(data.len()) > MAX_FRAME + MAX_HEADER + 8192 {
            return Err(invalid("DAP receive buffer limit exceeded"));
        }
        self.bytes.extend_from_slice(data);
        Ok(())
    }

    pub fn next_frame(&mut self) -> io::Result<Option<Value>> {
        loop {
            match self.phase {
                Phase::Header => {
                    let end = self.bytes.windows(4).position(|w| w == b"\r\n\r\n");
                    let Some(end) = end else {
                        if self.bytes.len() >= MAX_HEADER {
                            return Err(invalid(
                                "DAP header is oversized or missing CRLF terminator",
                            ));
                        }
                        return Ok(None);
                    };
                    let start = end + 4;
                    if start > MAX_HEADER {
                        return Err(invalid("DAP header limit exceeded"));
                    }
                    let length = header_length(&self.bytes[..end])?;
                    self.phase = Phase::Content {
                        start,
                        end: start + length,
                    };
                }
                Phase::Content { start, end } => {
                    if self.bytes.len() < end {
                        return Ok(None);
                    }
                    let object: Value = serde_json::from_slice(&self.bytes[start..end])
                        .map_err(|_| invalid("invalid UTF-8 JSON DAP message"))?;
                    if !object.is_object() {
                        return Err(invalid("DAP message must be a JSON object"));
                    }
                    self.bytes.drain(..end);
                    self.phase = Phase::Header;
                    return Ok(Some(object));
                }
            }
        }
    }

    fn finish(&self) -> io::Result<()> {
        if self.bytes.is_empty() {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "partial DAP frame",
            ))
        }
    }
}

fn header_length(bytes: &[u8]) -> io::Result<usize> {
    if !bytes
        .iter()
        .all(|b| b.is_ascii_graphic() || matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
    {
        return Err(invalid("DAP header must be ASCII"));
    }
    let text = std::str::from_utf8(bytes).map_err(|_| invalid("invalid DAP header"))?;
    let mut length = None;
    for line in text.split("\r\n") {
        let (key, value) = line
            .split_once(':')
            .ok_or_else(|| invalid("invalid DAP header field"))?;
        if key.is_empty()
            || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            || value.contains(['\n', '\r'])
        {
            return Err(invalid("invalid DAP header field"));
        }
        if key.eq_ignore_ascii_case("Content-Length") {
            if length.is_some() {
                return Err(invalid("duplicate DAP Content-Length"));
            }
            let value = value.trim_matches([' ', '\t']);
            if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
                return Err(invalid("invalid DAP Content-Length"));
            }
            let n = value
                .parse::<usize>()
                .map_err(|_| invalid("invalid DAP Content-Length"))?;
            if n == 0 || n > MAX_FRAME {
                return Err(invalid("DAP frame size is outside limits"));
            }
            length = Some(n);
        }
    }
    length.ok_or_else(|| invalid("missing DAP Content-Length"))
}

pub(super) fn invalid(text: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, text)
}

pub(super) fn encode(value: &Value, limit: usize) -> io::Result<Vec<u8>> {
    if !value.is_object() {
        return Err(invalid("DAP message must be a JSON object"));
    }
    let body = serde_json::to_vec(value).map_err(|_| invalid("invalid DAP message"))?;
    if body.len() > limit {
        return Err(invalid("DAP outgoing message exceeds limit"));
    }
    let mut result = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
    result.extend_from_slice(&body);
    Ok(result)
}

/// Synchronous framed reader for a caller-owned blocking transport.
pub struct FramedReader<R> {
    inner: R,
    decoder: FrameDecoder,
}

impl<R: Read> FramedReader<R> {
    pub fn new(inner: R) -> Self {
        Self {
            inner,
            decoder: FrameDecoder::new(),
        }
    }

    pub fn read_frame(&mut self) -> io::Result<Option<Value>> {
        let mut buf = [0; 8192];
        loop {
            if let Some(frame) = self.decoder.next_frame()? {
                return Ok(Some(frame));
            }
            match self.inner.read(&mut buf) {
                Ok(0) => {
                    self.decoder.finish()?;
                    return Ok(None);
                }
                Ok(n) => self.decoder.push(&buf[..n])?,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
    }
}

/// Synchronous writer for a caller-owned blocking transport. PythonSession
/// itself instead uses a nonblocking, deadline-aware subprocess pipe.
pub struct FramedWriter<W>(W);

impl<W: Write> FramedWriter<W> {
    pub fn new(inner: W) -> Self {
        Self(inner)
    }

    pub fn write_frame(&mut self, value: &Value) -> io::Result<()> {
        self.0.write_all(&encode(value, MAX_FRAME)?)?;
        self.0.flush()
    }

    pub fn into_inner(self) -> W {
        self.0
    }
}
