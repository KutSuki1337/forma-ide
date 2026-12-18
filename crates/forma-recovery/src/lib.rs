//! Versioned, bounded snapshots. The original file is never modified.
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const MAGIC: &[u8; 8] = b"FORMAJ01";
const MAX: usize = 64 * 1024 * 1024;
static NEXT: AtomicU64 = AtomicU64::new(0);

pub struct Journal {
    path: PathBuf,
}

fn profile() -> io::Result<PathBuf> {
    if let Some(dir) = std::env::var_os("FORMA_PROFILE_DIR").filter(|p| !p.is_empty()) {
        return Ok(PathBuf::from(dir));
    }
    let base = if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA").map(PathBuf::from)
    } else if cfg!(target_os = "macos") {
        std::env::var_os("HOME").map(|p| PathBuf::from(p).join("Library/Application Support"))
    } else {
        std::env::var_os("XDG_STATE_HOME")
            .filter(|p| Path::new(p).is_absolute())
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|p| PathBuf::from(p).join(".local/state")))
    };
    base.map(|p| p.join("FormaIDE"))
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no local profile directory"))
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn secret_error() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "recovery disabled for sensitive content",
    )
}

fn credential_path(path: &Path) -> bool {
    path.iter().any(|part| {
        let p = part.to_string_lossy().to_ascii_lowercase();
        p == ".env"
            || p.starts_with(".env.")
            || matches!(
                p.as_str(),
                ".ssh"
                    | ".aws"
                    | ".gnupg"
                    | ".netrc"
                    | ".npmrc"
                    | ".pypirc"
                    | ".git-credentials"
                    | "credentials.json"
                    | "secrets.json"
                    | "id_rsa"
                    | "id_ed25519"
            )
            || [".pem", ".key", ".pfx", ".p12"]
                .iter()
                .any(|suffix| p.ends_with(suffix))
    })
}

// A defense in depth, not a detector for every possible secret format.
// Never include the matched bytes in an error or diagnostic.
fn credential_ascii(bytes: &[u8]) -> bool {
    let token_byte = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-');
    if bytes
        .split(|b| *b == b'\n' || *b == b'\r')
        .any(|line| line.starts_with(b"-----BEGIN ") && line.ends_with(b"PRIVATE KEY-----"))
    {
        return true;
    }
    bytes.split(|b| !token_byte(*b)).any(|word| {
        if word.len() < 20 {
            return false;
        }
        let prefix: &[(&[u8], usize)] = &[
            (b"ghp_", 28),
            (b"github_pat_", 36),
            (b"sk-proj-", 24),
            (b"sk-ant-", 24),
            (b"sk-or-v1-", 24),
            (b"xoxb-", 20),
            (b"AIza", 32),
        ];
        prefix
            .iter()
            .any(|(start, suffix)| word.starts_with(start) && word.len() >= start.len() + suffix)
            || (word.len() == 20
                && (word.starts_with(b"AKIA") || word.starts_with(b"ASIA"))
                && word
                    .iter()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit()))
    })
}

fn credentials(bytes: &[u8]) -> bool {
    if credential_ascii(bytes) {
        return true;
    }
    if let Some((payload, be)) = bytes
        .strip_prefix(&[0xFF, 0xFE])
        .map(|b| (b, false))
        .or_else(|| bytes.strip_prefix(&[0xFE, 0xFF]).map(|b| (b, true)))
    {
        let ascii: Vec<_> = payload
            .chunks_exact(2)
            .map(|pair| {
                if pair[usize::from(!be)] == 0 {
                    pair[usize::from(be)]
                } else {
                    0x80
                }
            })
            .collect();
        return credential_ascii(&ascii);
    }
    false
}

impl Journal {
    pub fn for_document(path: impl AsRef<Path>) -> io::Result<Self> {
        Self::in_profile(profile()?, path)
    }

    pub fn in_profile(profile: impl AsRef<Path>, path: impl AsRef<Path>) -> io::Result<Self> {
        let path = path.as_ref();
        let absolute = if path.exists() {
            path.canonicalize()?
        } else {
            let file = path
                .file_name()
                .ok_or_else(|| invalid("document has no file name"))?;
            let parent = path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            parent.canonicalize()?.join(file)
        };
        if credential_path(path) || credential_path(&absolute) {
            return Err(secret_error());
        }
        let bucket = profile.as_ref().join("recovery-v1");
        let key = Sha256::digest(absolute.as_os_str().as_encoded_bytes());
        Ok(Self {
            path: bucket.join(format!("{key:x}.snapshot")),
        })
    }

