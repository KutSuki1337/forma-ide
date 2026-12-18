use std::ffi::OsString;
use std::io::{self, Write};
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use serde::Serialize;

use super::state::PreparedState;
use super::{input, tool, ErrorKind, PythonSuite, Result, RetryState, TestError};

const USAGE: &str = "Usage: forma-ide tests python list|run|retry ABSOLUTE_PROJECT --python ABSOLUTE_CPYTHON --trust-project [OPTIONS]\nOptions: --start RELATIVE_DIRECTORY; --timeout-ms 25..120000; run: --test EXACT_ID and/or --state ABSOLUTE_FILE; retry: --state ABSOLUTE_FILE.\nEven list imports code in the explicitly trusted project. Only standard CPython unittest, no dependency installation, and no captured project logs. Exit codes: 0 complete/pass, 1 failing cases, 2 invalid selection/state, 4 deadline/import/worker or incomplete suite.";

#[derive(Serialize)]
struct Listing {
    count: usize,
    tests: Vec<String>,
}

fn json(out: &mut impl Write, value: &impl Serialize) -> Result<()> {
    serde_json::to_writer(&mut *out, value)
        .map_err(|_| tool("unable to write structured unittest result"))?;
    writeln!(out).map_err(|_| tool("unable to write structured unittest result"))
}

fn invoke(args: &[OsString], out: &mut impl Write) -> Result<u8> {
    let [action, project, options @ ..] = args else {
        return Err(input(USAGE));
    };
    let action = action
        .to_str()
        .filter(|value| matches!(*value, "list" | "run" | "retry"))
        .ok_or_else(|| input(USAGE))?;
    let (mut python, mut start, mut state, mut selected, mut timeout) =
        (None, None, None, None, None);
    let mut trust = false;
    let mut options = options.iter();
    while let Some(flag) = options.next() {
        if flag == "--trust-project" && !trust {
            trust = true;
            continue;
        }
        let value = options.next().ok_or_else(|| input(USAGE))?;
        if flag == "--python" && python.is_none() {
            python = Some(Path::new(value));
        } else if flag == "--start" && start.is_none() {
            start = Some(Path::new(value));
        } else if flag == "--state" && state.is_none() && action != "list" {
            state = Some(Path::new(value));
        } else if flag == "--test" && selected.is_none() && action == "run" {
            selected = Some(
                value
                    .to_str()
                    .ok_or_else(|| input("unittest exact test ID must be UTF-8"))?
                    .to_owned(),
            );
        } else if flag == "--timeout-ms" && timeout.is_none() {
            let milliseconds = value
                .to_str()
                .and_then(|value| value.parse::<u64>().ok())
                .ok_or_else(|| input("unittest timeout must be a whole number of milliseconds"))?;
            timeout = Some(Duration::from_millis(milliseconds));
        } else {
            return Err(input(USAGE));
        }
    }
    if !trust {
        return Err(input(
            "unittest list/run/retry import project code; explicitly opt in with --trust-project",
        ));
    }
    if action == "retry" && state.is_none() {
        return Err(input("unittest retry requires an explicit --state file"));
    }
    let interpreter =
        python.ok_or_else(|| input("select a local absolute CPython path with --python"))?;
    let mut suite = PythonSuite::select_trusted(Path::new(project), interpreter, start)?;
    if let Some(timeout) = timeout {
        suite = suite.timeout(timeout)?;
    }
    if action == "list" {
        let tests = suite.list()?;
        json(
            out,
            &Listing {
                count: tests.len(),
                tests,
            },
        )?;
        return Ok(0);
    }
    let state = state
        .map(|path| PreparedState::open(&suite, path, action == "retry"))
        .transpose()?;
    let report = if action == "retry" {
        let previous = state
            .as_ref()
            .and_then(|(_, state)| state.as_ref())
            .ok_or_else(|| input("unittest retry state is missing"))?;
        suite.retry(previous)?
    } else {
        suite.run(&selected.into_iter().collect::<Vec<_>>())?
    };
    if !report.complete() {
        json(out, &report)?;
        return Ok(4);
    }
    if let Some((path, _)) = state {
        path.save(&suite, &RetryState::from_report(&suite, &report)?)?;
    }
    json(out, &report)?;
    let failed = report.failed().next().is_some();
    Ok(u8::from(failed))
}

pub fn cli(args: &[OsString]) -> io::Result<ExitCode> {
    if matches!(args, [flag] if flag == "-h" || flag == "--help") {
        writeln!(io::stdout().lock(), "{USAGE}")?;
        return Ok(ExitCode::SUCCESS);
    }
    match invoke(args, &mut io::stdout().lock()) {
        Ok(code) => Ok(ExitCode::from(code)),
        Err(TestError { kind, message }) => {
            let (label, code) = match kind {
                ErrorKind::Input => ("input", 2),
                ErrorKind::Tool => ("tool", 4),
                ErrorKind::Timeout => ("timeout", 4),
                ErrorKind::Discovery => ("discovery", 4),
            };
            writeln!(
                io::stderr().lock(),
                "forma-ide tests python [{label}]: {message}"
            )?;
            Ok(ExitCode::from(code))
        }
    }
}
