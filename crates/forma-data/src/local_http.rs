//! One explicit, finite HTTP/1.1 GET to a numeric loopback socket. No DNS,
//! proxies, credentials, redirects, retries, command runner, disk or history.
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::client::conn::http1;
use hyper::header::{CONNECTION, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_TYPE, HOST};
use hyper::{Method, Request, Response, Uri};
use hyper_util::rt::TokioIo;
use serde_json::Value;
use std::fmt;
use std::future::Future;
use std::net::SocketAddr;
use std::time::Duration;
use tokio::net::TcpStream;

pub mod sse_stream;

pub const MAX_BODY: usize = 2 * 1024 * 1024;
pub const MAX_TIMEOUT_MS: u64 = 30_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpError {
    BadEndpoint,
    BadLimits,
    Connect,
    Protocol,
    TimedOut,
    Cancelled,
    BodyTooLarge,
    InvalidJson,
    NotJson,
    EncodedBody,
}
impl fmt::Display for HttpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::BadEndpoint => "expected http://127.0.0.1:PORT/path or http://[::1]:PORT/path (no credentials or fragment)",
            Self::BadLimits => "timeout or body limit outside the supported range",
            Self::Connect => "could not connect to the selected loopback socket",
            Self::Protocol => "invalid or incomplete HTTP/1 response",
            Self::TimedOut => "request deadline expired",
            Self::Cancelled => "request cancelled",
            Self::BodyTooLarge => "response exceeds the selected byte limit",
            Self::InvalidJson => "response body is not valid bounded JSON",
            Self::NotJson => "JSON preview requires an application/json or +json content type",
            Self::EncodedBody => "compressed response bodies are not decoded by this client",
        })
    }
}
impl std::error::Error for HttpError {}

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub timeout_ms: u64,
    pub max_bytes: usize,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            timeout_ms: 5_000,
            max_bytes: 256 * 1024,
        }
    }
}
impl Limits {
    fn check(&self) -> Result<(), HttpError> {
        if !(1..=MAX_TIMEOUT_MS).contains(&self.timeout_ms)
            || !(1..=MAX_BODY).contains(&self.max_bytes)
        {
            return Err(HttpError::BadLimits);
        }
        Ok(())
    }
}

