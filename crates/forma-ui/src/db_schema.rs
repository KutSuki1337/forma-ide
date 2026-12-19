//! Strict standalone SQLite snapshot viewer: schema first, optional bounded
//! rows only on an explicit action. One trusted child and one latest request;
//! no DB handles, DDL, row editing or persistent results in the UI.
use crate::{bundled::Sidecar, model::Lang, tabs::TabId};
use forma_tools::{CommandSpec, RunResult, TaskRunner};
use serde::{
    de::{value::MapAccessDeserializer, MapAccess, Visitor},
    Deserialize, Deserializer,
};
use std::{
    collections::HashSet,
    ffi::OsStr,
    fmt,
    io::{self, Write},
    marker::PhantomData,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Condvar, Mutex,
    },
    thread::{self, JoinHandle},
    time::Duration,
};
mod relationships;
mod sample;
pub(crate) use relationships::{Entry as RelationshipEntry, TermKind};
pub use sample::Sample;

const MAX_FRAME: usize = 256 * 1024;
const MAX_ERROR: usize = 1024;
const MAX_DRAFT: usize = 32 * 1024;
const MAX_FIELD: usize = 1024;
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
    SelectionMismatch,
    UnsupportedTable,
    UnsupportedEncoding,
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
            SelectionMismatch => l.t(
                "The table has changed. Choose the snapshot again.",
                "Таблица изменилась. Выберите снимок заново.",
                "表已更改。请重新选择快照。",
            ),
            UnsupportedTable => l.t(
                "Only ordinary rowid tables with stored columns are supported.",
                "Нужна обычная таблица с rowid и хранимыми столбцами.",
                "仅支持包含存储列的普通 rowid 表。",
            ),
            UnsupportedEncoding => l.t(
                "Row preview needs a UTF-8 snapshot.",
                "Для просмотра строк нужен снимок в UTF-8.",
                "行预览需要 UTF-8 快照。",
            ),
        }
    }
    pub fn sample_text(self, l: Lang) -> &'static str {
        use Failure::*;
        match self {
            WorkerFailed => l.t(
                "The SQLite row worker could not run.",
                "Не удалось запустить просмотр строк SQLite.",
                "SQLite 行预览助手未能运行。",
            ),
            Timeout => l.t(
                "Row preview timed out. No records are shown.",
                "Время просмотра истекло. Строки не показаны.",
                "行预览超时，未显示记录。",
            ),
            SourceChanged => l.t(
                "The snapshot changed during the read. No rows are shown.",
                "Снимок изменился при чтении. Строки не показаны.",
                "快照在读取时发生变化，未显示行。",
            ),
            LimitsExceeded => l.t(
                "Row preview exceeded a limit. No partial result is shown.",
                "Превышен лимит просмотра. Частичный результат скрыт.",
                "行预览超出限制，不显示部分结果。",
            ),
            SqliteError => l.t(
                "SQLite could not read rows from this snapshot.",
                "SQLite не смог прочитать строки этого снимка.",
                "SQLite 无法读取此快照中的行。",
            ),
            _ => self.text(l),
        }
    }
    pub fn relationship_text(self, l: Lang) -> &'static str {
        use Failure::*;
        match self {
            WorkerFailed => l.t(
                "The SQLite relationships worker could not run.",
                "Не удалось запустить просмотр связей SQLite.",
                "SQLite 关系助手未能运行。",
            ),
            Timeout => l.t(
                "Relationship preview timed out. No metadata is shown.",
                "Время просмотра истекло. Связи не показаны.",
                "关系预览超时，不显示元数据。",
            ),
            SourceChanged => l.t(
                "The snapshot changed. No relationships are shown.",
                "Снимок изменился. Связи не показаны.",
                "快照已更改，不显示关系。",
            ),
            LimitsExceeded => l.t(
                "Relationship metadata exceeded a limit. No partial result is shown.",
                "Связи превысили лимит. Частичный результат скрыт.",
                "关系元数据超出限制，不显示部分结果。",
            ),
            SqliteError => l.t(
                "SQLite could not read this table’s relationships.",
                "SQLite не смог прочитать связи этой таблицы.",
                "SQLite 无法读取此表的关系。",
            ),
            _ => self.text(l),
        }
    }
    pub fn journal_policy(self) -> bool {
        matches!(
            self,
            Self::WalMissingCompanions | Self::WalWithCompanions | Self::JournalCompanions
        )
    }
}

