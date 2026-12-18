//! One explicit, finite, metadata-only SSE GET to 127.0.0.1 or ::1. An owned
//! network worker never calls a blocking output sink and never reconnects.
use super::{local_request_inner, Endpoint, HttpError};
use crate::sse_fixture::{self, Decoder, EventSummary, MAX_EVENTS, MAX_FIXTURE_BYTES};
use http_body_util::BodyExt;
use hyper::header::{CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_TYPE};
use hyper::{Method, StatusCode, Version};
use serde_json::{json, Value};
use std::fmt;
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio::time::{self, Instant};

pub const DEADLINE: Duration = Duration::from_secs(5);
const QUEUE: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    BadEndpoint,
    Connect,
    Protocol,
    HttpStatus,
    ContentType,
    EncodedBody,
    BodyLimit,
    InvalidUtf8,
    LineLimit,
    EventDataLimit,
    Deadline,
    Cancelled,
    OutputClosed,
    Worker,
}
impl Error {
    fn code(self) -> &'static str {
        match self {
            Self::BadEndpoint => "bad_endpoint",
            Self::Connect => "connect",
            Self::Protocol => "protocol",
            Self::HttpStatus => "http_status",
            Self::ContentType => "content_type",
            Self::EncodedBody => "encoded_body",
            Self::BodyLimit => "body_limit",
            Self::InvalidUtf8 => "invalid_utf8",
            Self::LineLimit => "line_limit",
            Self::EventDataLimit => "event_data_limit",
            Self::Deadline => "deadline",
            Self::Cancelled => "cancelled",
            Self::OutputClosed => "output_closed",
            Self::Worker => "worker",
        }
    }
}
impl fmt::Display for Error {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(match self {
            Self::BadEndpoint => "stream-sse requires http://127.0.0.1:PORT/path or http://[::1]:PORT/path without query, encoding or credentials",
            Self::Connect => "could not connect to the selected SSE loopback socket",
            Self::Protocol => "invalid or incomplete SSE HTTP/1 response",
            Self::HttpStatus => "SSE requires HTTP 200; no redirect was followed",
            Self::ContentType => "expected a single text/event-stream content type with optional UTF-8 charset",
            Self::EncodedBody => "SSE response content encoding is not identity",
            Self::BodyLimit => "SSE response exceeds 256 KiB",
            Self::InvalidUtf8 => "SSE response is not strict UTF-8",
            Self::LineLimit => "SSE response line exceeds 8 KiB",
            Self::EventDataLimit => "SSE response event data exceeds 16 KiB",
            Self::Deadline => "SSE request deadline expired",
            Self::Cancelled => "SSE request cancelled",
            Self::OutputClosed => "SSE metadata receiver closed",
            Self::Worker => "could not run the local SSE worker",
        })
    }
}
impl std::error::Error for Error {}

impl From<HttpError> for Error {
    fn from(error: HttpError) -> Self {
        match error {
            HttpError::Connect => Self::Connect,
            HttpError::BadEndpoint => Self::BadEndpoint,
            _ => Self::Protocol,
        }
    }
}
impl From<sse_fixture::Error> for Error {
    fn from(error: sse_fixture::Error) -> Self {
        match error {
            sse_fixture::Error::FixtureLimit => Self::BodyLimit,
            sse_fixture::Error::InvalidUtf8 => Self::InvalidUtf8,
            sse_fixture::Error::LineLimit => Self::LineLimit,
            sse_fixture::Error::EventDataLimit => Self::EventDataLimit,
            _ => Self::Protocol,
        }
    }
}

