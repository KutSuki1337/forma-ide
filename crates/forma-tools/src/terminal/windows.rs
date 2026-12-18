//! ConPTY loaded from system kernel32 only. No DLL search through a workspace,
//! implicit shell, registry environment dump, or inheritable process handles.

use std::ffi::OsStr;
use std::io::{self, PipeReader, PipeWriter, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, OwnedHandle};
use std::path::{Component, Path, Prefix};
use std::ptr;
use std::sync::OnceLock;

use windows_sys::Win32::Foundation::{
    ERROR_INSUFFICIENT_BUFFER, ERROR_NO_DATA, ERROR_PIPE_BUSY, HANDLE, WAIT_FAILED, WAIT_OBJECT_0,
    WAIT_TIMEOUT,
};
use windows_sys::Win32::System::Console::{COORD, HPCON};
use windows_sys::Win32::System::JobObjects::{AssignProcessToJobObject, TerminateJobObject};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows_sys::Win32::System::Pipes::{SetNamedPipeHandleState, PIPE_NOWAIT};
use windows_sys::Win32::System::Threading::{
    CreateProcessW, DeleteProcThreadAttributeList, GetExitCodeProcess,
    InitializeProcThreadAttributeList, ResumeThread, TerminateProcess, UpdateProcThreadAttribute,
    WaitForSingleObject, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT,
    EXTENDED_STARTUPINFO_PRESENT, LPPROC_THREAD_ATTRIBUTE_LIST, PROCESS_INFORMATION,
    PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, STARTUPINFOEXW,
};

use super::{cwd, invalid, TerminalSize, TerminalSpec};
use crate::{platform, tool_environment};

/// Resolve at request time: pre-1809 Windows 10 can still start ordinary Forma
/// and reports Unsupported only when asked to open a terminal.
type FarProc = unsafe extern "system" fn() -> isize;
type CreateConsole = unsafe extern "system" fn(COORD, HANDLE, HANDLE, u32, *mut HPCON) -> i32;
type ResizeConsole = unsafe extern "system" fn(HPCON, COORD) -> i32;
type CloseConsole = unsafe extern "system" fn(HPCON);

struct ConsoleApi {
    create: CreateConsole,
    resize: ResizeConsole,
    close: CloseConsole,
}

fn api() -> io::Result<&'static ConsoleApi> {
    static API: OnceLock<Option<ConsoleApi>> = OnceLock::new();
    API.get_or_init(|| {
        let kernel: Vec<u16> = "kernel32.dll\0".encode_utf16().collect();
        // SAFETY: kernel32 is already loaded for all supported Windows
        // versions. Each exact symbol has the signature provided by WinCon.
        // Module is never unloaded, and no library is searched or loaded.
        unsafe {
            let module = GetModuleHandleW(kernel.as_ptr());
            if module.is_null() {
                return None;
            }
            let create = GetProcAddress(module, c"CreatePseudoConsole".as_ptr().cast())?;
            let resize = GetProcAddress(module, c"ResizePseudoConsole".as_ptr().cast())?;
            let close = GetProcAddress(module, c"ClosePseudoConsole".as_ptr().cast())?;
            Some(ConsoleApi {
                create: std::mem::transmute::<FarProc, CreateConsole>(create),
                resize: std::mem::transmute::<FarProc, ResizeConsole>(resize),
                close: std::mem::transmute::<FarProc, CloseConsole>(close),
            })
        }
    })
    .as_ref()
    .ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::Unsupported,
            "ConPTY requires Windows 10 1809 or later",
        )
    })
}

struct Console {
    handle: HPCON,
    api: &'static ConsoleApi,
}

impl Drop for Console {
    fn drop(&mut self) {
        // SAFETY: this is the unique owner of the handle. Callers drop the
        // output reader before closing; old ConPTY hosts must not wait on it.
        unsafe {
            (self.api.close)(self.handle);
        }
    }
}