    pub fn capture(&self, base: &[u8], current: &[u8]) -> io::Result<()> {
        if current == base {
            return self.clear();
        }
        if current.len() > MAX {
            return Err(invalid("recovery snapshot above 64 MiB"));
        }
        if credentials(current) {
            return Err(secret_error());
        }
        let parent = self
            .path
            .parent()
            .ok_or_else(|| invalid("missing recovery directory"))?;
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(parent)?;
        let mut options = OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let sequence = NEXT.fetch_add(1, Ordering::Relaxed);
        let temp = parent.join(format!(".{}-{sequence}.tmp", std::process::id()));
        let mut file = options.open(&temp)?;
        let result = (|| {
            file.write_all(MAGIC)?;
            file.write_all(&Sha256::digest(base))?;
            file.write_all(&Sha256::digest(current))?;
            file.write_all(&(current.len() as u64).to_le_bytes())?;
            file.write_all(current)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&temp, &self.path)?;
            #[cfg(unix)]
            File::open(parent)?.sync_all()?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(temp);
        }
        result
    }

    /// A snapshot against a different version stays intact; it is not replayed.
    pub fn restore(&self, base: &[u8]) -> io::Result<Option<Vec<u8>>> {
        if base.len() > MAX || credentials(base) {
            return Err(secret_error());
        }
        let mut file = match File::open(&self.path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let mut magic = [0; 8];
        let mut base_hash = [0; 32];
        let mut saved_hash = [0; 32];
        let mut size = [0; 8];
        file.read_exact(&mut magic)?;
        file.read_exact(&mut base_hash)?;
        file.read_exact(&mut saved_hash)?;
        file.read_exact(&mut size)?;
        if &magic != MAGIC {
            return Err(invalid("unknown recovery snapshot format"));
        }
        let actual_base: [u8; 32] = Sha256::digest(base).into();
        if actual_base != base_hash {
            return Err(invalid(
                "recovery baseline differs from current file; snapshot retained",
            ));
        }
        let len = u64::from_le_bytes(size);
        if len > MAX as u64 || file.metadata()?.len() != 80 + len {
            return Err(invalid("invalid recovery snapshot length"));
        }
        let mut data = vec![0; len as usize];
        file.read_exact(&mut data)?;
        let actual_data: [u8; 32] = Sha256::digest(&data).into();
        if credentials(&data) {
            return Err(secret_error());
        }
        if actual_data != saved_hash {
            return Err(invalid("recovery snapshot checksum mismatch"));
        }
        Ok(Some(data))
    }

    pub fn clear(&self) -> io::Result<()> {
        match fs::remove_file(&self.path) {
            Ok(()) => {
                #[cfg(unix)]
                if let Some(parent) = self.path.parent() {
                    File::open(parent)?.sync_all()?;
                }
                Ok(())
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "forma-recovery-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&root).unwrap();
            Self(root)
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn saves_latest_snapshot_without_touching_source_and_clears_after_save() {
        let d = Fixture::new();
        let original = d.0.join("a");
        fs::write(&original, b"one\r\n").unwrap();
        let j = Journal::in_profile(&d.0, &original).unwrap();
        assert_eq!(j.restore(b"one\r\n").unwrap(), None);
        j.capture(b"one\r\n", b"two\r\n").unwrap();
        j.capture(b"one\r\n", b"three").unwrap();
        assert_eq!(fs::read(&original).unwrap(), b"one\r\n");
        assert_eq!(j.restore(b"one\r\n").unwrap().unwrap(), b"three");
        assert_eq!(
            j.restore(b"external").unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        j.clear().unwrap();
        assert_eq!(j.restore(b"one\r\n").unwrap(), None);
    }

    #[test]
    fn refuses_corrupt_snapshot() {
        let d = Fixture::new();
        let j = Journal::in_profile(&d.0, d.0.join("a")).unwrap();
        j.capture(b"base", b"ok").unwrap();
        let mut b = fs::read(&j.path).unwrap();
        *b.last_mut().unwrap() ^= 1;
        fs::write(&j.path, b).unwrap();
        assert_eq!(
            j.restore(b"base").unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn refuses_credential_paths_without_creating_snapshots() {
        let d = Fixture::new();
        let err = Journal::in_profile(&d.0, d.0.join(".env.local"))
            .err()
            .unwrap();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        assert!(!d.0.join("recovery-v1").exists());
    }
    #[test]
    fn never_persists_known_synthetic_credential_formats_in_text_or_utf16() {
        let d = Fixture::new();
        let j = Journal::in_profile(&d.0, d.0.join("normal").as_path()).unwrap();
        let fake = ["gh", "p_", &"A".repeat(34)].concat();
        for bytes in [
            fake.clone().into_bytes(),
            std::iter::once(0xfe)
                .chain(std::iter::once(0xff))
                .chain(fake.encode_utf16().flat_map(u16::to_be_bytes))
                .collect(),
            std::iter::once(0xff)
                .chain(std::iter::once(0xfe))
                .chain(fake.encode_utf16().flat_map(u16::to_le_bytes))
                .collect(),
        ] {
            assert_eq!(
                j.capture(b"clean", &bytes).unwrap_err().kind(),
                io::ErrorKind::PermissionDenied
            );
            assert!(!j.path.exists());
        }
    }
}
