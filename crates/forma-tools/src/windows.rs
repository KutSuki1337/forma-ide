//! Windows keeps the child tree in a Job Object. Pipe observation is
//! nonblocking even if a descendant retains an inherited pipe handle.

use std::ffi::{OsStr, OsString};
use std::io::{self, PipeReader, PipeWriter, Read, Write};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt;
use std::path::{Component, Path, PathBuf, Prefix};
use std::process::{Child, Command, ExitStatus};
use std::ptr;

use windows_sys::Win32::Foundation::{ERROR_BROKEN_PIPE, ERROR_NO_DATA, ERROR_PIPE_NOT_CONNECTED};
use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
    SetInformationJobObject, TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows_sys::Win32::System::Pipes::{PeekNamedPipe, SetNamedPipeHandleState, PIPE_NOWAIT};
use windows_sys::Win32::System::Threading::{
    GetProcessIdOfThread, OpenThread, ResumeThread, CREATE_NO_WINDOW, CREATE_SUSPENDED,
    THREAD_QUERY_LIMITED_INFORMATION, THREAD_SUSPEND_RESUME,
};

pub fn command(program: &OsStr) -> io::Result<Command> {
    // Rust can delegate .bat/.cmd launches to cmd.exe. This runner promises
    // literal arguments: only native images are accepted. A bare tool name
    // becomes an explicit .exe lookup, never a search for a batch script.
    let path = Path::new(program);
    match path.extension() {
        Some(ext) if ext.eq_ignore_ascii_case("exe") || ext.eq_ignore_ascii_case("com") => {
            Ok(Command::new(path))
        }
        None if path.file_name().is_some() => {
            let mut native = program.to_os_string();
            native.push(".exe");
            Ok(Command::new(native))
        }
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a native .exe or .com executable is required",
        )),
    }
}

/// Native tools invoked by a VS developer shell may reference SDK objects
/// through INCLUDE/LIB/LIBPATH. Forward only existing, ordinary drive paths
/// beneath installed VS or Windows SDK roots, not arbitrary developer-shell
/// variables, loader overrides, wrappers, or credential settings.
pub(crate) fn sdk_environment() -> impl Iterator<Item = (&'static str, OsString)> {
    let roots: Vec<_> = ["ProgramFiles", "ProgramFiles(x86)", "ProgramW6432"]
        .into_iter()
        .filter_map(std::env::var_os)
        .map(PathBuf::from)
        .filter(|root| local_drive_path(root))
        .flat_map(|root| {
            ["Microsoft Visual Studio", "Windows Kits", "Microsoft SDKs"]
                .into_iter()
                .map(move |prefix| root.join(prefix))
        })
        .filter_map(|root| root.canonicalize().ok())
        .filter(|root| local_drive_path(root) && root.is_dir())
        .collect();
    ["INCLUDE", "LIB", "LIBPATH"]
        .into_iter()
        .filter_map(move |name| {
            let value = std::env::var_os(name)?;
            filter_sdk_paths(&value, &roots).map(|safe| (name, safe))
        })
}

fn local_drive_path(path: &Path) -> bool {
    path.is_absolute()
        && matches!(
            path.components().next(),
            Some(Component::Prefix(prefix))
                if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
        )
}

fn filter_sdk_paths(value: &OsStr, roots: &[PathBuf]) -> Option<OsString> {
    // Limit both parsing and forwarded environment size. Lexical trust is
    // checked before canonicalizing so an arbitrary UNC path isn't probed.
    if value.as_encoded_bytes().len() > 32768 || roots.is_empty() {
        return None;
    }
    let chosen: Vec<_> = std::env::split_paths(value)
        .take(128)
        .filter(|path| local_drive_path(path))
        .filter(|path| {
            path.canonicalize().is_ok_and(|actual| {
                local_drive_path(&actual)
                    && roots.iter().any(|root| actual.starts_with(root))
                    && actual.is_dir()
            })
        })
        .collect();
    if chosen.is_empty() {
        None
    } else {
        std::env::join_paths(chosen).ok()
    }
}

