//! Forma's normal-size editor document.
//!
//! The public edit coordinate is a **u64 UTF-8 byte offset in logical LF
//! text**; only Unicode scalar boundaries are accepted. Line/column helpers
//! are zero-based, with columns measured in Unicode scalars, not pixels or
//! graphemes. Existing newline styles, BOM, encoding and final-newline state
//! survive a byte-for-byte round trip. No lossy decoding or fallback write.
#![forbid(unsafe_code)]
mod encoding;
mod file_io;
mod paged;
pub use paged::{
    BoundedExportDurability, BoundedExportPath, BoundedExportReceipt, PagedDocument,
    SparseLineIndex, StagedByteEdit, TextWindow, MAX_BOUNDED_EXPORT_BYTES, MAX_WINDOW_BYTES,
};
mod batch;
mod rectangle;
pub use rectangle::{
    CellPoint, RectangleBounds, RectanglePadding, RectangleRow, RectangleSelection, RectangleText,
    MAX_RECT_COLUMN, MAX_RECT_LINE_BYTES, MAX_RECT_SCAN_BYTES, MAX_RECT_TAB_WIDTH,
};
mod regex;
mod rope;
mod search;
pub use batch::{
    BatchConflict, BatchResult, EditBatchPlan, TextEdit, MAX_BATCH_BYTES, MAX_BATCH_EDITS,
    MAX_BATCH_TEXT_BYTES,
};

pub use encoding::Encoding;
pub use regex::{
    RegexError, RegexMatches, RegexOptions, RegexPattern, RegexSyntaxIssue, MAX_REGEX_MATCHES,
    MAX_REGEX_PATTERN_BYTES, MAX_REGEX_SNAPSHOT_BYTES,
};
use rope::Rope;
pub use search::{
    MatchSummary, ReplaceAll, ReplaceAllPlan, SearchDirection, MAX_LITERAL_BYTES,
    MAX_LITERAL_MATCHES, MAX_REPLACE_BYTES,
};
use std::{
    collections::VecDeque,
    fmt, fs, io,
    ops::Range,
    path::{Path, PathBuf},
    sync::Arc,
};

pub const MAX_DOCUMENT_BYTES: u64 = 32 * 1024 * 1024;
const HISTORY_LIMIT: usize = 256;
const HISTORY_WEIGHT_LIMIT: u64 = 64 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum LineEnding {
    #[default]
    Lf = 0,
    Crlf = 1,
    Cr = 2,
}
impl LineEnding {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Lf => "\n",
            Self::Crlf => "\r\n",
            Self::Cr => "\r",
        }
    }
}
impl fmt::Display for LineEnding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Lf => "LF",
            Self::Crlf => "CRLF",
            Self::Cr => "CR",
        })
    }
}

