//! Explicit literal project preview. Never sends a literal in argv, requests
//! file contents from the helper, or reopens any returned path.
use crate::{bundled::Sidecar, db_schema, model::Lang, tabs::TabId};
use forma_tools::{CommandSpec, RunResult, TaskRunner};
use serde::Deserialize;
use std::{
    cmp::Ordering as Compare,
    ffi::OsStr,
    path::{Component, Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Condvar, Mutex,
    },
    thread::{self, JoinHandle},
    time::Duration,
};
pub const MAX_LITERAL: usize = 1024;
const MAX_ENTRIES: u32 = 4096;
const MAX_FILE: u64 = 4 * 1024 * 1024;
const MAX_BYTES: u64 = 32 * 1024 * 1024;
const MAX_MATCHES: usize = 1024;
// Up to 1024 paths of up to 1024 bytes each, with JSON quote escaping
// and five bounded numeric coordinates. Anything larger is not this wire.
const MAX_FRAME: usize = 9 * 256 * 1024;
const DEADLINE: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(6);

pub fn literal(s: &str) -> bool {
    !s.is_empty() && s.len() <= MAX_LITERAL && !s.contains(['\n', '\r', '\0'])
}
pub fn directory(s: &str) -> Option<PathBuf> {
    crate::terminal_panel::path(s).filter(|path| {
        path.file_name().is_some()
            && !path.components().any(|c| matches!(c, Component::ParentDir))
            && path
                .components()
                .filter(|c| matches!(c, Component::Normal(_)))
                .count()
                <= 128
    })
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Failure {
    Missing,
    Folder,
    Failed,
    Timeout,
    Limits,
    Protocol,
}
impl Failure {
    pub fn text(self, l: Lang) -> &'static str {
        match self {
            Self::Missing => l.t(
                "Installed forma-search helper is missing or not trusted.",
                "Штатный помощник forma-search не найден или не доверен.",
                "找不到可信的已安装 forma-search 助手。",
            ),
            Self::Folder => l.t(
                "Choose a readable, absolute folder without symbolic links.",
                "Выберите доступную папку: абсолютный путь без символических ссылок.",
                "请选择可读取的绝对目录，路径中不能含符号链接。",
            ),
            Self::Failed => l.t(
                "The local search could not finish. No results were opened.",
                "Локальный поиск не завершён. Результаты не открыты.",
                "本地搜索未能完成，未打开任何结果。",
            ),
            Self::Timeout => l.t(
                "Search timed out. Narrow the folder and retry.",
                "Время поиска истекло. Выберите более узкую папку.",
                "搜索超时，请缩小目录范围后重试。",
            ),
            Self::Limits => l.t(
                "The result exceeded its transport limit. No partial frame is shown.",
                "Результат превысил лимит передачи. Неполные данные не показаны.",
                "搜索结果超出传输限制，不显示不完整结果。",
            ),
            Self::Protocol => l.t(
                "Invalid response from forma-search. Check the installed version.",
                "Неверный ответ forma-search. Проверьте версию установки.",
                "forma-search 返回无效结果。请检查安装版本。",
            ),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Match {
    pub file: String,
    pub line: u64,
    pub column: u64,
    byte_offset: u64,
    byte_len: usize,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Report {
    format: String,
    version: u16,
    pub matches: Vec<Match>,
    pub read_files: u32,
    read_bytes: u64,
    pub skipped: u32,
    pub limited: bool,
}

fn relative(file: &str) -> bool {
    if file.is_empty() || file.len() > 1024 || file.split('/').count() > 17 {
        return false;
    }
    file.split('/').all(|c| {
        if c.is_empty()
            || c.len() > 200
            || c.starts_with('.')
            || c.chars().any(|c| c.is_control() || matches!(c, '\\' | ':'))
        {
            return false;
        }
        let c = c.to_ascii_lowercase();
        !matches!(
            c.as_str(),
            "target"
                | "node_modules"
                | "vendor"
                | "build"
                | "dist"
                | "__pycache__"
                | "credentials.json"
                | "secrets.json"
                | "id_rsa"
                | "id_ed25519"
        ) && ![".pem", ".key", ".pfx", ".p12"]
            .iter()
            .any(|suffix| c.ends_with(suffix))
    })
}

fn validate_frame(raw: &[u8], literal_len: usize) -> Result<Report, Failure> {
    if raw.len() > MAX_FRAME {
        return Err(Failure::Limits);
    }
    if !(1..=MAX_LITERAL).contains(&literal_len) {
        return Err(Failure::Protocol);
    }
    let raw = raw.strip_suffix(b"\n").ok_or(Failure::Protocol)?;
    let raw = raw.strip_suffix(b"\r").unwrap_or(raw);
    if raw.is_empty() || raw.iter().any(|b| matches!(b, b'\r' | b'\n')) {
        return Err(Failure::Protocol);
    }
    let s: Report = serde_json::from_slice(raw).map_err(|_| Failure::Protocol)?;
    if s.format != "forma-project-literal-search" || s.version != 1 {
        return Err(Failure::Protocol);
    }
    if s.matches.len() > MAX_MATCHES
        || s.read_bytes > MAX_BYTES
        || s.read_files > MAX_ENTRIES
        || s.skipped > MAX_ENTRIES
    {
        return Err(Failure::Limits);
    }
    if s.read_files + s.skipped > MAX_ENTRIES
        || literal_len as u64 * s.matches.len() as u64 > s.read_bytes
    {
        return Err(Failure::Protocol);
    }
    let mut previous: Option<&Match> = None;
    let mut file_count = 0;
    for m in &s.matches {
        if m.line == 0
            || m.column == 0
            || m.line > MAX_FILE
            || m.column > MAX_FILE
            || m.byte_len != literal_len
            || m.byte_offset
                .checked_add(literal_len as u64)
                .is_none_or(|stop| stop > MAX_FILE)
            || m.line - 1 + m.column - 1 > m.byte_offset
            || !relative(&m.file)
        {
            return Err(Failure::Protocol);
        }
        if let Some(p) = previous {
            // Traversal sorts sibling components, not slash-joined strings:
            // a/child sorts before a-.txt even though '/' > '-'.
            match p.file.split('/').cmp(m.file.split('/')) {
                Compare::Greater => return Err(Failure::Protocol),
                Compare::Less => file_count += 1,
                Compare::Equal => {
                    if (p.line, p.column) >= (m.line, m.column)
                        || p.byte_offset + literal_len as u64 > m.byte_offset
                    {
                        return Err(Failure::Protocol);
                    }
                }
            }
        } else {
            file_count = 1;
        }
        previous = Some(m);
    }
    if file_count > s.read_files {
        return Err(Failure::Protocol);
    }
    Ok(s)
}

fn validate_result(out: RunResult, bytes: usize) -> Result<Report, Failure> {
    if out.timed_out {
        return Err(Failure::Timeout);
    }
    if out.stdout_truncated || out.stderr_truncated {
        return Err(Failure::Limits);
    }
    if out.cancelled || out.signal.is_some() {
        return Err(Failure::Failed);
    }
    if out.exit_code == Some(1) && out.stdout.is_empty() {
        // Classify only the exact machine-owned CLI error classes. No raw
        // stderr, paths, or supplied input are forwarded into UI or logs.
        let stderr = out.stderr.strip_suffix(b"\n").unwrap_or(&out.stderr);
        let stderr = stderr.strip_suffix(b"\r").unwrap_or(stderr);
        let kind = stderr
            .strip_prefix(b"forma-search: local search failed (")
            .and_then(|s| s.strip_suffix(b"); see --help"));
        return Err(
            if matches!(
                kind,
                Some(
                    b"InvalidInput"
                        | b"NotFound"
                        | b"NotADirectory"
                        | b"PermissionDenied"
                        | b"FilesystemLoop"
                )
            ) {
                Failure::Folder
            } else if kind.is_some() {
                Failure::Failed
            } else {
                Failure::Protocol
            },
        );
    }
    if !out.success()
        || !out.stderr.is_empty()
        || out.stdin_written != bytes
        || out.stdin_closed_early
    {
        return Err(Failure::Protocol);
    }
    validate_frame(&out.stdout, bytes)
}

fn execute(
    path: &Path,
    needle: String,
    worker: &Path,
    current: impl Fn() -> bool,
) -> Result<Report, Failure> {
    if !current() {
        return Err(Failure::Failed);
    }
    let bytes = needle.len();
    let cwd = worker.parent().ok_or(Failure::Missing)?;
    let cmd = CommandSpec::new(worker)
        .args([OsStr::new("--literal-stdin"), path.as_os_str()])
        .cwd(cwd)
        .stdin_bytes(needle.as_bytes())
        .map_err(|_| Failure::Protocol)?
        .capture_limit(MAX_FRAME)
        .timeout(DEADLINE);
    drop(needle);
    let task = TaskRunner::new(1).start(cmd).map_err(|_| Failure::Failed)?;
    loop {
        if !current() {
            task.cancel();
            let _ = task.wait();
            return Err(Failure::Failed);
        }
        if let Some(out) = task.try_result().map_err(|_| Failure::Failed)? {
            return validate_result(out, bytes);
        }
        for _ in 0..8 {
            if task.try_event().is_none() {
                break;
            }
        }
        thread::sleep(POLL);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Key {
    tab: TabId,
    epoch: u64,
}
struct Work {
    key: Key,
    directory: PathBuf,
    needle: String,
}
pub struct Reply {
    key: Key,
    result: Result<Report, Failure>,
}
#[derive(Default)]
struct Slot {
    latest: Option<Work>,
    stop: bool,
}
#[derive(Default)]
struct Shared {
    epoch: AtomicU64,
    slot: Mutex<Slot>,
    wake: Condvar,
}
type Notify = Box<dyn Fn(Reply) + Send + 'static>;
fn worker(shared: Arc<Shared>, notify: Notify) {
    loop {
        let work = {
            let mut slot = shared.slot.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if slot.stop {
                    return;
                }
                if let Some(job) = slot.latest.take() {
                    break job;
                }
                slot = shared.wake.wait(slot).unwrap_or_else(|e| e.into_inner());
            }
        };
        let current = || shared.epoch.load(Ordering::Acquire) == work.key.epoch;
        if !current() {
            continue;
        }
        let result = Sidecar::Search
            .installed()
            .ok_or(Failure::Missing)
            .and_then(|path| execute(&work.directory, work.needle, &path, current));
        if current() {
            notify(Reply {
                key: work.key,
                result,
            });
        }
    }
}

#[derive(Default)]
pub enum State {
    #[default]
    Closed,
    Pending,
    Ready(Report),
    Failed(Failure),
}
pub struct Panel {
    key: Option<Key>,
    shared: Arc<Shared>,
    worker: Option<JoinHandle<()>>,
    callback: Option<Notify>,
    pub state: State,
    pub directory: Option<PathBuf>,
    pub rejected_input: bool,
    pub folder_label: String,
    pub selected: usize,
    pub top: usize,
}
impl Panel {
    pub fn new(notify: impl Fn(Reply) + Send + 'static) -> Self {
        Self {
            key: None,
            shared: Arc::default(),
            worker: None,
            callback: Some(Box::new(notify)),
            state: State::Closed,
            directory: None,
            rejected_input: false,
            folder_label: String::new(),
            selected: 0,
            top: 0,
        }
    }
    pub fn start(&mut self, tab: TabId, path: PathBuf, needle: String) {
        self.close();
        self.folder_label = path
            .file_name()
            .and_then(OsStr::to_str)
            .map(db_schema::display)
            .unwrap_or_default();
        if self.worker.is_none() {
            let Some(callback) = self.callback.take() else {
                self.state = State::Failed(Failure::Failed);
                return;
            };
            let shared = Arc::clone(&self.shared);
            match thread::Builder::new()
                .name("forma-project-preview".into())
                .spawn(move || worker(shared, callback))
            {
                Ok(w) => self.worker = Some(w),
                Err(_) => {
                    self.state = State::Failed(Failure::Failed);
                    return;
                }
            }
        }
        let key = Key {
            tab,
            epoch: self.shared.epoch.load(Ordering::Acquire),
        };
        self.key = Some(key);
        self.state = State::Pending;
        self.shared
            .slot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .latest = Some(Work {
            key,
            directory: path,
            needle,
        });
        self.shared.wake.notify_one();
    }
    pub fn close(&mut self) {
        self.shared.epoch.fetch_add(1, Ordering::AcqRel);
        self.shared
            .slot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .latest = None;
        self.state = State::Closed;
        self.key = None;
        self.directory = None;
        self.rejected_input = false;
        self.folder_label = String::new();
        self.selected = 0;
        self.top = 0;
    }
    pub fn accept(&mut self, tab: TabId, reply: Reply) -> bool {
        if self.key != Some(reply.key)
            || tab != reply.key.tab
            || !matches!(self.state, State::Pending)
        {
            return false;
        }
        self.key = None;
        self.state = match reply.result {
            Ok(r) => State::Ready(r),
            Err(failure) => State::Failed(failure),
        };
        true
    }
    pub fn results(&self) -> &[Match] {
        if let State::Ready(r) = &self.state {
            &r.matches
        } else {
            &[]
        }
    }
    pub fn select(&mut self, index: usize, available: usize) {
        let len = self.results().len();
        if len == 0 {
            return;
        }
        self.selected = index.min(len - 1);
        let rows = available.max(1);
        self.top = self.top.min(len.saturating_sub(rows));
        if self.selected < self.top {
            self.top = self.selected;
        } else if self.selected >= self.top.saturating_add(rows) {
            self.top = (self.selected + 1).saturating_sub(rows);
        }
    }
    pub fn step(&mut self, delta: i64, available: usize) {
        self.select(
            self.selected.saturating_add_signed(delta as isize),
            available,
        );
    }
}
impl Drop for Panel {
    fn drop(&mut self) {
        self.close();
        self.shared
            .slot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .stop = true;
        self.shared.wake.notify_one();
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
    }
}

#[cfg(test)]
mod tests;
