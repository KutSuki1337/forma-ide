//! Transport owns only anonymous stdin/stdout pipes and a process group. No
//! external listener, authentication secret, trace sink, or stderr log.

use std::io::{self, PipeReader, PipeWriter};
use std::path::Path;
use std::process::Stdio;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

use super::frame::{encode, FrameDecoder, MAX_REQUEST};
use crate::{platform, set_tool_environment};

const POLL: Duration = Duration::from_millis(5);

pub(super) struct Transport {
    input: Option<PipeWriter>,
    output: PipeReader,
    decoder: FrameDecoder,
    group: platform::Group,
    cleanup_budget: Duration,
    reaped: bool,
}

impl Transport {
    pub(super) fn launch(
        python: &Path,
        adapter: &Path,
        cwd: &Path,
        cleanup_budget: Duration,
    ) -> io::Result<Self> {
        let (stdin_r, stdin_w) = io::pipe()?;
        let (stdout_r, stdout_w) = io::pipe()?;
        pipe::prepare_writer(&stdin_w)?;
        platform::prepare_reader(&stdout_r)?;
        let mut cmd = platform::command(python.as_os_str())?;
        set_tool_environment(&mut cmd);
        // Unlike the adapter and debuggee, the pinned adapter invokes its
        // launcher via bare Python. Suppress its package bytecode too.
        cmd.env("PYTHONDONTWRITEBYTECODE", "1")
            .args(["-I", "-S", "-B"])
            .arg(adapter)
            .current_dir(cwd)
            .stdin(stdin_r)
            .stdout(stdout_w)
            .stderr(Stdio::null());
        let group = platform::Group::spawn(&mut cmd)?;
        drop(cmd);
        Ok(Self {
            input: Some(stdin_w),
            output: stdout_r,
            decoder: FrameDecoder::new(),
            group,
            cleanup_budget,
            reaped: false,
        })
    }

    pub(super) fn send(&mut self, message: &Value, deadline: Instant) -> io::Result<()> {
        let bytes = encode(message, MAX_REQUEST)?;
        let input = self
            .input
            .as_mut()
            .ok_or_else(|| closed("debug adapter input is closed"))?;
        let mut offset = 0;
        while offset < bytes.len() {
            check_deadline(deadline)?;
            match pipe::write_available(input, &bytes[offset..]) {
                Ok(0) => return Err(closed("debug adapter input is closed")),
                Ok(n) => offset += n,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => wait(deadline),
                Err(err) => return Err(err),
            }
        }
        Ok(())
    }

    pub(super) fn buffered(&mut self) -> io::Result<Option<Value>> {
        self.decoder.next_frame()
    }

    pub(super) fn next(&mut self, deadline: Instant) -> io::Result<Value> {
        let mut buf = [0; 8192];
        loop {
            check_deadline(deadline)?;
            if let Some(msg) = self.decoder.next_frame()? {
                return Ok(msg);
            }
            match platform::read_available(&mut self.output, &mut buf) {
                Ok(0) => return Err(closed("debug adapter closed its output")),
                Ok(n) => self.decoder.push(&buf[..n])?,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => wait(deadline),
                Err(err) => return Err(err),
            }
        }
    }

    /// Close client input first so debugpy can tell its launcher to kill the
    /// separate Unix debuggee group. Then wait a *bounded* amount before
    /// falling back to killing just the adapter's own group/Windows job.
    pub(super) fn shutdown(&mut self) -> io::Result<()> {
        if self.reaped {
            return Ok(());
        }
        self.input.take();
        // A closed transport never retains an unparsed response or output.
        self.decoder = FrameDecoder::new();
        let limit = Instant::now() + self.cleanup_budget;
        let mut buf = [0; 8192];
        while Instant::now() < limit {
            if self.group.exited()? {
                self.group.finish_after_observed_exit()?;
                self.reaped = true;
                return Ok(());
            }
            // Drain output without logging it. An adapter can drop exit
            // packets on an explicit disconnect; they are already consumed.
            let _ = platform::read_available(&mut self.output, &mut buf);
            wait(limit);
        }
        self.group.finish()?;
        self.reaped = true;
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "debug adapter did not exit after disconnect",
        ))
    }
}

impl Drop for Transport {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

fn closed(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, message)
}

fn check_deadline(deadline: Instant) -> io::Result<()> {
    if Instant::now() >= deadline {
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "debug adapter request or event timed out",
        ))
    } else {
        Ok(())
    }
}

fn wait(deadline: Instant) {
    thread::sleep(POLL.min(deadline.saturating_duration_since(Instant::now())));
}

#[cfg(unix)]
mod pipe {
    use std::io::{self, PipeWriter, Write};
    use std::os::fd::AsRawFd;

    pub(super) fn prepare_writer(pipe: &PipeWriter) -> io::Result<()> {
        let fd = pipe.as_raw_fd();
        // SAFETY: fd is borrowed from a live pipe; F_GETFL takes no extra argument.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags == -1 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the live fd is the client-write end only, separate from the
        // blocking read end supplied as stdin to the child.
        if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub(super) fn write_available(pipe: &mut PipeWriter, bytes: &[u8]) -> io::Result<usize> {
        pipe.write(bytes)
    }
}

#[cfg(windows)]
mod pipe {
    use std::io::{self, PipeWriter, Write};
    use std::os::windows::io::AsRawHandle;
    use std::ptr;

    use windows_sys::Win32::Foundation::{ERROR_NO_DATA, ERROR_PIPE_BUSY};
    use windows_sys::Win32::System::Pipes::{SetNamedPipeHandleState, PIPE_NOWAIT};

    pub(super) fn prepare_writer(pipe: &PipeWriter) -> io::Result<()> {
        // SAFETY: the live anonymous pipe write handle has GENERIC_WRITE
        // rights. Changing wait mode on this end doesn't affect child stdin.
        if unsafe {
            SetNamedPipeHandleState(pipe.as_raw_handle(), &PIPE_NOWAIT, ptr::null(), ptr::null())
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub(super) fn write_available(pipe: &mut PipeWriter, bytes: &[u8]) -> io::Result<usize> {
        match pipe.write(bytes) {
            // A successful zero-byte write means the nonblocking pipe is full.
            // A closed reader is reported as ERROR_BROKEN_PIPE, not as zero.
            Ok(0) => Err(io::ErrorKind::WouldBlock.into()),
            Err(err)
                if matches!(
                    err.raw_os_error().map(|n| n as u32),
                    Some(ERROR_NO_DATA | ERROR_PIPE_BUSY)
                ) =>
            {
                Err(io::ErrorKind::WouldBlock.into())
            }
            other => other,
        }
    }
}