#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    Io(io::Error),
    Cancelled,
    StaleIndex,
    StaleEdit,
    ConflictingBatchEdits {
        first: usize,
        second: usize,
        reason: BatchConflict,
    },
    NonNormalizedNeedle,
    InvalidRectangle(&'static str),
    Limit(&'static str),
    InvalidByteRange {
        start: u64,
        end: u64,
    },
    InvalidRange {
        start: u64,
        end: u64,
    },
    InvalidEncoding {
        encoding: Encoding,
        offset: u64,
    },
    EncodingMismatch,
    EncodingRequired,
    Unrepresentable {
        encoding: Encoding,
        ch: char,
    },
    UnsupportedBom(Encoding),
    TooLarge {
        bytes: u64,
        limit: u64,
    },
    NoPath,
    ExternallyChanged(PathBuf),
    WouldOverwrite(PathBuf),
    NotRegular(PathBuf),
    ReadOnly(PathBuf),
    SpecialFile(PathBuf),
    ProtectedMetadata(PathBuf),
    CommittedButNotSynced(io::Error),
    CommittedButChanged(PathBuf),
}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => e.fmt(f),
            Self::ConflictingBatchEdits { first, second, reason } => {
                let why = match reason {
                    BatchConflict::DifferentText => "для одинакового диапазона задан разный текст",
                    BatchConflict::Overlap => "диапазоны пересекаются",
                    BatchConflict::Boundary => "курсор находится на границе заменяемого диапазона",
                };
                write!(f, "правки {} и {} несовместимы: {why}", first + 1, second + 1)
            }
            Self::StaleEdit => f.write_str("замена относится к предыдущей редакции; повторите поиск"),
            Self::InvalidRectangle(reason) => f.write_str(reason),
            Self::NonNormalizedNeedle => f.write_str("образец ищется в нормализованном тексте; используйте LF вместо CR"),
            Self::StaleIndex => f.write_str("индекс строк относится к предыдущей редакции; перестройте индекс"),
            Self::Cancelled => f.write_str("операция отменена"),
            Self::Limit(reason) => f.write_str(reason),
            Self::InvalidByteRange { start, end } => write!(f, "недопустимый диапазон байтов: {start}..{end}"),
            Self::InvalidRange {start,end} => write!(f,"недопустимые границы UTF-8: {start}..{end}"),
            Self::InvalidEncoding {encoding,offset} => write!(f,"некорректная последовательность {encoding} (байт {offset}); данные не заменены"),
            Self::EncodingMismatch => f.write_str("указанная кодировка не соответствует BOM"),
            Self::EncodingRequired => f.write_str("неопределённая кодировка или двоичный файл; укажите кодировку явно"),
            Self::Unrepresentable {encoding,ch} => write!(f,"символ U+{:04X} нельзя записать в {encoding}; выберите UTF-8",*ch as u32),
            Self::UnsupportedBom(e) => write!(f,"для {e} не определён BOM"),
            Self::TooLarge {bytes,limit} => write!(f,"{bytes} байт превышают лимит обычного редактора ({limit}); используйте постраничный режим"),
            Self::NoPath => f.write_str("у документа нет пути; выберите «Сохранить как»"),
            Self::ExternallyChanged(p) => write!(f,"файл изменён или удалён другой программой, сохранение отменено: {}",p.display()),
            Self::WouldOverwrite(p) => write!(f,"файл уже существует; для сохранения копии выберите новое имя: {}",p.display()),
            Self::NotRegular(p) => write!(f,"это не обычный файл: {}",p.display()),
            Self::ReadOnly(p) => write!(f,"файл только для чтения: {}",p.display()),
            Self::ProtectedMetadata(p) => write!(f,"нельзя гарантировать сохранность владельца, прав или атрибутов файла; сохраните копию: {}",p.display()),
            Self::SpecialFile(p) => write!(f,"у файла особые права или несколько жёстких ссылок; сохраните копию: {}",p.display()),
            Self::CommittedButChanged(p) => write!(f,"файл был сохранён, но источник или целевой путь снова изменился; откройте его заново: {}",p.display()),
            Self::CommittedButNotSynced(e) => write!(f,"файл заменён, но подтвердить сброс каталога на диск не удалось: {e}"),
        }
    }
}
impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) | Self::CommittedButNotSynced(e) => Some(e),
            _ => None,
        }
    }
}
impl From<io::Error> for Error {
    fn from(value: io::Error) -> Self {
        Self::Io(value)
    }
}

fn check_size(bytes: u64) -> Result<(), Error> {
    if bytes > MAX_DOCUMENT_BYTES {
        Err(Error::TooLarge {
            bytes,
            limit: MAX_DOCUMENT_BYTES,
        })
    } else {
        Ok(())
    }
}

#[derive(Debug, Clone)]
struct Revision {
    rope: Rope,
    encoding: Encoding,
    bom: bool,
    eol: LineEnding,
}
impl Revision {
    fn decode(bytes: &[u8], encoding: Option<Encoding>) -> Result<Self, Error> {
        check_size(bytes.len() as u64)?;
        let (text, encoding, bom) = encoding::decode(bytes, encoding)?;
        let (rope, eol) = Rope::parse(&text, None);
        Ok(Self {
            rope,
            encoding,
            bom,
            eol,
        })
    }
    fn encoded_len(&self) -> u64 {
        self.rope.external_len(self.encoding, self.bom)
    }
    fn write(&self, w: &mut impl io::Write) -> Result<(), Error> {
        self.rope.write(self.encoding, self.bom, w)
    }
}

