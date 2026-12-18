//! Large/binary documents. Byte coordinates are physical bytes, not the
//! normalized text offsets of Document. Opening performs stat + open only.
//! The base stays on disk. A bounded list of source/inserted spans records
//! edits; small immutable snapshots support undo/redo. No mmap of a mutable
//! external file, no eager line count, no 32-bit file positions.
//!
//! UTF-8 windows are strict. Byte search is exact (binary, not a regex), uses
//! bounded KMP state, and spans both read buffers and edit boundaries. Known
//! filesystem holes represent real zero bytes: searches cannot skip a seam.
mod bounded_export;
mod index;
mod staged;
use crate::{file_io, Encoding, Error};
pub use bounded_export::{
    BoundedExportDurability, BoundedExportPath, BoundedExportReceipt, MAX_BOUNDED_EXPORT_BYTES,
};
pub use index::SparseLineIndex;
pub use staged::StagedByteEdit;
use std::collections::VecDeque;
#[cfg(not(windows))]
use std::fs::Metadata;
use std::fs::{self, File};
use std::io::{self, Seek, SeekFrom, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::SystemTime;

pub const MAX_WINDOW_BYTES: usize = 8 * 1024 * 1024;
const CHUNK: usize = 64 * 1024;
const MAX_PATTERN: usize = 1024 * 1024;
const MAX_PIECES: usize = 4096;
const MAX_HISTORY: usize = 64;
// Cumulative allocations for this overlay, not just live inserted bytes.
// Thus undo stacks and sliced Arc buffers cannot bypass the RAM cap.
const MAX_ADDED: usize = 32 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct TextWindow {
    pub start: u64,
    pub end: u64,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Stamp {
    len: u64,
    modified: SystemTime,
    #[cfg(any(unix, windows))]
    dev: u64,
    #[cfg(any(unix, windows))]
    ino: u64,
    #[cfg(unix)]
    ctime: (i64, i64),
}
impl Stamp {
    fn same_data_identity(&self, other: &Self) -> bool {
        // Rename/link operations can alter ctime but must not change the
        // inode, size or last data write time used to bind this revision.
        let same = self.len == other.len && self.modified == other.modified;
        #[cfg(any(unix, windows))]
        let same = same && self.dev == other.dev && self.ino == other.ino;
        same
    }
    #[cfg(not(windows))]
    fn new(m: &Metadata) -> Result<Self, Error> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Ok(Self {
            len: m.len(),
            modified: m.modified()?,
            #[cfg(unix)]
            dev: m.dev(),
            #[cfg(unix)]
            ino: m.ino(),
            #[cfg(unix)]
            ctime: (m.ctime(), m.ctime_nsec()),
        })
    }

    fn from_handle(file: &File) -> Result<Self, Error> {
        #[cfg(windows)]
        {
            let info = winx::winapi_util::file::information(file)?;
            let ino = info.file_index();
            if ino == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "filesystem does not expose a usable file identifier",
                )
                .into());
            }
            Ok(Self {
                len: info.file_size(),
                modified: file.metadata()?.modified()?,
                dev: info.volume_serial_number(),
                ino,
            })
        }
        #[cfg(not(windows))]
        {
            Self::new(&file.metadata()?)
        }
    }

    fn from_path(path: &Path) -> Result<Self, Error> {
        let named = fs::symlink_metadata(path).map_err(|e| {
            if e.kind() == io::ErrorKind::NotFound {
                Error::ExternallyChanged(path.to_owned())
            } else {
                e.into()
            }
        })?;
        if !named.is_file() {
            return Err(Error::ExternallyChanged(path.to_owned()));
        }
        #[cfg(windows)]
        {
            Self::from_handle(&file_io::read_handle(path)?)
        }
        #[cfg(not(windows))]
        {
            Self::new(&named)
        }
    }
}

#[derive(Clone, Debug)]
enum Backing {
    Original,
    Added(Arc<[u8]>),
}
#[derive(Clone, Debug)]
struct Piece {
    backing: Backing,
    start: u64,
    len: u64,
}
impl Piece {
    fn sub(&self, local: Range<u64>) -> Self {
        Self {
            backing: self.backing.clone(),
            start: self.start + local.start,
            len: local.end - local.start,
        }
    }
    fn adjacent(&self, other: &Self) -> bool {
        self.start + self.len == other.start
            && match (&self.backing, &other.backing) {
                (Backing::Original, Backing::Original) => true,
                (Backing::Added(a), Backing::Added(b)) => Arc::ptr_eq(a, b),
                _ => false,
            }
    }
}

