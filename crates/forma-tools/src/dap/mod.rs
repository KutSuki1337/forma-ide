//! An explicit local debugpy launch over DAP stdio. This is a trusted code
//! execution feature, not a sandbox. No project configs are interpreted, no
//! PID attach, module/eval, terminal or remote requests are exposed. debugpy
//! uses loopback internally between adapter and launcher; Forma opens no port.
//! All API calls wait for the real adapter; call from a worker, not a UI loop.

// Transport purposely stays internal. Generic users can reuse only framing.
mod cli;
mod frame;
mod session;
mod step_over;
mod threads;
mod transport;

pub use cli::cli;
pub use frame::{FrameDecoder, FramedReader, FramedWriter, MAX_FRAME};
pub use session::{DebugOutput, OutputChannel};
pub use step_over::{step_over_once, StepOverReport};
pub use threads::PausedThreads;

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};

use frame::invalid;
use session::Session;
use threads::Pause;
use transport::Transport;

/// Runtime adapter reviewed and exercised by the first native Linux gate.
/// Users provision it separately; Forma does not download tools itself.
pub const SUPPORTED_DEBUGPY: &str = "1.8.16";
const MAX_LINES: usize = 32;

#[derive(Clone, Debug)]
pub struct PythonLaunch {
    /// Explicit path only. No fallback to a project-controlled executable.
    pub python: PathBuf,
    /// Explicit directory where the approved debugpy wheel was unpacked (or
    /// trusted site-packages directory), containing debugpy/adapter.
    pub debugpy_home: PathBuf,
    /// Explicit script only; no launch.json discovery, hooks, modules, code
    /// strings or process ID supplied by the adapter.
    pub program: PathBuf,
    pub cwd: Option<PathBuf>,
    pub breakpoints: Vec<u32>,
    /// Per-operation not session-lifetime timeout.
    pub timeout: Duration,
}