/// Immutable logical line lengths for a single revision. Creating this
/// handle retains just the shared rope root, not the document's path, saved
/// baseline or undo/redo history. Only numeric UTF-8 byte lengths are exposed.
#[derive(Clone)]
pub struct LineLengths {
    rope: Rope,
}

impl LineLengths {
    /// Total normalized UTF-8 bytes, including normalized LF separators.
    pub fn len_bytes(&self) -> u64 {
        self.rope.len()
    }

    pub fn line_count(&self) -> u64 {
        self.rope.rows()
    }

    /// Length of one zero-based row, excluding its line terminator. This
    /// uses rope offsets rather than allocating or copying text.
    pub fn row_bytes(&self, row: u64) -> Option<u64> {
        self.rope
            .row_range(row)
            .map(|range| range.end - range.start)
    }
}

/// Cheap immutable revisions are shared with clones and the undo/redo history.
/// Persistence preserves the exact saved revision, even after history eviction.
#[derive(Clone, Debug)]
pub struct Document {
    lineage: Arc<()>,
    current: Arc<Revision>,
    saved: Arc<Revision>,
    past: VecDeque<(Arc<Revision>, u64)>,
    future: Vec<(Arc<Revision>, u64)>,
    past_weight: u64,
    path: Option<PathBuf>,
}

impl Default for Document {
    fn default() -> Self {
        Self::untitled()
    }
}

impl Document {
    fn initial(rev: Revision, path: Option<PathBuf>) -> Self {
        let current = Arc::new(rev);
        Self {
            lineage: Arc::new(()),
            saved: current.clone(),
            current,
            past: VecDeque::new(),
            past_weight: 0,
            future: Vec::new(),
            path,
        }
    }

    pub fn untitled() -> Self {
        Self::initial(
            Revision {
                rope: Rope::default(),
                encoding: Encoding::Utf8,
                bom: false,
                eol: LineEnding::Lf,
            },
            None,
        )
    }