struct StartAttributes {
    // Windows requires its opaque list aligned for pointers.
    backing: Vec<usize>,
}

impl StartAttributes {
    fn new(console: &Console) -> io::Result<Self> {
        let mut size = 0usize;
        // SAFETY: documented sizing call with null list and valid size out.
        let probe = unsafe { InitializeProcThreadAttributeList(ptr::null_mut(), 1, 0, &mut size) };
        if probe != 0
            || size == 0
            || io::Error::last_os_error().raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER as i32)
            || size > 65536
        {
            return Err(io::Error::other("could not size ConPTY process attributes"));
        }
        let mut backing = vec![0; size.div_ceil(size_of::<usize>())];
        // SAFETY: backing is aligned, writable, and sized by the probe.
        platform::check(unsafe {
            InitializeProcThreadAttributeList(backing.as_mut_ptr().cast(), 1, 0, &mut size)
        })?;
        let mut list = Self { backing };
        // SAFETY: for the pseudoconsole attribute, lpValue is the HPCON
        // itself, cast directly as the SDK sample specifies. Both the handle
        // and the backed list are live until CreateProcessW returns.
        platform::check(unsafe {
            UpdateProcThreadAttribute(
                list.pointer(),
                0,
                PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
                console.handle as *const _,
                size_of::<HPCON>(),
                ptr::null_mut(),
                ptr::null(),
            )
        })?;
        Ok(list)
    }

    fn pointer(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.backing.as_mut_ptr().cast()
    }
}

impl Drop for StartAttributes {
    fn drop(&mut self) {
        // SAFETY: initialization succeeded and backing is still live.
        unsafe {
            DeleteProcThreadAttributeList(self.pointer());
        }
    }
}

pub(super) fn check_local(path: &Path) -> io::Result<()> {
    let drive = |p: &Path| matches!(p.components().next(), Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)));
    if !drive(path) || !drive(&path.canonicalize()?) {
        return Err(invalid(
            "terminal requires a local drive path, not UNC/device paths",
        ));
    }
    Ok(())
}

pub(super) struct Device {
    input: Option<PipeWriter>,
    process: OwnedHandle,
    job: Option<OwnedHandle>,
    console: Option<Console>,
}

pub(super) struct Output(PipeReader);

impl Output {
    pub(super) fn read_available(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        platform::read_available(&mut self.0, buf)
    }
}

