//! Offline inspection of one explicitly selected, narrowly shaped completed
//! text response fixture. No sockets, endpoint discovery, provider execution,
//! tool handling, request building, persistence, or upstream identity proof.
use crate::fixture_input::{self, Fixture};
use crate::fixture_json;
use serde_json::{json, Map, Value};
use std::{fmt, io::Read, path::Path};

pub const MAX_DOCUMENT_BYTES: usize = 64 * 1024;
pub const MAX_REPORT_BYTES: usize = 4 * 1024;
const MAX_MODEL_BYTES: usize = 128;
const MAX_METADATA_STRING_BYTES: usize = 256;
const MAX_BLOCKS: usize = 16;
const MAX_REPORTED_TOKENS: u64 = 1_000_000_000;
type Object = Map<String, Value>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protocol {
    AnthropicMessages,
    OpenAiResponses,
    CompatibleChatCompletions,
}
impl Protocol {
    pub fn parse(token: &str) -> Result<Self, Error> {
        match token {
            "anthropic-messages" => Ok(Self::AnthropicMessages),
            "openai-responses" => Ok(Self::OpenAiResponses),
            "compatible-chat-completions" => Ok(Self::CompatibleChatCompletions),
            _ => Err(Error::Protocol),
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::AnthropicMessages => "anthropic-messages",
            Self::OpenAiResponses => "openai-responses",
            Self::CompatibleChatCompletions => "compatible-chat-completions",
        }
    }

    fn marker(self) -> (&'static str, &'static str) {
        match self {
            Self::AnthropicMessages => ("type", "message"),
            Self::OpenAiResponses => ("object", "response"),
            Self::CompatibleChatCompletions => ("object", "chat.completion"),
        }
    }
}

/// Stable refusal names. Neither the Debug nor Display representation can
/// contain model IDs, fixture values, paths, or provider error messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    Arguments,
    Protocol,
    ExpectedModel,
    InvalidPath,
    NotRegularFile,
    InputChanged,
    ReadFailed,
    DocumentLimit,
    InvalidUtf8,
    InvalidJson,
    DuplicateKey,
    DepthLimit,
    NodeLimit,
    ProtocolMismatch,
    Shape,
    Content,
    ProviderRejected,
    Incomplete,
    ReportedModel,
    ModelMismatch,
    Usage,
    ReportLimit,
}
impl fmt::Display for Error {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(match self {
            Self::Arguments => "invalid_inspect_response_arguments",
            Self::Protocol => "unsupported_fixture_protocol",
            Self::ExpectedModel => "invalid_expected_model",
            Self::InvalidPath => "invalid_fixture_path",
            Self::NotRegularFile => "fixture_not_single_regular_file",
            Self::InputChanged => "fixture_changed",
            Self::ReadFailed => "fixture_read_failed",
            Self::DocumentLimit => "fixture_byte_limit",
            Self::InvalidUtf8 => "fixture_not_utf8",
            Self::InvalidJson => "invalid_fixture_json",
            Self::DuplicateKey => "duplicate_fixture_key",
            Self::DepthLimit => "fixture_depth_limit",
            Self::NodeLimit => "fixture_node_limit",
            Self::ProtocolMismatch => "fixture_protocol_mismatch",
            Self::Shape => "unsupported_response_shape",
            Self::Content => "nontext_or_unsupported_content",
            Self::ProviderRejected => "provider_error_payload_withheld",
            Self::Incomplete => "response_not_completed_text",
            Self::ReportedModel => "missing_or_invalid_reported_model",
            Self::ModelMismatch => "reported_model_mismatch",
            Self::Usage => "invalid_reported_usage",
            Self::ReportLimit => "report_byte_limit",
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

/// This type contains no fixture strings or executable result data.
#[derive(Debug, PartialEq, Eq)]
pub struct Inspection {
    protocol: Protocol,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
}
impl Inspection {
    pub fn to_json(&self) -> Result<Vec<u8>, Error> {
        let report = serde_json::to_vec(&json!({
            "format":"forma-provider-response-inspection", "version":1,
            "protocol":self.protocol.label(), "fixture_only":true,
            "model_identity":{"status":"exact_provider_reported_match","upstream_verified":false},
            "reported_usage":{"input_tokens":self.input_tokens,"output_tokens":self.output_tokens},
            "cost":"unknown",
            "capabilities":{
                "streaming":"untested", "images":"untested", "audio":"untested",
                "context_limits":"untested", "tools":"untested", "strict_schema":"untested",
            },
            "endpoint_contacted":false, "execution":"disabled",
        }))
        .map_err(|_| Error::ReportLimit)?;
        if report.len() + 1 > MAX_REPORT_BYTES {
            return Err(Error::ReportLimit);
        }
        Ok(report)
    }
}

/// The chosen protocol and exact expected label are independent of the file.
/// The result is a receipt-format check, not provider or capability validation.
pub fn inspect_file(
    protocol: Protocol,
    expected: &str,
    path: impl AsRef<Path>,
) -> Result<Inspection, Error> {
    if !model_label(expected) {
        return Err(Error::ExpectedModel);
    }
    inspect_opened(
        protocol,
        expected,
        Fixture::open(path.as_ref(), MAX_DOCUMENT_BYTES)?,
    )
}

fn inspect_opened(
    protocol: Protocol,
    expected: &str,
    mut fixture: Fixture,
) -> Result<Inspection, Error> {
    if fixture.is_empty() {
        // Never expand a zero-length OS pseudo-file into document data.
        fixture.verify_consumed(0)?;
        return Err(Error::InvalidJson);
    }
    let mut bytes = Vec::new();
    fixture
        .reader()
        .read_to_end(&mut bytes)
        .map_err(|_| Error::ReadFailed)?;
    let inspected = inspect(protocol, expected, &bytes)?;
    fixture.verify_consumed(bytes.len())?;
    Ok(inspected)
}

fn model_label(label: &str) -> bool {
    label.len() <= MAX_MODEL_BYTES
        && label
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && !label.contains("://")
        && label.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':' | b'/' | b'+')
        })
}

