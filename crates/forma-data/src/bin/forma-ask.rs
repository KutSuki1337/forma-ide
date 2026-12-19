#![forbid(unsafe_code)]
use forma_data::ollama_ask::{
    ask_local, validate_target, End, Error as AskError, Limits, Statistics, MAX_QUESTION_BYTES,
};
use forma_data::provider_fixture::{self, Error as FixtureError, Protocol};
use std::{
    env,
    io::{self, BufRead, IsTerminal, Read, Write},
    process::ExitCode,
};

type Error = Box<dyn std::error::Error>;
const HELP:&str="forma-ask http://127.0.0.1:PORT MODEL:TAG --trust-local [--timeout-ms N] [--max-bytes N] [--max-tokens N] [--usage-json]\nforma-ask inspect-response PROTOCOL EXPECTED_MODEL FIXTURE.json\n\nOne typed question to a selected, already installed text model. Use only a trusted Ollama server whose operator has disabled cloud mode (OLLAMA_NO_CLOUD=1). An interactive terminal is required. No prompt arguments, project/file reads, tools, downloads, credentials, history, or provider fallback. Ctrl+C cancels.\n\n--usage-json  After successful Ask completion, write a single versioned JSON line to stderr, not stdout. Reported token counts are decimal strings, or null if unknown; cost is unknown. Failures still use normal diagnostics and do not emit a usage record.\n\ninspect-response  Inspect one local synthetic completed-text JSON fixture without contacting a provider. Select anthropic-messages, openai-responses, or compatible-chat-completions explicitly. Shows only a reported model match and reported token counts; cost unknown, execution disabled. Not a complete protocol validator or identity proof.";

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("forma-ask: {e}");
            if e.downcast_ref::<AskError>() == Some(&AskError::Cancelled) {
                ExitCode::from(130)
            } else {
                ExitCode::FAILURE
            }
        }
    }
}
fn run() -> Result<(), Error> {
    let mut args = env::args_os().skip(1);
    let mut out = io::stdout().lock();
    let origin = args.next().ok_or("expected origin (see --help)")?;
    if origin == "--help" || origin == "-h" {
        writeln!(out, "{HELP}")?;
        out.flush()?;
        return Ok(());
    }
    if origin == "inspect-response" {
        let protocol = args.next().ok_or(FixtureError::Arguments)?;
        let protocol = Protocol::parse(protocol.to_str().ok_or(FixtureError::Arguments)?)?;
        let expected = args.next().ok_or(FixtureError::Arguments)?;
        let expected = expected.to_str().ok_or(FixtureError::ExpectedModel)?;
        let file = args.next().ok_or(FixtureError::Arguments)?;
        if args.next().is_some() {
            return Err(FixtureError::Arguments.into());
        }
        let report = provider_fixture::inspect_file(protocol, expected, file)?;
        out.write_all(&report.to_json()?)?;
        writeln!(out)?;
        out.flush()?;
        return Ok(());
    }
    let origin = origin.into_string().map_err(|_| "invalid origin")?;
    let model = args
        .next()
        .ok_or("expected model:tag (see --help)")?
        .into_string()
        .map_err(|_| "invalid model name")?;
    let mut trusted = false;
    let mut usage_json = false;
    let mut limits = Limits::default();
    while let Some(flag) = args.next() {
        match flag.to_str() {
            Some("--trust-local") => trusted = true,
            Some("--usage-json") => usage_json = true,
            Some("--timeout-ms") => {
                limits.timeout_ms = args
                    .next()
                    .and_then(|v| v.to_str().and_then(|v| v.parse().ok()))
                    .ok_or("expected milliseconds")?;
            }
            Some("--max-bytes") => {
                limits.max_wire_bytes = args
                    .next()
                    .and_then(|v| v.to_str().and_then(|v| v.parse().ok()))
                    .ok_or("expected byte cap")?;
            }
            Some("--max-tokens") => {
                limits.max_tokens = args
                    .next()
                    .and_then(|v| v.to_str().and_then(|v| v.parse().ok()))
                    .ok_or("expected token cap")?;
            }
            _ => return Err("unknown option (see --help)".into()),
        }
    }
    if !trusted {
        return Err(
            "verify cloud mode is disabled on this server, then supply --trust-local".into(),
        );
    }
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(
            "an interactive terminal is required; piped questions/output are disabled".into(),
        );
    }
    validate_target(&origin, &model, limits)?;
    writeln!(
        out,
        "Type one non-sensitive question for the selected local model:"
    )?;
    out.flush()?;
    let mut input = String::new();
    io::stdin()
        .lock()
        .take((MAX_QUESTION_BYTES + 2) as u64)
        .read_line(&mut input)
        .map_err(|_| "could not read UTF-8 question")?;
    let question = input
        .strip_suffix('\n')
        .ok_or("question must end with Enter and fit its byte cap")?;
    let question = question.strip_suffix('\r').unwrap_or(question);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let mut printed = false;
    let answer = runtime.block_on(ask_local(
        &origin,
        &model,
        question,
        limits,
        async {
            let _ = tokio::signal::ctrl_c().await;
        },
        |chunk| {
            printed = true;
            out.write_all(chunk.as_bytes())
                .and_then(|()| out.flush())
                .map_err(|_| AskError::Display)
        },
    ));
    if printed {
        writeln!(out)?;
        out.flush()?;
    }
    let stats = answer?;
    if usage_json {
        write_usage_json(stats, io::stderr().lock())?;
    } else if stats.end == End::Length {
        eprintln!("forma-ask: the model stopped at its generation limit");
    }
    Ok(())
}

fn write_usage_json(stats: Statistics, mut out: impl Write) -> io::Result<()> {
    let end = match stats.end {
        End::Stop => "stop",
        End::Length => "length",
        End::Other => "other",
    };
    // Use decimal strings for exact u64 round-trips even in JSON consumers
    // with limited number precision. Missing counters are not estimated.
    let mut line = serde_json::to_vec(&serde_json::json!({
        "format":"forma-ollama-usage", "version":1, "end":end,
        "reported_usage":{
            "input_tokens":stats.input_tokens.map(|count| count.to_string()),
            "output_tokens":stats.output_tokens.map(|count| count.to_string()),
        },
        "cost":"unknown",
    }))
    .map_err(io::Error::from)?;
    line.push(b'\n');
    out.write_all(&line)?;
    out.flush()
}