#[derive(Clone, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Column {
    pub name: String,
    pub declared_type: String,
}
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Table {
    pub name: String,
    pub columns: Vec<Column>,
    #[serde(skip)]
    sampleable: bool,
    #[serde(skip)]
    inspectable: bool,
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

struct Bounded<W> {
    target: W,
    bytes: usize,
}
impl<W: Write> Write for Bounded<W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if data.len() > MAX_DRAFT.saturating_sub(self.bytes) {
            return Err(io::Error::other("SQLite table request limit"));
        }
        let count = self.target.write(data)?;
        self.bytes += count;
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.target.flush()
    }
}

// Use the same exact encoding for the capability flag and the eventual
// selection, including JSON escapes from legal identifier/type characters.
fn write_selection(table: &Table, target: impl Write, tag: &str, max_columns: usize) -> Option<()> {
    let name = &table.name;
    if name.is_empty()
        || name.len() > MAX_FIELD
        || name.contains('\0')
        || name
            .get(..7)
            .is_some_and(|p| p.eq_ignore_ascii_case("sqlite_"))
        || !(1..=max_columns).contains(&table.columns.len())
    {
        return None;
    }
    let columns = table
        .columns
        .iter()
        .map(|column| {
            let (n, t) = (column.name.as_str(), column.declared_type.as_str());
            (n.len() <= MAX_FIELD && t.len() <= MAX_FIELD && !n.contains('\0') && !t.contains('\0'))
                .then_some((n, t))
        })
        .collect::<Option<Vec<_>>>()?;
    serde_json::to_writer(Bounded { target, bytes: 0 }, &(tag, 1, name, columns)).ok()
}

// Serde accepts positional arrays for structs; this protocol only permits
// named JSON objects. MapAccess keeps duplicate and unknown fields visible
// to the derived typed decoder instead of flattening them into maps.
struct Object<T>(T);
impl<'de, T: Deserialize<'de>> Deserialize<'de> for Object<T> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Map<T>(PhantomData<T>);
        impl<'de, T: Deserialize<'de>> Visitor<'de> for Map<T> {
            type Value = Object<T>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON object")
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                T::deserialize(MapAccessDeserializer::new(map)).map(Object)
            }
        }

        d.deserialize_map(Map(PhantomData))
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
    let mut b: Body =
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
    for table in &mut b.tables {
        table.sampleable = sample::write_draft(table, std::io::sink()).is_some();
        table.inspectable = relationships::write_draft(table, std::io::sink()).is_some();
    }
    Ok(b.tables)
}
fn run_state(r: &RunResult, stdin_bytes: usize) -> Result<(), Failure> {
    if r.timed_out {
        return Err(Failure::Timeout);
    }
    if r.stdout_truncated || r.stderr_truncated {
        return Err(Failure::LimitsExceeded);
    }
    if r.cancelled || r.stdin_written != stdin_bytes || r.stdin_closed_early || r.signal.is_some() {
        return Err(Failure::WorkerFailed);
    }
    Ok(())
}
fn response(r: RunResult) -> Result<Vec<Table>, Failure> {
    run_state(&r, 0)?;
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
            || matches!(c, '\\' | '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        {
            out.extend(c.escape_debug());
        } else {
            out.push(c);
        }
    }
    out
}