fn inspect(protocol: Protocol, expected: &str, bytes: &[u8]) -> Result<Inspection, Error> {
    if bytes.len() > MAX_DOCUMENT_BYTES {
        return Err(Error::DocumentLimit);
    }
    let (value, _) = fixture_json::parse(bytes)?;
    let root = value.as_object().ok_or(Error::Shape)?;
    // Error envelopes are untrusted, even if they contain a matching model.
    if root.get("error").is_some_and(|error| !error.is_null())
        || (protocol == Protocol::AnthropicMessages && token(root, "type") == Some("error"))
    {
        return Err(Error::ProviderRejected);
    }
    let (key, value) = protocol.marker();
    if token(root, key) != Some(value) {
        return Err(Error::ProtocolMismatch);
    }
    let reported = token(root, "model")
        .filter(|id| model_label(id))
        .ok_or(Error::ReportedModel)?;
    if reported != expected {
        return Err(Error::ModelMismatch);
    }
    match protocol {
        Protocol::AnthropicMessages => messages(root)?,
        Protocol::OpenAiResponses => responses(root)?,
        Protocol::CompatibleChatCompletions => chat_completions(root)?,
    }
    let (input_tokens, output_tokens) = usage(protocol, root.get("usage"))?;
    Ok(Inspection {
        protocol,
        input_tokens,
        output_tokens,
    })
}

fn token<'a>(obj: &'a Object, key: &str) -> Option<&'a str> {
    obj.get(key).and_then(Value::as_str)
}

fn only(obj: &Object, allowed: &[&str]) -> Result<(), Error> {
    if obj.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err(Error::Shape);
    }
    Ok(())
}

fn null_or_absent(obj: &Object, key: &str) -> bool {
    obj.get(key).is_none_or(Value::is_null)
}

