//! Worker-owned explicit Unix PTY / Windows ConPTY sessions, followed by a
//! bounded, printable transcript. This is not a terminal emulator or sandbox.
//! Trusted children can read user files and use the network with OS permissions.
//! No shell/project script runs just because an editor or project opens.

mod cli;
mod render;

#[cfg(unix)]
#[path = "unix.rs"]
mod native;
#[cfg(windows)]
#[path = "windows.rs"]
mod native;

pub use cli::cli;
pub use render::OutputText;

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub const MAX_SESSIONS: usize = 6;
pub const MAX_INPUT_BYTES: usize = 4096;
const MAX_INPUT_EVENTS: usize = 8;
const MAX_OUTPUT_EVENTS: usize = 32;
const MAX_ARG_BYTES: usize = 8192;
const READ_BYTES: usize = 4096;
const POLL: Duration = Duration::from_millis(8);
const FINAL_DRAIN: Duration = Duration::from_millis(160);

static ACTIVE_SESSIONS: AtomicUsize = AtomicUsize::new(0);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TerminalSize {
    pub rows: u16,
    pub cols: u16,
}

impl Default for TerminalSize {
    fn default() -> Self {
        Self { rows: 24, cols: 80 }
    }
}

impl TerminalSize {
    pub fn new(rows: u16, cols: u16) -> io::Result<Self> {
        Self { rows, cols }.validate()
    }

    fn validate(self) -> io::Result<Self> {
        if !(1..=512).contains(&self.rows) || !(1..=1024).contains(&self.cols) {
            return Err(invalid(
                "terminal size must be 1..512 rows and 1..1024 columns",
            ));
        }
        Ok(self)
    }

    fn packed(self) -> u32 {
        (u32::from(self.rows) << 16) | u32::from(self.cols)
    }

    fn from_packed(n: u32) -> Self {
        Self {
            rows: (n >> 16) as u16,
            cols: n as u16,
        }
    }
}

/// The executable is an explicitly selected absolute path. Arguments stay
/// literal; Forma inserts no shell, profile, login task, debugger or project
/// hook. A user-selected shell will still behave like that shell.
pub struct TerminalSpec {
    program: PathBuf,
    args: Vec<OsString>,
    cwd: Option<PathBuf>,
    size: TerminalSize,
    timeout: Option<Duration>,
}

impl TerminalSpec {
    pub fn new(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            cwd: None,
            size: TerminalSize::default(),
            timeout: None,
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

    pub fn cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    pub fn size(mut self, size: TerminalSize) -> Self {
        self.size = size;
        self
    }

    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    fn check(&self) -> io::Result<()> {
        self.size.validate()?;
        if !self.program.is_absolute() {
            return Err(invalid("select an absolute executable path"));
        }
        if self.args.len() > 96
            || self.program.as_os_str().as_encoded_bytes().len() > 4096
            || self
                .args
                .iter()
                .map(|s| s.as_encoded_bytes().len())
                .fold(0usize, usize::saturating_add)
                > MAX_ARG_BYTES
        {
            return Err(invalid("terminal invocation exceeds argument limits"));
        }
        if self
            .timeout
            .is_some_and(|t| t.is_zero() || t > Duration::from_secs(86_400))
        {
            return Err(invalid(
                "optional terminal timeout must be greater than zero and at most one day",
            ));
        }
        Ok(())
    }

    fn resolve_paths(&mut self) -> io::Result<()> {
        native::check_local(&self.program)?;
        if !self.program.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "terminal executable is not a regular file",
            ));
        }
        let cwd = cwd(self).canonicalize()?;
        native::check_local(&cwd)?;
        if !cwd.is_dir() {
            return Err(invalid("terminal current directory is not a directory"));
        }
        self.cwd = Some(cwd);
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Key {
    Enter,
    Tab,
    Backspace,
    Esc,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    Delete,
    Insert,
    PageUp,
    PageDown,
    Ctrl(char),
}

impl Key {
    fn encode(self) -> io::Result<Vec<u8>> {
        let seq: &[u8] = match self {
            Self::Enter => b"\r",
            Self::Tab => b"\t",
            Self::Backspace => b"\x7f",
            Self::Esc => b"\x1b",
            Self::Up => b"\x1b[A",
            Self::Down => b"\x1b[B",
            Self::Right => b"\x1b[C",
            Self::Left => b"\x1b[D",
            Self::Home => b"\x1b[H",
            Self::End => b"\x1b[F",
            Self::Delete => b"\x1b[3~",
            Self::Insert => b"\x1b[2~",
            Self::PageUp => b"\x1b[5~",
            Self::PageDown => b"\x1b[6~",
            Self::Ctrl(c) if c.is_ascii_alphabetic() => {
                return Ok(vec![(c as u8).to_ascii_lowercase() - b'a' + 1])
            }
            Self::Ctrl(_) => return Err(invalid("Ctrl key requires an ASCII letter")),
        };
        Ok(seq.to_vec())
    }
}