pub fn prepare_reader(_pipe: &PipeReader) -> io::Result<()> {
    Ok(())
}

pub fn prepare_writer(pipe: &PipeWriter) -> io::Result<()> {
    // SAFETY: this live anonymous pipe handle has GENERIC_WRITE permission.
    // Wait mode affects only the parent's writer, not the child's stdin.
    check(unsafe {
        SetNamedPipeHandleState(pipe.as_raw_handle(), &PIPE_NOWAIT, ptr::null(), ptr::null())
    })
}

pub fn write_available(pipe: &mut PipeWriter, bytes: &[u8]) -> io::Result<usize> {
    match pipe.write(bytes) {
        Err(err)
            if matches!(
                err.raw_os_error().map(|n| n as u32),
                Some(ERROR_BROKEN_PIPE | ERROR_NO_DATA | ERROR_PIPE_NOT_CONNECTED)
            ) =>
        {
            Err(io::ErrorKind::BrokenPipe.into())
        }
        // A byte pipe in PIPE_NOWAIT mode may write only a prefix, or zero
        // bytes when full. The caller pumps output and retries fairly.
        result => result,
    }
}

pub fn read_available(pipe: &mut PipeReader, buf: &mut [u8]) -> io::Result<usize> {
    let mut available = 0u32;
    // SAFETY: pipe owns a valid anonymous-pipe read handle and this is its
    // sole reader. No payload buffer is requested; available points to a
    // writable u32. Read at most the reported bytes so ReadFile cannot stall.
    let ok = unsafe {
        PeekNamedPipe(
            pipe.as_raw_handle(),
            ptr::null_mut(),
            0,
            ptr::null_mut(),
            &mut available,
            ptr::null_mut(),
        )
    };
    if ok == 0 {
        let err = io::Error::last_os_error();
        return match err.raw_os_error().map(|n| n as u32) {
            Some(ERROR_BROKEN_PIPE | ERROR_NO_DATA | ERROR_PIPE_NOT_CONNECTED) => Ok(0),
            _ => Err(err),
        };
    }
    if available == 0 {
        return Err(io::ErrorKind::WouldBlock.into());
    }
    let n = buf.len().min(available as usize);
    pipe.read(&mut buf[..n])
}

// Take unique ownership immediately. CreateJobObject/OpenThread use NULL
// on failure; CreateToolhelp32Snapshot instead uses INVALID_HANDLE_VALUE.
pub(crate) fn owned(raw: HANDLE) -> io::Result<OwnedHandle> {
    if raw.is_null() || raw == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: every caller passes a newly acquired, never-aliased handle
    // documented as releasable by CloseHandle; OwnedHandle closes it once.
    Ok(unsafe { OwnedHandle::from_raw_handle(raw) })
}

pub(crate) fn check(ok: i32) -> io::Result<()> {
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

pub(crate) fn new_job() -> io::Result<OwnedHandle> {
    // SAFETY: null parameters create an unnamed, non-inheritable Job Object.
    let job = owned(unsafe { CreateJobObjectW(ptr::null(), ptr::null()) })?;
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: the live job is borrowed; the buffer is the exact struct and
    // size required by JobObjectExtendedLimitInformation and is not retained.
    check(unsafe {
        SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            std::mem::size_of_val(&limits) as u32,
        )
    })?;
    Ok(job)
}