fn opaque_string(obj: &Object, key: &str) -> Result<(), Error> {
    if !null_or_absent(obj, key)
        && token(obj, key).is_none_or(|value| value.len() > MAX_METADATA_STRING_BYTES)
    {
        return Err(Error::Shape);
    }
    Ok(())
}

fn optional_timestamp(obj: &Object, key: &str) -> Result<(), Error> {
    if obj.get(key).is_some_and(|value| value.as_u64().is_none()) {
        return Err(Error::Shape);
    }
    Ok(())
}

fn is_text(value: Option<&Value>) -> bool {
    value
        .and_then(Value::as_str)
        .is_some_and(|text| !text.trim().is_empty())
}

fn text_blocks(value: Option<&Value>, kind: &str) -> Result<(), Error> {
    let blocks = value.and_then(Value::as_array).ok_or(Error::Content)?;
    if !(1..=MAX_BLOCKS).contains(&blocks.len()) {
        return Err(Error::Content);
    }
    for block in blocks {
        let block = block.as_object().ok_or(Error::Content)?;
        if token(block, "type") != Some(kind) || !is_text(block.get("text")) {
            return Err(Error::Content);
        }
        if kind == "output_text" {
            only(block, &["type", "text", "annotations"])?;
            if block
                .get("annotations")
                .is_some_and(|a| !a.as_array().is_some_and(Vec::is_empty))
            {
                return Err(Error::Content);
            }
        } else {
            only(block, &["type", "text"])?;
        }
    }
    Ok(())
}

fn messages(root: &Object) -> Result<(), Error> {
    only(
        root,
        &[
            "type",
            "id",
            "role",
            "model",
            "content",
            "stop_reason",
            "stop_sequence",
            "usage",
        ],
    )?;
    opaque_string(root, "id")?;
    if token(root, "role") != Some("assistant") {
        return Err(Error::Content);
    }
    if token(root, "stop_reason") != Some("end_turn") || !null_or_absent(root, "stop_sequence") {
        return Err(Error::Incomplete);
    }
    text_blocks(root.get("content"), "text")
}

fn responses(root: &Object) -> Result<(), Error> {
    only(
        root,
        &[
            "object",
            "id",
            "created_at",
            "model",
            "status",
            "output",
            "usage",
            "error",
            "incomplete_details",
        ],
    )?;
    opaque_string(root, "id")?;
    optional_timestamp(root, "created_at")?;
    if token(root, "status") != Some("completed") || !null_or_absent(root, "incomplete_details") {
        return Err(Error::Incomplete);
    }
    let Some([one]) = root
        .get("output")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
    else {
        return Err(Error::Content);
    };
    let message = one.as_object().ok_or(Error::Content)?;
    if token(message, "type") != Some("message") || token(message, "role") != Some("assistant") {
        return Err(Error::Content);
    }
    only(message, &["type", "id", "role", "status", "content"])?;
    opaque_string(message, "id")?;
    if token(message, "status") != Some("completed") {
        return Err(Error::Incomplete);
    }
    text_blocks(message.get("content"), "output_text")
}

fn chat_completions(root: &Object) -> Result<(), Error> {
    only(
        root,
        &[
            "object",
            "id",
            "created",
            "model",
            "choices",
            "usage",
            "system_fingerprint",
        ],
    )?;
    opaque_string(root, "id")?;
    opaque_string(root, "system_fingerprint")?;
    optional_timestamp(root, "created")?;
    let Some([one]) = root
        .get("choices")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
    else {
        return Err(Error::Content);
    };
    let choice = one.as_object().ok_or(Error::Content)?;
    only(choice, &["index", "message", "finish_reason", "logprobs"])?;
    if choice.get("index").and_then(Value::as_u64) != Some(0) || !null_or_absent(choice, "logprobs")
    {
        return Err(Error::Shape);
    }
    let message = choice
        .get("message")
        .and_then(Value::as_object)
        .ok_or(Error::Content)?;
    only(message, &["role", "content", "refusal"])?;
    if token(message, "role") != Some("assistant")
        || !is_text(message.get("content"))
        || !null_or_absent(message, "refusal")
    {
        return Err(Error::Content);
    }
    if token(choice, "finish_reason") != Some("stop") {
        return Err(Error::Incomplete);
    }
    Ok(())
}

