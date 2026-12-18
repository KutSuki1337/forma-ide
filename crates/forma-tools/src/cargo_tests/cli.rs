use std::ffi::OsString;
use std::io::{self, Write};
use std::path::Path;
use std::process::ExitCode;

use super::{CargoSuite, FailureKind, Result, RetryState, TestError, TestReport, Verdict};

const USAGE: &str = "Usage: forma-ide tests list PROJECT\n       forma-ide tests run PROJECT [--filter TEXT] [--state FILE]\n       forma-ide tests retry PROJECT --state FILE\n       forma-ide tests python --help\nList compiles and executes the selected trusted project's test harnesses. Cargo runs offline and locked. State is optional and must be outside the project. Codes: 0 pass, 1 failed tests, 2 invalid input, 3 build failed, 4 tool/harness error.";

/// Rust's libtest terminal protocol is text; keep descriptions readable without
/// interpreting control characters from the trusted-but-fallible child process.
fn plain(text: &str) -> String {
    let mut safe = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch.is_control() && !matches!(ch, '\n' | '\t') {
            safe.extend(ch.escape_default());
        } else {
            safe.push(ch);
        }
    }
    safe
}

fn report(report: &TestReport, out: &mut impl Write) -> io::Result<u8> {
    let mut counts = [0; 3];
    for case in &report.cases {
        let (index, tag) = match case.verdict {
            Verdict::Passed => (0, "PASS"),
            Verdict::Failed => (1, "FAIL"),
            Verdict::Ignored => (2, "SKIP"),
        };
        counts[index] += 1;
        writeln!(
            out,
            "{tag} {}:{} {} [{}]",
            plain(&case.id.target.kind),
            plain(&case.id.target.name),
            plain(&case.id.name),
            plain(&case.id.target.package_id)
        )?;
        if let Some(loc) = &case.location {
            writeln!(out, "  {}:{}:{}", plain(&loc.path), loc.line, loc.column)?;
        }
        if let Some(detail) = &case.diagnostic {
            writeln!(out, "{}", plain(detail))?;
        }
    }
    writeln!(
        out,
        "{} passed; {} failed; {} ignored",
        counts[0], counts[1], counts[2]
    )?;
    Ok(u8::from(counts[1] > 0))
}

fn invoke(args: &[OsString], out: &mut impl Write) -> Result<u8> {
    let [action, root, options @ ..] = args else {
        return Err(TestError::input(USAGE));
    };
    let suite = CargoSuite::detect(root)?
        .ok_or_else(|| TestError::input("no Cargo.toml at the selected path"))?;
    let mut filter = None;
    let mut state = None;
    let mut options = options.iter();
    while let Some(flag) = options.next() {
        let value = options.next().ok_or_else(|| TestError::input(USAGE))?;
        if flag == "--filter" && filter.is_none() {
            filter = Some(
                value
                    .to_str()
                    .ok_or_else(|| TestError::input("test filter must be valid UTF-8"))?,
            );
        } else if flag == "--state" && state.is_none() {
            state = Some(Path::new(value));
        } else {
            return Err(TestError::input(USAGE));
        }
    }
    match action.to_str() {
        Some("list") if state.is_none() && filter.is_none() => {
            let ids = suite.discover()?;
            for id in &ids {
                writeln!(
                    out,
                    "{}:{} {} [{}]",
                    plain(&id.target.kind),
                    plain(&id.target.name),
                    plain(&id.name),
                    plain(&id.target.package_id)
                )?;
            }
            writeln!(out, "{} test(s)", ids.len())?;
            Ok(0)
        }
        Some("run") => {
            if let Some(path) = state {
                let target = super::state::checked_path(&suite, path)?;
                // Fail before running if this explicitly chosen state path
                // already holds an unrelated file. Save rechecks at commit.
                if std::fs::symlink_metadata(&target).is_ok() {
                    RetryState::load(&suite, &target)?;
                }
            }
            let result = suite.run(filter)?;
            if let Some(path) = state {
                result.retry_state().save(&suite, path)?;
            }
            Ok(report(&result, out)?)
        }
        Some("retry") if filter.is_none() && state.is_some() => {
            let path = state.expect("checked above");
            let previous = RetryState::load(&suite, path)?;
            let result = suite.retry(&previous)?;
            result.retry_state().save(&suite, path)?;
            Ok(report(&result, out)?)
        }
        _ => Err(TestError::input(USAGE)),
    }
}

/// User-facing entry point. Pass the words *after* `forma-ide tests`.
/// Exit codes distinguish failing tests (1), invalid input/state (2), a
/// failed Cargo build (3), and a supervisor/protocol failure (4).
pub fn cli(args: &[OsString]) -> io::Result<ExitCode> {
    if let [language, tail @ ..] = args {
        if language == "python" {
            return crate::python_tests::cli(tail);
        }
    }
    if matches!(args, [flag] if flag == "-h" || flag == "--help") {
        writeln!(io::stdout().lock(), "{USAGE}")?;
        return Ok(ExitCode::SUCCESS);
    }
    match invoke(args, &mut io::stdout().lock()) {
        Ok(code) => Ok(ExitCode::from(code)),
        Err(error) => {
            let (tag, code) = match error.kind {
                FailureKind::Input => ("input", 2),
                FailureKind::Build => ("build", 3),
                FailureKind::Tool => ("tool", 4),
            };
            writeln!(
                io::stderr().lock(),
                "forma-ide tests [{tag}]: {}",
                plain(&error.message)
            )?;
            Ok(ExitCode::from(code))
        }
    }
}