// No Debug/Display: the target path and query may contain private values.
struct Endpoint {
    addr: SocketAddr,
    target: String,
}
impl Endpoint {
    fn parse(raw: &str) -> Result<Self, HttpError> {
        if raw.len() > 8192 || raw.contains('#') {
            return Err(HttpError::BadEndpoint);
        }
        let uri: Uri = raw.parse().map_err(|_| HttpError::BadEndpoint)?;
        if uri.scheme_str() != Some("http") {
            return Err(HttpError::BadEndpoint);
        }
        let authority = uri.authority().ok_or(HttpError::BadEndpoint)?.as_str();
        if authority.contains(['@', '%']) {
            return Err(HttpError::BadEndpoint);
        }
        let addr: SocketAddr = authority.parse().map_err(|_| HttpError::BadEndpoint)?;
        if !addr.ip().is_loopback() || addr.port() == 0 {
            return Err(HttpError::BadEndpoint);
        }
        let target = uri.path_and_query().map_or("/", |pq| pq.as_str());
        // Origin-form only; a query without an explicit slash still needs a '/' on the wire.
        let target = if target.starts_with('?') {
            format!("/{target}")
        } else {
            target.to_owned()
        };
        if !target.starts_with('/') {
            return Err(HttpError::BadEndpoint);
        }
        Ok(Self { addr, target })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Media {
    Json,
    Text,
    Other,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResponseSummary {
    pub status: u16,
    pub body_bytes: usize,
    pub media: Media,
}

/// The default view contains counts, response status, and a coarse media type
/// only. No raw target, headers, cookies, trailers or body in Debug/diagnostics.
pub struct HttpResponse {
    summary: ResponseSummary,
    encoded: bool,
    body: Vec<u8>,
}
impl fmt::Debug for HttpResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.summary.fmt(f)
    }
}
impl HttpResponse {
    pub fn summary(&self) -> ResponseSummary {
        self.summary
    }
    /// User-selected display only, not a general-purpose secret scanner. Credentials
    /// hidden by misleading keys or embedded in free text are unknowable; never log this view.
    pub fn redacted_json(&self) -> Result<Value, HttpError> {
        if self.encoded {
            return Err(HttpError::EncodedBody);
        }
        if self.summary.media != Media::Json {
            return Err(HttpError::NotJson);
        }
        let mut v = serde_json::from_slice(&self.body).map_err(|_| HttpError::InvalidJson)?;
        redact(&mut v);
        Ok(v)
    }
}

/// Executes just one request. Dropping this future, a resolved `cancel` future, or
/// expiry of the single connect+headers+body deadline closes the active transport.
pub async fn get_local(
    raw: &str,
    limits: Limits,
    cancel: impl Future<Output = ()>,
) -> Result<HttpResponse, HttpError> {
    let target = Endpoint::parse(raw)?;
    limits.check()?;
    tokio::select! {
        biased;
        _ = cancel => Err(HttpError::Cancelled),
        outcome = tokio::time::timeout(Duration::from_millis(limits.timeout_ms), exchange(target, limits.max_bytes)) => outcome.map_err(|_|HttpError::TimedOut)?,
    }
}

pub(crate) struct Driver(tokio::task::JoinHandle<()>);
impl Drop for Driver {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Internal transport for explicitly authorized local calls. No DNS, retry,
/// redirects, proxy or cookies; callers own the caps and deadline.
pub(crate) async fn local_request(
    addr: SocketAddr,
    method: Method,
    target: &str,
    body: Option<Bytes>,
) -> Result<(Response<Incoming>, Driver), HttpError> {
    local_request_inner(addr, method, target, body, false).await
}

async fn local_request_inner(
    addr: SocketAddr,
    method: Method,
    target: &str,
    body: Option<Bytes>,
    sse_accept: bool,
) -> Result<(Response<Incoming>, Driver), HttpError> {
    if !addr.ip().is_loopback() || addr.port() == 0 || !target.starts_with('/') {
        return Err(HttpError::BadEndpoint);
    }
    let socket = TcpStream::connect(addr)
        .await
        .map_err(|_| HttpError::Connect)?;
    let mut builder = http1::Builder::new();
    builder.max_headers(64).max_buf_size(16 * 1024);
    let (mut sender, conn) = builder
        .handshake(TokioIo::new(socket))
        .await
        .map_err(|_| HttpError::Protocol)?;
    // Aborting on drop matters: simply dropping a JoinHandle detaches the task and
    // might keep a slow server's socket alive after timeout/cancellation.
    let driver = Driver(tokio::spawn(async move {
        let _ = conn.await;
    }));
    let mut request = Request::builder()
        .method(method)
        .uri(target)
        .header(HOST, addr.to_string())
        .header(CONNECTION, "close");
    if body.is_some() {
        request = request.header(CONTENT_TYPE, "application/json");
    }
    if sse_accept {
        request = request.header(hyper::header::ACCEPT, "text/event-stream");
    }
    let request = request
        .body(Full::new(body.unwrap_or_default()))
        .map_err(|_| HttpError::BadEndpoint)?;
    let response = sender
        .send_request(request)
        .await
        .map_err(|_| HttpError::Protocol)?;
    Ok((response, driver))
}

async fn exchange(endpoint: Endpoint, cap: usize) -> Result<HttpResponse, HttpError> {
    let (resp, _driver) = local_request(endpoint.addr, Method::GET, &endpoint.target, None).await?;
    if resp
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|n| n.parse::<u64>().ok())
        .is_some_and(|n| n > cap as u64)
    {
        return Err(HttpError::BodyTooLarge);
    }
    let media = classify(
        resp.headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or(""),
    );
    let encoded = resp
        .headers()
        .get_all(CONTENT_ENCODING)
        .iter()
        .any(|v| !v.as_bytes().eq_ignore_ascii_case(b"identity"));
    let status = resp.status().as_u16();
    let mut stream = resp.into_body();
    let mut body = Vec::new();
    while let Some(frame) = stream.frame().await {
        let frame = frame.map_err(|_| HttpError::Protocol)?;
        if let Ok(chunk) = frame.into_data() {
            if chunk.len() > cap - body.len() {
                return Err(HttpError::BodyTooLarge);
            }
            body.extend_from_slice(&chunk);
        }
        // Trailers, like headers, never enter the response summary or diagnostics.
    }
    Ok(HttpResponse {
        summary: ResponseSummary {
            status,
            body_bytes: body.len(),
            media,
        },
        encoded,
        body,
    })
}

fn classify(value: &str) -> Media {
    let base = value
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if base == "application/json"
        || base
            .split_once('/')
            .is_some_and(|(_, sub)| sub.ends_with("+json"))
    {
        Media::Json
    } else if base.starts_with("text/") {
        Media::Text
    } else {
        Media::Other
    }
}

fn sensitive_key(key: &str) -> bool {
    let key = key
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect::<String>();
    matches!(
        key.as_str(),
        "auth" | "key" | "pass" | "pwd" | "session" | "headers" | "userinfo"
    ) || [
        "token",
        "authorization",
        "password",
        "passwd",
        "secret",
        "credential",
        "apikey",
        "accesskey",
        "privatekey",
        "cookie",
        "sessionid",
        "connectionstring",
    ]
    .iter()
    .any(|part| key.contains(part))
}
fn redact(value: &mut Value) {
    const MASK: &str = "[REDACTED]";
    match value {
        Value::Array(values) => values.iter_mut().for_each(redact),
        Value::Object(object) => {
            for (key, val) in object {
                if sensitive_key(key) {
                    *val = Value::String(MASK.into());
                } else {
                    redact(val);
                }
            }
        }
        Value::String(s) => {
            let start = s.trim_start();
            let auth = start
                .as_bytes()
                .get(..7)
                .is_some_and(|v| v.eq_ignore_ascii_case(b"bearer "))
                || start
                    .as_bytes()
                    .get(..6)
                    .is_some_and(|v| v.eq_ignore_ascii_case(b"basic "));
            // Avoid reflecting credentials from request-targets or URLs in a JSON echo.
            let private_url = (start.starts_with('/') || start.contains("://"))
                && (start.contains('?') || start.contains('@'));
            if auth || private_url {
                *s = MASK.into();
            }
        }
        _ => {}
    }
}
