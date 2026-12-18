//! Run a *user-selected* local executable, with literal OS arguments. Nothing
//! runs merely because a workspace was opened. This is a process supervisor,
//! not a sandbox: trusted build tools and their inputs run with the user's OS
//! permissions. Stdin is closed unless a bounded in-memory payload was explicitly
//! supplied. An interactive terminal needs a PTY instead.
//!
//! Use [`TaskRunner`] in a UI, [`run`] in a synchronous CLI. Output is binary:
//! the caller, not the supervisor, chooses an encoding. Never display raw
//! control sequences as commands in a privileged terminal.

pub mod cargo_tests;
pub mod dap;
pub mod git;
pub mod python_tests;
pub mod terminal;
pub mod toolchains;

use std::ffi::{OsStr, OsString};
use std::io::{self, PipeReader, PipeWriter};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

#[cfg(unix)]
#[path = "unix.rs"]
mod platform;
#[cfg(windows)]
#[path = "windows.rs"]
mod platform;

/// Maximum number of simultaneous workers in one runner.
pub const MAX_JOBS: usize = 16;
/// Strict cap on a caller-supplied, one-shot stdin payload.
pub const MAX_STDIN_BYTES: usize = 1024 * 1024;
/// Maximum retained prefix of each stream; additional bytes are still drained.
pub const MAX_CAPTURE_BYTES: usize = 4 * 1024 * 1024;
/// Default retained prefix of each stream.
pub const DEFAULT_CAPTURE_BYTES: usize = 512 * 1024;
const EVENT_CAPACITY: usize = 16;
const CHUNK_BYTES: usize = 8192;
const POLL_INTERVAL: Duration = Duration::from_millis(10);
const DRAIN_GRACE: Duration = Duration::from_millis(200);

/// A direct executable invocation. Only named toolchain/OS variables pass to the child.
/// Prefer an absolute path from a trusted toolchain for saved configurations.
#[derive(Clone)]
pub struct CommandSpec {
    program: OsString,
    args: Vec<OsString>,
    cwd: Option<PathBuf>,
    input: Option<Arc<[u8]>>,
    environment: Vec<(OsString, OsString)>,
    isolated_version: bool,
    timeout: Duration,
    capture_limit: usize,
}

impl CommandSpec {
    pub fn new(program: impl AsRef<OsStr>) -> Self {
        Self {
            program: program.as_ref().to_owned(),
            args: Vec::new(),
            cwd: None,
            input: None,
            environment: Vec::new(),
            isolated_version: false,
            timeout: Duration::from_secs(300),
            capture_limit: DEFAULT_CAPTURE_BYTES,
        }
    }

    pub fn arg(mut self, arg: impl AsRef<OsStr>) -> Self {
        self.args.push(arg.as_ref().to_owned());
        self
    }

    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.args
            .extend(args.into_iter().map(|arg| arg.as_ref().to_owned()));
        self
    }

    pub fn cwd(mut self, directory: impl Into<PathBuf>) -> Self {
        self.cwd = Some(directory.into());
        self
    }

    // Only Forma's trusted adapters supply fixed, nonsecret flags. Project
    // files and API callers cannot add inherited credentials through this.
    fn env(mut self, name: impl AsRef<OsStr>, value: impl AsRef<OsStr>) -> Self {
        self.environment
            .push((name.as_ref().to_owned(), value.as_ref().to_owned()));
        self
    }

    /// Deliver these bytes verbatim, then close stdin. No terminal, file,
    /// command interpolation or logging. Intended, for example, for a
    /// trusted local worker receiving an in-memory editor snapshot.
    pub fn stdin_bytes(mut self, bytes: impl AsRef<[u8]>) -> io::Result<Self> {
        let bytes = bytes.as_ref();
        if bytes.len() > MAX_STDIN_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "tool stdin payload exceeds 1 MiB",
            ));
        }
        self.input = (!bytes.is_empty()).then(|| Arc::from(bytes));
        Ok(self)
    }

    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Retain the first `bytes` from *each* stream, capped at [`MAX_CAPTURE_BYTES`].
    /// A zero limit counts and drains all bytes without retaining any.
    pub fn capture_limit(mut self, bytes: usize) -> Self {
        self.capture_limit = bytes.min(MAX_CAPTURE_BYTES);
        self
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Stream {
    Stdout,
    Stderr,
}

/// A best-effort live preview. The final result is independent of preview loss.
#[derive(Debug)]
pub struct OutputChunk {
    pub stream: Stream,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Default)]
