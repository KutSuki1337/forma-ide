//! POSIX calls are restricted to this module. The spawned child is the leader
//! of a fresh process group. Only this object reaps that leader.

use std::ffi::OsStr;
use std::io::{self, PipeReader, PipeWriter, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, ExitStatus};

pub fn command(program: &OsStr) -> io::Result<Command> {
    Ok(Command::new(program))
}

pub fn prepare_reader(pipe: &PipeReader) -> io::Result<()> {
    nonblocking(pipe.as_raw_fd())
}

pub fn prepare_writer(pipe: &PipeWriter) -> io::Result<()> {
    nonblocking(pipe.as_raw_fd())
}

fn nonblocking(fd: std::os::fd::RawFd) -> io::Result<()> {
    // SAFETY: fd is borrowed from a live pipe; F_GETFL takes no extra argument.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags == -1 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the live fd is the parent's pipe end; flags are the current
    // status bits with O_NONBLOCK added. The separate child end stays blocking.
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub fn read_available(pipe: &mut PipeReader, buf: &mut [u8]) -> io::Result<usize> {
    pipe.read(buf)
}

pub fn write_available(pipe: &mut PipeWriter, bytes: &[u8]) -> io::Result<usize> {
    pipe.write(bytes)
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

    /// The caller configured setsid before child exec, so PID also owns PGID.
    pub(crate) fn for_terminal(child: Child) -> Self {
        Self { child, owned: true }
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

    pub fn finish_after_observed_exit(&mut self) -> io::Result<ExitStatus> {
        self.finish()
    }

    pub fn finish(&mut self) -> io::Result<ExitStatus> {
        debug_assert!(self.owned);
        let pgid = self.child.id() as libc::pid_t;
        // SAFETY: process_group(0) made this leader's PID the owned PGID;
        // WNOWAIT kept it reserved. Signal only that group, never group zero.
        let rc = unsafe { libc::killpg(pgid, libc::SIGKILL) };
        let group_error = (rc == -1).then(io::Error::last_os_error);
        // Some Darwin releases keep the unreaped leader's PGID reserved but
        // reject killpg with EPERM if none of its members can be signaled.
        // Tolerate only a group freshly proven to be all zombies while its
        // leader is still pinned. It can exit between a stop/timeout decision
        // and SIGKILL. A live or unverified group still returns the error;
        // the earlier observation and pipe EOF are not cleanup evidence.
        #[cfg(target_os = "macos")]
        let finished_group = group_error.as_ref().and_then(io::Error::raw_os_error)
            == Some(libc::EPERM)
            && self.exited()?
            && darwin_group_exited(pgid);
        #[cfg(not(target_os = "macos"))]
        let finished_group = false;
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
            Some(err) if err.raw_os_error() != Some(libc::ESRCH) && !finished_group => Err(err),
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

#[cfg(target_os = "macos")]
fn darwin_group_exited(pgid: libc::pid_t) -> bool {
    use std::mem::MaybeUninit;
    // The pinned leader is still present in the process table. A full buffer,
    // a denied/empty snapshot, or an unverified member fails closed. Consult
    // only this owned PGID, not a system-wide list or an external command.
    let mut members = [0 as libc::pid_t; 64];
    // SAFETY: libproc's bounded buffer is writable, aligned, and sized in
    // bytes. The pgid is still pinned by our unreaped child.
    let count = unsafe {
        libc::proc_listpgrppids(
            pgid,
            members.as_mut_ptr().cast(),
            std::mem::size_of_val(&members) as libc::c_int,
        )
    };
    let Ok(count) = usize::try_from(count) else {
        return false;
    };
    if count == 0 || count >= members.len() || !members[..count].contains(&pgid) {
        return false;
    }
    members[..count].iter().all(|&pid| {
        if pid == pgid {
            return true; // waitid(WNOWAIT) proved the unreaped leader exited.
        }
        let mut info = MaybeUninit::<libc::proc_bsdinfo>::uninit();
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
        // SAFETY: libproc writes at most size bytes; read the C struct only
        // after proc_pidinfo confirms it wrote the full result.
        let read = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTBSDINFO,
                0,
                info.as_mut_ptr().cast(),
                size,
            )
        };
        if read != size {
            return false;
        }
        // SAFETY: full size for PROC_PIDTBSDINFO means initialized.
        let info = unsafe { info.assume_init() };
        info.pbi_pid == pid as u32 && info.pbi_pgid == pgid as u32 && info.pbi_status == libc::SZOMB
    })
}

#[cfg(all(test, target_os = "macos"))]
mod darwin_tests {
    use super::*;
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    fn exited_shell(script: &str) -> Group {
        let mut cmd = Command::new("/bin/sh");
        crate::set_tool_environment(&mut cmd);
        cmd.args(["-c", script])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut group = Group::spawn(&mut cmd).unwrap();
        let limit = Instant::now() + Duration::from_secs(4);
        while !group.exited().unwrap() {
            assert!(Instant::now() < limit, "fixture did not exit");
            std::thread::sleep(Duration::from_millis(5));
        }
        group
    }

    #[test]
    fn unreaped_exited_leader_is_not_a_live_group_member() {
        let mut group = exited_shell("exit 13");
        assert!(darwin_group_exited(group.child.id() as libc::pid_t));
        assert_eq!(group.finish_after_observed_exit().unwrap().code(), Some(13));
    }

    #[test]
    fn stop_cleanup_accepts_a_group_that_exited_before_its_kill() {
        let mut group = exited_shell("exit 17");
        assert!(darwin_group_exited(group.child.id() as libc::pid_t));
        // Exercise the stop/deadline route, not finish_after_observed_exit.
        assert_eq!(group.finish().unwrap().code(), Some(17));
    }

    #[test]
    fn jobs_without_inherited_pipes_are_still_visible_to_group_cleanup() {
        let mut group = exited_shell("/bin/sleep 15 </dev/null >/dev/null 2>&1 & exit 13");
        assert!(!darwin_group_exited(group.child.id() as libc::pid_t));
        assert_eq!(group.finish_after_observed_exit().unwrap().code(), Some(13));
    }
}