fn usage(protocol: Protocol, value: Option<&Value>) -> Result<(Option<u64>, Option<u64>), Error> {
    let value = match value {
        None | Some(Value::Null) => return Ok((None, None)),
        Some(value) => value.as_object().ok_or(Error::Usage)?,
    };
    let (input, output) = match protocol {
        Protocol::AnthropicMessages | Protocol::OpenAiResponses => {
            ("input_tokens", "output_tokens")
        }
        Protocol::CompatibleChatCompletions => ("prompt_tokens", "completion_tokens"),
    };
    let total_allowed = protocol != Protocol::AnthropicMessages;
    let allowed =
        |key: &str| key == input || key == output || (total_allowed && key == "total_tokens");
    if value.keys().any(|key| !allowed(key)) {
        return Err(Error::Usage);
    }
    let count = |key| match value.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(raw) => raw
            .as_u64()
            .filter(|n| *n <= MAX_REPORTED_TOKENS)
            .map(Some)
            .ok_or(Error::Usage),
    };
    // A total, if supplied in these two fixture shapes, is validated only as
    // a scalar. It never substitutes for absent components or proves billing.
    let _ = count("total_tokens")?;
    Ok((count(input)?, count(output)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MODEL: &str = "fixture/expected:1";
    const MESSAGE: &[u8] = br#"{"type":"message","model":"fixture/expected:1","role":"assistant","stop_reason":"end_turn","content":[{"type":"text","text":"opaque-text-marker"}]}"#;

    #[test]
    fn shape_is_explicit_and_never_promotes_model_report_to_identity_proof() {
        let result = inspect(Protocol::AnthropicMessages, MODEL, MESSAGE).unwrap();
        assert_eq!((result.input_tokens, result.output_tokens), (None, None));
        let wire: Value = serde_json::from_slice(&result.to_json().unwrap()).unwrap();
        assert_eq!(wire["model_identity"]["upstream_verified"], false);
        assert_eq!(wire["capabilities"]["tools"], "untested");
        assert_eq!(wire["execution"], "disabled");
        assert!(!format!("{result:?} {wire}").contains("opaque-text-marker"));
        assert!(!format!("{result:?} {wire}").contains(MODEL));
        assert_eq!(
            inspect(Protocol::OpenAiResponses, MODEL, MESSAGE),
            Err(Error::ProtocolMismatch)
        );
        assert_eq!(
            inspect(Protocol::AnthropicMessages, "different:1", MESSAGE),
            Err(Error::ModelMismatch)
        );
    }

    #[test]
    fn counts_are_reported_only_and_never_inferred_from_totals() {
        let value = json!({"total_tokens":7,"completion_tokens":0});
        assert_eq!(
            usage(Protocol::CompatibleChatCompletions, Some(&value)),
            Ok((None, Some(0)))
        );
        assert_eq!(
            usage(Protocol::OpenAiResponses, Some(&value)),
            Err(Error::Usage)
        );
        for bad in [
            json!(-1),
            json!(1.5),
            json!("0"),
            json!(true),
            json!(MAX_REPORTED_TOKENS + 1),
        ] {
            assert_eq!(
                usage(
                    Protocol::AnthropicMessages,
                    Some(&json!({"input_tokens":bad}))
                ),
                Err(Error::Usage)
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn held_fixture_replacement_is_refused_even_when_bytes_match() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let path = root.join("selected.json");
        let replacement = root.join("replacement.json");
        std::fs::write(&path, MESSAGE).unwrap();
        std::fs::write(&replacement, MESSAGE).unwrap();
        let fixture = Fixture::open(&path, MAX_DOCUMENT_BYTES).unwrap();
        std::fs::rename(replacement, path).unwrap();
        assert_eq!(
            inspect_opened(Protocol::AnthropicMessages, MODEL, fixture),
            Err(Error::InputChanged)
        );
    }
}
