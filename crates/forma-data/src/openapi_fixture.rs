//! Offline OpenAPI JSON metadata inventory. This is not a validator, importer,
//! or link resolver. Only direct paths and recognized inline method slots are
//! counted; arbitrary input strings are never included in the report.
use crate::fixture_input::{self, Fixture};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::fmt;
use std::io::Read;
use std::path::Path;

pub const MAX_DOCUMENT_BYTES: usize = 512 * 1024;
pub const MAX_JSON_DEPTH: usize = 32;
/// JSON container/leaf values plus object member names, including ignored sections.
pub const MAX_JSON_NODES: usize = 16_384;
pub const MAX_PATH_ITEMS: usize = 256;
pub const MAX_OPERATION_SLOTS: usize = 512;
pub const MAX_REPORT_BYTES: usize = 8 * 1024;
const METHODS: [&str; 8] = [
    "get", "put", "post", "delete", "options", "head", "patch", "trace",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    InvalidPath,
    NotRegularFile,
    InputChanged,
    ReadFailed,
    InvalidUtf8,
    InvalidJson,
    DuplicateKey,
    UnsupportedVersion,
    InvalidShape,
    DocumentLimit,
    DepthLimit,
    NodeLimit,
    PathLimit,
    OperationLimit,
    ReportLimit,
}
impl fmt::Display for Error {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(match self {
            Self::InvalidPath => {
                "expected an explicit OpenAPI JSON fixture path without links, traversal or a URL"
            }
            Self::NotRegularFile => "OpenAPI fixture must be an ordinary file without aliases",
            Self::InputChanged => "OpenAPI fixture changed while being inspected",
            Self::ReadFailed => "could not read the selected OpenAPI fixture",
            Self::InvalidUtf8 => "OpenAPI fixture is not strict UTF-8",
            Self::InvalidJson => "OpenAPI fixture is not a single strict JSON document",
            Self::DuplicateKey => "OpenAPI fixture has a duplicate JSON object key",
            Self::UnsupportedVersion => {
                "OpenAPI metadata inspection supports JSON documents declaring 3.0.x or 3.1.x"
            }
            Self::InvalidShape => "invalid OpenAPI metadata shape for this inspector",
            Self::DocumentLimit => "OpenAPI fixture exceeds 512 KiB",
            Self::DepthLimit => "OpenAPI fixture exceeds 32 JSON container levels",
            Self::NodeLimit => "OpenAPI fixture exceeds 16384 JSON nodes and member names",
            Self::PathLimit => "OpenAPI fixture exceeds 256 direct path items",
            Self::OperationLimit => "OpenAPI fixture exceeds 512 direct method slots",
            Self::ReportLimit => "OpenAPI metadata report exceeds 8 KiB",
        })
    }
}
impl std::error::Error for Error {}
impl From<fixture_input::Error> for Error {
    fn from(error: fixture_input::Error) -> Self {
        match error {
            fixture_input::Error::InvalidPath => Self::InvalidPath,
            fixture_input::Error::NotRegularFile => Self::NotRegularFile,
            fixture_input::Error::InputChanged => Self::InputChanged,
            fixture_input::Error::ReadFailed => Self::ReadFailed,
            fixture_input::Error::TooLarge => Self::DocumentLimit,
        }
    }
}