#[derive(Debug)]
struct Snapshot {
    pieces: Vec<Piece>,
    ends: Vec<u64>,
}
impl Snapshot {
    fn new(pieces: Vec<Piece>) -> Result<Self, Error> {
        let mut merged: Vec<Piece> = Vec::new();
        for p in pieces.into_iter().filter(|p| p.len != 0) {
            if let Some(prev) = merged.last_mut() {
                if prev.adjacent(&p) {
                    prev.len += p.len;
                    continue;
                }
            }
            merged.push(p);
        }
        if merged.len() > MAX_PIECES {
            return Err(Error::Limit(
                "достигнут лимит фрагментов; сохраните и откройте файл заново",
            ));
        }
        let mut ends = Vec::with_capacity(merged.len());
        let mut n = 0u64;
        for piece in &merged {
            n = n
                .checked_add(piece.len)
                .filter(|n| *n <= i64::MAX as u64)
                .ok_or(Error::Limit("файл превышает диапазон файловой системы"))?;
            ends.push(n);
        }
        Ok(Self {
            pieces: merged,
            ends,
        })
    }
    fn len(&self) -> u64 {
        self.ends.last().copied().unwrap_or(0)
    }

    fn visit(
        &self,
        range: Range<u64>,
        mut visitor: impl FnMut(&Piece, Range<u64>) -> Result<bool, Error>,
    ) -> Result<(), Error> {
        if range.start > range.end || range.end > self.len() {
            return Err(Error::InvalidByteRange {
                start: range.start,
                end: range.end,
            });
        }
        if range.is_empty() {
            return Ok(());
        }
        let from = self.ends.partition_point(|end| *end <= range.start);
        let mut at = if from == 0 { 0 } else { self.ends[from - 1] };
        for (piece, end) in self.pieces[from..].iter().zip(&self.ends[from..]) {
            if at >= range.end {
                break;
            }
            let a = range.start.saturating_sub(at);
            let b = range.end.min(*end) - at;
            if !visitor(piece, a..b)? {
                break;
            }
            at = *end;
        }
        Ok(())
    }
}

#[derive(Debug)]
pub struct PagedDocument {
    path: PathBuf,
    base: File,
    base_stamp: Stamp,
    disk_stamp: Stamp,
    current: Arc<Snapshot>,
    saved: Arc<Snapshot>,
    past: VecDeque<Arc<Snapshot>>,
    future: Vec<Arc<Snapshot>>,
    allocated: usize,
}

fn check_cancel(cancel: &AtomicBool) -> Result<(), Error> {
    if cancel.load(Ordering::Relaxed) {
        Err(Error::Cancelled)
    } else {
        Ok(())
    }
}

enum Block<'a> {
    Bytes(&'a [u8]),
    Zeros(u64),
}

