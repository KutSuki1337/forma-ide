use std::ffi::OsString;
use std::fmt::Write as _;
use std::io::{self, Write};
use std::path::Path;
use std::process::ExitCode;

use super::{step_over_once, OutputChannel, PythonLaunch, PythonSession};

const USAGE: &str = "Usage: forma-ide debug python PYTHON DEBUGPY_HOME SCRIPT LINE [--show-locals] [--stop] [--threads-only] [--step-over]\nRuns the selected trusted local script with debugpy 1.8.16. DEBUGPY_HOME contains the debugpy package. Continues after the first breakpoint, unless --stop terminates while paused. With --threads-only, inspect paused thread IDs only, then terminate without continuing; cannot combine with --show-locals or --stop. With --step-over, step once from the exact breakpoint in a single observed paused thread, then terminate; cannot combine with other options. Locals and script output are displayed only with --show-locals. Nothing is written to a log.";

fn escaped(text: &str) -> String {
    let mut result = String::new();
    for ch in text.chars().take(240) {
        if ch.is_control() {
            let _ = write!(result, "{}", ch.escape_default());
        } else {
            result.push(ch);
        }
    }
    result
}

/// This command is explicit and noninteractive; the library session remains
/// available for a future worker-driven GUI. Never parse project launch files.
pub fn cli(args: &[OsString]) -> io::Result<ExitCode> {
    if matches!(args, [flag] if flag == "-h" || flag == "--help") {
        writeln!(io::stdout().lock(), "{USAGE}")?;
        return Ok(ExitCode::SUCCESS);
    }
    let [kind, python, adapter, script, line, options @ ..] = args else {
        return usage();
    };
    if kind != "python" {
        return usage();
    }
    let Some(line) = line
        .to_str()
        .and_then(|s| s.parse().ok())
        .filter(|n| *n > 0)
    else {
        return usage();
    };
    let mut reveal = false;
    let mut stop_after = false;
    let mut threads_only = false;
    let mut step = false;
    for flag in options {
        if flag == "--show-locals" && !reveal {
            reveal = true;
        } else if flag == "--stop" && !stop_after {
            stop_after = true;
        } else if flag == "--threads-only" && !threads_only {
            threads_only = true;
        } else if flag == "--step-over" && !step {
            step = true;
        } else {
            return usage();
        }
    }
    if (threads_only || step) && (reveal || stop_after) || (threads_only && step) {
        return usage();
    }
    let mut spec = PythonLaunch::new(Path::new(python), Path::new(adapter), Path::new(script));
    spec.breakpoints.push(line);
    let run = if step {
        step_over_once(&spec).and_then(|report| {
            let mut out = io::stdout().lock();
            writeln!(
                out,
                "step over: line {} -> line {}; thread {}",
                report.from_line, report.to_line, report.thread_id
            )?;
            writeln!(out, "debuggee terminated while paused")?;
            Ok(0)
        })
    } else {
        debug(&spec, reveal, stop_after, threads_only)
    };
    match run {
        Ok(code) => Ok(ExitCode::from(code)),
        Err(error) => {
            writeln!(io::stderr().lock(), "forma-ide debug: {error}")?;
            Ok(ExitCode::from(1))
        }
    }
}

fn usage() -> io::Result<ExitCode> {
    writeln!(io::stderr().lock(), "{USAGE}")?;
    Ok(ExitCode::from(2))
}

