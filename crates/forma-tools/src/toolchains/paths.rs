use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

use super::{input, native_name, Tool};

pub(crate) fn local_absolute(path: &Path) -> bool {
    if path.as_os_str().as_encoded_bytes().len() > 8192
        || !path.is_absolute()
        || path
            .components()
            .any(|part| matches!(part, Component::ParentDir))
    {
        return false;
    }
    #[cfg(windows)]
    {
        if drive_letter(path).is_none() {
            return false;
        }
        for part in path.components() {
            if let Component::Normal(name) = part {
                let bytes = name.as_encoded_bytes();
                if bytes.contains(&b':') || bytes.ends_with(b" ") || bytes.ends_with(b".") {
                    return false;
                }
                if let Some(stem) = name.to_str().and_then(|name| name.split('.').next()) {
                    let stem = stem.to_ascii_uppercase();
                    if matches!(
                        stem.as_str(),
                        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
                    ) || (stem.starts_with("COM") || stem.starts_with("LPT"))
                        && matches!(stem.as_bytes().get(3..), Some([b'1'..=b'9']))
                    {
                        return false;
                    }
                }
            }
        }
    }
    #[cfg(unix)]
    if path.as_os_str().as_encoded_bytes().starts_with(b"//") {
        return false;
    }
    !path.as_os_str().as_encoded_bytes().contains(&0)
}

pub(crate) struct LocalPaths {
    #[cfg(unix)]
    mounts: unix_mounts::Mounts,
}

impl LocalPaths {
    pub(crate) fn new() -> io::Result<Self> {
        Ok(Self {
            #[cfg(unix)]
            mounts: unix_mounts::Mounts::system()?,
        })
    }

    pub(crate) fn canonical_local(&self, path: &Path) -> io::Result<PathBuf> {
        self.resolve_local(path, true)
    }

    /// Reject ordinary and reparse links instead of resolving their targets.
    pub(super) fn direct_local(&self, path: &Path) -> io::Result<PathBuf> {
        self.resolve_local(path, false)
    }

    fn resolve_local(&self, path: &Path, follow_links: bool) -> io::Result<PathBuf> {
        if !local_absolute(path) {
            return Err(input("select an absolute local disk path"));
        }
        #[cfg(unix)]
        let canonical = {
            let canonical = self.mounts.resolve(path, follow_links)?;
            self.mounts.verify_resolved(&canonical)?;
            canonical
        };
        #[cfg(windows)]
        let canonical = {
            // Windows discovery already requires direct, non-reparse paths.
            let _ = follow_links;
            check_windows_components(path)?;
            path.canonicalize()?
        };
        if !local_absolute(&canonical) {
            return Err(input("selected path does not resolve to a local disk path"));
        }
        Ok(canonical)
    }

    pub(super) fn discovery_directory(&self, path: &Path) -> bool {
        self.canonical_local(path).is_ok_and(|path| path.is_dir())
    }

    pub(super) fn plain_file(&self, path: &Path) -> io::Result<PathBuf> {
        let file = self.canonical_local(path)?;
        if !fs::symlink_metadata(&file)?.file_type().is_file() {
            return Err(input("select a local regular file"));
        }
        Ok(file)
    }

    pub(crate) fn plain_native_file(&self, path: &Path) -> io::Result<PathBuf> {
        let file = self.plain_file(path)?;
        if !has_native_header(&file)? {
            return Err(input(
                "select a local native executable, not a shell wrapper",
            ));
        }
        Ok(file)
    }

    pub(crate) fn native_binary(&self, tool: Tool, path: &Path) -> io::Result<PathBuf> {
        let file = self.plain_file(path)?;
        if managed_launcher(tool, path, &file) {
            return Err(input("select the installed tool binary, not a rustup, app-store, or developer-tools launcher"));
        }
        if !has_native_header(&file)? {
            return Err(input(
                "selected tool is not a native executable; shell scripts and shims are not run",
            ));
        }
        Ok(file)
    }