/// No raw control sequences or side effects from the child are exposed here.
/// Standard output and standard error are joined by the native terminal.
pub struct TerminalOutput {
    pub text: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TerminalExit {
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub stopped: bool,
    pub timed_out: bool,
    /// Number of sanitized UTF-8 bytes lost because the consumer was behind.
    pub dropped_output: u64,
    /// True if the platform had not closed the output by the final drain limit.
    pub incomplete_output: bool,
}

impl TerminalExit {
    pub fn success(self) -> bool {
        !self.stopped && !self.timed_out && self.exit_code == Some(0)
    }
}

/// Drop requests a stop without joining on the UI. Native startup, actual I/O
/// and cleanup run on workers. Starting requires explicit user authorization.
pub struct TerminalSession {
    inputs: SyncSender<Vec<u8>>,
    output: Receiver<TerminalOutput>,
    outcomes: Receiver<io::Result<TerminalExit>>,
    flags: Arc<Flags>,
}

struct Flags {
    stop: AtomicBool,
    requested: AtomicU32,
    actual: AtomicU32,
}

impl TerminalSession {
    pub fn launch(spec: TerminalSpec) -> io::Result<Self> {
        spec.check()?;
        ACTIVE_SESSIONS
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < MAX_SESSIONS).then_some(n + 1)
            })
            .map_err(|_| {
                io::Error::new(io::ErrorKind::WouldBlock, "terminal session limit reached")
            })?;
        let permit = Permit;
        let flags = Arc::new(Flags {
            stop: AtomicBool::new(false),
            requested: AtomicU32::new(spec.size.packed()),
            actual: AtomicU32::new(0),
        });
        let (inputs, recv_input) = mpsc::sync_channel(MAX_INPUT_EVENTS);
        let (send_output, output) = mpsc::sync_channel(MAX_OUTPUT_EVENTS);
        let (send_exit, outcomes) = mpsc::sync_channel(1);
        let worker_flags = Arc::clone(&flags);
        thread::Builder::new()
            .name("forma-pty".into())
            .spawn(move || {
                let result = supervise(spec, &worker_flags, recv_input, send_output);
                drop(permit);
                let _ = send_exit.send(result);
            })?;
        Ok(Self {
            inputs,
            output,
            outcomes,
            flags,
        })
    }

    /// Raw input is only for the trusted in-process UI's interpreted keyboard,
    /// not adapter output. Backpressure returns WouldBlock (nothing enqueued).
    pub fn send_input(&self, bytes: &[u8]) -> io::Result<()> {
        if bytes.len() > MAX_INPUT_BYTES {
            return Err(invalid("terminal input packet exceeds 4 KiB"));
        }
        if bytes.is_empty() {
            return Ok(());
        }
        if self.flags.stop.load(Ordering::Acquire) {
            return Err(closed());
        }
        self.inputs
            .try_send(bytes.to_vec())
            .map_err(|error| match error {
                TrySendError::Full(_) => {
                    io::Error::new(io::ErrorKind::WouldBlock, "terminal input queue is full")
                }
                TrySendError::Disconnected(_) => closed(),
            })
    }

    pub fn type_text(&self, text: &str) -> io::Result<()> {
        self.send_input(text.as_bytes())
    }

    pub fn press(&self, key: Key) -> io::Result<()> {
        self.send_input(&key.encode()?)
    }

    /// Coalesces rapid resize requests. actual_size reflects the last
    /// successfully applied native window size once startup has completed.
    pub fn resize(&self, size: TerminalSize) -> io::Result<()> {
        let size = size.validate()?;
        if self.flags.stop.load(Ordering::Acquire) {
            return Err(closed());
        }
        self.flags.requested.store(size.packed(), Ordering::Release);
        Ok(())
    }

    pub fn actual_size(&self) -> Option<TerminalSize> {
        let n = self.flags.actual.load(Ordering::Acquire);
        (n != 0).then(|| TerminalSize::from_packed(n))
    }

    pub fn try_output(&self) -> Option<TerminalOutput> {
        self.output.try_recv().ok()
    }

    pub fn try_exit(&self) -> io::Result<Option<TerminalExit>> {
        match self.outcomes.try_recv() {
            Ok(outcome) => outcome.map(Some),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => Err(closed()),
        }
    }

    pub fn stop(&self) {
        self.flags.stop.store(true, Ordering::Release);
    }

    /// Consume the terminal outcome once. Caller should render/consume output
    /// while running when a lossless preview is needed within the queue limit.
    pub fn wait(self) -> io::Result<TerminalExit> {
        self.outcomes.recv().map_err(|_| closed())?
    }
}

impl Drop for TerminalSession {
    fn drop(&mut self) {
        self.stop();
    }
}

struct Permit;
impl Drop for Permit {
    fn drop(&mut self) {
        ACTIVE_SESSIONS.fetch_sub(1, Ordering::AcqRel);
    }
}

