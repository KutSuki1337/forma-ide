//! Offline metadata-only inspection of a declared Postman Collection v2.1
//! JSON export. This checks a small inventory shape, not the collection schema,
//! URL validity, usability, or request semantics. Input strings stay local and
//! are never copied into the report or diagnostics.
use crate::fixture_input::{self, Fixture};
use crate::fixture_json;
use serde_json::{json, Map, Value};
use std::{fmt, io::Read, path::Path};

pub const MAX_DOCUMENT_BYTES: usize = 512 * 1024;
pub const MAX_ITEMS: usize = 1024;
pub const MAX_FOLDER_DEPTH: usize = 12;
pub const MAX_REPORT_BYTES: usize = 4 * 1024;

// These are exact, inert format markers. Neither a schema document nor any
// part of an input URL is fetched, normalized, validated, or displayed.
const V21_SCHEMAS: [&str; 4] = [
    "https://schema.getpostman.com/json/collection/v2.1.0/collection.json",
    "http://schema.getpostman.com/json/collection/v2.1.0/collection.json",
    "https://schema.getpostman.com/json/draft-07/collection/v2.1.0/",
    "https://schema.postman.com/collection/json/v2.1.0/draft-07/collection.json",
];
// HTTP core methods and the extra named methods in the Postman schema.
// HTTP method tokens are case-sensitive; arbitrary/custom strings are not keys.
const METHODS: [&str; 17] = [
    "GET", "HEAD", "POST", "PUT", "DELETE", "CONNECT", "OPTIONS", "TRACE", "PATCH", "COPY", "LINK",
    "UNLINK", "PURGE", "LOCK", "UNLOCK", "PROPFIND", "VIEW",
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
    ItemLimit,
    FolderDepthLimit,
    ReportLimit,
}
impl fmt::Display for Error {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(match self {
            Self::InvalidPath => {
                "expected an explicit Postman JSON fixture path without links, traversal or a URL"
            }
            Self::NotRegularFile => "Postman fixture must be an ordinary file without aliases",
            Self::InputChanged => "Postman fixture changed while being inspected",
            Self::ReadFailed => "could not read the selected Postman fixture",
            Self::InvalidUtf8 => "Postman fixture is not strict UTF-8",
            Self::InvalidJson => "Postman fixture is not a single strict JSON document",
            Self::DuplicateKey => "Postman fixture has a duplicate JSON object key",
            Self::UnsupportedVersion => {
                "Postman metadata inspection requires a recognized v2.1 collection declaration"
            }
            Self::InvalidShape => "invalid Postman collection envelope for this inspector",
            Self::DocumentLimit => "Postman fixture exceeds 512 KiB",
            Self::DepthLimit => "Postman fixture exceeds 32 JSON container levels",
            Self::NodeLimit => "Postman fixture exceeds 16384 JSON nodes and member names",
            Self::ItemLimit => "Postman fixture exceeds 1024 inspected item slots",
            Self::FolderDepthLimit => "Postman fixture exceeds 12 inspected folder levels",
            Self::ReportLimit => "Postman metadata report exceeds 4 KiB",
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
impl From<fixture_json::Error> for Error {
    fn from(error: fixture_json::Error) -> Self {
        match error {
            fixture_json::Error::InvalidUtf8 => Self::InvalidUtf8,
            fixture_json::Error::InvalidJson => Self::InvalidJson,
            fixture_json::Error::DuplicateKey => Self::DuplicateKey,
            fixture_json::Error::DepthLimit => Self::DepthLimit,
            fixture_json::Error::NodeLimit => Self::NodeLimit,
        }
    }
}

/// Aggregate counts only. No input string is retained even in the Debug view.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Inspection {
    bytes: usize,
    items: usize,
    folders: usize,
    requests: usize,
    string_requests: usize,
    methods: [usize; METHODS.len()],
    method_missing: usize,
    method_not_string: usize,
    method_unrecognized: usize,
    omissions: Omissions,
    literal_ref_keys: usize,
}
#[derive(Debug, Default, PartialEq, Eq)]
struct Omissions {
    not_object: usize,
    unknown_kind: usize,
    ambiguous_kind: usize,
    malformed_folder: usize,
    malformed_request: usize,
    reference: usize,
}
impl Inspection {
    pub fn to_json(&self) -> Result<Vec<u8>, Error> {
        let methods: Map<String, Value> = METHODS
            .into_iter()
            .zip(self.methods)
            .map(|(method, count)| (method.to_owned(), Value::from(count)))
            .collect();
        let report = serde_json::to_vec(&json!({
            "format":"forma-postman-metadata", "version":1,
            "collection_format":"2.1.0", "document_bytes":self.bytes,
            "visited_items":self.items, "folders":self.folders, "requests":self.requests,
            "string_form_requests":self.string_requests, "requests_by_method":methods,
            "object_requests_without_method":self.method_missing,
            "object_requests_with_non_string_method":self.method_not_string,
            "object_requests_with_unrecognized_method":self.method_unrecognized,
            "omitted_items":{
                "not_object":self.omissions.not_object,
                "unknown_kind":self.omissions.unknown_kind,
                "ambiguous_kind":self.omissions.ambiguous_kind,
                "malformed_folder":self.omissions.malformed_folder,
                "malformed_request":self.omissions.malformed_request,
                "reference":self.omissions.reference,
            },
            "literal_ref_keys":self.literal_ref_keys,
            "references_resolved":false, "collection_imported":false, "requests_executed":false,
        }))
        .map_err(|_| Error::ReportLimit)?;
        if report.len() + 1 > MAX_REPORT_BYTES {
            return Err(Error::ReportLimit);
        }
        Ok(report)
    }

    fn inspect_items(&mut self, items: &[Value], parent_depth: usize) -> Result<(), Error> {
        for item in items {
            self.items += 1;
            if self.items > MAX_ITEMS {
                return Err(Error::ItemLimit);
            }
            let Some(object) = item.as_object() else {
                self.omissions.not_object += 1;
                continue;
            };
            let (children, request) = (object.get("item"), object.get("request"));
            match (children, request) {
                (Some(_), Some(_)) => self.omissions.ambiguous_kind += 1,
                _ if object.contains_key("$ref") => self.omissions.reference += 1,
                (Some(Value::Array(children)), None) => {
                    if parent_depth == MAX_FOLDER_DEPTH {
                        return Err(Error::FolderDepthLimit);
                    }
                    self.folders += 1;
                    self.inspect_items(children, parent_depth + 1)?;
                }
                (Some(_), None) => self.omissions.malformed_folder += 1,
                (None, Some(request)) => self.inspect_request(request),
                (None, None) => self.omissions.unknown_kind += 1,
            }
        }
        Ok(())
    }

    fn inspect_request(&mut self, request: &Value) {
        match request {
            // v2.1 defines a string-form request as an implicit GET. Its
            // string is not inspected or retained, even for an empty URL.
            Value::String(_) => {
                self.requests += 1;
                self.string_requests += 1;
                self.methods[0] += 1;
            }
            Value::Object(object) if object.contains_key("$ref") => {
                self.omissions.reference += 1;
            }
            Value::Object(object) => {
                self.requests += 1;
                match object.get("method") {
                    None => self.method_missing += 1,
                    Some(Value::String(method)) => {
                        if let Some(position) = METHODS.iter().position(|known| method == known) {
                            self.methods[position] += 1;
                        } else {
                            self.method_unrecognized += 1;
                        }
                    }
                    Some(_) => self.method_not_string += 1,
                }
            }
            _ => self.omissions.malformed_request += 1,
        }
    }
}

/// Reads only the explicit file, through the shared read-only no-follow
/// opener. Nothing is imported, installed, saved, dereferenced or sent.
pub fn inspect_file(path: impl AsRef<Path>) -> Result<Inspection, Error> {
    inspect_opened(Fixture::open(path.as_ref(), MAX_DOCUMENT_BYTES)?)
}

fn inspect_opened(mut fixture: Fixture) -> Result<Inspection, Error> {
    if fixture.is_empty() {
        // As with the other inspectors, never expand a zero-length OS pseudo-file.
        fixture.verify_consumed(0)?;
        return Err(Error::InvalidJson);
    }
    let mut bytes = Vec::new();
    fixture
        .reader()
        .read_to_end(&mut bytes)
        .map_err(|_| Error::ReadFailed)?;
    let report = inspect(&bytes)?;
    fixture.verify_consumed(bytes.len())?;
    Ok(report)
}

fn inspect(bytes: &[u8]) -> Result<Inspection, Error> {
    if bytes.len() > MAX_DOCUMENT_BYTES {
        return Err(Error::DocumentLimit);
    }
    let (parsed, literal_ref_keys) = fixture_json::parse(bytes)?;
    let doc = parsed.as_object().ok_or(Error::InvalidShape)?;
    let info = doc
        .get("info")
        .and_then(Value::as_object)
        .ok_or(Error::InvalidShape)?;
    if !info
        .get("schema")
        .and_then(Value::as_str)
        .is_some_and(|schema| V21_SCHEMAS.contains(&schema))
    {
        return Err(Error::UnsupportedVersion);
    }
    if doc.contains_key("$ref")
        || doc.contains_key("request")
        || info.contains_key("$ref")
        || info.get("name").and_then(Value::as_str).is_none()
    {
        return Err(Error::InvalidShape);
    }
    let items = doc
        .get("item")
        .and_then(Value::as_array)
        .ok_or(Error::InvalidShape)?;
    let mut report = Inspection {
        bytes: bytes.len(),
        literal_ref_keys,
        ..Inspection::default()
    };
    report.inspect_items(items, 0)?;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    const OPAQUE: &str = "opaque-postman-fixture-marker";

    fn document(items: Value) -> Value {
        json!({"info":{"name":OPAQUE,"schema":V21_SCHEMAS[0]},"item":items})
    }

    fn encode(value: Value) -> Vec<u8> {
        serde_json::to_vec(&value).unwrap()
    }

    #[test]
    fn aggregate_classification_never_retains_input_strings_or_descends_omitted_slots() {
        let hidden = json!({"request":{"method":"DELETE","url":OPAQUE}});
        let complete = encode(document(json!([
            {"name":format!("папка {OPAQUE}"),"item":[
                {"request":OPAQUE},
                {"request":{"method":"POST","url":{"raw":OPAQUE},"body":{"$ref":OPAQUE}}},
                {"request":{"method":OPAQUE}},
                {"request":{"method":"get"}},
                {"request":{"method":false}},
                {"request":{}},
                {"item":[{"item":[]}]},
            ]},
            {"item":[hidden.clone()],"request":{"method":"DELETE"}},
            {"$ref":OPAQUE,"item":[hidden]},
            {"request":{"$ref":OPAQUE,"method":"DELETE"}},
            {"item":true},
            {"request":null},
            {"name":OPAQUE},
            false,
        ])));
        let report = inspect(&complete).unwrap();
        assert_eq!(report.items, 16);
        assert_eq!(
            (report.folders, report.requests, report.string_requests),
            (3, 6, 1)
        );
        assert_eq!(report.methods[0], 1);
        assert_eq!(report.methods[2], 1);
        assert_eq!(report.methods.iter().sum::<usize>(), 2);
        assert_eq!(
            (
                report.method_missing,
                report.method_not_string,
                report.method_unrecognized
            ),
            (1, 1, 2)
        );
        assert_eq!(
            report.omissions,
            Omissions {
                not_object: 1,
                unknown_kind: 1,
                ambiguous_kind: 1,
                malformed_folder: 1,
                malformed_request: 1,
                reference: 2
            }
        );
        assert_eq!(report.literal_ref_keys, 3);
        let out = report.to_json().unwrap();
        assert!(out.len() < MAX_REPORT_BYTES);
        assert!(!String::from_utf8_lossy(&out).contains(OPAQUE));
        assert!(!format!("{report:?}").contains(OPAQUE));
    }

    #[test]
    fn only_a_declared_v21_export_with_an_unambiguous_root_is_recognized() {
        for schema in V21_SCHEMAS {
            let mut input = document(json!([]));
            input["info"]["schema"] = json!(schema);
            assert_eq!(inspect(&encode(input)).unwrap().items, 0);
        }
        for schema in [
            V21_SCHEMAS[0].replace("2.1.0", "2.0.0"),
            V21_SCHEMAS[0].replace("2.1.0", "3.0.0"),
            format!("{}?x=1", V21_SCHEMAS[0]),
            V21_SCHEMAS[0].replace("schema.getpostman.com", "example.invalid"),
            "2.1.0".into(),
        ] {
            let mut input = document(json!([]));
            input["info"]["schema"] = json!(schema);
            assert_eq!(inspect(&encode(input)), Err(Error::UnsupportedVersion));
        }
        for bad in [
            json!([]),
            json!({"collection":document(json!([]))}),
            document(json!({})),
            json!({"info":{"schema":V21_SCHEMAS[0]},"item":[]}),
            json!({"info":{"schema":V21_SCHEMAS[0],"name":OPAQUE}}),
            json!({"info":{"schema":V21_SCHEMAS[0],"name":OPAQUE},"item":[],"$ref":OPAQUE}),
            json!({"info":{"schema":V21_SCHEMAS[0],"name":OPAQUE},"item":[],"request":{}}),
        ] {
            assert_eq!(inspect(&encode(bad)), Err(Error::InvalidShape));
        }
    }

    #[test]
    fn strict_json_and_item_folder_and_byte_bounds_fail_closed() {
        assert_eq!(
            inspect(br#"{"info":{},"in\u0066o":{}}"#),
            Err(Error::DuplicateKey)
        );
        assert_eq!(
            inspect(br#"{"ignored":{"\uD83D\uDE00":0,"\uD83d\uDE00":1}}"#),
            Err(Error::DuplicateKey)
        );
        let mut valid = encode(document(json!([])));
        let start = valid.clone();
        valid.extend(b"{}");
        assert_eq!(inspect(&valid), Err(Error::InvalidJson));
        let mut valid = start.clone();
        valid.push(0xff);
        assert_eq!(inspect(&valid), Err(Error::InvalidUtf8));
        assert_eq!(
            inspect(&encode(document(json!(vec![Value::Null; MAX_ITEMS]))))
                .unwrap()
                .items,
            MAX_ITEMS
        );
        assert_eq!(
            inspect(&encode(document(json!(vec![Value::Null; MAX_ITEMS + 1])))),
            Err(Error::ItemLimit)
        );
        let deep = |levels| (0..levels).fold(json!([]), |child, _| json!([{"item":child}]));
        assert_eq!(
            inspect(&encode(document(deep(MAX_FOLDER_DEPTH))))
                .unwrap()
                .folders,
            MAX_FOLDER_DEPTH
        );
        assert_eq!(
            inspect(&encode(document(deep(MAX_FOLDER_DEPTH + 1)))),
            Err(Error::FolderDepthLimit)
        );
        let mut valid = start;
        valid.resize(MAX_DOCUMENT_BYTES, b' ');
        assert_eq!(inspect(&valid).unwrap().bytes, MAX_DOCUMENT_BYTES);
        valid.push(b' ');
        assert_eq!(inspect(&valid), Err(Error::DocumentLimit));
    }

    #[cfg(unix)]
    #[test]
    fn byte_identical_replacement_of_the_opened_fixture_is_rejected() {
        let garden = tempfile::tempdir().unwrap();
        let directory = garden.path().canonicalize().unwrap();
        let path = directory.join("selected.json");
        let replacement = directory.join("replacement.json");
        let bytes = encode(document(json!([{"request":{"method":"GET"}}])));
        std::fs::write(&path, &bytes).unwrap();
        std::fs::write(&replacement, &bytes).unwrap();
        let fixture = Fixture::open(&path, MAX_DOCUMENT_BYTES).unwrap();
        std::fs::rename(replacement, path).unwrap();
        assert_eq!(inspect_opened(fixture), Err(Error::InputChanged));
    }
}
