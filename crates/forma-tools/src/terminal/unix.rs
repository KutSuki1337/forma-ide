use std::fs::File;
use std::io::{self, Read, Write};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Command, Stdio};

use rustix::fs::{self, Mode, OFlags};
use rustix::pty;
use rustix::termios::{self, Winsize};

use super::{cwd, TerminalSize, TerminalSpec};
use crate::{platform, set_tool_environment};

pub(super) fn check_local(_: &Path) -> io::Result<()> {
    // POSIX does not distinguish a mounted remote filesystem by path shape.
    Ok(())
}

pub(super) struct Device {
    // Field drop order also keeps the master open during emergency group
    // cleanup if supervision returns before explicitly finishing.
    process: platform::Group,
    input: Option<File>,
}

pub(super) struct Output(File);

impl Output {
    pub(super) fn read_available(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self.0.read(buf) {
            // Linux maps slave hangup to EIO instead of a zero-byte read.
            Err(e) if e.raw_os_error() == Some(libc::EIO) => Ok(0),
            other => other,
        }
    }
}

pub(super) fn launch(spec: &TerminalSpec) -> io::Result<(Device, Output)> {
    // Use CLOEXEC from creation; no unprotected openpty->fcntl window with
    // other tool spawns. Linux and Darwin both provide /dev/ptmx.
    let master = fs::open(
        "/dev/ptmx",
        OFlags::RDWR | OFlags::NOCTTY | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    pty::grantpt(&master)?;
    pty::unlockpt(&master)?;
    let slave = {
        #[cfg(target_os = "linux")]
        {
            use rustix::io::Errno;
            use rustix::pty::OpenptFlags;
            match pty::ioctl_tiocgptpeer(
                &master,
                OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC,
            ) {
                Ok(peer) => peer,
                Err(Errno::NOTTY | Errno::INVAL | Errno::NOSYS) => slave_from_path(&master)?,
                Err(error) => return Err(error.into()),
            }
        }
        #[cfg(not(target_os = "linux"))]
        slave_from_path(&master)?
    };
    termios::tcsetwinsize(&master, winsize(spec.size))?;
    #[cfg(target_os = "linux")]
    {
        let mut mode = termios::tcgetattr(&slave)?;
        mode.input_modes.insert(termios::InputModes::IUTF8);
        termios::tcsetattr(&slave, termios::OptionalActions::Now, &mode)?;
    }
    let input = File::from(master);
    let output = Output(input.try_clone()?);
    let slave = File::from(slave);
    let mut command = Command::new(&spec.program);
    set_tool_environment(&mut command);
    command
        .env("TERM", "dumb")
        .args(&spec.args)
        .current_dir(cwd(spec))
        .stdin(Stdio::from(slave.try_clone()?))
        .stdout(Stdio::from(slave.try_clone()?))
        .stderr(Stdio::from(slave));
    // SAFETY: between fork and exec, perform only async-signal-safe syscalls.
    // stdin is already the chosen slave; setsid creates an exclusive new
    // session/leader; TIOCSCTTY assigns only that slave then exec proceeds.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1
                || libc::ioctl(libc::STDIN_FILENO, libc::TIOCSCTTY as libc::c_ulong, 0) == -1
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = command.spawn()?;
    // The parent must release its three slave handles so EOF means hangup.
    drop(command);
    Ok((
        Device {
            process: platform::Group::for_terminal(child),
            input: Some(input),
        },
        output,
    ))
}

fn slave_from_path(master: &rustix::fd::OwnedFd) -> io::Result<rustix::fd::OwnedFd> {
    let path = pty::ptsname(master, Vec::new())?;
    Ok(fs::open(
        path.as_c_str(),
        OFlags::RDWR | OFlags::NOCTTY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?)
}

fn winsize(size: TerminalSize) -> Winsize {
    Winsize {
        ws_row: size.rows,
        ws_col: size.cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    }
}

impl Device {
    pub(super) fn exited(&mut self) -> io::Result<bool> {
        self.process.exited()
    }

    pub(super) fn resize(&mut self, size: TerminalSize) -> io::Result<()> {
        termios::tcsetwinsize(self.input.as_ref().expect("live PTY"), winsize(size))?;
        Ok(())
    }

    pub(super) fn write_available(&mut self, bytes: &[u8]) -> io::Result<usize> {
        match self.input.as_mut().expect("live PTY").write(bytes) {
            Err(e) if e.raw_os_error() == Some(libc::EIO) => Err(io::ErrorKind::BrokenPipe.into()),
            other => other,
        }
    }

    pub(super) fn finish(&mut self, observed_exit: bool) -> io::Result<(Option<i32>, Option<i32>)> {
        // The output reader has closed its duplicate. Keep the final
        // master open until the owned group is killed and the leader reaped;
        // a terminal hangup must not race the explicit shutdown signal.
        let status = if observed_exit {
            self.process.finish_after_observed_exit()?
        } else {
            self.process.finish()?
        };
        self.input.take();
        Ok((status.code(), status.signal()))
    }
}
