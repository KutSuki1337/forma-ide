//! Keep ordinary visible user metadata without inventing privilege-bearing
//! attributes. Unsupported/special metadata or differing ownership fails
//! closed. All writes below are to the uncommitted sibling temporary file.
use super::read_handle;
use crate::Error;
use rustix::fs::{fgetxattr, fgetxattr_query, flistxattr, flistxattr_query, fsetxattr, XattrFlags};
use rustix::io::Errno;
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs::{self, File, Metadata};
use std::os::unix::{ffi::OsStrExt, fs::MetadataExt};
use std::path::Path;

const MAX_NAMES: usize = 65536;
const MAX_ITEM: usize = 65536;
const MAX_TOTAL: usize = 1024 * 1024;
type Attributes = BTreeMap<Vec<u8>, Vec<u8>>;
fn unsupported(p: &Path) -> Error {
    Error::ProtectedMetadata(p.to_owned())
}

fn visible(file: &File, p: &Path) -> Result<Attributes, Error> {
    let n = match flistxattr_query(file) {
        Ok(n) => n,
        Err(Errno::NOTSUP | Errno::NOSYS) => return Ok(Attributes::new()),
        Err(_) => return Err(unsupported(p)),
    };
    if n > MAX_NAMES {
        return Err(unsupported(p));
    }
    let mut list = vec![0; n.max(1)];
    let actual = match flistxattr(file, &mut list[..]) {
        Ok(n) => n,
        Err(Errno::NOTSUP | Errno::NOSYS) if n == 0 => return Ok(Attributes::new()),
        Err(_) => return Err(unsupported(p)),
    };
    if actual != n {
        return Err(Error::ExternallyChanged(p.to_owned()));
    }
    let mut attrs = Attributes::new();
    let mut total = 0;
    for name in list[..n].split(|b| *b == 0).filter(|s| !s.is_empty()) {
        let key = OsStr::from_bytes(name);
        let n = fgetxattr_query(file, key).map_err(|_| unsupported(p))?;
        if n > MAX_ITEM || n > MAX_TOTAL - total || attrs.len() >= 1024 {
            return Err(unsupported(p));
        }
        let mut bytes = vec![0; n.max(1)];
        let actual = fgetxattr(file, key, &mut bytes[..]).map_err(|_| unsupported(p))?;
        if actual != n {
            return Err(Error::ExternallyChanged(p.to_owned()));
        }
        bytes.truncate(n);
        total += n;
        attrs.insert(name.to_vec(), bytes);
    }
    Ok(attrs)
}
fn copyable(key: &[u8]) -> bool {
    if key.starts_with(b"user.") {
        return true;
    }
    #[cfg(target_os = "linux")]
    if key == b"system.posix_acl_access" {
        return true;
    }
    #[cfg(target_os = "macos")]
    if matches!(key, b"com.apple.FinderInfo" | b"com.apple.quarantine")
        || key.starts_with(b"com.apple.metadata:")
    {
        return true;
    }
    false
}

fn same(a: &Metadata, b: &Metadata) -> bool {
    a.dev() == b.dev()
        && a.ino() == b.ino()
        && a.ctime() == b.ctime()
        && a.ctime_nsec() == b.ctime_nsec()
        && a.uid() == b.uid()
        && a.gid() == b.gid()
        && a.mode() == b.mode()
        && a.len() == b.len()
}
/// Recheck source identity and metadata immediately before publication.
pub(super) struct Guard(Metadata);
impl Guard {
    pub fn recheck(&self, p: &Path) -> Result<(), Error> {
        match fs::symlink_metadata(p) {
            Ok(m) if same(&self.0, &m) => Ok(()),
            Ok(_) => Err(Error::ExternallyChanged(p.to_owned())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                Err(Error::ExternallyChanged(p.to_owned()))
            }
            Err(e) => Err(e.into()),
        }
    }
}

pub(super) fn carry(path: &Path, temp: &File, expected: &Metadata) -> Result<Guard, Error> {
    let source = read_handle(path)?;
    let sm = source.metadata()?;
    if !same(expected, &sm) {
        return Err(Error::ExternallyChanged(path.to_owned()));
    }
    let tm = temp.metadata()?;
    if sm.uid() != tm.uid() || sm.gid() != tm.gid() {
        return Err(unsupported(path));
    }
    let original = visible(&source, path)?;
    let actual = visible(temp, path)?;
    // Refuse to publish new inherited ACL/security attributes that would
    // grant or remove access compared with the source inode.
    if actual.keys().any(|k| !original.contains_key(k)) {
        return Err(unsupported(path));
    }
    for (name, value) in &original {
        if name == b"security.capability" {
            return Err(unsupported(path));
        }
        if actual.get(name) == Some(value) {
            continue;
        }
        if !copyable(name) {
            return Err(unsupported(path));
        }
        fsetxattr(temp, OsStr::from_bytes(name), value, XattrFlags::empty())
            .map_err(|_| unsupported(path))?;
    }
    if visible(temp, path)? != original || temp.metadata()?.mode() & 0o777 != sm.mode() & 0o777 {
        return Err(unsupported(path));
    }
    let guard = Guard(sm);
    guard.recheck(path)?;
    Ok(guard)
}
