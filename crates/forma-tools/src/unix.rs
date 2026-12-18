//! POSIX calls are restricted to this module. The spawned child is the leader
//! of a fresh process group. Only this object reaps that leader.

use std::ffi::OsStr;
use std::io::{self, PipeReader, Read};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, ExitStatus};

pub fn command(program: &OsStr) -> io::Result<Command> {
    Ok(Command::new(program))
}

pub fn prepare_reader(pipe: &PipeReader) -> io::Result<()> {
    let fd = pipe.as_raw_fd();
    // SAFETY: fd is borrowed from a live pipe; F_GETFL takes no extra argument.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags == -1 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: only this end is read here; flags are the current status bits
    // with O_NONBLOCK added. The separate child write end stays blocking.
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub fn read_available(pipe: &mut PipeReader, buf: &mut [u8]) -> io::Result<usize> {
    pipe.read(buf)
}

pub struct Group {
    child: Child,
    owned: bool,
}

impl Group {
    pub fn spawn(cmd: &mut Command) -> io::Result<Self> {
        let child = cmd.process_group(0).spawn()?;
        Ok(Self { child, owned: true })
    }

    /// Check without reaping: until finish(), the kernel cannot reuse this
    /// PID as a different process group. This avoids killing an unrelated
    /// process when a short-lived leader has left descendants holding pipes.
    pub fn exited(&mut self) -> io::Result<bool> {
        loop {
            // SAFETY: all-zero is a valid siginfo_t output buffer. POSIX does
            // not require older kernels to clear it when WNOHANG finds no exit.
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            // SAFETY: the PID is that of our sole-owned unreaped child; waitid
            // writes exactly one siginfo_t and does not retain its address.
            let rc = unsafe {
                libc::waitid(
                    libc::P_PID,
                    self.child.id() as libc::id_t,
                    &mut info,
                    libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
                )
            };
            if rc == 0 {
                return Ok(info.si_signo == libc::SIGCHLD);
            }
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            if err.raw_os_error() == Some(libc::ECHILD) {
                // Unexpected external reaping: ownership of the numeric ID is
                // no longer proven. Never send a signal using that stale ID.
                self.owned = false;
            }
            return Err(err);
        }
    }

    pub fn finish(&mut self) -> io::Result<ExitStatus> {
        debug_assert!(self.owned);
        let pgid = self.child.id() as libc::pid_t;
        // SAFETY: process_group(0) made this leader's PID the owned PGID;
        // WNOWAIT kept it reserved. Signal only that group, never group zero.
        let rc = unsafe { libc::killpg(pgid, libc::SIGKILL) };
        let group_error = (rc == -1).then(io::Error::last_os_error);
        // Protect against a tool that changed its own process group. The
        // leader may already be a zombie; its original status is preserved.
        let kill_error = self.child.kill().err();
        if let Some(err) = kill_error {
            if !self.exited()? {
                return Err(err);
            }
        }
        let status = self.child.wait()?;
        self.owned = false;
        match group_error {
            Some(err) if err.raw_os_error() != Some(libc::ESRCH) => Err(err),
            _ => Ok(status),
        }
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        // Covers I/O errors and unwinding. Do not retry using an already
        // reaped PID. Normal completion always went through finish().
        if self.owned && self.exited().is_ok() {
            let _ = self.finish();
        }
    }
}