/// Redacted, complete event metadata. No payload, actual event name or ID,
/// retry value, endpoint, header, or trailer is retained in this view.
#[derive(Debug)]
pub struct Event {
    index: usize,
    summary: EventSummary,
}
impl Event {
    pub fn to_json(&self) -> Value {
        json!({
            "format":"forma-sse-event", "version":1, "index":self.index,
            "event_kind":if self.summary.custom { "custom" } else { "message" },
            "data_lines":self.summary.data_lines, "data_bytes":self.summary.data_bytes,
            "payloads_included":false,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stop {
    Eof { discarded_tail: bool },
    EventLimit,
}

#[derive(Debug, Default)]
struct Progress {
    enqueued: usize,
    processed_bytes: usize,
}

/// Terminal status for one manual request. An accepted prefix remains valid
/// if the report ends in an error; HTTP/validation failures with no prefix
/// are surfaced by the CLI without any stdout record.
#[derive(Debug)]
pub struct End {
    result: Result<Stop, Error>,
    progress: Progress,
}
impl End {
    pub fn events_enqueued(&self) -> usize {
        self.progress.enqueued
    }
    pub fn error(&self) -> Option<Error> {
        self.result.err()
    }
    pub fn to_json(&self) -> Value {
        let (reason, discarded_tail) = match self.result {
            Ok(Stop::Eof { discarded_tail }) => ("eof", Some(discarded_tail)),
            Ok(Stop::EventLimit) => ("event_limit", None),
            Err(error) => (error.code(), None),
        };
        json!({
            "format":"forma-sse-stream-end", "version":1, "ok":self.result.is_ok(),
            "reason":reason, "events":self.progress.enqueued,
            "body_bytes_processed":self.progress.processed_bytes,
            "discarded_incomplete_tail":discarded_tail,
        })
    }
}

/// Single request worker with a finite metadata queue. Dropping the receiver
/// or sending cancellation stops the worker even when no events are available
/// or its queue is full. Transport lifetime does not depend on stdout progress.
pub struct Session {
    receiver: Option<mpsc::Receiver<Event>>,
    stop: Option<oneshot::Sender<()>>,
    worker: Option<JoinHandle<End>>,
}
impl Session {
    pub fn start(raw: &str) -> Result<Self, Error> {
        Self::start_inner(raw, false)
    }

    /// For an explicitly invoked CLI owning process-wide Ctrl+C handling.
    pub fn start_cli(raw: &str) -> Result<Self, Error> {
        Self::start_inner(raw, true)
    }

    fn start_inner(raw: &str, cancel_on_ctrl_c: bool) -> Result<Self, Error> {
        let endpoint = parse_endpoint(raw)?;
        let (output, receiver) = mpsc::channel(QUEUE);
        let (stop, cancelled) = oneshot::channel();
        let worker = thread::Builder::new()
            .name("forma-local-sse".into())
            .spawn(move || {
                let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    return End {
                        result: Err(Error::Worker),
                        progress: Progress::default(),
                    };
                };
                runtime.block_on(drive(endpoint, &output, async move {
                    if cancel_on_ctrl_c {
                        tokio::select! {
                            biased;
                            _ = cancelled => (),
                            _ = tokio::signal::ctrl_c() => (),
                        }
                    } else {
                        let _ = cancelled.await;
                    }
                }))
            })
            .map_err(|_| Error::Worker)?;
        Ok(Self {
            receiver: Some(receiver),
            stop: Some(stop),
            worker: Some(worker),
        })
    }

    /// Blocking CLI-side read; call outside an async runtime. Never runs on
    /// the thread driving the network and its deadline.
    pub fn next_blocking(&mut self) -> Option<Event> {
        self.receiver.as_mut()?.blocking_recv()
    }

    pub async fn next(&mut self) -> Option<Event> {
        self.receiver.as_mut()?.recv().await
    }

    pub fn cancel(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }

    /// After draining, retrieve the final status. Calling early closes the
    /// metadata receiver and stops transport; no queue can deadlock join.
    pub fn finish(mut self) -> Result<End, Error> {
        drop(self.receiver.take());
        self.worker
            .take()
            .ok_or(Error::Worker)?
            .join()
            .map_err(|_| Error::Worker)
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        self.cancel();
        // Drop never blocks the caller on an OS stdout sink or pending read.
        // The awakened worker performs its own transport teardown.
        drop(self.receiver.take());
    }
}

fn parse_endpoint(raw: &str) -> Result<Endpoint, Error> {
    if raw.len() > 8192 || raw.contains(['?', '#', '@', '%']) {
        return Err(Error::BadEndpoint);
    }
    let authority = raw
        .strip_prefix("http://")
        .and_then(|origin| origin.split('/').next())
        .ok_or(Error::BadEndpoint)?;
    let port = authority
        .strip_prefix("127.0.0.1:")
        .or_else(|| authority.strip_prefix("[::1]:"))
        .ok_or(Error::BadEndpoint)?;
    if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Error::BadEndpoint);
    }
    let result = Endpoint::parse(raw)?;
    if !matches!(
        result.addr.ip(),
        IpAddr::V4(Ipv4Addr::LOCALHOST) | IpAddr::V6(Ipv6Addr::LOCALHOST)
    ) || result.target.starts_with("//")
        || result
            .target
            .split('/')
            .any(|part| matches!(part, "." | ".."))
        || !result
            .target
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~'))
    {
        return Err(Error::BadEndpoint);
    }
    Ok(result)
}

async fn drive(
    endpoint: Endpoint,
    output: &mpsc::Sender<Event>,
    cancel: impl Future<Output = ()>,
) -> End {
    let deadline = Instant::now() + DEADLINE;
    let mut progress = Progress::default();
    let result = tokio::select! {
        biased;
        _ = cancel => Err(Error::Cancelled),
        _ = output.closed() => Err(Error::OutputClosed),
        result = time::timeout_at(deadline, exchange(endpoint, output, &mut progress, deadline)) =>
            result.unwrap_or(Err(Error::Deadline)),
    };
    End { result, progress }
}

async fn exchange(
    endpoint: Endpoint,
    output: &mpsc::Sender<Event>,
    progress: &mut Progress,
    deadline: Instant,
) -> Result<Stop, Error> {
    let (response, _driver) =
        local_request_inner(endpoint.addr, Method::GET, &endpoint.target, None, true).await?;
    if response.version() != Version::HTTP_11 {
        return Err(Error::Protocol);
    }
    if response.status() != StatusCode::OK {
        return Err(Error::HttpStatus);
    }
    response_headers(response.headers())?;
    let mut body = response.into_body();
    let mut decoder = Decoder::default();
    while let Some(frame) = body.frame().await {
        if Instant::now() >= deadline {
            return Err(Error::Deadline);
        }
        let frame = frame.map_err(|_| Error::Protocol)?;
        let Ok(data) = frame.into_data() else {
            continue;
        };
        // Bound synchronous parsing between cancellation/timeout opportunities,
        // even if the body and metadata queue are immediately ready.
        for chunk in data.chunks(4096) {
            let mut chunk = chunk;
            while !chunk.is_empty() {
                if Instant::now() >= deadline {
                    return Err(Error::Deadline);
                }
                let event = decoder.next_event(&mut chunk);
                progress.processed_bytes = decoder.bytes_seen();
                if let Some(summary) = event? {
                    output
                        .send(Event {
                            index: progress.enqueued + 1,
                            summary,
                        })
                        .await
                        .map_err(|_| Error::OutputClosed)?;
                    progress.enqueued += 1;
                    if progress.enqueued == MAX_EVENTS {
                        return Ok(Stop::EventLimit);
                    }
                }
            }
            // Make a ready, busy peer cooperative even with a fast reader.
            tokio::task::yield_now().await;
        }
    }
    if Instant::now() >= deadline {
        return Err(Error::Deadline);
    }
    Ok(Stop::Eof {
        discarded_tail: decoder.finish()?,
    })
}

fn response_headers(headers: &hyper::HeaderMap) -> Result<(), Error> {
    let mut types = headers.get_all(CONTENT_TYPE).into_iter();
    let kind = types
        .next()
        .ok_or(Error::ContentType)?
        .to_str()
        .map_err(|_| Error::ContentType)?;
    if types.next().is_some() || !valid_type(kind) {
        return Err(Error::ContentType);
    }
    let mut encoding = headers.get_all(CONTENT_ENCODING).into_iter();
    if encoding
        .next()
        .is_some_and(|value| !value.as_bytes().eq_ignore_ascii_case(b"identity"))
        || encoding.next().is_some()
    {
        return Err(Error::EncodedBody);
    }
    let mut lengths = headers.get_all(CONTENT_LENGTH).into_iter();
    if let Some(length) = lengths.next() {
        let length = length
            .to_str()
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .ok_or(Error::Protocol)?;
        if lengths.next().is_some() {
            return Err(Error::Protocol);
        }
        if length > MAX_FIXTURE_BYTES as u64 {
            return Err(Error::BodyLimit);
        }
    }
    Ok(())
}
fn valid_type(kind: &str) -> bool {
    let mut parts = kind.split(';');
    if !parts
        .next()
        .is_some_and(|part| part.trim().eq_ignore_ascii_case("text/event-stream"))
    {
        return false;
    }
    if let Some(parameter) = parts.next() {
        let Some((name, value)) = parameter.split_once('=') else {
            return false;
        };
        let value = value.trim();
        let unquoted = value
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .unwrap_or(value);
        if !name.trim().eq_ignore_ascii_case("charset") || !unquoted.eq_ignore_ascii_case("utf-8") {
            return false;
        }
    }
    parts.next().is_none()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{self, Read, Write};
    use std::net::TcpListener;
    use std::time::Instant as WallClock;

    #[test]
    fn endpoint_policy_is_stricter_than_legacy_get() {
        for valid in ["http://127.0.0.1:8080/sse", "http://[::1]:8080/a-b_c.1/~"] {
            assert!(parse_endpoint(valid).is_ok());
        }
        for invalid in [
            "http://127.0.0.2:8080/sse",
            "http://[::ffff:127.0.0.1]:8080/sse",
            "http://192.0.2.1:8080/sse",
            "http://localhost:8080/sse",
            "http://127.0.0.1/sse",
            "http://127.0.0.1:8080/sse?value=fixture",
            "http://127.0.0.1:8080/%73se",
            "http://127.0.0.1:8080/sse#fragment",
            "http://127.0.0.1:8080//target",
            "http://127.0.0.1:8080/../sse",
        ] {
            assert!(matches!(parse_endpoint(invalid), Err(Error::BadEndpoint)));
        }
    }

    #[test]
    fn content_type_is_single_utf8_sse_only() {
        for valid in [
            "text/event-stream",
            " TEXT/EVENT-STREAM ; CHARSET = \"UTF-8\" ",
        ] {
            assert!(valid_type(valid));
        }
        for invalid in [
            "text/plain",
            "text/event-stream; charset=latin-1",
            "text/event-stream; garbage",
            "text/event-stream; charset=utf-8; charset=utf-8",
        ] {
            assert!(!valid_type(invalid));
        }
        let mut headers = hyper::HeaderMap::new();
        headers.append(
            CONTENT_TYPE,
            hyper::header::HeaderValue::from_static("text/event-stream"),
        );
        assert_eq!(response_headers(&headers), Ok(()));
        headers.append(
            CONTENT_TYPE,
            hyper::header::HeaderValue::from_static("text/event-stream"),
        );
        assert_eq!(response_headers(&headers), Err(Error::ContentType));
    }

    fn stalled_output_fixture() -> (String, JoinHandle<()>) {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}/sse", server.local_addr().unwrap());
        let peer = thread::spawn(move || {
            let (mut stream, _) = server.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(9)))
                .unwrap();
            let mut request = Vec::new();
            let mut part = [0; 256];
            while !request.ends_with(b"\r\n\r\n") {
                let size = stream.read(&mut part).unwrap();
                assert!(size > 0);
                request.extend_from_slice(&part[..size]);
                assert!(request.len() < 2048);
            }
            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n").unwrap();
            let block = b"data: synthetic\n\n".repeat(QUEUE * 3);
            write!(stream, "{:x}\r\n", block.len()).unwrap();
            stream.write_all(&block).unwrap();
            stream.write_all(b"\r\n").unwrap();
            // Deliberately never send the final HTTP chunk or EOF.
            let mut byte = [0];
            match stream.read(&mut byte) {
                Ok(0) => (),
                Err(error) if error.kind() == io::ErrorKind::ConnectionReset => (),
                _ => panic!("the stopped metadata worker did not close its socket"),
            }
        });
        (endpoint, peer)
    }

    fn wait_full(session: &Session) {
        let limit = WallClock::now() + Duration::from_secs(2);
        while session.receiver.as_ref().unwrap().len() != QUEUE {
            assert!(
                WallClock::now() < limit,
                "fixture did not fill the metadata queue"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn cancellation_and_drop_close_a_full_queue_without_a_reader() {
        let (endpoint, peer) = stalled_output_fixture();
        let mut session = Session::start(&endpoint).unwrap();
        wait_full(&session);
        session.cancel();
        session.cancel();
        peer.join().unwrap();
        let end = session.finish().unwrap();
        assert_eq!(end.events_enqueued(), QUEUE);
        assert_eq!(end.error(), Some(Error::Cancelled));

        let (endpoint, peer) = stalled_output_fixture();
        let session = Session::start(&endpoint).unwrap();
        wait_full(&session);
        drop(session);
        peer.join().unwrap();
    }

    #[test]
    fn deadline_is_independent_of_full_metadata_queue() {
        let (endpoint, peer) = stalled_output_fixture();
        let session = Session::start(&endpoint).unwrap();
        wait_full(&session);
        // Observe transport close before draining or dropping the receiver.
        peer.join().unwrap();
        let end = session.finish().unwrap();
        assert_eq!(end.events_enqueued(), QUEUE);
        assert_eq!(end.error(), Some(Error::Deadline));
    }
}