/// Redacted, complete v1 output. No path, URL, title, server, ID, schema or
/// example value is retained in this result or its Debug view.
#[derive(Debug, PartialEq, Eq)]
pub struct Inspection {
    family: &'static str,
    bytes: usize,
    paths_present: bool,
    paths: usize,
    referenced_paths: usize,
    referenced_operations: usize,
    methods: [usize; METHODS.len()],
    literal_ref_keys: usize,
}
impl Inspection {
    pub fn to_json(&self) -> Result<Vec<u8>, Error> {
        let methods: Map<String, Value> = METHODS
            .into_iter()
            .zip(self.methods)
            .map(|(method, count)| (method.to_owned(), Value::from(count)))
            .collect();
        let result = serde_json::to_vec(&json!({
            "format":"forma-openapi-metadata", "version":1,
            "openapi_family":self.family,
            "document_bytes":self.bytes,
            "paths_present":self.paths_present,
            "direct_path_items":self.paths,
            "inline_operations":self.methods.iter().sum::<usize>(),
            "inline_operations_by_method":methods,
            "omitted_path_items_with_ref":self.referenced_paths,
            "omitted_operation_slots_with_ref":self.referenced_operations,
            "literal_ref_keys":self.literal_ref_keys,
            "references_resolved":false,
            "not_interpreted":["callbacks", "components", "examples", "schemas", "security", "servers", "webhooks"],
        })).map_err(|_| Error::ReportLimit)?;
        if result.len() + 1 > MAX_REPORT_BYTES {
            return Err(Error::ReportLimit);
        }
        Ok(result)
    }
}

/// Inspect only the foreground-selected ordinary file. The no-follow reader
/// never reopens a name discovered in a document. No network, history, config
/// discovery, executable collection save, or complete OpenAPI validation.
pub fn inspect_file(path: impl AsRef<Path>) -> Result<Inspection, Error> {
    let mut fixture = Fixture::open(path.as_ref(), MAX_DOCUMENT_BYTES)?;
    if fixture.is_empty() {
        // Never expand zero-length OS pseudo-files into document data.
        fixture.verify_consumed(0)?;
        return Err(Error::InvalidJson);
    }
    let mut bytes = Vec::new();
    fixture
        .reader()
        .read_to_end(&mut bytes)
        .map_err(|_| Error::ReadFailed)?;
    let inspected = inspect(&bytes)?;
    fixture.verify_consumed(bytes.len())?;
    Ok(inspected)
}

fn inspect(bytes: &[u8]) -> Result<Inspection, Error> {
    if bytes.len() > MAX_DOCUMENT_BYTES {
        return Err(Error::DocumentLimit);
    }
    let _ = std::str::from_utf8(bytes).map_err(|_| Error::InvalidUtf8)?;
    let literal_ref_keys = preflight_json(bytes)?;
    let parsed: Value = serde_json::from_slice(bytes).map_err(|_| Error::InvalidJson)?;
    let doc = parsed.as_object().ok_or(Error::InvalidShape)?;
    let family = version_family(doc.get("openapi").and_then(Value::as_str))?;
    let info = doc
        .get("info")
        .and_then(Value::as_object)
        .ok_or(Error::InvalidShape)?;
    if info.get("title").and_then(Value::as_str).is_none()
        || info.get("version").and_then(Value::as_str).is_none()
    {
        return Err(Error::InvalidShape);
    }
    let paths = match doc.get("paths") {
        Some(value) => Some(value.as_object().ok_or(Error::InvalidShape)?),
        None if family == "3.1"
            && ["components", "webhooks"]
                .iter()
                .any(|key| doc.get(*key).is_some_and(Value::is_object)) =>
        {
            None
        }
        None => return Err(Error::InvalidShape),
    };
    let mut report = Inspection {
        family,
        bytes: bytes.len(),
        paths_present: paths.is_some(),
        paths: 0,
        referenced_paths: 0,
        referenced_operations: 0,
        methods: [0; METHODS.len()],
        literal_ref_keys,
    };
    let mut slots = 0;
    if let Some(paths) = paths {
        for (name, value) in paths {
            if name.starts_with("x-") {
                continue;
            }
            if !name.starts_with('/') {
                return Err(Error::InvalidShape);
            }
            report.paths += 1;
            if report.paths > MAX_PATH_ITEMS {
                return Err(Error::PathLimit);
            }
            let item = value.as_object().ok_or(Error::InvalidShape)?;
            let has_ref = has_reference_field(item)?;
            if has_ref {
                // Omit the full Path Item, including any method siblings.
                // The slots still count toward the resource limit.
                report.referenced_paths += 1;
            }
            for (position, method) in METHODS.into_iter().enumerate() {
                if let Some(slot) = item.get(method) {
                    slots += 1;
                    if slots > MAX_OPERATION_SLOTS {
                        return Err(Error::OperationLimit);
                    }
                    if has_ref {
                        continue;
                    }
                    let operation = slot.as_object().ok_or(Error::InvalidShape)?;
                    if has_reference_field(operation)? {
                        report.referenced_operations += 1;
                    } else {
                        report.methods[position] += 1;
                    }
                }
            }
        }
    }
    Ok(report)
}