pub(super) fn launch(spec: &TerminalSpec) -> io::Result<(Device, Output)> {
    let api = api()?;
    if !spec
        .program
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("exe") || ext.eq_ignore_ascii_case("com"))
    {
        return Err(invalid(
            "terminal requires a native .exe or .com executable; batch files are not expanded",
        ));
    }
    let job = platform::new_job()?;
    let executable = wide(spec.program.as_os_str())?;
    let directory = cwd(spec);
    // Canonicalize yields an extended drive prefix on Windows. Older console
    // clients expect an ordinary drive cwd; retain the prefix only if it is
    // needed for a long path or the OS string is not Unicode.
    let directory = directory
        .to_str()
        .and_then(|path| path.strip_prefix(r"\\?\"))
        .filter(|path| path.encode_utf16().count() < 260)
        .map(OsStr::new)
        .unwrap_or_else(|| directory.as_os_str());
    let directory = wide(directory)?;
    let mut commandline = Vec::new();
    for arg in
        std::iter::once(spec.program.as_os_str()).chain(spec.args.iter().map(|arg| arg.as_os_str()))
    {
        if !commandline.is_empty() {
            commandline.push(b' ' as u16);
        }
        quote_units(&mut commandline, &arg.encode_wide().collect::<Vec<_>>())?;
    }
    if commandline.len() >= 32767 {
        return Err(invalid("terminal command line exceeds Windows limit"));
    }
    commandline.push(0);
    let environment = environment()?;

    let (to_console, from_us) = io::pipe()?;
    let (to_us, from_console) = io::pipe()?;
    // SAFETY: writer is a valid local anonymous pipe with write privilege;
    // only the parent writer's wait mode changes, not ConPTY's input handle.
    platform::check(unsafe {
        SetNamedPipeHandleState(
            from_us.as_raw_handle(),
            &PIPE_NOWAIT,
            ptr::null(),
            ptr::null(),
        )
    })?;
    let mut console = 0;
    // SAFETY: child ends are live, synchronous pipes, and console is a
    // writable handle destination. No INHERIT_CURSOR flag asks the client
    // to send undocumented input responses.
    hresult(unsafe {
        (api.create)(
            coord(spec.size),
            to_console.as_raw_handle(),
            from_console.as_raw_handle(),
            0,
            &mut console,
        )
    })?;
    let console = Console {
        handle: console,
        api,
    };
    // If launch fails below, close both sides *before* calling
    // ClosePseudoConsole. Closing an undrained pipe in the reverse order can hang.
    let output = Output(to_us);
    drop(to_console);
    drop(from_console);
    let spawned = spawn(
        &console,
        &job,
        &executable,
        &mut commandline,
        &directory,
        &environment,
    );
    let process = match spawned {
        Ok(process) => process,
        Err(error) => {
            drop(output);
            drop(from_us);
            return Err(error);
        }
    };
    Ok((
        Device {
            input: Some(from_us),
            process,
            job: Some(job),
            console: Some(console),
        },
        output,
    ))
}

fn spawn(
    console: &Console,
    job: &OwnedHandle,
    executable: &[u16],
    commandline: &mut [u16],
    directory: &[u16],
    environment: &[u16],
) -> io::Result<OwnedHandle> {
    let mut attrs = StartAttributes::new(console)?;
    let mut startup = STARTUPINFOEXW::default();
    startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    startup.lpAttributeList = attrs.pointer();
    let mut info = PROCESS_INFORMATION::default();
    // SAFETY: UTF-16 args are NUL-terminated, mutable command buffer is
    // independent, environment has a double NUL, startup attributes live
    // through the call. Child is suspended and inherits no arbitrary handle.
    platform::check(unsafe {
        CreateProcessW(
            executable.as_ptr(),
            commandline.as_mut_ptr(),
            ptr::null(),
            ptr::null(),
            0,
            EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT | CREATE_SUSPENDED,
            environment.as_ptr().cast(),
            directory.as_ptr(),
            &startup.StartupInfo,
            &mut info,
        )
    })?;
    let process = platform::owned(info.hProcess)?;
    let thread = platform::owned(info.hThread)?;
    // SAFETY: Job and child handles are live with access provided by creation;
    // the initial thread has not run, so no child fork can escape assignment.
    let result = platform::check(unsafe {
        AssignProcessToJobObject(job.as_raw_handle(), process.as_raw_handle())
    })
    .and_then(|()| {
        // SAFETY: the live initial thread belongs to this process.
        if unsafe { ResumeThread(thread.as_raw_handle()) } == u32::MAX {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    });
    if let Err(error) = result {
        // SAFETY: the live process handle identifies only the suspended child.
        unsafe {
            TerminateProcess(process.as_raw_handle(), 1);
            WaitForSingleObject(process.as_raw_handle(), 2000);
        }
        return Err(error);
    }
    Ok(process)
}

impl Device {
    pub(super) fn exited(&mut self) -> io::Result<bool> {
        wait(&self.process, 0)
    }

    pub(super) fn resize(&mut self, size: TerminalSize) -> io::Result<()> {
        let console = self.console.as_ref().expect("live ConPTY");
        // SAFETY: live console; output is being drained by the other worker.
        hresult(unsafe { (console.api.resize)(console.handle, coord(size)) })
    }

    pub(super) fn write_available(&mut self, bytes: &[u8]) -> io::Result<usize> {
        match self.input.as_mut().expect("live ConPTY").write(bytes) {
            Ok(0) => Err(io::ErrorKind::WouldBlock.into()),
            Err(e)
                if matches!(
                    e.raw_os_error().map(|n| n as u32),
                    Some(ERROR_NO_DATA | ERROR_PIPE_BUSY)
                ) =>
            {
                Err(io::ErrorKind::WouldBlock.into())
            }
            other => other,
        }
    }

    pub(super) fn finish(
        &mut self,
        _observed_exit: bool,
    ) -> io::Result<(Option<i32>, Option<i32>)> {
        self.input.take();
        if let Some(job) = self.job.take() {
            // SAFETY: a live Job Object is exclusively ours. Terminate works
            // tree-wide; dropping this handle also has KILL_ON_JOB_CLOSE.
            platform::check(unsafe { TerminateJobObject(job.as_raw_handle(), 1) })?;
        }
        if !wait(&self.process, 3000)? {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "ConPTY child did not exit after job close",
            ));
        }
        let mut code = 0;
        // SAFETY: process is a live handle containing terminated status.
        platform::check(unsafe { GetExitCodeProcess(self.process.as_raw_handle(), &mut code) })?;
        self.console.take();
        Ok((Some(code as i32), None))
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        self.input.take();
        self.job.take();
        self.console.take();
    }
}