pub struct RunResult {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub exit_code: Option<i32>,
    /// POSIX signal number, if available.
    pub signal: Option<i32>,
    pub cancelled: bool,
    pub timed_out: bool,
    /// Bytes accepted by the OS pipe, not proof the child consumed them.
    pub stdin_written: usize,
    /// The child closed its input/exited before the whole payload was queued.
    /// A supervisor stop or deadline is reported separately.
    pub stdin_closed_early: bool,
    /// True if the byte cap was exceeded or an inherited writer outlived cleanup.
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    /// Total bytes actually read, even after the retention limit.
    pub stdout_bytes: u64,
    pub stderr_bytes: u64,
    pub dropped_live_chunks: u64,
    pub elapsed: Duration,
}

impl RunResult {
    pub fn success(&self) -> bool {
        !self.cancelled && !self.timed_out && !self.stdin_closed_early && self.exit_code == Some(0)
    }
}

/// Blocking (CLI) entry point. Returns an OS error on lookup or spawn failure;
/// an actual nonzero exit is a [`RunResult`], not a supervisor error.
pub fn run(spec: &CommandSpec) -> io::Result<RunResult> {
    execute(spec, &AtomicBool::new(false), None)
}

/// Bounded background runner. Clones share a single capacity counter. There
/// is no hidden queue: a full runner returns [`io::ErrorKind::WouldBlock`].
#[derive(Clone, Debug)]
pub struct TaskRunner {
    active: Arc<AtomicUsize>,
    max_jobs: usize,
}

impl TaskRunner {
    /// A zero capacity deliberately disables task execution.
    pub fn new(max_jobs: usize) -> Self {
        Self {
            active: Arc::new(AtomicUsize::new(0)),
            max_jobs: max_jobs.min(MAX_JOBS),
        }
    }

    pub fn active(&self) -> usize {
        self.active.load(Ordering::Acquire)
    }

    /// Returns after starting one supervisor thread. Actual process creation
    /// and all I/O happen there; spawn errors arrive through [`TaskHandle`].
    pub fn start(&self, spec: CommandSpec) -> io::Result<TaskHandle> {
        self.active
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < self.max_jobs).then_some(n + 1)
            })
            .map_err(|_| io::Error::new(io::ErrorKind::WouldBlock, "task runner is full"))?;
        let permit = Permit(Arc::clone(&self.active));
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancelled);
        let (done_tx, done_rx) = mpsc::sync_channel(1);
        let (event_tx, event_rx) = mpsc::sync_channel(EVENT_CAPACITY);
        thread::Builder::new()
            .name("forma-tool".into())
            .spawn(move || {
                let result = execute(&spec, &worker_cancel, Some(&event_tx));
                // An observed result guarantees immediate reuse of the slot.
                drop(permit);
                let _ = done_tx.send(result);
            })?;
        Ok(TaskHandle {
            cancelled,
            done_rx,
            event_rx,
        })
    }
}

struct Permit(Arc<AtomicUsize>);

impl Drop for Permit {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Drop requests cancellation and never blocks the UI. To observe cleanup and
/// reclaim the slot synchronously, call [`TaskHandle::wait`] off the UI thread.
#[derive(Debug)]
pub struct TaskHandle {
    cancelled: Arc<AtomicBool>,
    done_rx: Receiver<io::Result<RunResult>>,
    event_rx: Receiver<OutputChunk>,
}

impl TaskHandle {
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    /// Pull one chunk without blocking. A slow or absent consumer never
    /// backpressures the subprocess; dropped chunks are counted in the result.
    pub fn try_event(&self) -> Option<OutputChunk> {
        self.event_rx.try_recv().ok()
    }

    /// Take the terminal result once. After a successful take, do not call
    /// this or `wait` again; a disconnected channel reports `BrokenPipe`.
    pub fn try_result(&self) -> io::Result<Option<RunResult>> {
        match self.done_rx.try_recv() {
            Ok(result) => result.map(Some),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => Err(no_result()),
        }
    }