impl PythonLaunch {
    pub fn new(
        python: impl Into<PathBuf>,
        debugpy_home: impl Into<PathBuf>,
        program: impl Into<PathBuf>,
    ) -> Self {
        Self {
            python: python.into(),
            debugpy_home: debugpy_home.into(),
            program: program.into(),
            cwd: None,
            breakpoints: Vec::new(),
            timeout: Duration::from_secs(8),
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Breakpoint {
    pub id: Option<i64>,
    pub verified: bool,
    pub line: Option<u32>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Stop {
    pub reason: String,
    #[serde(rename = "threadId")]
    pub thread_id: i64,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Source {
    pub name: Option<String>,
    /// An informational path; no read permission granted by its presence.
    pub path: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct StackFrame {
    pub id: i64,
    pub name: String,
    pub source: Option<Source>,
    pub line: u32,
    pub column: u32,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Scope {
    pub name: String,
    pub presentation_hint: Option<String>,
    pub variables_reference: i64,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Variable {
    pub name: String,
    pub value: String,
    #[serde(rename = "type")]
    pub type_name: Option<String>,
    pub variables_reference: i64,
}

/// Local session owning one native adapter. Drop closes stdio (which asks the
/// adapter to end the debuggee) and reaps its group. Explicit disconnect is
/// preferred. Runtime stdout, locals and JSON are kept in memory, never logged.
pub struct PythonSession {
    session: Session,
    breakpoints: Vec<Breakpoint>,
    program: PathBuf,
    pause: Option<Pause>,
    terminate_supported: bool,
}

impl PythonSession {
    pub fn launch(spec: &PythonLaunch) -> io::Result<Self> {
        Self::launch_inner(spec, true, false)
    }

    fn launch_quiet(spec: &PythonLaunch) -> io::Result<Self> {
        Self::launch_inner(spec, false, false)
    }

    fn launch_for_step(spec: &PythonLaunch) -> io::Result<Self> {
        Self::launch_inner(spec, false, true)
    }

    fn launch_inner(
        spec: &PythonLaunch,
        capture_output: bool,
        require_exact_breakpoint: bool,
    ) -> io::Result<Self> {
        if spec.timeout < Duration::from_millis(100) || spec.timeout > Duration::from_secs(60) {
            return Err(input("debug timeout must be between 100 ms and 60 s"));
        }
        if spec.breakpoints.is_empty()
            || spec.breakpoints.len() > MAX_LINES
            || spec.breakpoints.contains(&0)
        {
            return Err(input("provide 1 to 32 positive breakpoint lines"));
        }
        let python = canonical_file(&spec.python)?;
        let program = canonical_file(&spec.program)?;
        let cwd = match &spec.cwd {
            Some(path) => canonical_dir(path)?,
            None => program
                .parent()
                .ok_or_else(|| input("script working directory missing"))?
                .to_path_buf(),
        };
        let adapter = pinned_adapter(&spec.debugpy_home)?;
        let program_path = dap_path(&program)?;
        let python_path = dap_path(&python)?;
        let cwd_path = dap_path(&cwd)?;
        let adapter_boot = Transport::launch(
            &python,
            &adapter,
            &adapter,
            spec.timeout.min(Duration::from_secs(3)),
        )?;
        let mut session = Session::new(adapter_boot, spec.timeout, capture_output);
        let caps = session.call(
            "initialize",
            json!({
                "clientID": "forma", "clientName": "Forma IDE", "adapterID": "debugpy",
                "linesStartAt1":true, "columnsStartAt1":true, "pathFormat":"path",
                "supportsRunInTerminalRequest":false, "supportsStartDebuggingRequest":false,
                "supportsArgsCanBeInterpretedByShell":false, "supportsVariablePaging":false
            }),
        )?;
        if caps["supportsConfigurationDoneRequest"] != true {
            return Err(invalid(
                "debug adapter does not support DAP configurationDone",
            ));
        }
        let info = session.call("debugpySystemInfo", json!({}))?;
        if info["debugpy"]["version"] != SUPPORTED_DEBUGPY {
            return Err(input(
                "unsupported debugpy version; this adapter requires 1.8.16",
            ));
        }
        let terminate_supported = caps["supportsTerminateRequest"] == true;
        let start = session.start_request(
            "launch",
            json!({
                "program": program_path, "cwd": cwd_path,
                "python": [python_path, "-I", "-S", "-B"],
                "console": "internalConsole", "redirectOutput": true,
                "justMyCode": true, "stopOnEntry": false, "subProcess":false,
                "debugAdapterHost": "127.0.0.1"
            }),
        )?;
        // launch is deliberately pending until after configurationDone.
        session.event("initialized")?;
        let requested: Vec<_> = spec
            .breakpoints
            .iter()
            .map(|line| json!({"line":line}))
            .collect();
        let reply = session.call(
            "setBreakpoints",
            json!({
                "source": {"path":program_path}, "breakpoints":requested, "sourceModified":false
            }),
        )?;
        let breakpoints: Vec<Breakpoint> = body(reply, "breakpoints")?;
        if breakpoints.len() != spec.breakpoints.len() {
            return Err(invalid("adapter returned the wrong number of breakpoints"));
        }
        if require_exact_breakpoint
            && !matches!(
                (spec.breakpoints.as_slice(), breakpoints.as_slice()),
                ([line], [bp]) if bp.verified && bp.line == Some(*line)
            )
        {
            if session.abort().is_err() {
                return Err(invalid(
                    "unverified breakpoint; debuggee cleanup was not confirmed",
                ));
            }
            return Err(invalid(
                "adapter did not verify the exact step-over breakpoint",
            ));
        }
        session.call("configurationDone", json!({}))?;
        session.response(start)?;
        Ok(Self {
            session,
            breakpoints,
            program,
            pause: None,
            terminate_supported,
        })
    }

    pub fn breakpoints(&self) -> &[Breakpoint] {
        &self.breakpoints
    }

    pub fn wait_for_stop(&mut self) -> io::Result<Stop> {
        if self
            .pause
            .is_some_and(|pause| self.session.is_current(pause.generation))
        {
            return Err(input("continue the current stop before waiting again"));
        }
        self.pause = None;
        let (body, generation) = self.session.stop_event()?;
        let all_threads_stopped = match body.get("allThreadsStopped") {
            None => None,
            Some(Value::Bool(value)) => Some(*value),
            _ => return Err(invalid("invalid all-threads-stopped indicator")),
        };
        let stop: Stop = decode(body)?;
        if stop.thread_id <= 0 {
            return Err(invalid("invalid stopped thread ID"));
        }
        self.pause = Some(Pause {
            generation,
            stopped_thread_id: stop.thread_id,
            all_threads_stopped,
        });
        Ok(stop)
    }

    /// Read bounded numeric IDs from the current observed pause, not thread
    /// names, source, variable data or anything inferred from a missing flag.
    /// An error during an initiated inspection closes the owned session.
    pub fn paused_threads(&mut self) -> io::Result<PausedThreads> {
        let pause = self.require_stopped()?;
        let result = (|| {
            self.session.observe_buffered()?;
            self.check_pause(pause)?;
            let body = self.session.call("threads", json!({}))?;
            self.session.observe_buffered()?;
            self.check_pause(pause)?;
            threads::project(&body, pause)
        })();
        match result {
            Ok(inventory) => Ok(inventory),
            Err(error) => {
                self.pause = None;
                if self.session.abort().is_err() {
                    Err(io::Error::new(
                        error.kind(),
                        "debug thread inspection failed; debuggee cleanup was not confirmed",
                    ))
                } else {
                    Err(error)
                }
            }
        }
    }

    fn check_pause(&self, pause: Pause) -> io::Result<()> {
        if self.session.is_current(pause.generation) {
            Ok(())
        } else {
            Err(invalid("debuggee changed state during thread inspection"))
        }
    }

    pub fn stack_trace(&mut self, thread_id: i64) -> io::Result<Vec<StackFrame>> {
        self.require_stopped()?;
        let data = self.session.call(
            "stackTrace",
            json!({"threadId":thread_id,"startFrame":0,"levels":20}),
        )?;
        body(data, "stackFrames")
    }

    pub fn scopes(&mut self, frame_id: i64) -> io::Result<Vec<Scope>> {
        self.require_stopped()?;
        let data = self.session.call("scopes", json!({"frameId":frame_id}))?;
        body(data, "scopes")
    }

    pub fn variables(&mut self, variables_reference: i64) -> io::Result<Vec<Variable>> {
        self.require_stopped()?;
        if variables_reference <= 0 {
            return Err(input("invalid variables reference"));
        }
        let data = self.session.call(
            "variables",
            json!({"variablesReference":variables_reference}),
        )?;
        body(data, "variables")
    }

    pub fn continue_execution(&mut self, thread_id: i64) -> io::Result<()> {
        self.require_stopped()?;
        self.session
            .call("continue", json!({"threadId":thread_id}))?;
        self.pause = None;
        Ok(())
    }

    pub fn wait_for_exit(&mut self) -> io::Result<Option<i32>> {
        if self
            .pause
            .is_some_and(|pause| self.session.is_current(pause.generation))
        {
            return Err(input("continue or terminate the paused debuggee"));
        }
        self.session.wait_for_exit()
    }

    pub fn take_output(&mut self) -> (Vec<DebugOutput>, usize) {
        self.session.drain_output()
    }

    /// Terminate is not detach. Fallback disconnect also requests debuggee
    /// termination. Consumes the session so stale frame/variable IDs cannot
    /// accidentally be reused after a session is ended.
    pub fn terminate(mut self) -> io::Result<Option<i32>> {
        if !self.session.terminated && self.terminate_supported {
            self.session.call("terminate", json!({"restart":false}))?;
            self.session.wait_for_exit()?;
        }
        let code = self.session.exit_code;
        self.session.disconnect()?;
        Ok(code)
    }

    /// Does not leave the debuggee running.
    pub fn disconnect(mut self) -> io::Result<()> {
        self.session.disconnect()
    }

    fn require_stopped(&self) -> io::Result<Pause> {
        self.pause
            .filter(|pause| self.session.is_current(pause.generation))
            .ok_or_else(|| input("debuggee is not paused"))
    }
}

fn input(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn pinned_adapter(directory: &Path) -> io::Result<PathBuf> {
    use std::io::Read;
    let home = canonical_dir(directory)?;
    let adapter = canonical_dir(&home.join("debugpy").join("adapter"))?;
    if !adapter.starts_with(&home) || !adapter.join("__main__.py").is_file() {
        return Err(input(
            "debugpy home does not contain a local adapter package",
        ));
    }
    // Require an explicit wheel installation marker before starting any
    // executable. This compatibility check is not package authentication;
    // pick a trusted installation, never a package from an untrusted project.
    let metadata =
        canonical_file(&home.join(format!("debugpy-{SUPPORTED_DEBUGPY}.dist-info/METADATA")))?;
    if !metadata.starts_with(&home) {
        return Err(input(
            "debugpy installation metadata is outside its package root",
        ));
    }
    let mut prefix = Vec::new();
    std::fs::File::open(metadata)?
        .take(8192)
        .read_to_end(&mut prefix)?;
    let prefix = String::from_utf8_lossy(&prefix);
    let mut name_ok = false;
    let mut version_ok = false;
    for line in prefix.lines().take_while(|line| !line.is_empty()) {
        name_ok |= line == "Name: debugpy";
        version_ok |= line.strip_prefix("Version: ") == Some(SUPPORTED_DEBUGPY);
    }
    if !name_ok || !version_ok {
        return Err(input(
            "unsupported debugpy installation; use the trusted 1.8.16 wheel",
        ));
    }
    Ok(adapter)
}

fn canonical_file(path: &Path) -> io::Result<PathBuf> {
    let path = local_absolute(path)?;
    if !path.is_file() {
        return Err(input("a regular file is required"));
    }
    Ok(path)
}

fn canonical_dir(path: &Path) -> io::Result<PathBuf> {
    let path = local_absolute(path)?;
    if !path.is_dir() {
        return Err(input("a local directory is required"));
    }
    Ok(path)
}

// Reject explicit UNC/network device paths on Windows before resolution and
// again after, so a link cannot silently change a selected local path to UNC.
// Unix network-mounted filesystems (and Windows mapped volumes) are outside
// this lexical check; this feature never attaches to a remote debugger.
fn local_absolute(path: &Path) -> io::Result<PathBuf> {
    #[cfg(windows)]
    require_drive_path(path)?;
    let path = path.canonicalize()?;
    #[cfg(windows)]
    require_drive_path(&path)?;
    Ok(path)
}

#[cfg(windows)]
fn require_drive_path(path: &Path) -> io::Result<()> {
    use std::path::{Component, Prefix};
    if let Some(Component::Prefix(prefix)) = path.components().next() {
        if !matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)) {
            return Err(input("a local drive path is required for debugging"));
        }
    }
    Ok(())
}

fn dap_path(path: &Path) -> io::Result<&str> {
    path.to_str()
        .filter(|s| s.len() <= 2048 && !s.chars().any(|c| c.is_control()))
        .ok_or_else(|| input("DAP requires a valid UTF-8 path within length limits"))
}

fn body<T: DeserializeOwned>(mut value: Value, key: &'static str) -> io::Result<T> {
    decode(value[key].take())
}

fn decode<T: DeserializeOwned>(value: Value) -> io::Result<T> {
    serde_json::from_value(value).map_err(|_| invalid("malformed debug adapter response body"))
}