impl PagedDocument {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, Error> {
        let path = path.as_ref().canonicalize()?;
        let base = file_io::read_handle(&path)?;
        let meta = base.metadata()?;
        if !meta.is_file() {
            return Err(Error::NotRegular(path));
        }
        let stamp = Stamp::from_handle(&base)?;
        let current = Arc::new(Snapshot::new(vec![Piece {
            backing: Backing::Original,
            start: 0,
            len: meta.len(),
        }])?);
        Ok(Self {
            path,
            base,
            base_stamp: stamp.clone(),
            disk_stamp: stamp,
            saved: current.clone(),
            current,
            past: VecDeque::new(),
            future: vec![],
            allocated: 0,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
    pub fn len_bytes(&self) -> u64 {
        self.current.len()
    }
    pub fn is_dirty(&self) -> bool {
        !Arc::ptr_eq(&self.current, &self.saved)
    }

    fn verify(&self) -> Result<(), Error> {
        if Stamp::from_handle(&self.base)? != self.base_stamp
            || Stamp::from_path(&self.path)? != self.disk_stamp
        {
            return Err(Error::ExternallyChanged(self.path.clone()));
        }
        Ok(())
    }

    fn original_into(&self, mut pos: u64, mut out: &mut [u8]) -> Result<(), Error> {
        while !out.is_empty() {
            #[cfg(unix)]
            let read = std::os::unix::fs::FileExt::read_at(&self.base, out, pos);
            #[cfg(windows)]
            let read = std::os::windows::fs::FileExt::seek_read(&self.base, out, pos);
            #[cfg(not(any(unix, windows)))]
            let read = {
                use std::io::Read;
                let mut file = File::open(&self.path)?;
                file.seek(SeekFrom::Start(pos))?;
                file.read(out)
            };
            match read {
                Ok(0) => return Err(Error::ExternallyChanged(self.path.clone())),
                Ok(n) => {
                    pos += n as u64;
                    out = &mut out[n..];
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    fn read_bounded(&self, offset: u64, len: usize) -> Result<Vec<u8>, Error> {
        if offset > self.len_bytes() {
            return Err(Error::InvalidByteRange {
                start: offset,
                end: offset,
            });
        }
        let len = (self.len_bytes() - offset).min(len as u64) as usize;
        self.verify()?;
        let mut data = vec![0; len];
        let mut at = 0;
        self.current.visit(offset..offset + len as u64, |p, r| {
            let n = (r.end - r.start) as usize;
            let source = p.start + r.start;
            match &p.backing {
                Backing::Original => self.original_into(source, &mut data[at..at + n])?,
                Backing::Added(bytes) => {
                    data[at..at + n].copy_from_slice(&bytes[source as usize..source as usize + n])
                }
            }
            at += n;
            Ok(true)
        })?;
        self.verify()?;
        Ok(data)
    }

    /// Reads at most the requested window, clamped to EOF. A position beyond
    /// EOF or a request above the fixed RAM limit is reported, not truncated.
    pub fn read_window(&self, offset: u64, length: usize) -> Result<Vec<u8>, Error> {
        if length > MAX_WINDOW_BYTES {
            return Err(Error::Limit("окно чтения больше 8 МиБ"));
        }
        self.read_bounded(offset, length)
    }

    /// Expand the requested byte range by at most 3 bytes at either end so
    /// it contains complete UTF-8 scalars. Invalid sequences remain errors.
    pub fn utf8_window(&self, offset: u64, length: usize) -> Result<TextWindow, Error> {
        if length > MAX_WINDOW_BYTES {
            return Err(Error::Limit("окно чтения больше 8 МиБ"));
        }
        if offset > self.len_bytes() {
            return Err(Error::InvalidByteRange {
                start: offset,
                end: offset,
            });
        }
        if length == 0 || offset == self.len_bytes() {
            self.verify()?;
            return Ok(TextWindow {
                start: offset,
                end: offset,
                text: String::new(),
            });
        }
        let start = offset.saturating_sub(3);
        let prefix = (offset - start) as usize;
        let buf = self.read_bounded(start, prefix + length + 3)?;
        let mut a = prefix;
        let mut b = (prefix + length).min(buf.len());
        while a > 0 && buf[a] & 0xc0 == 0x80 {
            a -= 1;
        }
        while b < buf.len() && buf[b] & 0xc0 == 0x80 {
            b += 1;
        }
        let text = std::str::from_utf8(&buf[a..b])
            .map_err(|e| Error::InvalidEncoding {
                encoding: Encoding::Utf8,
                offset: start + a as u64 + e.valid_up_to() as u64,
            })?
            .to_owned();
        Ok(TextWindow {
            start: start + a as u64,
            end: start + b as u64,
            text,
        })
    }

    pub fn replace(&mut self, range: Range<u64>, bytes: &[u8]) -> Result<(), Error> {
        if range.start > range.end || range.end > self.len_bytes() {
            return Err(Error::InvalidByteRange {
                start: range.start,
                end: range.end,
            });
        }
        if range.is_empty() && bytes.is_empty() {
            return Ok(());
        }
        if bytes.len() > MAX_ADDED - self.allocated {
            return Err(Error::Limit(
                "достигнут лимит журнала вставок (32 МиБ); сохраните и откройте файл заново",
            ));
        }
        self.verify()?;
        let mut pieces = Vec::new();
        self.current.visit(0..range.start, |p, r| {
            pieces.push(p.sub(r));
            Ok(true)
        })?;
        if !bytes.is_empty() {
            pieces.push(Piece {
                backing: Backing::Added(bytes.into()),
                start: 0,
                len: bytes.len() as u64,
            });
        }
        self.current.visit(range.end..self.len_bytes(), |p, r| {
            pieces.push(p.sub(r));
            Ok(true)
        })?;
        let next = Arc::new(Snapshot::new(pieces)?);
        if self.past.len() == MAX_HISTORY {
            self.past.pop_front();
        }
        self.past
            .push_back(std::mem::replace(&mut self.current, next));
        self.allocated += bytes.len();
        self.future.clear();
        Ok(())
    }
    pub fn undo(&mut self) -> bool {
        if let Some(prev) = self.past.pop_back() {
            self.future.push(std::mem::replace(&mut self.current, prev));
            true
        } else {
            false
        }
    }
    pub fn redo(&mut self) -> bool {
        if let Some(next) = self.future.pop() {
            self.past
                .push_back(std::mem::replace(&mut self.current, next));
            true
        } else {
            false
        }
    }

    // (is_known_hole, exclusive_end). Query by absolute source offsets. Some
    // filesystems legally report all bytes as data; ordinary bounded reads
    // remain correct there. No allocation proportional to sparse file size.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn extent(&self, pos: u64, end: u64) -> Result<(bool, u64), Error> {
        use rustix::fs::{seek, SeekFrom as From};
        use rustix::io::Errno;
        let data = match seek(&self.base, From::Data(pos)) {
            Ok(d) => d.min(end),
            Err(Errno::NXIO) => return Ok((true, end)),
            Err(Errno::INVAL | Errno::NOTSUP | Errno::NOSYS) => return Ok((false, end)),
            Err(e) => return Err(io::Error::from(e).into()),
        };
        if data > pos {
            return Ok((true, data));
        }
        match seek(&self.base, From::Hole(pos)) {
            Ok(h) if h > pos => Ok((false, h.min(end))),
            Ok(_) | Err(Errno::INVAL | Errno::NOTSUP | Errno::NOSYS | Errno::NXIO) => {
                Ok((false, end))
            }
            Err(e) => Err(io::Error::from(e).into()),
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    fn extent(&self, _pos: u64, end: u64) -> Result<(bool, u64), Error> {
        Ok((false, end))
    }

    fn visit_blocks(
        &self,
        range: Range<u64>,
        cancel: &AtomicBool,
        mut visit: impl FnMut(Block<'_>) -> Result<bool, Error>,
    ) -> Result<(), Error> {
        check_cancel(cancel)?;
        self.verify()?;
        let mut buf = vec![0u8; CHUNK];
        self.current.visit(range, |piece, local| {
            check_cancel(cancel)?;
            let mut cursor = piece.start + local.start;
            let end = piece.start + local.end;
            while cursor < end {
                check_cancel(cancel)?;
                match &piece.backing {
                    Backing::Added(a) => {
                        let n = (end - cursor).min(CHUNK as u64) as usize;
                        if !visit(Block::Bytes(&a[cursor as usize..cursor as usize + n]))? {
                            return Ok(false);
                        }
                        cursor += n as u64;
                    }
                    Backing::Original => {
                        let (hole, until) = self.extent(cursor, end)?;
                        if hole {
                            if !visit(Block::Zeros(until - cursor))? {
                                return Ok(false);
                            }
                            cursor = until;
                        } else {
                            while cursor < until {
                                check_cancel(cancel)?;
                                let n = (until - cursor).min(CHUNK as u64) as usize;
                                self.original_into(cursor, &mut buf[..n])?;
                                if !visit(Block::Bytes(&buf[..n]))? {
                                    return Ok(false);
                                }
                                cursor += n as u64;
                            }
                        }
                    }
                }
            }
            Ok(true)
        })?;
        self.verify()?;
        check_cancel(cancel)
    }

    /// First exact match at or after start. Empty patterns are rejected.
    pub fn find(
        &self,
        needle: &[u8],
        start: u64,
        cancel: &AtomicBool,
    ) -> Result<Option<u64>, Error> {
        self.find_with_progress(needle, start, cancel, |_, _| {})
    }

    /// Progress expresses logical bytes examined relative to start. A hole
    /// advances it by its full length without pretending those bytes were read.
    pub fn find_with_progress(
        &self,
        needle: &[u8],
        start: u64,
        cancel: &AtomicBool,
        mut progress: impl FnMut(u64, u64),
    ) -> Result<Option<u64>, Error> {
        check_cancel(cancel)?;

        if needle.is_empty() || needle.len() > MAX_PATTERN {
            return Err(Error::Limit(
                "образец поиска должен занимать от 1 байта до 1 МиБ",
            ));
        }
        let mut prefix = vec![0usize; needle.len()];
        let mut k = 0;
        for i in 1..needle.len() {
            while k > 0 && needle[k] != needle[i] {
                k = prefix[k - 1];
            }
            if needle[k] == needle[i] {
                k += 1;
            }
            prefix[i] = k;
        }
        let mut pos = start;
        let mut k = 0;
        let mut found = None;
        self.visit_blocks(start..self.len_bytes(), cancel, |event| {
            let mut feed = |b: u8| {
                while k > 0 && needle[k] != b {
                    k = prefix[k - 1];
                }
                if needle[k] == b {
                    k += 1;
                }
                pos += 1;
                if k == needle.len() {
                    found = Some(pos - needle.len() as u64);
                    false
                } else {
                    true
                }
            };
            match event {
                Block::Bytes(buf) => {
                    for &b in buf {
                        if !feed(b) {
                            return Ok(false);
                        }
                    }
                }
                Block::Zeros(n) => {
                    // After m consecutive zeros, all suffixes of length <= m
                    // are zeros: KMP has reached its fixed state or a match.
                    let first = n.min(needle.len() as u64);
                    for _ in 0..first {
                        if !feed(0) {
                            return Ok(false);
                        }
                    }
                    pos += n - first;
                }
            }
            progress(pos - start, self.len_bytes() - start);
            Ok(true)
        })?;
        if found.is_some() {
            progress(pos - start, self.len_bytes() - start);
        }
        Ok(found)
    }

    fn write_to(
        &self,
        dst: &Path,
        replace: bool,
        cancel: &AtomicBool,
        mut progress: impl FnMut(u64, u64),
    ) -> Result<file_io::Published, Error> {
        check_cancel(cancel)?;
        file_io::atomic_file(
            dst,
            replace,
            self.len_bytes(),
            |out| self.stream_to(out, cancel, &mut progress),
            || {
                check_cancel(cancel)?;
                self.verify()
            },
        )
    }

    fn stream_to(
        &self,
        out: &mut File,
        cancel: &AtomicBool,
        progress: &mut impl FnMut(u64, u64),
    ) -> Result<(), Error> {
        let mut at = 0u64;
        self.visit_blocks(0..self.len_bytes(), cancel, |event| {
            match event {
                Block::Zeros(n) => {
                    at += n;
                    out.seek(SeekFrom::Start(at))?;
                }
                Block::Bytes(b) => {
                    at += b.len() as u64;
                    // Portable sparse fallback when no kernel extent
                    // query is available or the source stores zeros.
                    if b.len() >= 4096 && b.iter().all(|v| *v == 0) {
                        out.seek(SeekFrom::Start(at))?;
                    } else {
                        out.write_all(b)?;
                    }
                }
            }
            progress(at, self.len_bytes());
            Ok(true)
        })?;
        out.set_len(self.len_bytes())?;
        Ok(())
    }

    /// Stream to a brand-new name. Never overwrites or rebinds the source;
    /// open the exported path as a fresh document for an independent baseline.
    pub fn export_new(&self, dst: impl AsRef<Path>, cancel: &AtomicBool) -> Result<(), Error> {
        self.export_new_with_progress(dst, cancel, |_, _| {})
    }

    pub fn export_new_with_progress(
        &self,
        dst: impl AsRef<Path>,
        cancel: &AtomicBool,
        progress: impl FnMut(u64, u64),
    ) -> Result<(), Error> {
        let dst = file_io::new_path(dst.as_ref())?;
        let published = self.write_to(&dst, false, cancel, progress)?;
        published
            .sync_error
            .map_or(Ok(()), |e| Err(Error::CommittedButNotSynced(e)))
    }

    /// Stream/sync a sibling temporary, re-check source identity and replace
    /// the named file. Keep the old base file handle for undo. Disk space for
    /// old allocated extents may therefore remain in use until close.
    pub fn save(&mut self, cancel: &AtomicBool) -> Result<(), Error> {
        self.save_with_progress(cancel, |_, _| {})
    }

    pub fn save_with_progress(
        &mut self,
        cancel: &AtomicBool,
        progress: impl FnMut(u64, u64),
    ) -> Result<(), Error> {
        check_cancel(cancel)?;
        if !self.is_dirty() {
            return self.verify();
        }
        let published = self.write_to(&self.path, true, cancel, progress)?;
        self.saved = self.current.clone();
        let after_commit = |e| Error::CommittedButNotSynced(io::Error::other(e));
        let base = Stamp::from_handle(&self.base).map_err(after_commit)?;
        let disk = Stamp::from_path(&self.path).map_err(after_commit)?;
        #[cfg(not(windows))]
        let written = Stamp::new(&published.temp_meta).map_err(after_commit)?;
        // Windows only finalizes write timestamps after writer close, and
        // directory-entry creation time can be tunneled. Compare the reopened
        // path to the live, write-denying post-close publication handle instead.
        #[cfg(windows)]
        let written = Stamp::from_handle(&published.witness).map_err(after_commit)?;
        let base_unchanged = if self.base_stamp.same_data_identity(&self.disk_stamp) {
            // The first save unlinked this old inode: its ctime may change.
            self.base_stamp.same_data_identity(&base)
        } else {
            self.base_stamp == base
        };
        if !base_unchanged || !written.same_data_identity(&disk) {
            return Err(Error::CommittedButChanged(self.path.clone()));
        }
        self.base_stamp = base;
        self.disk_stamp = disk;
        published
            .sync_error
            .map_or(Ok(()), |e| Err(Error::CommittedButNotSynced(e)))
    }
}
