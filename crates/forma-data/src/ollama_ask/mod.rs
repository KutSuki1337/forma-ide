//! One explicitly requested, text-only Ask on a trusted local Ollama server.
//! No project context, history, file/network discovery, model download, keys,
//! tool execution, automatic retries or provider fallback.
mod stream;

use crate::local_http::{local_request, HttpError};
use http_body_util::BodyExt;
use hyper::body::{Bytes, Incoming};
use hyper::header::{CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_TYPE};
use hyper::{Method, Response};
use serde_json::{json, Value};
use std::{fmt, future::Future, net::SocketAddr, time::Duration};

pub const MAX_QUESTION_BYTES: usize = 8192;
pub const MAX_ASK_TIMEOUT_MS: u64 = 90_000;
pub const MAX_WIRE_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_NUM_PREDICT: u32 = 512;
const MAX_PREFLIGHT: usize = 256 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Preflight,
    Chat,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    Origin,
    Model,
    Question,
    CredentialLikeQuestion,
    Limits,
    Connect,
    Deadline,
    Cancelled,
    UnverifiedLocalModel,
    ResponseFormat,
    Status(Stage, u16),
    WireSize,
    LineSize,
    RecordCount,
    OutputSize,
    TokenLimit,
    ServerRejected,
    ToolsDenied,
    Incomplete,
    EmptyAnswer,
    Display,
}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Origin=>"expected an explicit plain HTTP numeric loopback origin with a port and no path, query or credentials",
            Self::Model=>"expected an explicit local model:tag (cloud/remote references are forbidden)",
            Self::Question=>"expected one nonempty UTF-8 question within the input bound",
            Self::CredentialLikeQuestion=>"possible credential in question; nothing was sent",
            Self::Limits=>"Ask limits outside the supported ranges",
            Self::Connect=>"could not connect to the selected local Ollama server",
            Self::Deadline=>"Ollama Ask deadline expired; output may be incomplete",
            Self::Cancelled=>"Ollama Ask cancelled; output may be incomplete",
            Self::UnverifiedLocalModel=>"selected model did not report compatible local metadata; question not sent",
            Self::ResponseFormat=>"invalid or unsupported Ollama response; raw payload withheld",
            Self::Status(stage,code)=>return write!(f,"local Ollama {stage:?} returned HTTP {code}; raw payload withheld"),
            Self::WireSize=>"Ollama response exceeded the transport byte cap",
            Self::LineSize=>"Ollama stream record exceeded the line byte cap",
            Self::RecordCount=>"Ollama stream exceeded the record cap",
            Self::OutputSize=>"Ollama text exceeded the display byte cap",
            Self::TokenLimit=>"Ollama reported a token count above the requested generation cap",
            Self::ServerRejected=>"Ollama reported a stream error; raw message withheld",
            Self::ToolsDenied=>"Ollama returned a tool or non-assistant message; not executed",
            Self::Incomplete=>"Ollama response ended before a valid final record",
            Self::EmptyAnswer=>"Ollama completed without visible assistant text",
            Self::Display=>"could not display the local answer",
        })
    }
}
impl std::error::Error for Error {}

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub timeout_ms: u64,
    pub max_wire_bytes: usize,
    pub max_tokens: u32,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            timeout_ms: 45_000,
            max_wire_bytes: 256 * 1024,
            max_tokens: MAX_NUM_PREDICT,
        }
    }
}
impl Limits {
    fn check(&self) -> Result<(), Error> {
        if !(1..=MAX_ASK_TIMEOUT_MS).contains(&self.timeout_ms)
            || !(1..=MAX_WIRE_BYTES).contains(&self.max_wire_bytes)
            || !(1..=MAX_NUM_PREDICT).contains(&self.max_tokens)
        {
            return Err(Error::Limits);
        }
        Ok(())
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    Stop,
    Length,
    Other,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Statistics {
    pub end: End,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub displayed_bytes: usize,
}

/// The host is responsible for a human-selected, trusted Ollama instance in
/// local-only mode. Numeric loopback and model metadata cannot attest a proxy.
/// Invokes `display` for validated, plain assistant deltas only. No cumulative
/// response is retained. Callback must be short/nonblocking and not save the text.
/// A failed stream may already have delivered partial deltas; only `Ok` is complete.
pub async fn ask_local(
    origin: &str,
    model: &str,
    question: &str,
    limits: Limits,
    cancel: impl Future<Output = ()>,
    display: impl FnMut(&str) -> Result<(), Error>,
) -> Result<Statistics, Error> {
    let addr = parse_origin(origin)?;
    validate_model(model)?;
    validate_question(question)?;
    limits.check()?;
    tokio::select! {
        biased;
        _ = cancel => Err(Error::Cancelled),
        result=tokio::time::timeout(Duration::from_millis(limits.timeout_ms),exchange(addr,model,question,limits,display))=>result.map_err(|_|Error::Deadline)?,
    }
}
/// Validate explicit routing and bounds before the user types a question.
pub fn validate_target(origin: &str, model: &str, limits: Limits) -> Result<(), Error> {
    parse_origin(origin)?;
    validate_model(model)?;
    limits.check()
}

fn parse_origin(origin: &str) -> Result<SocketAddr, Error> {
    let mut authority = origin.strip_prefix("http://").ok_or(Error::Origin)?;
    if authority.len() > 96 || authority.contains(['@', '?', '#', '%']) {
        return Err(Error::Origin);
    }
    if let Some(a) = authority.strip_suffix('/') {
        authority = a;
    }
    let addr = authority.parse::<SocketAddr>().map_err(|_| Error::Origin)?;
    if !addr.ip().is_loopback() || addr.port() == 0 {
        return Err(Error::Origin);
    }
    Ok(addr)
}
fn validate_model(model: &str) -> Result<(), Error> {
    let (name, tag) = model.split_once(':').ok_or(Error::Model)?;
    let allowed = |s: &str| {
        !s.is_empty()
            && s.as_bytes()[0].is_ascii_alphanumeric()
            && s.bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b'_'))
    };
    let lower = model.to_ascii_lowercase();
    if model.len() > 127
        || !allowed(name)
        || !allowed(tag)
        || lower.contains("cloud")
        || lower.contains("remote")
    {
        return Err(Error::Model);
    }
    Ok(())
}
pub fn validate_question(question: &str) -> Result<(), Error> {
    if question.len() > MAX_QUESTION_BYTES
        || question.trim().is_empty()
        || question.chars().any(|c| c.is_control() && c != '\t')
    {
        return Err(Error::Question);
    }
    let lower = question.to_ascii_lowercase();
    let normal = lower
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect::<String>();
    if lower.contains("bearer ")
        || normal.contains("beginprivatekey")
        || normal.contains("beginopensshprivatekey")
        || normal.contains("beginrsaprivatekey")
        || (lower.contains(['=', ':'])
            && [
                "apikey",
                "accesstoken",
                "clientsecret",
                "password",
                "authorization",
                "sessioncookie",
            ]
            .iter()
            .any(|name| normal.contains(name)))
    {
        return Err(Error::CredentialLikeQuestion);
    }
    Ok(())
}

