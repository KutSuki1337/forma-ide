//! Shared bounded strict JSON reader for offline API metadata fixtures.
//! Parser and scanner errors are static; neither returns input or a path.
use serde_json::Value;
use std::collections::BTreeSet;

pub(crate) const MAX_JSON_DEPTH: usize = 32;
/// JSON container/leaf values plus object member names, including ignored sections.
pub(crate) const MAX_JSON_NODES: usize = 16_384;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Error {
    InvalidUtf8,
    InvalidJson,
    DuplicateKey,
    DepthLimit,
    NodeLimit,
}

/// The selected-file reader and caller cap input bytes before decoding.
/// The second return value counts literal `$ref` keys, not resolved links.
pub(crate) fn parse(bytes: &[u8]) -> Result<(Value, usize), Error> {
    let _ = std::str::from_utf8(bytes).map_err(|_| Error::InvalidUtf8)?;
    let literal_ref_keys = preflight_json(bytes)?;
    let parsed = serde_json::from_slice(bytes).map_err(|_| Error::InvalidJson)?;
    Ok((parsed, literal_ref_keys))
}

/// A structural/token budget pass, not an alternative JSON parser. Actual
/// token, separator, literal, number, Unicode escape and complete-document
/// semantics remain serde_json's. This pass detects escaped duplicate member
/// names before serde_json's object map would collapse them, including in
/// ignored structures. Counts literal `$ref` keys, even in examples or
/// extensions; this metric is not a count of semantically valid references.
fn preflight_json(input: &[u8]) -> Result<usize, Error> {
    enum Container {
        Object(BTreeSet<String>),
        Array,
    }
    let mut containers = Vec::new();
    let mut offset = 0;
    let mut nodes = 0;
    let mut refs = 0;
    while let Some(&byte) = input.get(offset) {
        if is_json_space(byte) || matches!(byte, b':' | b',') {
            offset += 1;
            continue;
        }
        match byte {
            b'{' | b'[' => {
                if containers.len() == MAX_JSON_DEPTH {
                    return Err(Error::DepthLimit);
                }
                containers.push(if byte == b'{' {
                    Container::Object(BTreeSet::new())
                } else {
                    Container::Array
                });
                offset += 1;
            }
            b'}' | b']' => {
                let closed = containers.pop();
                if !matches!(
                    (byte, closed),
                    (b'}', Some(Container::Object(_))) | (b']', Some(Container::Array))
                ) {
                    return Err(Error::InvalidJson);
                }
                offset += 1;
                continue;
            }
            b'"' => {
                let end = string_end(input, offset)?;
                let next = input[end..].iter().copied().find(|&b| !is_json_space(b));
                if next == Some(b':') {
                    let Some(Container::Object(seen)) = containers.last_mut() else {
                        return Err(Error::InvalidJson);
                    };
                    let name: String = serde_json::from_slice(&input[offset..end])
                        .map_err(|_| Error::InvalidJson)?;
                    refs += usize::from(name == "$ref");
                    if !seen.insert(name) {
                        return Err(Error::DuplicateKey);
                    }
                }
                offset = end;
            }
            b'n' | b't' | b'f' | b'-' | b'0'..=b'9' => {
                offset += 1;
                while input.get(offset).is_some_and(|&b| {
                    !is_json_space(b)
                        && !matches!(b, b'{' | b'}' | b'[' | b']' | b'"' | b',' | b':')
                }) {
                    offset += 1;
                }
            }
            _ => return Err(Error::InvalidJson),
        }
        nodes += 1;
        if nodes > MAX_JSON_NODES {
            return Err(Error::NodeLimit);
        }
    }
    if !containers.is_empty() {
        return Err(Error::InvalidJson);
    }
    Ok(refs)
}

fn string_end(input: &[u8], start: usize) -> Result<usize, Error> {
    let mut i = start + 1;
    while let Some(&b) = input.get(i) {
        match b {
            b'"' => return Ok(i + 1),
            // Escape contents (including Unicode/surrogate validity) are
            // checked by serde_json, not interpreted by this structural pass.
            b'\\' => i += 2,
            _ => i += 1,
        }
    }
    Err(Error::InvalidJson)
}

fn is_json_space(b: u8) -> bool {
    matches!(b, b' ' | b'\r' | b'\n' | b'\t')
}
