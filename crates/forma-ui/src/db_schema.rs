//! Explicit strict standalone SQLite metadata viewer. One trusted child and
//! at most one latest request; no DB handles, rows, DDL, or schema files in UI.
use crate::{bundled::Sidecar, model::Lang, tabs::TabId};
use forma_tools::{CommandSpec, RunResult, TaskRunner};
use serde::Deserialize;
use std::{
    collections::HashSet,
    ffi::OsStr,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Condvar, Mutex,
    },
    thread::{self, JoinHandle},
    time::Duration,
};
const MAX_FRAME: usize = 256 * 1024;
const MAX_ERROR: usize = 1024;
const MAX_TABLES: usize = 128;
const MAX_COLUMNS: usize = 256;
const MAX_TOTAL_COLUMNS: usize = 1024;
const LIMIT: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(6);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Failure {
    HelperMissing,
    WorkerFailed,
    InvalidReply,
    Timeout,
    InvalidSource,
    UnsupportedHeader,
    WalMissingCompanions,
    WalWithCompanions,
    JournalCompanions,
    SourceChanged,
    UnsupportedVirtualDatabase,
    LimitsExceeded,
    Busy,
    SqliteError,
    InvalidArguments,
}
impl Failure {
    pub fn text(self, l: Lang) -> &'static str {
        use Failure::*;
        match self {
            HelperMissing => l.t(
                "Installed forma-db helper not found or not trusted.",
                "Штатный помощник forma-db не найден или не доверен.",
                "找不到可信的已安装 forma-db 助手。",
            ),
            WorkerFailed => l.t(
                "The SQLite catalog worker could not run.",
                "Не удалось запустить помощник схемы SQLite.",
                "SQLite 架构助手未能运行。",
            ),
            InvalidReply | InvalidArguments => l.t(
                "The SQLite helper response was invalid. Check the installed version.",
                "Неверный ответ помощника SQLite. Проверьте версию установки.",
                "SQLite 助手返回无效结果。请检查安装版本。",
            ),
            Timeout => l.t(
                "Schema request timed out. No catalog was opened.",
                "Время ожидания схемы истекло. Каталог не открыт.",
                "架构请求超时，未打开目录。",
            ),
            InvalidSource => l.t(
                "Select a readable, existing standalone SQLite file.",
                "Выберите доступный существующий автономный файл SQLite.",
                "请选择现有且可读取的独立 SQLite 文件。",
            ),
            UnsupportedHeader => l.t(
                "The file is not a supported SQLite snapshot.",
                "Файл не является поддерживаемым снимком SQLite.",
                "此文件不是受支持的 SQLite 快照。",
            ),
            WalMissingCompanions | WalWithCompanions => l.t(
                "WAL database refused. Select a standalone rollback-journal snapshot.",
                "Файл WAL отклонён. Выберите автономный снимок с журналом отката.",
                "已拒绝 WAL 数据库。请选择回滚日志模式下的独立快照。",
            ),
            JournalCompanions => l.t(
                "Database journal files are present. Select a standalone snapshot.",
                "Найдены файлы журнала. Выберите автономный снимок.",
                "检测到数据库日志文件。请选择独立快照。",
            ),
            SourceChanged => l.t(
                "The selected file changed while reading. No catalog was opened.",
                "Файл изменился при чтении. Каталог не открыт.",
                "所选文件在读取时发生变化，未打开目录。",
            ),
            UnsupportedVirtualDatabase => l.t(
                "A database with virtual tables is not supported in this viewer.",
                "Этот просмотр не поддерживает базы с виртуальными таблицами.",
                "此查看器不支持包含虚拟表的数据库。",
            ),
            LimitsExceeded => l.t(
                "The schema exceeded its size limit. No partial catalog is shown.",
                "Схема превысила лимит. Неполный каталог не показывается.",
                "架构超出限制，不显示不完整的目录。",
            ),
            Busy => l.t(
                "The snapshot is busy. Select an inactive copy.",
                "Снимок занят. Выберите неиспользуемую копию.",
                "快照正被占用，请选择未使用的副本。",
            ),
            SqliteError => l.t(
                "SQLite could not read this catalog.",
                "SQLite не смог прочитать этот каталог.",
                "SQLite 无法读取此目录。",
            ),
        }
    }
    pub fn journal_policy(self) -> bool {
        matches!(
            self,
            Self::WalMissingCompanions | Self::WalWithCompanions | Self::JournalCompanions
        )
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Column {
    pub name: String,
    pub declared_type: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Table {
    pub name: String,
    pub columns: Vec<Column>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Body {
    format: String,
    version: u16,
    schema: String,
    tables: Vec<Table>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rejection {
    format: String,
    version: u16,
    code: RejectionCode,
}
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum RejectionCode {
    InvalidSource,
    UnsupportedHeader,
    WalMissingCompanions,
    WalWithCompanions,
    JournalCompanions,
    SourceChanged,
    UnsupportedVirtualDatabase,
    LimitsExceeded,
    Busy,
    SqliteError,
    InvalidArguments,
}
impl From<RejectionCode> for Failure {
    fn from(code: RejectionCode) -> Self {
        use RejectionCode::*;
        match code {
            InvalidSource => Self::InvalidSource,
            UnsupportedHeader => Self::UnsupportedHeader,
            WalMissingCompanions => Self::WalMissingCompanions,
            WalWithCompanions => Self::WalWithCompanions,
            JournalCompanions => Self::JournalCompanions,
            SourceChanged => Self::SourceChanged,
            UnsupportedVirtualDatabase => Self::UnsupportedVirtualDatabase,
            LimitsExceeded => Self::LimitsExceeded,
            Busy => Self::Busy,
            SqliteError => Self::SqliteError,
            InvalidArguments => Self::InvalidArguments,
        }
    }
}

fn frame(raw: &[u8], limit: usize) -> Result<&[u8], Failure> {
    if raw.len() > limit {
        return Err(Failure::LimitsExceeded);
    }
    let body = raw.strip_suffix(b"\n").ok_or(Failure::InvalidReply)?;
    let body = body.strip_suffix(b"\r").unwrap_or(body);
    if body.is_empty() || body.iter().any(|b| matches!(b, b'\r' | b'\n')) {
        return Err(Failure::InvalidReply);
    }
    Ok(body)
}
fn catalog(raw: &[u8]) -> Result<Vec<Table>, Failure> {
    let b: Body =
        serde_json::from_slice(frame(raw, MAX_FRAME)?).map_err(|_| Failure::InvalidReply)?;
    if b.version != 1 || b.format != "forma-sqlite-catalog" || b.schema != "main" {
        return Err(Failure::InvalidReply);
    }
    if b.tables.len() > MAX_TABLES {
        return Err(Failure::LimitsExceeded);
    }
    let mut total = 0;
    let mut prev = None::<&str>;
    let mut table_names = HashSet::new();
    for t in &b.tables {
        // Stable UTF-8 lexical order and unique main catalog identifiers.
        let folded = t.name.to_ascii_lowercase();
        if prev.is_some_and(|p| p >= t.name.as_str())
            || folded.starts_with("sqlite_")
            || !table_names.insert(folded)
            || t.name.contains('\0')
            || t.columns.is_empty()
        {
            return Err(Failure::InvalidReply);
        }
        prev = Some(&t.name);
        total += t.columns.len();
        if t.columns.len() > MAX_COLUMNS || total > MAX_TOTAL_COLUMNS {
            return Err(Failure::LimitsExceeded);
        }
        let mut names = HashSet::new();
        for c in &t.columns {
            if c.name.contains('\0')
                || c.declared_type.contains('\0')
                || !names.insert(c.name.to_ascii_lowercase())
            {
                return Err(Failure::InvalidReply);
            }
        }
    }
    Ok(b.tables)
}
fn response(r: RunResult) -> Result<Vec<Table>, Failure> {
    if r.timed_out {
        return Err(Failure::Timeout);
    }
    if r.stdout_truncated || r.stderr_truncated {
        return Err(Failure::LimitsExceeded);
    }
    if r.cancelled || r.stdin_written != 0 || r.stdin_closed_early || r.signal.is_some() {
        return Err(Failure::WorkerFailed);
    }
    match r.exit_code {
        Some(0) if r.stderr.is_empty() => catalog(&r.stdout),
        Some(1) if r.stdout.is_empty() => {
            let e: Rejection = serde_json::from_slice(frame(&r.stderr, MAX_ERROR)?)
                .map_err(|_| Failure::InvalidReply)?;
            if e.format == "forma-sqlite-catalog-error" && e.version == 1 {
                Err(Failure::from(e.code))
            } else {
                Err(Failure::InvalidReply)
            }
        }
        _ => Err(Failure::InvalidReply),
    }
}

/// Produce an unambiguous, inert display slice. Legal escaped identifiers
/// are not collapsed to different names; overlong glyph runs are visibly cut.
pub fn display(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars().take(481) {
        if out.len() + c.len_utf8() > 480 {
            out.push('…');
            break;
        }
        if c.is_control()
            || matches!(c, '\\' | '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        {
            out.extend(c.escape_debug());
        } else {
            out.push(c);
        }
    }
    out
}

fn command(worker: &Path, snapshot: &Path) -> Option<CommandSpec> {
    Some(
        CommandSpec::new(worker)
            .args([
                OsStr::new("--strict-read-only"),
                snapshot.as_os_str(),
                OsStr::new("schema"),
                OsStr::new("--catalog-json"),
            ])
            .cwd(worker.parent()?)
            .capture_limit(MAX_FRAME)
            .timeout(LIMIT),
    )
}

fn execute(path: &Path, worker: &Path, current: impl Fn() -> bool) -> Result<Vec<Table>, Failure> {
    if !current() {
        return Err(Failure::WorkerFailed);
    }
    let spec = command(worker, path).ok_or(Failure::HelperMissing)?;
    let h = TaskRunner::new(1)
        .start(spec)
        .map_err(|_| Failure::WorkerFailed)?;
    loop {
        if !current() {
            h.cancel();
            let _ = h.wait();
            return Err(Failure::WorkerFailed);
        }
        if let Some(r) = h.try_result().map_err(|_| Failure::WorkerFailed)? {
            return response(r);
        }
        // No streaming of raw output: render only the validated full frame.
        for _ in 0..8 {
            if h.try_event().is_none() {
                break;
            }
        }
        thread::sleep(POLL);
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Key {
    tab: TabId,
    epoch: u64,
}
struct Request {
    key: Key,
    path: PathBuf,
}
pub struct Reply {
    key: Key,
    data: Result<Vec<Table>, Failure>,
}
type Notify = Box<dyn Fn(Reply) + Send + 'static>;
#[derive(Default)]
struct Pending {
    latest: Option<Request>,
    stop: bool,
}
#[derive(Default)]
struct Shared {
    queue: Mutex<Pending>,
    changed: Condvar,
    epoch: AtomicU64,
}
fn drive(shared: Arc<Shared>, notify: Notify) {
    loop {
        let r = {
            let mut queue = shared.queue.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if queue.stop {
                    return;
                }
                if let Some(r) = queue.latest.take() {
                    break r;
                }
                queue = shared
                    .changed
                    .wait(queue)
                    .unwrap_or_else(|e| e.into_inner());
            }
        };
        let matches = || shared.epoch.load(Ordering::Acquire) == r.key.epoch;
        if !matches() {
            continue;
        }
        let data = Sidecar::Catalog
            .installed()
            .ok_or(Failure::HelperMissing)
            .and_then(|w| execute(&r.path, &w, matches));
        if matches() {
            notify(Reply { key: r.key, data });
        }
    }
}

#[derive(Default, PartialEq, Eq, Clone, Copy)]
pub enum List {
    #[default]
    Tables,
    Columns,
}
#[derive(Default)]
pub enum State {
    #[default]
    Closed,
    Loading,
    Ready(Vec<Table>),
    Error(Failure),
}
#[derive(Default)]
pub struct Selection {
    pub list: List,
    pub table: usize,
    pub column: usize,
    pub table_start: usize,
    pub column_start: usize,
}
impl Selection {
    fn reveal(start: &mut usize, index: usize, total: usize, rows: usize) {
        let rows = rows.max(1);
        *start = (*start).min(total.saturating_sub(rows));
        if index < *start {
            *start = index;
        } else if index >= start.saturating_add(rows) {
            *start = (index + 1).saturating_sub(rows);
        }
    }
}

pub struct Viewer {
    key: Option<Key>,
    shared: Arc<Shared>,
    worker: Option<JoinHandle<()>>,
    notify: Option<Notify>,
    pub state: State,
    pub selection: Selection,
    pub snapshot_name: String,
}
impl Viewer {
    pub fn new(notify: impl Fn(Reply) + Send + 'static) -> Self {
        Self {
            key: None,
            shared: Arc::default(),
            worker: None,
            notify: Some(Box::new(notify)),
            state: State::Closed,
            selection: Selection::default(),
            snapshot_name: String::new(),
        }
    }
    pub fn open(&mut self, tab: TabId, path: PathBuf) {
        self.close();
        self.snapshot_name = path
            .file_name()
            .and_then(OsStr::to_str)
            .map(display)
            .unwrap_or_default();
        if self.worker.is_none() {
            let Some(notify) = self.notify.take() else {
                self.state = State::Error(Failure::WorkerFailed);
                return;
            };
            let shared = Arc::clone(&self.shared);
            match thread::Builder::new()
                .name("forma-schema-viewer".into())
                .spawn(move || drive(shared, notify))
            {
                Ok(w) => self.worker = Some(w),
                Err(_) => {
                    self.state = State::Error(Failure::WorkerFailed);
                    return;
                }
            }
        }
        let key = Key {
            tab,
            epoch: self.shared.epoch.load(Ordering::Acquire),
        };
        self.key = Some(key);
        self.state = State::Loading;
        let mut q = self.shared.queue.lock().unwrap_or_else(|e| e.into_inner());
        q.latest = Some(Request { key, path });
        self.shared.changed.notify_one();
    }
    pub fn close(&mut self) {
        self.key = None;
        self.state = State::Closed;
        self.snapshot_name.clear();
        self.selection = Selection::default();
        self.shared.epoch.fetch_add(1, Ordering::AcqRel);
        self.shared
            .queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .latest = None;
    }
    pub fn accept(&mut self, live_tab: TabId, reply: Reply) -> bool {
        if self.key != Some(reply.key)
            || live_tab != reply.key.tab
            || !matches!(self.state, State::Loading)
        {
            return false;
        }
        self.key = None;
        self.state = match reply.data {
            Ok(tables) => State::Ready(tables),
            Err(failure) => State::Error(failure),
        };
        true
    }
    pub fn tables(&self) -> &[Table] {
        if let State::Ready(t) = &self.state {
            t
        } else {
            &[]
        }
    }
    pub fn select_table(&mut self, index: usize, visible: usize) {
        let count = self.tables().len();
        if index >= count {
            return;
        }
        let s = &mut self.selection;
        s.list = List::Tables;
        if s.table != index {
            s.table = index;
            s.column = 0;
            s.column_start = 0;
        }
        Selection::reveal(&mut s.table_start, index, count, visible);
    }
    pub fn select_column(&mut self, index: usize, visible: usize) {
        let count = self
            .tables()
            .get(self.selection.table)
            .map_or(0, |t| t.columns.len());
        if index >= count {
            return;
        }
        let s = &mut self.selection;
        s.list = List::Columns;
        s.column = index;
        Selection::reveal(&mut s.column_start, index, count, visible);
    }
    pub fn reflow(&mut self, left: usize, right: usize) {
        let total = self.tables().len();
        let n = self
            .tables()
            .get(self.selection.table)
            .map_or(0, |t| t.columns.len());
        let s = &mut self.selection;
        Selection::reveal(&mut s.table_start, s.table, total, left);
        Selection::reveal(&mut s.column_start, s.column, n, right);
    }
    pub fn step(&mut self, list: List, delta: i64, visible: usize) {
        let s = &self.selection;
        match list {
            List::Tables => self.select_table(
                s.table
                    .saturating_add_signed(delta as isize)
                    .min(self.tables().len().saturating_sub(1)),
                visible,
            ),
            List::Columns => {
                let total = self.tables().get(s.table).map_or(0, |t| t.columns.len());
                self.select_column(
                    s.column
                        .saturating_add_signed(delta as isize)
                        .min(total.saturating_sub(1)),
                    visible,
                );
            }
        }
    }
}
impl Drop for Viewer {
    fn drop(&mut self) {
        self.close();
        self.shared
            .queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .stop = true;
        self.shared.changed.notify_one();
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
    }
}

#[cfg(test)]
mod tests;