    #[cfg(windows)]
    pub(crate) fn command_path(&self, canonical: &Path) -> io::Result<PathBuf> {
        let drive = drive_letter(canonical)
            .ok_or_else(|| input("select a local Windows executable path"))?;
        let mut ordinary = PathBuf::from(format!("{}:\\", char::from(drive)));
        for component in canonical.components().skip(2) {
            ordinary.push(component.as_os_str());
        }
        if self.canonical_local(&ordinary)? != canonical {
            return Err(input(
                "Windows path normalization did not resolve to the selected file",
            ));
        }
        Ok(ordinary)
    }

    #[cfg(not(windows))]
    pub(crate) fn command_path(&self, canonical: &Path) -> io::Result<PathBuf> {
        Ok(canonical.to_path_buf())
    }
}

pub(super) fn is_npm_entry(path: &Path) -> bool {
    path.file_name().is_some_and(|name| name == "npm-cli.js")
        && path
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|name| name == "bin")
}

pub(super) fn managed_launcher(tool: Tool, selected: &Path, resolved: &Path) -> bool {
    #[cfg(windows)]
    if [selected, resolved].into_iter().any(|path| {
        path.components().any(|part| {
        matches!(part, Component::Normal(name) if name.eq_ignore_ascii_case("WindowsApps"))
    })
    }) {
        return true;
    }
    #[cfg(target_os = "macos")]
    if matches!(tool, Tool::Python | Tool::Make)
        && [selected, resolved].into_iter().any(|path| {
            matches!(
                path.to_str(),
                Some("/usr/bin/python" | "/usr/bin/python3" | "/usr/bin/make")
            )
        })
    {
        // These paths can be developer-tool launchers on macOS. A version
        // check must not ask the system to install command-line tools.
        return true;
    }
    let rustup = native_name("rustup");
    if resolved
        .file_name()
        .is_some_and(|name| name.eq_ignore_ascii_case(&rustup))
    {
        return true;
    }
    if matches!(tool, Tool::Rustc | Tool::Cargo) {
        // In addition to symbolic links, rustup uses proxy hardlinks and
        // copies on some hosts; reject an adjacent rustup proxy layout.
        if [selected, resolved]
            .into_iter()
            .filter_map(Path::parent)
            .any(|directory| fs::symlink_metadata(directory.join(&rustup)).is_ok())
        {
            return true;
        }
    }
    false
}

fn owned_read(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(input("selected tool does not name a regular executable"));
    }
    Ok(file)
}

#[cfg(unix)]
fn has_native_header(path: &Path) -> io::Result<bool> {
    use std::os::unix::fs::PermissionsExt;
    let mut file = owned_read(path)?;
    let mode = file.metadata()?.permissions().mode();
    if mode & 0o111 == 0 || mode & 0o6000 != 0 {
        return Ok(false);
    }
    let mut header = [0; 4];
    match file.read_exact(&mut header) {
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(false),
        result => result?,
    }
    #[cfg(target_os = "macos")]
    let native = matches!(
        u32::from_be_bytes(header),
        0xfeed_face
            | 0xcefa_edfe
            | 0xfeed_facf
            | 0xcffa_edfe
            | 0xcafe_babe
            | 0xbeba_feca
            | 0xcafe_babf
            | 0xbfba_feca
    );
    #[cfg(not(target_os = "macos"))]
    let native = header == *b"\x7fELF";
    Ok(native)
}

#[cfg(windows)]
fn has_native_header(path: &Path) -> io::Result<bool> {
    use std::io::{Seek, SeekFrom};
    if !path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
    {
        return Ok(false);
    }
    let mut file = owned_read(path)?;
    let mut header = [0; 64];
    match file.read_exact(&mut header) {
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(false),
        result => result?,
    }
    if &header[..2] != b"MZ" {
        return Ok(false);
    }
    let offset = u64::from(u32::from_le_bytes(
        header[60..64].try_into().expect("PE offset"),
    ));
    if !(64..=1024 * 1024).contains(&offset) || offset + 4 > file.metadata()?.len() {
        return Ok(false);
    }
    let mut signature = [0; 4];
    file.seek(SeekFrom::Start(offset))?;
    file.read_exact(&mut signature)?;
    Ok(signature == *b"PE\0\0")
}