fn catalog_command(worker: &Path, snapshot: &Path) -> Option<CommandSpec> {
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

fn execute(spec: CommandSpec, current: impl Fn() -> bool) -> Result<RunResult, Failure> {
    if !current() {
        return Err(Failure::WorkerFailed);
    }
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
            return Ok(r);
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
enum Target {
    Catalog,
    Rows(usize),
    Relationships(usize),
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Key {
    tab: TabId,
    catalog: u64,
    epoch: u64,
    target: Target,
}
struct Snapshot {
    tab: TabId,
    catalog: u64,
    path: PathBuf,
}
struct Request {
    key: Key,
    path: PathBuf,
    work: Work,
}
enum Work {
    Catalog,
    Rows(sample::Request),
    Relationships(relationships::Request),
}
enum Data {
    Catalog(Vec<Table>),
    Rows(Sample),
    Relationships(relationships::Report),
}
pub struct Reply {
    key: Key,
    data: Result<Data, Failure>,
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
            .and_then(|w| match r.work {
                Work::Catalog => {
                    let spec = catalog_command(&w, &r.path).ok_or(Failure::WorkerFailed)?;
                    response(execute(spec, matches)?).map(Data::Catalog)
                }
                Work::Rows(sample) => {
                    let spec = sample.command(&w, &r.path).ok_or(Failure::WorkerFailed)?;
                    sample.response(execute(spec, matches)?).map(Data::Rows)
                }
                Work::Relationships(request) => {
                    let spec = request.command(&w, &r.path).ok_or(Failure::WorkerFailed)?;
                    request
                        .response(execute(spec, matches)?)
                        .map(Data::Relationships)
                }
            });
        if matches() {
            notify(Reply { key: r.key, data });
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum List {
    Tables,
    Columns,
}
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Focus {
    #[default]
    Tables,
    Detail,
    Action,
    Relationships,
}
impl Focus {
    pub fn list(self) -> Option<List> {
        match self {
            Self::Tables => Some(List::Tables),
            Self::Detail => Some(List::Columns),
            Self::Action | Self::Relationships => None,
        }
    }
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Action {
    Preview,
    InspectRelationships,
    Back,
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
pub enum Rows {
    #[default]
    Off,
    Loading,
    Ready(Sample),
    Refused(Failure),
}
#[derive(Default)]
pub enum Relationships {
    #[default]
    Off,
    Loading,
    Ready(relationships::Report),
    Refused(Failure),
}
#[derive(Default)]
pub struct Selection {
    pub table: usize,
    pub column: usize,
    pub table_start: usize,
    pub column_start: usize,
}
#[derive(Default)]
pub struct Position {
    pub row: usize,
    pub field: usize,
    pub first_field: usize,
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
    snapshot: Option<Snapshot>,
    focus: Focus,
    shared: Arc<Shared>,
    worker: Option<JoinHandle<()>>,
    notify: Option<Notify>,
    pub state: State,
    pub selection: Selection,
    pub rows: Rows,
    pub relationships: Relationships,
    pub relationship_entry: usize,
    pub relationship_start: usize,
    pub position: Position,
    pub snapshot_name: String,
}
impl Viewer {
    pub fn new(notify: impl Fn(Reply) + Send + 'static) -> Self {
        Self {
            key: None,
            snapshot: None,
            focus: Focus::Tables,
            shared: Arc::default(),
            worker: None,
            notify: Some(Box::new(notify)),
            state: State::Closed,
            selection: Selection::default(),
            rows: Rows::Off,
            relationships: Relationships::Off,
            relationship_entry: 0,
            relationship_start: 0,
            position: Position::default(),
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
        let epoch = self.shared.epoch.load(Ordering::Acquire);
        self.snapshot = Some(Snapshot {
            tab,
            catalog: epoch,
            path: path.clone(),
        });
        self.state = State::Loading;
        self.enqueue(Request {
            key: Key {
                tab,
                catalog: epoch,
                epoch,
                target: Target::Catalog,
            },
            path,
            work: Work::Catalog,
        });
    }
    fn enqueue(&mut self, r: Request) {
        self.key = Some(r.key);
        let mut q = self.shared.queue.lock().unwrap_or_else(|e| e.into_inner());
        q.latest = Some(r);
        self.shared.changed.notify_one();
    }
    fn invalidate(&mut self) -> u64 {
        self.key = None;
        let epoch = self
            .shared
            .epoch
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1);
        self.shared
            .queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .latest = None;
        epoch
    }
    pub fn close(&mut self) {
        self.invalidate();
        self.snapshot = None;
        self.state = State::Closed;
        self.rows = Rows::Off;
        self.relationships = Relationships::Off;
        self.relationship_entry = 0;
        self.relationship_start = 0;
        self.position = Position::default();
        self.snapshot_name.clear();
        self.selection = Selection::default();
        self.focus = Focus::Tables;
    }
    pub fn accept(&mut self, live_tab: TabId, reply: Reply) -> bool {
        let key = reply.key;
        if self.key != Some(key)
            || live_tab != key.tab
            || !self
                .snapshot
                .as_ref()
                .is_some_and(|s| s.tab == key.tab && s.catalog == key.catalog)
        {
            return false;
        }
        match key.target {
            Target::Catalog if matches!(self.state, State::Loading) => match reply.data {
                Ok(Data::Catalog(tables)) => self.state = State::Ready(tables),
                Err(failure) => self.state = State::Error(failure),
                Ok(_) => return false,
            },
            Target::Rows(table)
                if matches!(self.rows, Rows::Loading)
                    && self.selection.table == table
                    && self.tables().get(table).is_some() =>
            {
                match reply.data {
                    Ok(Data::Rows(sample)) => self.rows = Rows::Ready(sample),
                    Err(failure) => self.rows = Rows::Refused(failure),
                    Ok(_) => return false,
                }
            }
            Target::Relationships(table)
                if matches!(self.relationships, Relationships::Loading)
                    && self.selection.table == table
                    && self.tables().get(table).is_some() =>
            {
                match reply.data {
                    Ok(Data::Relationships(report)) => {
                        self.relationships = Relationships::Ready(report)
                    }
                    Err(failure) => self.relationships = Relationships::Refused(failure),
                    Ok(_) => return false,
                }
            }
            _ => return false,
        }
        self.key = None;
        true
    }
    pub fn showing_rows(&self) -> bool {
        !matches!(self.rows, Rows::Off)
    }
    pub fn showing_relationships(&self) -> bool {
        !matches!(self.relationships, Relationships::Off)
    }
    pub fn showing_detail(&self) -> bool {
        self.showing_rows() || self.showing_relationships()
    }
    pub fn relationship_action(&self, usable: bool) -> bool {
        usable
            && !self.showing_detail()
            && self
                .tables()
                .get(self.selection.table)
                .is_some_and(|t| t.inspectable)
    }
    pub fn can_sample_selection(&self) -> bool {
        self.tables()
            .get(self.selection.table)
            .is_some_and(|t| t.sampleable)
    }
    pub fn action(&self, usable: bool) -> Option<Action> {
        if self.showing_detail() {
            Some(Action::Back)
        } else if usable && self.can_sample_selection() {
            Some(Action::Preview)
        } else {
            None
        }
    }
    pub fn keyboard_action(&self, usable: bool, repeat: bool, modified: bool) -> Option<Action> {
        if repeat || modified {
            return None;
        }
        match self.focus(usable) {
            Focus::Action => self.action(usable),
            Focus::Relationships => Some(Action::InspectRelationships),
            _ => None,
        }
    }
    pub fn activate(&mut self, live_tab: TabId, usable: bool, action: Action) -> bool {
        if action == Action::InspectRelationships {
            if !self.relationship_action(usable) {
                return false;
            }
        } else if self.action(usable) != Some(action) {
            return false;
        }
        let Some(s) = self.snapshot.as_ref().filter(|s| s.tab == live_tab) else {
            return false;
        };
        let (catalog, path) = (s.catalog, s.path.clone());
        let table = self.selection.table;
        let (target, work) = match action {
            Action::Back => {
                self.leave_detail();
                self.focus = Focus::Detail;
                return true;
            }
            Action::Preview => {
                let Some(sample) = self.tables().get(table).and_then(sample::Request::new) else {
                    return false;
                };
                self.rows = Rows::Loading;
                self.position = Position::default();
                (Target::Rows(table), Work::Rows(sample))
            }
            Action::InspectRelationships => {
                let Some(request) = self
                    .tables()
                    .get(table)
                    .and_then(relationships::Request::new)
                else {
                    return false;
                };
                self.relationships = Relationships::Loading;
                self.relationship_entry = 0;
                self.relationship_start = 0;
                (Target::Relationships(table), Work::Relationships(request))
            }
        };
        let epoch = self.invalidate();
        self.enqueue(Request {
            key: Key {
                tab: live_tab,
                catalog,
                epoch,
                target,
            },
            path,
            work,
        });
        self.focus = Focus::Detail;
        true
    }
    fn leave_detail(&mut self) {
        if self.showing_detail() {
            self.invalidate();
            self.rows = Rows::Off;
            self.relationships = Relationships::Off;
            self.position = Position::default();
            self.relationship_entry = 0;
            self.relationship_start = 0;
        }
    }
    pub fn focus(&self, usable: bool) -> Focus {
        match self.focus {
            Focus::Action if self.action(usable).is_none() => Focus::Detail,
            Focus::Relationships if !self.relationship_action(usable) => Focus::Detail,
            focus => focus,
        }
    }
    pub fn focus_list(&mut self, list: List) {
        self.focus = match list {
            List::Tables => Focus::Tables,
            List::Columns => Focus::Detail,
        };
    }
    pub fn cycle_focus(&mut self, back: bool, usable: bool) {
        let mut order = [
            Focus::Tables,
            Focus::Detail,
            Focus::Action,
            Focus::Relationships,
        ];
        let mut len = 2;
        if self.action(usable).is_some() {
            len += 1;
        }
        if self.relationship_action(usable) {
            order[len] = Focus::Relationships;
            len += 1;
        }
        let order = &order[..len];
        let index = order
            .iter()
            .position(|f| *f == self.focus(usable))
            .unwrap_or(0);
        self.focus = order[(index + if back { len - 1 } else { 1 }) % len];
    }
    pub fn step_relationship(&mut self, delta: i64, visible: usize) {
        let Relationships::Ready(report) = &self.relationships else {
            return;
        };
        let total = report.len();
        self.relationship_entry = self
            .relationship_entry
            .saturating_add_signed(delta as isize)
            .min(total.saturating_sub(1));
        Selection::reveal(
            &mut self.relationship_start,
            self.relationship_entry,
            total,
            visible,
        );
    }
    pub fn row_count(&self) -> usize {
        match &self.rows {
            Rows::Ready(data) => data.rows.len(),
            _ => 0,
        }
    }
    pub fn step_row(&mut self, delta: isize) {
        self.position.row = self
            .position
            .row
            .saturating_add_signed(delta)
            .min(self.row_count().saturating_sub(1));
    }
    pub fn step_field(&mut self, delta: i64, visible: usize) {
        if self.row_count() == 0 {
            return;
        }
        let total = self
            .tables()
            .get(self.selection.table)
            .map_or(0, |t| t.columns.len());
        let p = &mut self.position;
        p.field = p
            .field
            .saturating_add_signed(delta as isize)
            .min(total.saturating_sub(1));
        Selection::reveal(&mut p.first_field, p.field, total, visible);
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
        if self.selection.table != index {
            self.leave_detail();
            self.focus = Focus::Tables;
            self.selection.table = index;
            self.selection.column = 0;
            self.selection.column_start = 0;
        }
        let s = &mut self.selection;
        Selection::reveal(&mut s.table_start, index, count, visible);
    }
    pub fn select_column(&mut self, index: usize, visible: usize) {
        let count = self
            .tables()
            .get(self.selection.table)
            .map_or(0, |t| t.columns.len());
        if index >= count || self.showing_detail() {
            return;
        }
        let s = &mut self.selection;
        s.column = index;
        Selection::reveal(&mut s.column_start, index, count, visible);
    }
    pub fn reflow(&mut self, left: usize, right: usize, usable: bool) {
        let total = self.tables().len();
        let n = self
            .tables()
            .get(self.selection.table)
            .map_or(0, |t| t.columns.len());
        let s = &mut self.selection;
        Selection::reveal(&mut s.table_start, s.table, total, left);
        Selection::reveal(&mut s.column_start, s.column, n, right);
        if usable && self.showing_rows() {
            self.step_field(0, right);
        } else if usable && self.showing_relationships() {
            self.step_relationship(0, right);
        }
        self.focus = self.focus(usable);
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
