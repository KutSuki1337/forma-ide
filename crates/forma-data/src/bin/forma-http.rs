#![forbid(unsafe_code)]

use forma_data::local_http::{get_local, HttpError, Limits, Media};
use std::{
    env,
    io::{self, Write},
    process::ExitCode,
};

const USAGE: &str="forma-http get http://127.0.0.1:PORT/path [--timeout-ms 1..30000] [--max-bytes 1..2097152] [--json]\n\nOne HTTP/1.1 GET to a numeric loopback address. No redirects, retries, credentials, proxy, history or automatic header display. Ctrl+C cancels the request. Default: 5 s, 256 KiB.\n--json  Show a local JSON preview with common credential fields redacted. Free-form text may still be sensitive.";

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
            if e.downcast_ref::<HttpError>() == Some(&HttpError::Cancelled) {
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
    if op != "get" {
        return Err("only get is supported (see --help)".into());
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