#[cfg(windows)]
fn drive_letter(path: &Path) -> Option<u8> {
    use std::path::Prefix;
    match path.components().next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => Some(letter),
            _ => None,
        },
        _ => None,
    }
}

#[cfg(any(windows, test))]
fn local_windows_drive(kind: u32) -> bool {
    matches!(kind, 2 | 3 | 5 | 6)
}

#[cfg(windows)]
fn check_windows_components(path: &Path) -> io::Result<()> {
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
    let drive = drive_letter(path).ok_or_else(|| input("select a local Windows drive"))?;
    let wide = [u16::from(drive), u16::from(b':'), u16::from(b'\\'), 0];
    // SAFETY: this is a nul-terminated drive root, not a user-provided UNC.
    let drive_kind = unsafe { GetDriveTypeW(wide.as_ptr()) };
    if !local_windows_drive(drive_kind) {
        return Err(input(
            "remote or unavailable Windows drives are not inspected",
        ));
    }
    let mut part = PathBuf::from(format!("{}:\\", char::from(drive)));
    for component in path.components().skip(2) {
        if let Component::Normal(name) = component {
            part.push(name);
            let meta = fs::symlink_metadata(&part)?;
            if meta.file_attributes() & 0x400 != 0 {
                return Err(input(
                    "Windows reparse paths and Store aliases are not inspected",
                ));
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn prepare_exact_unix_exec(cmd: &mut std::process::Command) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::process::CommandExt;

    const MAX_ARGS: usize = 8;
    const MAX_ENV: usize = 32;
    let encoded = |value: &std::ffi::OsStr| {
        CString::new(value.as_encoded_bytes()).map_err(|_| input("invalid local version argument"))
    };
    let file = encoded(cmd.get_program())?;
    let argv: Vec<CString> = std::iter::once(cmd.get_program())
        .chain(cmd.get_args())
        .map(encoded)
        .collect::<io::Result<_>>()?;
    let env: Vec<CString> = cmd
        .get_envs()
        .filter_map(|(key, value)| {
            let value = value?;
            let mut joined = key.as_encoded_bytes().to_vec();
            joined.push(b'=');
            joined.extend_from_slice(value.as_encoded_bytes());
            Some(CString::new(joined).map_err(|_| input("invalid isolated version environment")))
        })
        .collect::<io::Result<_>>()?;
    if argv.len() > MAX_ARGS || env.len() > MAX_ENV {
        return Err(input(
            "version probe exceeds fixed argument or environment limits",
        ));
    }
    // SAFETY: std has configured cwd/Fds/process group before the callback.
    // All CString storage was prepared before fork; the callback only
    // fills fixed stack arrays and calls async-signal-safe execve. Returning
    // an error on ENOEXEC prevents an execvp-style shell fallback entirely.
    unsafe {
        cmd.pre_exec(move || {
            let mut args = [std::ptr::null(); MAX_ARGS + 1];
            for (dst, argument) in args.iter_mut().zip(&argv) {
                *dst = argument.as_ptr();
            }
            let mut values = [std::ptr::null(); MAX_ENV + 1];
            for (dst, value) in values.iter_mut().zip(&env) {
                *dst = value.as_ptr();
            }
            libc::execve(file.as_ptr(), args.as_ptr(), values.as_ptr());
            Err(io::Error::last_os_error())
        });
    }
    Ok(())
}

#[cfg(unix)]
mod unix_mounts {
    use std::collections::VecDeque;
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    use super::*;

    const MAX_MOUNTS: usize = 4096;

    struct Mount {
        point: PathBuf,
        local: bool,
        #[cfg(target_os = "linux")]
        id: u64,
    }

    pub(super) struct Mounts(Vec<Mount>);

    enum Part {
        Root,
        Parent,
        Name(OsString),
    }

    impl Mounts {
        #[cfg(target_os = "linux")]
        pub(super) fn system() -> io::Result<Self> {
            // Kernel metadata only. In particular do not stat a volume just
            // to discover whether that operation would cross a remote mount.
            const READ_LIMIT: u64 = 2 * 1024 * 1024;
            let mut table = Vec::new();
            File::open("/proc/self/mountinfo")?
                .take(READ_LIMIT + 1)
                .read_to_end(&mut table)?;
            if table.len() as u64 > READ_LIMIT || !table.ends_with(b"\n") {
                return Err(mount_error());
            }
            Self::parse_linux(&table)
        }

        #[cfg(target_os = "linux")]
        fn parse_linux(table: &[u8]) -> io::Result<Self> {
            let mut mounts = Vec::new();
            for row in table
                .split(|byte| *byte == b'\n')
                .filter(|row| !row.is_empty())
            {
                if mounts.len() >= MAX_MOUNTS {
                    return Err(mount_error());
                }
                let mut fields = row.split(|byte| *byte == b' ');
                let id = Self::numeric_id(fields.next().ok_or_else(mount_error)?)?;
                let encoded = fields.nth(3).ok_or_else(mount_error)?;
                fields
                    .by_ref()
                    .find(|field| *field == b"-")
                    .ok_or_else(mount_error)?;
                let filesystem = fields.next().ok_or_else(mount_error)?;
                let point = Self::linux_path(encoded)?;
                if !local_absolute(&point) {
                    return Err(mount_error());
                }
                mounts.push(Mount {
                    point,
                    id,
                    // Unknown and remotely backed filesystem types are not
                    // traversed. FUSE, NFS, SMB, 9p and autofs are not allowed.
                    local: matches!(
                        filesystem,
                        b"ext2"
                            | b"ext3"
                            | b"ext4"
                            | b"xfs"
                            | b"btrfs"
                            | b"zfs"
                            | b"jfs"
                            | b"reiserfs"
                            | b"f2fs"
                            | b"bcachefs"
                            | b"tmpfs"
                            | b"ramfs"
                            | b"overlay"
                            | b"aufs"
                            | b"squashfs"
                            | b"erofs"
                            | b"iso9660"
                            | b"udf"
                            | b"vfat"
                            | b"msdos"
                            | b"exfat"
                            | b"ntfs"
                            | b"ntfs3"
                            | b"hfs"
                            | b"hfsplus"
                    ),
                });
            }
            if mounts.is_empty() {
                return Err(mount_error());
            }
            Ok(Self(mounts))
        }

        #[cfg(target_os = "linux")]
        fn linux_path(encoded: &[u8]) -> io::Result<PathBuf> {
            let mut decoded = Vec::new();
            let mut rest = encoded;
            while let Some((&head, tail)) = rest.split_first() {
                if head == b'\\' {
                    let escape = tail.get(..3).ok_or_else(mount_error)?;
                    decoded.push(match escape {
                        b"040" => b' ',
                        b"011" => b'\t',
                        b"012" => b'\n',
                        b"134" => b'\\',
                        _ => return Err(mount_error()),
                    });
                    rest = &tail[3..];
                } else {
                    decoded.push(head);
                    rest = tail;
                }
            }
            Ok(PathBuf::from(OsString::from_vec(decoded)))
        }

        #[cfg(target_os = "macos")]
        pub(super) fn system() -> io::Result<Self> {
            use std::mem::{size_of, MaybeUninit};
            let mut records = vec![MaybeUninit::<libc::statfs>::uninit(); MAX_MOUNTS + 1];
            let bytes = i32::try_from(records.len() * size_of::<libc::statfs>())
                .map_err(|_| mount_error())?;
            // SAFETY: the buffer is properly aligned/writable for exactly
            // `bytes`; MNT_NOWAIT asks for cached kernel mount data only.
            let count =
                unsafe { libc::getfsstat(records.as_mut_ptr().cast(), bytes, libc::MNT_NOWAIT) };
            if count <= 0 || count as usize > MAX_MOUNTS {
                return Err(mount_error());
            }
            let mut mounts = Vec::new();
            for record in &records[..count as usize] {
                // SAFETY: successful getfsstat initialized this many entries.
                let record = unsafe { record.assume_init_ref() };
                let encoded = record
                    .f_mntonname
                    .iter()
                    .copied()
                    .take_while(|byte| *byte != 0)
                    .map(|byte| byte as u8)
                    .collect();
                let point = PathBuf::from(OsString::from_vec(encoded));
                if !local_absolute(&point) {
                    return Err(mount_error());
                }
                mounts.push(Mount {
                    point,
                    local: record.f_flags & (libc::MNT_LOCAL as u32) != 0,
                });
            }
            Ok(Self(mounts))
        }

        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        pub(super) fn system() -> io::Result<Self> {
            Err(mount_error())
        }

        #[cfg(target_os = "linux")]
        fn numeric_id(encoded: &[u8]) -> io::Result<u64> {
            std::str::from_utf8(encoded)
                .ok()
                .and_then(|id| id.trim().parse().ok())
                .ok_or_else(mount_error)
        }

        #[cfg(target_os = "linux")]
        pub(super) fn verify_resolved(&self, path: &Path) -> io::Result<()> {
            // O_PATH does not open file contents. The kernel descriptor's
            // mount ID also catches alternate spellings on casefold mounts.
            use std::os::fd::AsRawFd;
            use std::os::unix::fs::OpenOptionsExt;
            let handle = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_PATH | libc::O_NOFOLLOW)
                .open(path)?;
            if handle.metadata()?.file_type().is_symlink() {
                return Err(mount_error());
            }
            let mut fdinfo = Vec::new();
            File::open(format!("/proc/self/fdinfo/{}", handle.as_raw_fd()))?
                .take(4097)
                .read_to_end(&mut fdinfo)?;
            if fdinfo.len() > 4096 {
                return Err(mount_error());
            }
            let id = Self::numeric_id(
                fdinfo
                    .split(|byte| *byte == b'\n')
                    .find_map(|line| line.strip_prefix(b"mnt_id:"))
                    .ok_or_else(mount_error)?,
            )?;
            if self.0.iter().any(|mount| mount.id == id && mount.local) {
                Ok(())
            } else {
                Err(remote_mount())
            }
        }

        #[cfg(target_os = "macos")]
        pub(super) fn verify_resolved(&self, path: &Path) -> io::Result<()> {
            use std::ffi::CString;
            use std::mem::MaybeUninit;
            let path =
                CString::new(path.as_os_str().as_encoded_bytes()).map_err(|_| mount_error())?;
            let mut record = MaybeUninit::<libc::statfs>::uninit();
            // SAFETY: NUL-terminated validated path and writable statfs. The
            // prefix check already refuses known remote mounts before lookup;
            // this checks the actual mounted file system for path aliases.
            if unsafe { libc::statfs(path.as_ptr(), record.as_mut_ptr()) } != 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: successful statfs initialized the whole structure.
            let record = unsafe { record.assume_init() };
            if record.f_flags & (libc::MNT_LOCAL as u32) != 0 {
                Ok(())
            } else {
                Err(remote_mount())
            }
        }

        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        pub(super) fn verify_resolved(&self, _: &Path) -> io::Result<()> {
            Err(mount_error())
        }

        pub(super) fn resolve(&self, path: &Path, follow_links: bool) -> io::Result<PathBuf> {
            let mut todo: VecDeque<_> = parts(path).collect();
            let mut current = PathBuf::from("/");
            let mut links = 0;
            let mut checked = 0;
            self.require_local(&current)?;
            while let Some(part) = todo.pop_front() {
                checked += 1;
                if checked > 4096 {
                    return Err(input("selected path exceeds the local resolution bound"));
                }
                match part {
                    Part::Root => {
                        current.clear();
                        current.push("/");
                    }
                    Part::Parent => {
                        current.pop();
                    }
                    Part::Name(name) => {
                        current.push(name);
                        if current.as_os_str().as_encoded_bytes().len() > 8192 {
                            return Err(input("selected path exceeds the local resolution bound"));
                        }
                        self.require_local(&current)?;
                        if fs::symlink_metadata(&current)?.file_type().is_symlink() {
                            if !follow_links {
                                return Err(input("symbolic links are not inspected"));
                            }
                            links += 1;
                            if links > 40 {
                                return Err(input("selected path exceeds the symbolic link bound"));
                            }
                            let target = fs::read_link(&current)?;
                            if target.as_os_str().as_encoded_bytes().starts_with(b"//") {
                                return Err(input("network-style link targets are not inspected"));
                            }
                            current.pop();
                            let extra: Vec<_> = parts(&target).collect();
                            for part in extra.into_iter().rev() {
                                todo.push_front(part);
                            }
                        }
                    }
                }
            }
            Ok(current)
        }

        fn require_local(&self, path: &Path) -> io::Result<()> {
            let mut deepest = 0;
            let mut local = false;
            for mount in self.0.iter().filter(|mount| path.starts_with(&mount.point)) {
                let length = mount.point.as_os_str().as_encoded_bytes().len();
                if length > deepest {
                    deepest = length;
                    local = mount.local;
                } else if length == deepest {
                    local &= mount.local;
                }
            }
            if local {
                Ok(())
            } else {
                Err(remote_mount())
            }
        }
    }

    fn remote_mount() -> io::Error {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "remote or unclassified filesystem paths are not inspected",
        )
    }

    fn parts(path: &Path) -> impl Iterator<Item = Part> + '_ {
        path.components().filter_map(|part| match part {
            Component::RootDir => Some(Part::Root),
            Component::ParentDir => Some(Part::Parent),
            Component::Normal(name) => Some(Part::Name(name.to_os_string())),
            _ => None,
        })
    }

    fn mount_error() -> io::Error {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "could not verify the local mount table within its limits",
        )
    }

    #[cfg(all(test, target_os = "linux"))]
    mod tests {
        use super::*;

        #[test]
        fn linux_mount_table_uses_the_most_specific_boundary_and_known_filesystems() {
            let table = b"1 0 0:1 / / rw - overlay overlay rw\n2 1 0:2 / /local/remote\\040space rw - nfs host:/x rw\n3 1 0:3 / /local/unknown rw - fuse.somewhere object rw\n4 1 0:4 / /local/remote\\040space/local-child rw - tmpfs tmpfs rw\n";
            let mounts = Mounts::parse_linux(table).unwrap();
            assert!(mounts
                .require_local(Path::new("/local/remote space/file"))
                .is_err());
            assert!(mounts
                .require_local(Path::new("/local/unknown/file"))
                .is_err());
            assert!(mounts
                .require_local(Path::new("/local/remote space/local-child/file"))
                .is_ok());
            assert!(mounts
                .require_local(Path::new("/local/otherwise-local"))
                .is_ok());
        }

        #[test]
        fn refuses_to_cross_a_symlink_to_a_remote_mount_even_if_target_is_absent() {
            let fixture = tempfile::tempdir().unwrap();
            let root = fixture.path().canonicalize().unwrap();
            let remote = root.join("remote");
            std::os::unix::fs::symlink(remote.join("absent-executable"), root.join("link"))
                .unwrap();
            let mounts = Mounts(vec![
                Mount {
                    point: PathBuf::from("/"),
                    local: true,
                    id: 1,
                },
                Mount {
                    point: remote,
                    local: false,
                    id: 2,
                },
            ]);
            assert_eq!(
                mounts.resolve(&root.join("link"), true).unwrap_err().kind(),
                io::ErrorKind::PermissionDenied
            );
            assert_eq!(
                mounts
                    .resolve(&root.join("link"), false)
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidInput
            );
        }
    }
}

#[cfg(test)]
#[test]
fn windows_drive_kind_rejects_mapped_remote_before_path_metadata() {
    assert!(!local_windows_drive(4));
    assert!(!local_windows_drive(0));
    assert!(!local_windows_drive(1));
    assert!(local_windows_drive(3));
}