    pub fn wait(self) -> io::Result<RunResult> {
        self.done_rx.recv().map_err(|_| no_result())?
    }
}

impl Drop for TaskHandle {
    fn drop(&mut self) {
        self.cancel();
    }
}

fn no_result() -> io::Error {
    io::Error::new(
        io::ErrorKind::BrokenPipe,
        "task result is no longer available",
    )
}

struct Capture {
    pipe: PipeReader,
    stream: Stream,
    eof: bool,
    bytes: Vec<u8>,
    seen: u64,
}

impl Capture {
    fn new(pipe: PipeReader, stream: Stream) -> io::Result<Self> {
        platform::prepare_reader(&pipe)?;
        Ok(Self {
            pipe,
            stream,
            eof: false,
            bytes: Vec::new(),
            seen: 0,
        })
    }

    /// Bounded work per pass keeps a chatty stream from starving its peer,
    /// the cancellation flag, or the timeout. Discard overflow instead of
    /// blocking a compiler when its pipe buffer fills.
    fn pump(
        &mut self,
        limit: usize,
        events: Option<&SyncSender<OutputChunk>>,
        dropped: &mut u64,
    ) -> io::Result<bool> {
        if self.eof {
            return Ok(false);
        }
        let mut buf = [0; CHUNK_BYTES];
        let mut advanced = false;
        for _ in 0..8 {
            match platform::read_available(&mut self.pipe, &mut buf) {
                Ok(0) => {
                    self.eof = true;
                    break;
                }
                Ok(n) => {
                    advanced = true;
                    self.seen = self.seen.saturating_add(n as u64);
                    let keep = n.min(limit - self.bytes.len());
                    self.bytes.extend_from_slice(&buf[..keep]);
                    if let Some(tx) = events {
                        if tx
                            .try_send(OutputChunk {
                                stream: self.stream,
                                bytes: buf[..n].to_vec(),
                            })
                            .is_err()
                        {
                            *dropped = dropped.saturating_add(1);
                        }
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(e),
            }
        }
        Ok(advanced)
    }

    fn truncated(&self) -> bool {
        !self.eof || self.seen > self.bytes.len() as u64
    }
}

struct Input<'a> {
    bytes: &'a [u8],
    writer: Option<PipeWriter>,
    written: usize,
    closed_early: bool,
}

impl<'a> Input<'a> {
    fn new(bytes: Option<&'a [u8]>) -> io::Result<(Self, Stdio)> {
        let (writer, stdin) = if bytes.is_some() {
            let (read, write) = io::pipe()?;
            platform::prepare_writer(&write)?;
            (Some(write), Stdio::from(read))
        } else {
            (None, Stdio::null())
        };
        Ok((
            Self {
                bytes: bytes.unwrap_or_default(),
                writer,
                written: 0,
                closed_early: false,
            },
            stdin,
        ))
    }

    fn pump(&mut self) -> io::Result<bool> {
        let Some(writer) = &mut self.writer else {
            return Ok(false);
        };
        let end = (self.written + CHUNK_BYTES).min(self.bytes.len());
        match platform::write_available(writer, &self.bytes[self.written..end]) {
            Ok(0) => Ok(false),
            Ok(n) => {
                self.written += n;
                if self.written == self.bytes.len() {
                    // There is no parent duplicate of this write handle.
                    // Close immediately, including when a worker waits for EOF.
                    self.writer.take();
                }
                Ok(true)
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                ) =>
            {
                Ok(false)
            }
            Err(e) if e.kind() == io::ErrorKind::BrokenPipe => {
                self.close(true);
                Ok(true)
            }
            Err(e) => Err(e),
        }
    }