fn wait(process: &OwnedHandle, millis: u32) -> io::Result<bool> {
    // SAFETY: process is live, caller requests a bounded wait.
    match unsafe { WaitForSingleObject(process.as_raw_handle(), millis) } {
        WAIT_OBJECT_0 => Ok(true),
        WAIT_TIMEOUT => Ok(false),
        WAIT_FAILED => Err(io::Error::last_os_error()),
        _ => Err(io::Error::other("unexpected ConPTY child wait result")),
    }
}

fn hresult(code: i32) -> io::Result<()> {
    if code < 0 {
        Err(io::Error::other(format!(
            "ConPTY HRESULT 0x{:08x}",
            code as u32
        )))
    } else {
        Ok(())
    }
}

fn coord(size: TerminalSize) -> COORD {
    COORD {
        X: size.cols as i16,
        Y: size.rows as i16,
    }
}

fn wide(s: &OsStr) -> io::Result<Vec<u16>> {
    let mut n: Vec<_> = s.encode_wide().collect();
    if n.contains(&0) {
        return Err(invalid(
            "NUL is not allowed in terminal executable paths or values",
        ));
    }
    n.push(0);
    Ok(n)
}

fn environment() -> io::Result<Vec<u16>> {
    let mut entries: Vec<_> = tool_environment().collect();
    entries.push(("TERM", "dumb".into()));
    entries.sort_by_cached_key(|(name, _)| name.to_ascii_uppercase());
    let mut env = Vec::new();
    for (name, value) in entries {
        env.extend(name.encode_utf16());
        env.push(b'=' as u16);
        env.extend(wide(&value)?);
    }
    env.push(0);
    Ok(env)
}

/// Microsoft CRT quoting. No cmd.exe parsing, percent-expansion, or strings
/// interpolated into a shell. Works losslessly on the UTF-16 argument units.
fn quote_units(dst: &mut Vec<u16>, arg: &[u16]) -> io::Result<()> {
    if arg.contains(&0) {
        return Err(invalid("NUL is not allowed in terminal arguments"));
    }
    let quote = b'"' as u16;
    let slash = b'\\' as u16;
    dst.push(quote);
    let mut run = 0;
    for &ch in arg {
        if ch == slash {
            run += 1;
            continue;
        }
        let count = if ch == quote { run * 2 + 1 } else { run };
        dst.extend(std::iter::repeat_n(slash, count));
        dst.push(ch);
        run = 0;
    }
    dst.extend(std::iter::repeat_n(slash, run * 2));
    dst.push(quote);
    Ok(())
}