#[derive(Default)]
struct OutputStatus {
    dropped: u64,
    complete: bool,
}

struct ReaderTask {
    closing: Arc<AtomicBool>,
    worker: Option<JoinHandle<io::Result<OutputStatus>>>,
}

impl ReaderTask {
    fn start(reader: native::Output, out: SyncSender<TerminalOutput>) -> io::Result<Self> {
        let closing = Arc::new(AtomicBool::new(false));
        let copy = Arc::clone(&closing);
        let worker = thread::Builder::new()
            .name("forma-pty-output".into())
            .spawn(move || read_output(reader, &copy, out))?;
        Ok(Self {
            closing,
            worker: Some(worker),
        })
    }

    fn finish(&mut self) -> io::Result<OutputStatus> {
        self.closing.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            return worker
                .join()
                .map_err(|_| io::Error::other("terminal output worker failed"))?;
        }
        Ok(OutputStatus::default())
    }
}

impl Drop for ReaderTask {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}

fn read_output(
    mut reader: native::Output,
    closing: &AtomicBool,
    out: SyncSender<TerminalOutput>,
) -> io::Result<OutputStatus> {
    let mut buffer = [0; READ_BYTES];
    let mut transcript = OutputText::default();
    let mut stats = OutputStatus::default();
    let mut final_drain = None;
    loop {
        if closing.load(Ordering::Acquire) {
            let began = final_drain.get_or_insert_with(Instant::now);
            if began.elapsed() >= FINAL_DRAIN {
                return Ok(stats);
            }
        }
        match reader.read_available(&mut buffer) {
            Ok(0) => {
                stats.complete = true;
                return Ok(stats);
            }
            Ok(n) => {
                let text = transcript.feed(&buffer[..n])?;
                let len = text.len();
                if len != 0 && out.try_send(TerminalOutput { text }).is_err() {
                    stats.dropped = stats.dropped.saturating_add(len as u64);
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => thread::sleep(POLL),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

fn supervise(
    mut spec: TerminalSpec,
    flags: &Flags,
    input: Receiver<Vec<u8>>,
    output: SyncSender<TerminalOutput>,
) -> io::Result<TerminalExit> {
    let start = Instant::now();
    spec.resolve_paths()?;
    if flags.stop.load(Ordering::Acquire) {
        return Ok(TerminalExit {
            exit_code: None,
            signal: None,
            stopped: true,
            timed_out: false,
            dropped_output: 0,
            incomplete_output: false,
        });
    }
    let (mut device, reader) = native::launch(&spec)?;
    // Reader must finish before the device closes, preventing ConPTY's
    // ClosePseudoConsole from blocking on a full synchronous output pipe.
    // It also runs during resize, which can redraw the screen immediately.
    let mut reader = ReaderTask::start(reader, output)?;
    let mut applied = spec.size.packed();
    flags.actual.store(applied, Ordering::Release);
    let mut packet: Option<(Vec<u8>, usize)> = None;
    let mut delivered = None;
    let (stopped, timed_out) = loop {
        if device.exited()? {
            break (false, false);
        }
        if flags.stop.load(Ordering::Acquire) {
            break (true, false);
        }
        if spec.timeout.is_some_and(|t| start.elapsed() >= t) {
            break (false, true);
        }
        let requested = flags.requested.load(Ordering::Acquire);
        if applied != requested {
            device.resize(TerminalSize::from_packed(requested))?;
            applied = requested;
            flags.actual.store(applied, Ordering::Release);
        }
        if packet.is_none() {
            packet = input.try_recv().ok().map(|bytes| (bytes, 0));
        }
        if let Some((bytes, offset)) = &mut packet {
            match device.write_available(&bytes[*offset..]) {
                Ok(n) if n != 0 => {
                    *offset += n;
                    if *offset == bytes.len() {
                        packet.take();
                    }
                    continue;
                }
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) if e.kind() == io::ErrorKind::BrokenPipe => {
                    packet.take();
                }
                Err(e) => return Err(e),
            }
        }
        // A child can intentionally close stdio and continue before
        // returning an exit code; only a reader error aborts the session.
        if reader.worker.as_ref().is_some_and(JoinHandle::is_finished) {
            delivered = Some(reader.finish()?);
        }
        thread::sleep(POLL);
    };
    let delivered = match delivered {
        Some(status) => status,
        None => reader.finish()?,
    };
    let (exit_code, signal) = device.finish(!stopped && !timed_out)?;
    Ok(TerminalExit {
        exit_code,
        signal,
        stopped,
        timed_out,
        dropped_output: delivered.dropped,
        incomplete_output: !delivered.complete,
    })
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}
fn closed() -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, "terminal session is closed")
}

fn cwd(spec: &TerminalSpec) -> &Path {
    spec.cwd
        .as_deref()
        .or_else(|| spec.program.parent())
        .unwrap_or_else(|| Path::new("."))
}