fn version_family(version: Option<&str>) -> Result<&'static str, Error> {
    let mut parts = version.ok_or(Error::UnsupportedVersion)?.split('.');
    match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some("3"), Some(minor @ ("0" | "1")), Some(patch), None)
            if !patch.is_empty()
                && patch.bytes().all(|b| b.is_ascii_digit())
                && (!patch.starts_with('0') || patch == "0") =>
        {
            Ok(if minor == "0" { "3.0" } else { "3.1" })
        }
        _ => Err(Error::UnsupportedVersion),
    }
}

fn has_reference_field(object: &Map<String, Value>) -> Result<bool, Error> {
    match object.get("$ref") {
        Some(value) if value.is_string() => Ok(true),
        Some(_) => Err(Error::InvalidShape),
        None => Ok(false),
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_inline_methods_only_and_reference_omissions_are_separate() {
        let source = br##"{
            "openapi":"3.1.2", "info":{"title":"fixture-title-opaque","version":"fixture-version-opaque"},
            "servers":[{"url":"https://example.invalid/fixture-server-opaque"}],
            "paths":{
                "/fixture-path-opaque":{
                    "get":{"operationId":"fixture-operation-opaque","responses":{"200":{"$ref":"fixture-response-opaque"}}},
                    "post":{"$ref":"fixture-operation-ref-opaque"},
                    "trace":{}
                },
                "/fixture-skipped-path-opaque":{"$ref":"fixture-path-ref-opaque", "delete":{}},
                "x-fixture-extension-opaque":[{"$ref":"fixture-example-opaque"}],
                "/empty":{}
            },
            "webhooks":{"fixture-hook-opaque":{"post":{}}}
        }"##;
        let result = inspect(source).unwrap();
        assert_eq!(result.family, "3.1");
        assert_eq!(result.paths, 3);
        assert_eq!(result.referenced_paths, 1);
        assert_eq!(result.referenced_operations, 1);
        assert_eq!(result.literal_ref_keys, 4);
        assert_eq!(result.methods, [1, 0, 0, 0, 0, 0, 0, 1]);
        let output = result.to_json().unwrap();
        let wire: Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(wire["format"], "forma-openapi-metadata");
        assert_eq!(wire["inline_operations"], 2);
        assert_eq!(wire["references_resolved"], false);
        assert!(!String::from_utf8_lossy(&output).contains("opaque"));
        assert!(!format!("{result:?}").contains("opaque"));
    }

    #[test]
    fn supported_family_and_required_metadata_shape_are_deliberately_small() {
        let root = |version: &str, body: Value| {
            let mut fields = body.as_object().unwrap().clone();
            fields.insert("openapi".into(), json!(version));
            fields.insert("info".into(), json!({"title":"fixture","version":"1"}));
            serde_json::to_vec(&fields).unwrap()
        };
        for version in ["2.0.0", "3.2.1", "3.1.0-beta", "3.1.01", "3.1", "3.1.2.0"] {
            assert_eq!(
                inspect(&root(version, json!({"paths":{}}))),
                Err(Error::UnsupportedVersion)
            );
        }
        assert_eq!(
            inspect(&root("3.0.4", json!({"components":{}}))),
            Err(Error::InvalidShape)
        );
        let metadata_only =
            inspect(&root("3.1.2", json!({"webhooks":{"event":{"post":{}}}}))).unwrap();
        assert!(!metadata_only.paths_present);
        assert_eq!(metadata_only.paths, 0);
        assert_eq!(metadata_only.methods, [0; METHODS.len()]);
        assert_eq!(
            inspect(&root("3.1.2", json!({"paths":null}))),
            Err(Error::InvalidShape)
        );
        assert_eq!(
            inspect(&root("3.0.4", json!({"paths":{"bad":{}}}))),
            Err(Error::InvalidShape)
        );
        assert_eq!(
            inspect(&root("3.0.4", json!({"paths":{"/bad":{"get":7}}}))),
            Err(Error::InvalidShape)
        );
    }

    #[test]
    fn duplicate_decoded_keys_and_invalid_trailing_bytes_are_not_lost() {
        assert_eq!(
            inspect(br#"{"p\u0061ths":{}, "paths":{}}"#),
            Err(Error::DuplicateKey)
        );
        assert_eq!(
            inspect(r#"{"examples":{"\uD83D\uDE00": 1,"😀":2}}"#.as_bytes()),
            Err(Error::DuplicateKey)
        );
        assert_eq!(inspect(br#"{} {}"#), Err(Error::InvalidJson));
        assert_eq!(inspect(br#"{"a":8,}"#), Err(Error::InvalidJson));
        assert_eq!(inspect(b"{\"a\":\"\xff\"}"), Err(Error::InvalidUtf8));
        assert_eq!(
            preflight_json(
                br#"{"$ref":null,"\"literal\"":"{$ref:stub:}","nested":{"\u0024ref":null}}"#
            ),
            Ok(2)
        );
    }

    #[test]
    fn depth_nodes_paths_slots_and_bytes_fail_closed_at_the_boundaries() {
        let arrays = |n: usize| format!("{}null{}", "[".repeat(n), "]".repeat(n));
        assert_eq!(preflight_json(arrays(MAX_JSON_DEPTH).as_bytes()), Ok(0));
        assert_eq!(
            preflight_json(arrays(MAX_JSON_DEPTH + 1).as_bytes()),
            Err(Error::DepthLimit)
        );
        let nodes = |count: usize| format!("[{}]", vec!["null"; count].join(","));
        assert_eq!(preflight_json(nodes(MAX_JSON_NODES - 1).as_bytes()), Ok(0));
        assert_eq!(
            preflight_json(nodes(MAX_JSON_NODES).as_bytes()),
            Err(Error::NodeLimit)
        );
        assert_eq!(
            inspect(&vec![b' '; MAX_DOCUMENT_BYTES + 1]),
            Err(Error::DocumentLimit)
        );
        let empty_paths: Map<String, Value> = (0..=MAX_PATH_ITEMS)
            .map(|i| (format!("/p{i}"), json!({})))
            .collect();
        let all_methods: Map<String, Value> = METHODS
            .into_iter()
            .map(|name| (name.into(), json!({})))
            .collect();
        let method_paths = |n| {
            Value::Object(
                (0..n)
                    .map(|i| (format!("/p{i}"), Value::Object(all_methods.clone())))
                    .collect(),
            )
        };
        let source = |paths| {
            serde_json::to_vec(
                &json!({"openapi":"3.0.4","info":{"title":"fixture","version":"1"}, "paths":paths}),
            )
            .unwrap()
        };
        assert_eq!(
            inspect(&source(Value::Object(empty_paths))),
            Err(Error::PathLimit)
        );
        assert_eq!(
            inspect(&source(method_paths(64)))
                .unwrap()
                .methods
                .iter()
                .sum::<usize>(),
            MAX_OPERATION_SLOTS
        );
        assert_eq!(
            inspect(&source(method_paths(65))),
            Err(Error::OperationLimit)
        );
    }
}