fn debug(
    spec: &PythonLaunch,
    reveal: bool,
    stop_after: bool,
    threads_only: bool,
) -> io::Result<u8> {
    let mut session = if threads_only {
        PythonSession::launch_quiet(spec)?
    } else {
        PythonSession::launch(spec)?
    };
    let stopped = session.wait_for_stop()?;
    if stopped.reason != "breakpoint" {
        return Err(io::Error::other(
            "debug adapter stopped for a reason other than the requested breakpoint",
        ));
    }
    let frames = session.stack_trace(stopped.thread_id)?;
    let top = frames
        .first()
        .ok_or_else(|| io::Error::other("debug adapter returned no stack frames"))?;
    let wanted = spec.program.canonicalize()?;
    let actual = top
        .source
        .as_ref()
        .and_then(|source| source.path.as_deref())
        .ok_or_else(|| io::Error::other("breakpoint does not identify a source file"))?;
    // Check that the adapter stopped in the selected file. A true verified
    // breakpoint may move to the next executable source line.
    let actual = viewer_path(actual)?;
    #[cfg(windows)]
    let same = wanted
        .to_str()
        .and_then(|path| viewer_path(path).ok())
        .and_then(|path| path.to_str().map(|value| value.to_lowercase()))
        .zip(actual.to_str().map(str::to_lowercase))
        .is_some_and(|(a, b)| a == b);
    #[cfg(not(windows))]
    let same = wanted == actual;
    if !same {
        return Err(io::Error::other(
            "breakpoint source differs from the selected script",
        ));
    }
    if !session
        .breakpoints()
        .iter()
        .any(|bp| bp.verified && bp.line == Some(top.line))
    {
        return Err(io::Error::other(
            "adapter did not verify the line at which the script paused",
        ));
    }
    if threads_only {
        let inventory = session.paused_threads()?;
        // Publish the review only after the explicit termination succeeds.
        session.terminate()?;
        let mut out = io::stdout().lock();
        writeln!(
            out,
            "paused thread inventory: {}",
            inventory.thread_ids.len()
        )?;
        writeln!(out, "stopped thread: {}", inventory.stopped_thread_id)?;
        writeln!(
            out,
            "all threads stopped: {}",
            match inventory.all_threads_stopped {
                Some(true) => "yes (adapter reported)",
                Some(false) => "no",
                None => "not reported",
            }
        )?;
        for id in inventory.thread_ids {
            writeln!(out, "thread: {id}")?;
        }
        writeln!(out, "debuggee terminated while paused")?;
        return Ok(0);
    }
    let mut out = io::stdout().lock();
    writeln!(
        out,
        "breakpoint hit at line {}; thread {}",
        top.line, stopped.thread_id
    )?;
    for frame in &frames {
        let path = frame
            .source
            .as_ref()
            .and_then(|s| s.path.as_deref())
            .unwrap_or("?");
        let name = Path::new(path)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("?");
        writeln!(
            out,
            "  {} at {}:{}",
            escaped(&frame.name),
            escaped(name),
            frame.line
        )?;
    }
    if reveal {
        if let Some(scope) = session.scopes(top.id)?.into_iter().find(|scope| {
            scope.presentation_hint.as_deref() == Some("locals") || scope.name == "Locals"
        }) {
            for variable in session
                .variables(scope.variables_reference)?
                .iter()
                .take(64)
            {
                writeln!(
                    out,
                    "  {} = {}",
                    escaped(&variable.name),
                    escaped(&variable.value)
                )?;
            }
        }
    }
    if stop_after {
        session.terminate()?;
        writeln!(out, "debuggee terminated while paused")?;
        return Ok(0);
    }
    session.continue_execution(stopped.thread_id)?;
    let code = session.wait_for_exit()?;
    if reveal {
        let (output, dropped) = session.take_output();
        for message in output {
            let channel = match message.channel {
                OutputChannel::Stdout => "stdout",
                OutputChannel::Stderr => "stderr",
            };
            for line in message.text.lines() {
                writeln!(out, "{channel}: {}", escaped(line))?;
            }
        }
        if dropped > 0 {
            writeln!(out, "output omitted: {dropped} bytes")?;
        }
    }
    session.disconnect()?;
    writeln!(
        out,
        "debuggee exit: {}",
        code.map_or_else(|| "not reported".to_owned(), |v| v.to_string())
    )?;
    Ok(code.and_then(|v| u8::try_from(v).ok()).unwrap_or(1))
}

// Adapter paths are untrusted metadata. Never open or canonicalize its path
// just because the debuggee reported it; only compare in lexical form after
// stripping Rust's Windows extended-length prefix for normal absolute paths.
fn viewer_path(value: &str) -> io::Result<std::path::PathBuf> {
    let path = Path::new(value);
    if !path.is_absolute() {
        return Err(io::Error::other(
            "breakpoint source is not an absolute path",
        ));
    }
    #[cfg(windows)]
    let path = Path::new(value.strip_prefix(r"\\?\").unwrap_or(value));
    Ok(path.to_path_buf())
}