    fn close(&mut self, natural_completion: bool) {
        self.writer.take();
        self.closed_early |= natural_completion && self.written < self.bytes.len();
    }
}

fn tool_environment() -> impl Iterator<Item = (&'static str, OsString)> {
    // Read only explicitly allowed names; never enumerate, log, or persist
    // the host environment. Keep dynamic loaders, wrappers, proxies, tokens,
    // agent sockets, and arbitrary tool-specific credentials out of children.
    let base = [
        "PATH",
        "HOME",
        "USERPROFILE",
        "HOMEDRIVE",
        "HOMEPATH",
        "TMP",
        "TEMP",
        "TMPDIR",
        "SystemRoot",
        "WINDIR",
        "APPDATA",
        "LOCALAPPDATA",
        "ProgramFiles",
        "ProgramFiles(x86)",
        "ProgramW6432",
        "PATHEXT",
        "LANG",
        "LC_ALL",
        "LC_CTYPE",
        "LC_MESSAGES",
        "TZ",
        "CARGO_HOME",
        "RUSTUP_HOME",
        "RUSTUP_TOOLCHAIN",
    ]
    .into_iter()
    .filter_map(|name| std::env::var_os(name).map(|value| (name, value)));
    #[cfg(windows)]
    let installed_sdk = platform::sdk_environment();
    #[cfg(not(windows))]
    let installed_sdk = std::iter::empty();
    base.chain(installed_sdk)
}

fn set_tool_environment(cmd: &mut Command) {
    cmd.env_clear().envs(tool_environment());
}

fn execute(
    spec: &CommandSpec,
    cancellation: &AtomicBool,
    events: Option<&SyncSender<OutputChunk>>,
) -> io::Result<RunResult> {
    let started = Instant::now();
    if spec.program.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "executable is empty",
        ));
    }
    let mut cmd = platform::command(&spec.program)?;
    let cancelled = cancellation.load(Ordering::Acquire);
    if cancelled || spec.timeout.is_zero() {
        return Ok(RunResult {
            cancelled,
            timed_out: !cancelled,
            elapsed: started.elapsed(),
            ..Default::default()
        });
    }

    let (mut input, stdin) = Input::new(spec.input.as_deref())?;
    let (out_read, out_write) = io::pipe()?;
    let (err_read, err_write) = io::pipe()?;
    let mut out = Capture::new(out_read, Stream::Stdout)?;
    let mut err = Capture::new(err_read, Stream::Stderr)?;
    if spec.isolated_version {
        toolchains::clear_version_environment(&mut cmd);
    } else {
        set_tool_environment(&mut cmd);
    }
    cmd.args(&spec.args)
        .envs(spec.environment.iter().map(|(key, value)| (key, value)))
        .stdin(stdin)
        .stdout(out_write)
        .stderr(err_write);
    if let Some(cwd) = &spec.cwd {
        cmd.current_dir(cwd);
    }
    #[cfg(unix)]
    if spec.isolated_version {
        toolchains::prepare_exact_unix_exec(&mut cmd)?;
    }
    let mut group = platform::Group::spawn(&mut cmd)?;
    // The parent must not keep a writer alive; EOF belongs to the child tree.
    drop(cmd);

    let mut dropped = 0;
    let (cancelled, timed_out) = loop {
        if group.exited()? {
            break (false, false);
        }
        if cancellation.load(Ordering::Acquire) {
            break (true, false);
        }
        if started.elapsed() >= spec.timeout {
            break (false, true);
        }
        let output = out.pump(spec.capture_limit, events, &mut dropped)?;
        let errors = err.pump(spec.capture_limit, events, &mut dropped)?;
        let sent = input.pump()?;
        if !output && !errors && !sent {
            thread::sleep(POLL_INTERVAL.min(spec.timeout.saturating_sub(started.elapsed())));
        }
    };

    let status = if cancelled || timed_out {
        // Kill before signalling EOF: an input-blocked worker should not
        // start processing a partial request merely because it was stopped.
        let status = group.finish()?;
        input.close(false);
        status
    } else {
        input.close(true);
        group.finish_after_observed_exit()?
    };
    // Draining after wait preserves trailing bytes from short-lived tools.
    // Even an intentionally detached Unix child that holds a writer cannot
    // retain a supervisor thread or its slot indefinitely.
    let draining = Instant::now();
    while (!out.eof || !err.eof) && draining.elapsed() < DRAIN_GRACE {
        let output = out.pump(spec.capture_limit, events, &mut dropped)?;
        let errors = err.pump(spec.capture_limit, events, &mut dropped)?;
        if !output && !errors && (!out.eof || !err.eof) {
            thread::sleep(POLL_INTERVAL);
        }
    }
    #[cfg(unix)]
    let signal = std::os::unix::process::ExitStatusExt::signal(&status);
    #[cfg(windows)]
    let signal = None;
    Ok(RunResult {
        exit_code: status.code(),
        signal,
        cancelled,
        timed_out,
        stdin_written: input.written,
        stdin_closed_early: input.closed_early,
        stdout_truncated: out.truncated(),
        stderr_truncated: err.truncated(),
        stdout_bytes: out.seen,
        stderr_bytes: err.seen,
        stdout: out.bytes,
        stderr: err.bytes,
        dropped_live_chunks: dropped,
        elapsed: started.elapsed(),
    })
}