async fn exchange(
    addr: SocketAddr,
    model: &str,
    question: &str,
    limits: Limits,
    display: impl FnMut(&str) -> Result<(), Error>,
) -> Result<Statistics, Error> {
    preflight(addr, model).await?;
    let body = json!({"model":model,"messages":[{"role":"user","content":question}],"stream":true,"think":false,"keep_alive":0,"options":{"num_ctx":4096,"num_predict":limits.max_tokens}});
    let (res, _driver) = local_request(addr, Method::POST, "/api/chat", Some(encode(&body)?))
        .await
        .map_err(map_transport)?;
    header(
        &res,
        Stage::Chat,
        "application/x-ndjson",
        limits.max_wire_bytes,
    )?;
    let mut frames = res.into_body();
    let mut parser = stream::Stream::new(limits, display);
    while let Some(frame) = frames.frame().await {
        let frame = frame.map_err(|_| Error::ResponseFormat)?;
        if let Ok(data) = frame.into_data() {
            parser.push(&data)?;
        }
    }
    parser.finish()
}
async fn preflight(addr: SocketAddr, model: &str) -> Result<(), Error> {
    // Query only this exact model, before transmitting any user question. An
    // absent model is an error, never a request to pull or choose a replacement.
    let body = json!({"model":model,"verbose":false});
    let (res, _driver) = local_request(addr, Method::POST, "/api/show", Some(encode(&body)?))
        .await
        .map_err(map_transport)?;
    header(&res, Stage::Preflight, "application/json", MAX_PREFLIGHT)?;
    let mut frames = res.into_body();
    let mut bytes = Vec::new();
    while let Some(frame) = frames.frame().await {
        let frame = frame.map_err(|_| Error::ResponseFormat)?;
        if let Ok(data) = frame.into_data() {
            if data.len() > MAX_PREFLIGHT - bytes.len() {
                return Err(Error::WireSize);
            }
            bytes.extend_from_slice(&data);
        }
    }
    let doc: Value = serde_json::from_slice(&bytes).map_err(|_| Error::ResponseFormat)?;
    let root = doc.as_object().ok_or(Error::UnverifiedLocalModel)?;
    let architecture = doc
        .pointer("/model_info/general.architecture")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty());
    let completion = root
        .get("capabilities")
        .and_then(Value::as_array)
        .is_some_and(|items| items.iter().any(|x| x.as_str() == Some("completion")));
    let remote_mark = ["remote_model", "remote_host"].iter().any(|name| {
        root.get(*name)
            .is_some_and(|v| !v.is_null() && v.as_str() != Some(""))
    });
    if !architecture || !completion || remote_mark || root.contains_key("error") {
        return Err(Error::UnverifiedLocalModel);
    }
    Ok(())
}
fn header(res: &Response<Incoming>, stage: Stage, media: &str, cap: usize) -> Result<(), Error> {
    if res.status().as_u16() != 200 {
        return Err(Error::Status(stage, res.status().as_u16()));
    }
    if res
        .headers()
        .get_all(CONTENT_ENCODING)
        .iter()
        .any(|v| !v.as_bytes().eq_ignore_ascii_case(b"identity"))
    {
        return Err(Error::ResponseFormat);
    }
    let good = res
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case(media));
    if !good {
        return Err(Error::ResponseFormat);
    }
    if res
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|n| n.parse::<u64>().ok())
        .is_some_and(|n| n > cap as u64)
    {
        return Err(Error::WireSize);
    }
    Ok(())
}
fn encode(value: &Value) -> Result<Bytes, Error> {
    serde_json::to_vec(value)
        .map(Bytes::from)
        .map_err(|_| Error::ResponseFormat)
}
fn map_transport(e: HttpError) -> Error {
    if e == HttpError::Connect {
        Error::Connect
    } else {
        Error::ResponseFormat
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn origin_model_and_credential_frames_are_checked_before_connecting() {
        let local = "http://127.0.0.1:11434";
        let fictional_userinfo = ["fictional-user", "fictional-value"].join(":");
        let userinfo_url = format!(
            "http://{fictional_userinfo}{}127.0.0.1:11434",
            char::from(64)
        );
        for origin in [
            "http://localhost:11434",
            "https://127.0.0.1:11434",
            "http://192.0.2.1:11434",
            "http://127.0.0.1:11434/api/chat",
            "http://127.0.0.1:11434?x=1",
            userinfo_url.as_str(),
        ] {
            assert_eq!(
                validate_target(origin, "fixture:local", Limits::default()),
                Err(Error::Origin)
            );
        }
        for model in [
            "fixture",
            "fixture:cloud",
            "fixture:remote",
            "scope/model:v1",
            "fixture:a:b",
        ] {
            assert_eq!(
                validate_target(local, model, Limits::default()),
                Err(Error::Model)
            );
        }
        assert_eq!(
            validate_target("http://[::1]:11434/", "fixture:local", Limits::default()),
            Ok(())
        );
        let synthetic = ["access", "Token", "=", "fictional-value"].concat();
        assert_eq!(
            validate_question(&synthetic),
            Err(Error::CredentialLikeQuestion)
        );
    }
}