// Stable Rust 1.91 does not expose Child's initial-thread handle. The
// CREATE_SUSPENDED child cannot yet create threads; resume only its thread,
// identified while the live process handle pins that process identity.
fn resume_child(child: &Child) -> io::Result<()> {
    // SAFETY: documented thread-snapshot flags require no borrowed input.
    let snapshot = owned(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) })?;
    let size = size_of::<THREADENTRY32>() as u32;
    let mut entry = THREADENTRY32 {
        dwSize: size,
        ..Default::default()
    };
    // SAFETY: snapshot is live and entry is a correctly sized writable record.
    check(unsafe { Thread32First(snapshot.as_raw_handle(), &mut entry) })?;
    loop {
        if entry.dwSize
            >= (std::mem::offset_of!(THREADENTRY32, th32OwnerProcessID) + size_of::<u32>()) as u32
            && entry.th32OwnerProcessID == child.id()
        {
            // SAFETY: only the owned child's suspended thread is selected.
            let thread = owned(unsafe {
                OpenThread(
                    THREAD_SUSPEND_RESUME | THREAD_QUERY_LIMITED_INFORMATION,
                    0,
                    entry.th32ThreadID,
                )
            })?;
            // The thread could have been terminated externally since the
            // snapshot. Verify the opened handle before changing any thread.
            // SAFETY: thread has THREAD_QUERY_LIMITED_INFORMATION permission.
            if unsafe { GetProcessIdOfThread(thread.as_raw_handle()) } != child.id() {
                return Err(io::Error::other("suspended child thread no longer exists"));
            }
            // SAFETY: this live handle has THREAD_SUSPEND_RESUME permission.
            if unsafe { ResumeThread(thread.as_raw_handle()) } == u32::MAX {
                return Err(io::Error::last_os_error());
            }
            return Ok(());
        }
        entry.dwSize = size;
        // SAFETY: same live snapshot and writable record as Thread32First.
        check(unsafe { Thread32Next(snapshot.as_raw_handle(), &mut entry) })?;
    }
}

pub struct Group {
    child: Child,
    job: OwnedHandle,
}

impl Group {
    pub fn spawn(cmd: &mut Command) -> io::Result<Self> {
        let job = new_job()?;
        let mut child = cmd
            .creation_flags(CREATE_SUSPENDED | CREATE_NO_WINDOW)
            .spawn()?;
        // SAFETY: both owned handles are live with the rights granted by
        // CreateJobObjectW / Command::spawn. No thread of our child has run.
        let setup =
            check(unsafe { AssignProcessToJobObject(job.as_raw_handle(), child.as_raw_handle()) })
                .and_then(|()| resume_child(&child));
        if let Err(error) = setup {
            // Never strand a suspended child when nested jobs are disallowed,
            // thread lookup fails, or the OS refuses assignment.
            if child.kill().is_ok() {
                let _ = child.wait();
            }
            return Err(error);
        }
        Ok(Self { child, job })
    }

    pub fn exited(&mut self) -> io::Result<bool> {
        Ok(self.child.try_wait()?.is_some())
    }

    pub fn finish_after_observed_exit(&mut self) -> io::Result<ExitStatus> {
        self.finish()
    }

    pub fn finish(&mut self) -> io::Result<ExitStatus> {
        // SAFETY: kill by owned job HANDLE, never by a recycled numeric PID.
        check(unsafe { TerminateJobObject(self.job.as_raw_handle(), 1) })?;
        self.child.wait()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sdk_environment_keeps_only_local_directories_inside_known_roots() {
        let box_dir = tempfile::tempdir().unwrap();
        let root = box_dir.path().join("Trusted SDK");
        let proper = root.join("installed lib");
        let sibling = box_dir.path().join("untrusted-lib");
        std::fs::create_dir_all(&proper).unwrap();
        std::fs::create_dir_all(&sibling).unwrap();
        let value = std::env::join_paths([
            proper.clone(),
            sibling,
            PathBuf::from("arbitrary-relative"),
            PathBuf::from(r"\\local.invalid\remote"),
            root.join("nonexistent"),
        ])
        .unwrap();
        let safe = filter_sdk_paths(&value, &[root.canonicalize().unwrap()]).unwrap();
        assert_eq!(std::env::split_paths(&safe).collect::<Vec<_>>(), [proper]);
        assert!(filter_sdk_paths(OsStr::new("not-a-sdk-directory"), &[]).is_none());
    }
}
