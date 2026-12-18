//! File/schema-bound cursor token. Its checksum detects errors, not authority:
//! browsing always requires selecting the real local database and table again.
use super::{Error, Hash, Result};
use cap_fs_ext::{FollowSymlinks, MetadataExt, OpenOptionsFollowExt};
use sha2::{Digest, Sha256};
use std::{
    fs, io,
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

pub(super) fn hex(data: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(data.len() * 2);
    for &b in data {
        out.push(char::from(HEX[usize::from(b >> 4)]));
        out.push(char::from(HEX[usize::from(b & 15)]));
    }
    out
}
fn proof(scope: &str, key: &str) -> String {
    let mut h = Sha256::new_with_prefix(b"Forma SQLite browse page v1\0");
    h.update(scope.as_bytes());
    h.update(key.as_bytes());
    hex(&h.finalize()[..8])
}
pub(super) fn encode(scope: Hash, rowid: i64) -> String {
    let scope = hex(&scope);
    let key = hex(&rowid.to_be_bytes());
    let tag = proof(&scope, &key);
    format!("v1.{scope}.{key}.{tag}")
}
pub(super) fn decode(value: &str, scope: Hash) -> Result<i64> {
    if value.len() != 101 {
        return Err(Error::BadCursor);
    }
    let mut parts = value.split('.');
    if parts.next() != Some("v1") {
        return Err(Error::BadCursor);
    }
    let (Some(stamp), Some(key), Some(tag), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(Error::BadCursor);
    };
    let is_hex = |v: &str, n: usize| {
        v.len() == n
            && v.bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
    };
    if !is_hex(stamp, 64) || !is_hex(key, 16) || !is_hex(tag, 16) || proof(stamp, key) != tag {
        return Err(Error::BadCursor);
    }
    if stamp != hex(&scope) {
        return Err(Error::Changed);
    }
    let bits = u64::from_str_radix(key, 16).map_err(|_| Error::BadCursor)?;
    Ok(i64::from_be_bytes(bits.to_be_bytes()))
}

/// Conservative guard against file replacement and ordinary database/WAL
/// commits while paging. Never reads the WAL payload, lock state or rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Stamp {
    pub file_id: (u64, u64),
    pub combined: Hash,
}
pub(super) fn stamp(path: &Path) -> Result<Stamp> {
    let mut h = Sha256::new_with_prefix(b"Forma SQLite viewer file stamp v1\0");
    h.update(path.as_os_str().as_encoded_bytes());
    let mut origin = None;
    for (n, part) in std::iter::once(path.to_owned())
        .chain(sidecars(path))
        .enumerate()
    {
        h.update([n as u8]);
        match file_mark(&part) {
            Ok((id, m)) => {
                if n == 0 {
                    origin = Some(id);
                }
                h.update([1]);
                h.update(m);
            }
            Err(Error::Io(io::ErrorKind::NotFound)) if n != 0 => {
                h.update([0]);
            }
            Err(e) => return Err(e),
        }
    }
    Ok(Stamp {
        file_id: origin.ok_or(Error::NotRegular)?,
        combined: h.finalize().into(),
    })
}
fn sidecars(path: &Path) -> impl Iterator<Item = PathBuf> + '_ {
    // -shm carries reader locks/volatile coordination, not version evidence.
    ["-wal", "-journal"].into_iter().map(move |suffix| {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        name.into()
    })
}
fn file_mark(path: &Path) -> Result<((u64, u64), Hash)> {
    if !fs::symlink_metadata(path)?.is_file() {
        return Err(Error::NotRegular);
    }
    let mut opts = cap_std::fs::OpenOptions::new();
    opts.read(true).follow(FollowSymlinks::No);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        opts.custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32);
    }
    let file = cap_std::fs::File::open_ambient_with(path, &opts, cap_std::ambient_authority())?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(Error::NotRegular);
    }
    let mut h = Sha256::new();
    for n in [meta.len(), meta.dev(), meta.ino()] {
        h.update(n.to_le_bytes());
    }
    let modified = meta.modified()?.into_std();
    match modified.duration_since(UNIX_EPOCH) {
        Ok(d) => {
            h.update([1]);
            h.update(d.as_nanos().to_le_bytes());
        }
        Err(e) => {
            h.update([0]);
            h.update(e.duration().as_nanos().to_le_bytes());
        }
    }
    #[cfg(unix)]
    {
        use cap_std::fs::MetadataExt as UnixMetadata;
        h.update(UnixMetadata::ctime(&meta).to_le_bytes());
        h.update(UnixMetadata::ctime_nsec(&meta).to_le_bytes());
    }
    Ok(((meta.dev(), meta.ino()), h.finalize().into()))
}
