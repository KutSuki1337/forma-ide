//! Run an explicitly selected local program, exposing its actual output/status.
//! Usage: cargo run -p forma-tools --example forma-run -- PROGRAM [ARG ...]
use std::io::{self, Write};
use std::process::ExitCode;

use forma_tools::{run, CommandSpec};

fn main() -> ExitCode {
    match launch() {
        Ok(code) => code,
        Err(err) => {
            eprintln!("forma-run: {err}");
            ExitCode::from(125)
        }
    }
}

fn launch() -> io::Result<ExitCode> {
    let mut args = std::env::args_os().skip(1);
    let Some(program) = args.next() else {
        eprintln!("Usage: forma-run PROGRAM [ARG ...]");
        return Ok(ExitCode::from(2));
    };
    let report = run(&CommandSpec::new(program).args(args))?;
    io::stdout().lock().write_all(&report.stdout)?;
    io::stderr().lock().write_all(&report.stderr)?;
    if report.stdout_truncated || report.stderr_truncated {
        eprintln!(
            "forma-run: output truncated (read {} stdout / {} stderr bytes)",
            report.stdout_bytes, report.stderr_bytes
        );
    }
    let code = if report.timed_out {
        eprintln!("forma-run: timed out");
        124
    } else {
        report
            .exit_code
            .or_else(|| report.signal.map(|n| 128 + n))
            .unwrap_or(1)
    };
    Ok(ExitCode::from(u8::try_from(code).unwrap_or(1)))
}
