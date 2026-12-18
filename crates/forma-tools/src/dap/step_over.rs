//! One explicit step on a freshly launched, trusted local Python debuggee.
//! No locals, source fetching, arbitrary thread selection or reusable resume.

use std::io;
use std::path::Path;
use std::time::SystemTime;

use serde_json::{json, Value};

use crate::toolchains::{paths::LocalPaths, Tool};

use super::{
    dap_path, frame::invalid, input, Pause, PythonLaunch, PythonSession, SUPPORTED_DEBUGPY,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StepOverReport {
    pub from_line: u32,
    pub to_line: u32,
    pub thread_id: i64,
}

/// Launch the explicit trusted script, take exactly one DAP next and report
/// only a verified same-file step stop after terminating the owned session.
/// Debugpy does not guarantee single-thread execution. Refuse unless its
/// before/after observations report the same sole, fully paused thread.
pub fn step_over_once(spec: &PythonLaunch) -> io::Result<StepOverReport> {
    let selected = checked_launch(spec)?;
    let pinned = ProgramStamp::read(&selected.program)?;
    let mut debug = PythonSession::launch_for_step(&selected)?;
    let result = if debug.program != selected.program {
        Err(invalid("the selected step-over script changed"))
    } else {
        step(&mut debug, selected.breakpoints[0], pinned)
    };
    match result {
        Ok(report) => {
            debug.terminate().map_err(|error| {
                io::Error::new(
                    error.kind(),
                    "step-over stop was verified, but debuggee cleanup was not confirmed",
                )
            })?;
            Ok(report)
        }
        Err(error) => {
            debug.pause = None;
            if debug.session.abort().is_err() {
                Err(io::Error::new(
                    error.kind(),
                    "step-over failed; debuggee cleanup was not confirmed",
                ))
            } else {
                Err(error)
            }
        }
    }
}

fn checked_launch(spec: &PythonLaunch) -> io::Result<PythonLaunch> {
    if !matches!(spec.breakpoints.as_slice(), [line] if *line > 0) || spec.cwd.is_some() {
        return Err(input(
            "step-over requires one exact breakpoint and the script's default directory",
        ));
    }
    let unavailable =
        || input("step-over requires explicit local Python, debugpy and script paths");
    let local = LocalPaths::new().map_err(|_| unavailable())?;
    let python = local
        .native_binary(Tool::Python, &spec.python)
        .map_err(|_| unavailable())?;
    let select = |path: &Path| local.canonical_local(path).map_err(|_| unavailable());
    let debugpy_home = select(&spec.debugpy_home)?;
    for item in [
        "debugpy/adapter".to_owned(),
        "debugpy/adapter/__main__.py".to_owned(),
        format!("debugpy-{SUPPORTED_DEBUGPY}.dist-info/METADATA"),
    ] {
        if !select(&debugpy_home.join(item))?.starts_with(&debugpy_home) {
            return Err(unavailable());
        }
    }
    Ok(PythonLaunch {
        python,
        debugpy_home,
        program: select(&spec.program)?,
        ..spec.clone()
    })
}

fn step(
    debug: &mut PythonSession,
    wanted: u32,
    pinned: ProgramStamp,
) -> io::Result<StepOverReport> {
    let stopped = debug.wait_for_stop()?;
    if stopped.reason != "breakpoint" {
        return Err(invalid(
            "step-over did not start at the requested breakpoint",
        ));
    }
    let before = debug.require_stopped()?;
    let from_line = location(debug, before)?;
    if from_line != wanted {
        return Err(invalid(
            "step-over requires the exact verified breakpoint line",
        ));
    }
    sole_thread(debug, before)?;
    pinned.check(&debug.program)?;
    observe_pause(debug, before)?;

    // The pinned adapter's next implementation only consumes threadId. Do
    // not send unsupported singleThread/granularity promises. Invalidate the
    // old pause as soon as the one request is attempted; never retry it.
    debug.pause = None;
    debug
        .session
        .call("next", json!({"threadId":before.stopped_thread_id}))?;
    let stopped = debug.wait_for_stop()?;
    let after = debug.require_stopped()?;
    if stopped.reason != "step"
        || after.stopped_thread_id != before.stopped_thread_id
        || !debug
            .session
            .is_step_stop(before.generation, after.generation)
    {
        return Err(invalid(
            "adapter did not report the expected step-over stop",
        ));
    }
    let to_line = location(debug, after)?;
    if to_line == from_line {
        return Err(invalid(
            "adapter did not verify a different source line after step-over",
        ));
    }
    sole_thread(debug, after)?;
    pinned.check(&debug.program)?;
    observe_pause(debug, after)?;
    Ok(StepOverReport {
        from_line,
        to_line,
        thread_id: after.stopped_thread_id,
    })
}

fn sole_thread(debug: &mut PythonSession, pause: Pause) -> io::Result<()> {
    let inventory = debug.paused_threads()?;
    if inventory.generation != pause.generation
        || inventory.stopped_thread_id != pause.stopped_thread_id
        || inventory.all_threads_stopped != Some(true)
        || inventory.thread_ids != [pause.stopped_thread_id]
    {
        return Err(invalid("step-over requires one verified paused thread"));
    }
    Ok(())
}

fn observe_pause(debug: &mut PythonSession, pause: Pause) -> io::Result<()> {
    debug.session.observe_buffered()?;
    if !debug.session.is_current(pause.generation) {
        return Err(invalid("debuggee changed state during step-over"));
    }
    Ok(())
}

fn location(debug: &mut PythonSession, pause: Pause) -> io::Result<u32> {
    observe_pause(debug, pause)?;
    let body = debug.session.call(
        "stackTrace",
        json!({"threadId":pause.stopped_thread_id,"startFrame":0,"levels":1}),
    )?;
    observe_pause(debug, pause)?;
    top_line(&body, &debug.program)
}

fn top_line(body: &Value, selected: &Path) -> io::Result<u32> {
    let Some([frame]) = body["stackFrames"].as_array().map(Vec::as_slice) else {
        return Err(invalid("adapter returned no unique step-over top frame"));
    };
    let source = &frame["source"];
    if source
        .get("sourceReference")
        .is_some_and(|reference| reference.as_u64() != Some(0))
    {
        return Err(invalid("step-over source is not an ordinary local file"));
    }
    let path = source["path"]
        .as_str()
        .ok_or_else(|| invalid("step-over frame has no source path"))?;
    if !same_source(selected, path) {
        return Err(invalid("step-over source differs from the selected script"));
    }
    frame["line"]
        .as_u64()
        .and_then(|line| u32::try_from(line).ok())
        .filter(|&line| line > 0)
        .ok_or_else(|| invalid("adapter returned an invalid step-over source line"))
}

fn same_source(selected: &Path, observed: &str) -> bool {
    let path = Path::new(observed);
    if !path.is_absolute() || dap_path(path).is_err() {
        return false;
    }
    let Ok(selected) = dap_path(selected) else {
        return false;
    };
    #[cfg(not(windows))]
    {
        selected == observed
    }
    #[cfg(windows)]
    {
        fn drive_path(path: &str) -> Option<String> {
            let plain = path
                .strip_prefix(r"\\?\")
                .unwrap_or(path)
                .replace('/', "\\");
            let bytes = plain.as_bytes();
            if !matches!(bytes, [drive, b':', b'\\', ..] if drive.is_ascii_alphabetic()) {
                return None;
            }
            // Drive letters are aliases; directory/file names must match
            // exactly (Windows supports case-sensitive directories).
            let mut plain = plain;
            plain[..1].make_ascii_uppercase();
            Some(plain)
        }
        drive_path(selected)
            .zip(drive_path(observed))
            .is_some_and(|(a, b)| a == b)
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct ProgramStamp {
    size: u64,
    modified: SystemTime,
    #[cfg(unix)]
    unix: (u64, u64, i64, i64),
    #[cfg(windows)]
    windows: (u64, u32),
}

impl ProgramStamp {
    fn read(path: &Path) -> io::Result<Self> {
        let unavailable = || invalid("the selected step-over script could not be verified");
        let meta = std::fs::symlink_metadata(path).map_err(|_| unavailable())?;
        if !meta.file_type().is_file() {
            return Err(unavailable());
        }
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        #[cfg(windows)]
        use std::os::windows::fs::MetadataExt;
        #[cfg(windows)]
        if meta.file_attributes() & 0x400 != 0 {
            return Err(unavailable());
        }
        Ok(Self {
            size: meta.len(),
            modified: meta.modified().map_err(|_| unavailable())?,
            #[cfg(unix)]
            unix: (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec()),
            #[cfg(windows)]
            windows: (meta.creation_time(), meta.file_attributes()),
        })
    }

    fn check(self, path: &Path) -> io::Result<()> {
        if self != Self::read(path)? {
            return Err(invalid("the selected step-over script changed"));
        }
        Ok(())
    }
}
