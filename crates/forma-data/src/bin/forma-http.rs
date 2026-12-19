#![forbid(unsafe_code)]

use forma_data::local_http::{get_local, sse_stream, HttpError, Limits, Media};
use forma_data::{openapi_fixture, postman_fixture, sse_fixture};
use std::{
    env,
    io::{self, Write},
    process::ExitCode,
};

const USAGE: &str="forma-http get http://127.0.0.1:PORT/path [--timeout-ms 1..30000] [--max-bytes 1..2097152] [--json]\nforma-http inspect-sse FIXTURE.sse\nforma-http inspect-openapi DOCUMENT.json\nforma-http inspect-postman COLLECTION.json\nforma-http stream-sse http://127.0.0.1:PORT/path\n\nOne HTTP/1.1 GET to a numeric loopback address. No redirects, retries, credentials, proxy, history or automatic header display. Ctrl+C cancels the request. Default: 5 s, 256 KiB.\n--json  Show a local JSON preview with common credential fields redacted. Free-form text may still be sensitive.\ninspect-sse  Offline, bounded metadata-only preview of an explicitly selected UTF-8 SSE fixture; no URLs, sockets or payload output.\ninspect-openapi  Offline metadata-only inventory of one local JSON OpenAPI 3.0/3.1 document. No reference resolution, validation or collection import.\ninspect-postman  Offline folder, request and method counts from one explicitly selected Postman Collection v2.1 JSON export (max 512 KiB). No reference resolution, validation, import or execution. Postman v3 Native Git YAML collection directories are not supported.\nstream-sse  One explicit loopback SSE GET (127.0.0.1 or [::1]) without redirects, reconnects or authentication. Flushes metadata records as events complete; 5 s total and 256 KiB, Ctrl+C cancels.";

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e)
            if e.downcast_ref::<io::Error>()
                .is_some_and(|io| io.kind() == io::ErrorKind::BrokenPipe) =>
        {
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("forma-http: {e}");
            if e.downcast_ref::<HttpError>() == Some(&HttpError::Cancelled)
                || e.downcast_ref::<sse_stream::Error>() == Some(&sse_stream::Error::Cancelled)
            {
                ExitCode::from(130)
            } else {
                ExitCode::FAILURE
            }
        }
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    // A non-Unicode argument should produce a generic validation error, never a
    // panic that includes a potentially sensitive URL or query string.
    let mut args = env::args_os().skip(1);
    let op = args.next().ok_or("expected get or --help")?;
    let mut stdout = io::BufWriter::new(io::stdout().lock());
    if op == "--help" || op == "-h" {
        writeln!(stdout, "{USAGE}")?;
        stdout.flush()?;
        return Ok(());
    }
    if op == "inspect-sse" {
        let fixture = args.next().ok_or("expected one SSE fixture file")?;
        if args.next().is_some() {
            return Err("expected one SSE fixture file without options".into());
        }
        let inspected = sse_fixture::inspect_file(fixture)?;
        stdout.write_all(&inspected.to_json()?)?;
        writeln!(stdout)?;
        stdout.flush()?;
        return Ok(());
    }
    if op == "inspect-openapi" {
        let fixture = args
            .next()
            .ok_or("expected one OpenAPI JSON fixture file")?;
        if args.next().is_some() {
            return Err("expected one OpenAPI JSON fixture file without options".into());
        }
        let inspected = openapi_fixture::inspect_file(fixture)?;
        stdout.write_all(&inspected.to_json()?)?;
        writeln!(stdout)?;
        stdout.flush()?;
        return Ok(());
    }
    if op == "inspect-postman" {
        let fixture = args
            .next()
            .ok_or("expected one Postman Collection JSON file")?;
        if args.next().is_some() {
            return Err("expected one Postman Collection JSON file without options".into());
        }
        let inspected = postman_fixture::inspect_file(fixture)?;
        stdout.write_all(&inspected.to_json()?)?;
        writeln!(stdout)?;
        stdout.flush()?;
        return Ok(());
    }
    if op == "stream-sse" {
        let raw = args
            .next()
            .ok_or("expected one numeric loopback SSE endpoint")?
            .into_string()
            .map_err(|_| sse_stream::Error::BadEndpoint)?;
        if args.next().is_some() {
            return Err("expected one numeric loopback SSE endpoint without options".into());
        }
        return stream_sse(&raw, &mut stdout);
    }
    if op != "get" {
        return Err("expected get, inspect-sse, inspect-openapi, inspect-postman or stream-sse (see --help)".into());
    }
    let raw = args
        .next()
        .ok_or("missing URL")?
        .into_string()
        .map_err(|_| "invalid URL")?;
    let mut limits = Limits::default();
    let mut json = false;
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--json") => json = true,
            Some("--max-bytes") => {
                limits.max_bytes = args
                    .next()
                    .and_then(|v| v.to_str().and_then(|s| s.parse().ok()))
                    .ok_or("expected byte limit")?
            }
            Some("--timeout-ms") => {
                limits.timeout_ms = args
                    .next()
                    .and_then(|v| v.to_str().and_then(|s| s.parse().ok()))
                    .ok_or("expected deadline in milliseconds")?
            }
            _ => return Err("unknown option (see --help)".into()),
        }
    }
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let response = rt.block_on(get_local(&raw, limits, async {
        let _ = tokio::signal::ctrl_c().await;
    }))?;
    let summary = response.summary();
    let media = match summary.media {
        Media::Json => "json",
        Media::Text => "text",
        Media::Other => "other",
    };
    writeln!(
        stdout,
        "status={} body_bytes={} media={media}",
        summary.status, summary.body_bytes
    )?;
    if json {
        let data = response.redacted_json()?;
        serde_json::to_writer(&mut stdout, &data)?;
        writeln!(stdout)?;
    }
    stdout.flush()?;
    Ok(())
}

fn stream_sse(raw: &str, out: &mut impl Write) -> Result<(), Box<dyn std::error::Error>> {
    let mut stream = sse_stream::Session::start_cli(raw)?;
    while let Some(event) = stream.next_blocking() {
        if let Err(error) = write_record(out, &event.to_json()) {
            stream.cancel();
            let _ = stream.finish();
            return Err(error.into());
        }
    }
    let end = stream.finish()?;
    if end.events_enqueued() != 0 || end.error().is_none() {
        write_record(out, &end.to_json())?;
    }
    match end.error() {
        Some(error) => Err(error.into()),
        None => Ok(()),
    }
}

fn write_record(out: &mut impl Write, value: &serde_json::Value) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(value)?;
    bytes.push(b'\n');
    out.write_all(&bytes)?;
    out.flush()
}