    /// Auto-detection accepts UTF-8 or a UTF-8/16 BOM. Never guess a legacy
    /// code page or BOM-less UTF-16. Select it with `from_bytes_with_encoding`.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, Error> {
        Ok(Self::initial(Revision::decode(bytes, None)?, None))
    }
    pub fn from_bytes_with_encoding(bytes: &[u8], encoding: Encoding) -> Result<Self, Error> {
        Ok(Self::initial(
            Revision::decode(bytes, Some(encoding))?,
            None,
        ))
    }
    pub fn open(path: impl AsRef<Path>) -> Result<Self, Error> {
        Self::open_inner(path.as_ref(), None)
    }
    pub fn open_with_encoding(path: impl AsRef<Path>, encoding: Encoding) -> Result<Self, Error> {
        Self::open_inner(path.as_ref(), Some(encoding))
    }
    fn open_inner(path: &Path, encoding: Option<Encoding>) -> Result<Self, Error> {
        let (path, bytes) = file_io::read_normal(path)?;
        Ok(Self::initial(
            Revision::decode(&bytes, encoding)?,
            Some(path),
        ))
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }
    pub fn encoding(&self) -> Encoding {
        self.current.encoding
    }
    pub fn has_bom(&self) -> bool {
        self.current.bom
    }
    pub fn preferred_eol(&self) -> LineEnding {
        self.current.eol
    }
    pub fn is_dirty(&self) -> bool {
        !Arc::ptr_eq(&self.current, &self.saved)
    }
    pub fn len_bytes(&self) -> u64 {
        self.current.rope.len()
    }
    pub fn line_count(&self) -> u64 {
        self.current.rope.rows()
    }
    /// Pin just the current rope for a background line layout calculation.
    pub fn line_lengths(&self) -> LineLengths {
        LineLengths {
            rope: self.current.rope.clone(),
        }
    }

    /// Materialize logical text; for UI rendering prefer `line_slice`.
    pub fn text(&self) -> String {
        self.current.rope.range_text(0..self.len_bytes())
    }
    pub fn line(&self, row: u64) -> Option<String> {
        Some(
            self.current
                .rope
                .range_text(self.current.rope.row_range(row)?),
        )
    }
    /// Get at most max_cols Unicode scalars without copying the rest of the line.
    pub fn line_slice(&self, row: u64, skip_cols: u64, max_cols: usize) -> Option<String> {
        let start = self.offset_at(row, skip_cols)?;
        let end = self.offset_at(row, skip_cols.saturating_add(max_cols as u64))?;
        Some(self.current.rope.range_text(start..end))
    }
    pub fn line_start(&self, row: u64) -> Option<u64> {
        self.current.rope.line_start(row)
    }
    /// Out-of-range row is None; an oversized column clamps to end of line.
    pub fn offset_at(&self, row: u64, column: u64) -> Option<u64> {
        self.current.rope.offset_at(row, column)
    }
    pub fn position(&self, offset: u64) -> Option<(u64, u64)> {
        self.current.rope.position(offset)
    }
    pub fn previous_offset(&self, offset: u64) -> Option<u64> {
        self.current.rope.previous(offset)
    }
    pub fn next_offset(&self, offset: u64) -> Option<u64> {
        self.current.rope.next(offset)
    }
    pub fn slice(&self, range: Range<u64>) -> Result<String, Error> {
        self.validate(&range)?;
        Ok(self.current.rope.range_text(range))
    }

    fn validate(&self, range: &Range<u64>) -> Result<(), Error> {
        if range.start > range.end
            || range.end > self.len_bytes()
            || !self.current.rope.boundary(range.start)
            || !self.current.rope.boundary(range.end)
        {
            Err(Error::InvalidRange {
                start: range.start,
                end: range.end,
            })
        } else {
            Ok(())
        }
    }

    fn commit(&mut self, rev: Revision, weight: u64) {
        // Conservative bytes-changed budget in addition to the snapshot cap:
        // whole-buffer replacements must not retain 256 independent 32 MiB
        // trees. Small edits share every unaffected subtree. One large edit
        // can always be undone, even if its own weight exceeds the budget.
        while !self.past.is_empty()
            && (self.past.len() >= HISTORY_LIMIT
                || self.past_weight.saturating_add(weight) > HISTORY_WEIGHT_LIMIT)
        {
            let (_, removed) = self.past.pop_front().unwrap();
            self.past_weight -= removed;
        }
        self.past_weight += weight;
        self.past
            .push_back((std::mem::replace(&mut self.current, Arc::new(rev)), weight));
        self.future.clear();
    }

    /// Replaces a half-open range in logical UTF-8. Input LF follows the
    /// preferred EOL of the source; explicitly pasted CR/CRLF is preserved.
    /// Any invalid range or unrepresentable character leaves history untouched.
    pub fn replace(&mut self, range: Range<u64>, text: &str) -> Result<(), Error> {
        self.validate(&range)?;
        if range.is_empty() && text.is_empty() {
            return Ok(());
        }
        if text.len() as u64 > MAX_DOCUMENT_BYTES * 4 {
            return Err(Error::TooLarge {
                bytes: text.len() as u64,
                limit: MAX_DOCUMENT_BYTES,
            });
        }
        self.current.encoding.check(text)?;
        let (add, _) = Rope::parse(text, Some(self.current.eol));
        let weight = range.end - range.start + add.len() + 8192;
        let rev = Revision {
            rope: self.current.rope.replace(range, &add),
            ..(*self.current).clone()
        };
        check_size(rev.encoded_len())?;
        self.commit(rev, weight);
        Ok(())
    }
    pub fn insert(&mut self, offset: u64, text: &str) -> Result<(), Error> {
        self.replace(offset..offset, text)
    }
    pub fn delete(&mut self, range: Range<u64>) -> Result<(), Error> {
        self.replace(range, "")
    }
    pub fn can_undo(&self) -> bool {
        !self.past.is_empty()
    }
    pub fn can_redo(&self) -> bool {
        !self.future.is_empty()
    }
    pub fn undo(&mut self) -> bool {
        if let Some((prev, w)) = self.past.pop_back() {
            self.past_weight -= w;
            self.future
                .push((std::mem::replace(&mut self.current, prev), w));
            true
        } else {
            false
        }
    }
    pub fn redo(&mut self) -> bool {
        if let Some((next, w)) = self.future.pop() {
            self.past_weight += w;
            self.past
                .push_back((std::mem::replace(&mut self.current, next), w));
            true
        } else {
            false
        }
    }

    /// Intentional, undoable conversion. Failure never replaces characters.
    pub fn set_encoding(&mut self, encoding: Encoding, bom: bool) -> Result<(), Error> {
        if encoding == self.encoding() && bom == self.has_bom() {
            return Ok(());
        }
        if bom && encoding.bom().is_empty() {
            return Err(Error::UnsupportedBom(encoding));
        }
        self.current.rope.check_encoding(encoding)?;
        let rev = Revision {
            encoding,
            bom,
            ..(*self.current).clone()
        };
        check_size(rev.encoded_len())?;
        self.commit(rev, 0);
        Ok(())
    }

    pub fn to_bytes(&self) -> Result<Vec<u8>, Error> {
        let mut bytes = Vec::with_capacity(self.current.encoded_len() as usize);
        self.current.write(&mut bytes)?;
        Ok(bytes)
    }
    /// Capture the last saved bytes, not the current edit. Useful when binding
    /// an independently stored crash journal to an on-disk base revision.
    pub fn saved_bytes(&self) -> Result<Vec<u8>, Error> {
        let mut bytes = Vec::with_capacity(self.saved.encoded_len() as usize);
        self.saved.write(&mut bytes)?;
        Ok(bytes)
    }

    /// Restore a verified physical-byte snapshot while retaining the path and
    /// original disk baseline. It is an undoable edit, not an implicit save.
    pub fn restore_bytes(&mut self, snapshot: &[u8]) -> Result<(), Error> {
        check_size(snapshot.len() as u64)?;
        if self.to_bytes()? == snapshot {
            return Ok(());
        }
        let has_mark = [Encoding::Utf8, Encoding::Utf16Le, Encoding::Utf16Be]
            .iter()
            .any(|e| snapshot.starts_with(e.bom()));
        let rev = Revision::decode(
            snapshot,
            if has_mark {
                None
            } else {
                Some(self.encoding())
            },
        )?;
        let weight = self.len_bytes() + rev.rope.len();
        self.commit(rev, weight);
        Ok(())
    }
    /// Reconcile completion of a background save of a clone. Never discard edits
    /// made after the snapshot, nor adopt a different document's path. The
    /// caller must serialize saves and deliver completions in commit order.
    pub fn adopt_saved_baseline(&mut self, snapshot: &Document) -> bool {
        if !Arc::ptr_eq(&self.lineage, &snapshot.lineage)
            || snapshot.path.is_none()
            || snapshot.is_dirty()
        {
            return false;
        }
        self.saved = snapshot.saved.clone();
        self.path.clone_from(&snapshot.path);
        true
    }

    pub fn check_disk_unchanged(&self) -> Result<(), Error> {
        file_io::unchanged(self.path().ok_or(Error::NoPath)?, &self.saved)
    }
    /// Verifies on-disk bytes against the last saved revision, writes/syncs a
    /// sibling temp and atomically renames it. No in-place truncate fallback.
    pub fn save(&mut self) -> Result<(), Error> {
        let path = self.path().ok_or(Error::NoPath)?.to_owned();
        if !self.is_dirty() {
            return self.check_disk_unchanged();
        }
        let durability = file_io::publish(&path, &self.current, Some(&self.saved))?;
        self.saved = self.current.clone();
        durability.map_or(Ok(()), |e| Err(Error::CommittedButNotSynced(e)))
    }
    /// Create a new destination without overwriting an unrelated existing
    /// file. Re-selecting this document's own path uses conflict-aware save().
    pub fn save_as(&mut self, path: impl AsRef<Path>) -> Result<(), Error> {
        let path = file_io::new_path(path.as_ref())?;
        match fs::symlink_metadata(&path) {
            Ok(_) => {
                if self.path.is_some()
                    && self.path.as_deref() == path.canonicalize().ok().as_deref()
                {
                    return self.save();
                }
                return Err(Error::WouldOverwrite(path));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        // A deleted current path is a conflict, not a new blank file.
        if self.path.as_deref() == Some(&path) {
            return self.save();
        }
        let durability = file_io::publish(&path, &self.current, None)?;
        self.path = Some(path);
        self.saved = self.current.clone();
        durability.map_or(Ok(()), |e| Err(Error::CommittedButNotSynced(e)))
    }
}

#[cfg(test)]
mod tests;
