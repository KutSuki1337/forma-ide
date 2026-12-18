//! One debounced, cancellable query at a time for the active text tab. Source
//! is a bounded immutable snapshot on a pipe, never a project path or tempfile.
use crate::{
    lexical::{Language, Lexical, MAX_INPUT_BYTES, MAX_REPLY_BYTES},
    model::Model,
    tabs::TabId,
};
use forma_text::Document;
use forma_tools::{CommandSpec, TaskRunner};
use std::{
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Condvar, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
const DEBOUNCE: Duration = Duration::from_millis(95);
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Key {
    tab: TabId,
    generation: u64,
    language: Language,
    large: bool,
}
impl Key {
    fn model(tab: TabId, m: &Model) -> Option<Self> {
        if m.page.is_some() {
            return None;
        }
        Some(Self {
            tab,
            generation: m.generation,
            language: Language::for_path(m.doc.path()?)?,
            large: m.doc.len_bytes() > MAX_INPUT_BYTES as u64,
        })
    }
}
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum State {
    None,
    Pending,
    Ready,
    Partial,
    Unavailable,
    Large,
}
#[derive(Clone, Copy)]
pub struct Paint<'a> {
    pub lexical: Option<&'a Lexical>,
    pub state: State,
}
struct Request {
    key: Key,
    epoch: u64,
    doc: Document,
}
pub struct Reply {
    key: Key,
    epoch: u64,
    result: Option<Lexical>,
}
type Notify = Box<dyn Fn(Reply) + Send + 'static>;
#[derive(Default)]
struct Slot {
    stop: bool,
    latest: Option<Request>,
}
struct Shared {
    slot: Mutex<Slot>,
    wake: Condvar,
    epoch: AtomicU64,
}
impl Default for Shared {
    fn default() -> Self {
        Self {
            slot: Mutex::new(Slot::default()),
            wake: Condvar::new(),
            epoch: AtomicU64::new(0),
        }
    }
}
fn worker_at(executable: &Path) -> Option<PathBuf> {
    // Bundled companion only. Never resolve a program through PATH, the open
    // project, an environment override, or a filename supplied by the source.
    let executable = executable.canonicalize().ok()?;
    let dir = executable.parent()?;
    let worker = dir.join(format!("forma-lang{}", std::env::consts::EXE_SUFFIX));
    let info = std::fs::symlink_metadata(&worker).ok()?;
    if !info.file_type().is_file() || worker.canonicalize().ok()?.parent() != Some(dir) {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let owner = std::fs::metadata(&executable).ok()?.uid();
        let parent = std::fs::metadata(dir).ok()?;
        if info.uid() != owner
            || info.mode() & 0o111 == 0
            || info.mode() & 0o022 != 0
            || parent.mode() & 0o022 != 0
            || parent.uid() != owner
        {
            return None;
        }
    }
    Some(worker)
}
fn installed() -> Option<PathBuf> {
    worker_at(&std::env::current_exe().ok()?)
}
#[derive(Clone, Copy)]
enum Query {
    Folds,
    Highlight,
    Symbols,
}
fn response(
    mode: Query,
    doc: &Document,
    language: Language,
    worker: &Path,
    current: impl Fn() -> bool,
) -> Option<(String, Vec<u8>)> {
    if !current() || doc.len_bytes() > MAX_INPUT_BYTES as u64 {
        return None;
    }
    let text = doc.text();
    if text.len() > MAX_INPUT_BYTES || !current() {
        return None;
    }
    let spec = CommandSpec::new(worker)
        .args([
            match mode {
                Query::Folds => "folds-stdin",
                Query::Highlight => "highlight-stdin",
                Query::Symbols => "analyze-stdin",
            },
            language.arg(),
        ])
        .cwd(worker.parent()?)
        .stdin_bytes(text.as_bytes())
        .ok()?
        .capture_limit(MAX_REPLY_BYTES)
        .timeout(Duration::from_secs(4));
    let h = TaskRunner::new(1).start(spec).ok()?;
    let result = loop {
        if !current() {
            h.cancel();
            let _ = h.wait();
            return None;
        }
        if let Some(r) = h.try_result().ok()? {
            break r;
        }
        // Previews have no meaning until a complete JSON frame is validated.
        for _ in 0..16 {
            if h.try_event().is_none() {
                break;
            }
        }
        thread::sleep(Duration::from_millis(6));
    };
    if !current()
        || !result.success()
        || result.stdin_written != text.len()
        || result.stdin_closed_early
        || result.stdout_truncated
        || result.stderr_truncated
    {
        return None;
    }
    Some((text, result.stdout))
}
fn execute(
    doc: &Document,
    language: Language,
    worker: &Path,
    current: impl Fn() -> bool,
) -> Option<Lexical> {
    let (text, bytes) = response(Query::Highlight, doc, language, worker, current)?;
    Lexical::parse_json(language, &text, &bytes).ok()
}
pub(super) fn analyze_symbols(
    doc: &Document,
    language: Language,
    current: impl Fn() -> bool,
) -> Option<(String, Vec<u8>)> {
    let worker = installed()?;
    response(Query::Symbols, doc, language, &worker, current)
}
pub(super) fn analyze_folds(
    doc: &Document,
    language: Language,
    current: impl Fn() -> bool,
) -> Option<crate::folding::FoldMap> {
    let worker = installed()?;
    let (src, bytes) = response(Query::Folds, doc, language, &worker, &current)?;
    if !current() {
        return None;
    }
    crate::folding::FoldMap::parse_json(language, &src, &bytes).ok()
}
fn drive(shared: Arc<Shared>, notify: Notify) {
    let worker = installed();
    loop {
        let r = {
            let mut lock = shared.slot.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if lock.stop {
                    return;
                }
                if let Some(r) = lock.latest.take() {
                    break r;
                }
                lock = shared.wake.wait(lock).unwrap_or_else(|e| e.into_inner());
            }
        };
        let current = || shared.epoch.load(Ordering::Acquire) == r.epoch;
        if !current() {
            continue;
        }
        let result = worker
            .as_deref()
            .and_then(|w| execute(&r.doc, r.key.language, w, current));
        if current() {
            notify(Reply {
                key: r.key,
                epoch: r.epoch,
                result,
            });
        }
    }
}
/// Compute for an explicitly requested offscreen export. Ordinary redraws never
/// synchronously invoke this. Missing, invalid and oversized inputs stay plain.
pub fn for_export(m: &Model) -> (Option<Lexical>, State) {
    let Some(k) = Key::model(1, m) else {
        return (None, State::None);
    };
    if k.large {
        return (None, State::Large);
    }
    let value = installed().and_then(|w| execute(&m.doc, k.language, &w, || true));
    let state = state_of(value.as_ref());
    (value, state)
}
fn state_of(v: Option<&Lexical>) -> State {
    match v {
        Some(v) if v.complete() => State::Ready,
        Some(_) => State::Partial,
        None => State::Unavailable,
    }
}
pub struct Hub {
    key: Option<Key>,
    epoch: u64,
    state: State,
    cache: Option<Lexical>,
    deadline: Option<Instant>,
    shared: Arc<Shared>,
    notify: Option<Notify>,
    worker: Option<JoinHandle<()>>,
}
impl Hub {
    pub fn new(notify: impl Fn(Reply) + Send + 'static) -> Self {
        Self {
            key: None,
            epoch: 0,
            state: State::None,
            cache: None,
            deadline: None,
            shared: Arc::default(),
            notify: Some(Box::new(notify)),
            worker: None,
        }
    }
    pub fn observe(&mut self, tab: TabId, m: &Model, now: Instant) {
        let next = Key::model(tab, m);
        if next == self.key {
            return;
        }
        self.key = next;
        self.epoch = self.epoch.wrapping_add(1);
        self.shared.epoch.store(self.epoch, Ordering::Release);
        self.shared
            .slot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .latest = None;
        self.cache = None;
        self.deadline = None;
        self.state = match next {
            None => State::None,
            Some(k) if k.large => State::Large,
            Some(_) => {
                self.deadline = Some(now + DEBOUNCE);
                State::Pending
            }
        };
    }
    pub fn tick(&mut self, tab: TabId, m: &Model, now: Instant) -> bool {
        self.observe(tab, m, now);
        if self.deadline.is_none_or(|d| now < d) {
            return false;
        }
        self.deadline = None;
        let Some(key) = self.key else {
            return false;
        };
        if self.worker.is_none() {
            let Some(notify) = self.notify.take() else {
                self.state = State::Unavailable;
                return true;
            };
            let shared = self.shared.clone();
            match thread::Builder::new()
                .name("forma-language-requests".into())
                .spawn(move || drive(shared, notify))
            {
                Ok(h) => self.worker = Some(h),
                Err(_) => {
                    self.state = State::Unavailable;
                    return true;
                }
            }
        }
        self.shared
            .slot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .latest = Some(Request {
            key,
            epoch: self.epoch,
            doc: m.doc.clone(),
        });
        self.shared.wake.notify_one();
        false
    }
    pub fn apply(&mut self, r: Reply, tab: TabId, m: &Model, now: Instant) -> bool {
        self.observe(tab, m, now);
        if Some(r.key) != self.key || r.epoch != self.epoch {
            return false;
        }
        self.state = state_of(r.result.as_ref());
        self.cache = r.result;
        true
    }
    pub fn view(&self, tab: TabId, m: &Model) -> Paint<'_> {
        let k = Key::model(tab, m);
        if k != self.key {
            return Paint {
                lexical: None,
                state: match k {
                    None => State::None,
                    Some(k) if k.large => State::Large,
                    Some(_) => State::Pending,
                },
            };
        }
        Paint {
            lexical: self.cache.as_ref(),
            state: self.state,
        }
    }
    pub fn deadline(&self) -> Option<Instant> {
        self.deadline
    }
}
impl Drop for Hub {
    fn drop(&mut self) {
        self.shared.epoch.fetch_add(1, Ordering::AcqRel);
        {
            let mut lock = self.shared.slot.lock().unwrap_or_else(|e| e.into_inner());
            lock.stop = true;
            lock.latest = None;
        }
        self.shared.wake.notify_all();
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn no_worker_is_taken_from_project_or_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let e = dir.path().join("ide");
        std::fs::write(&e, b"synthetic-app").unwrap();
        assert!(worker_at(&e).is_none());
        #[cfg(unix)]
        {
            let elsewhere = dir.path().join("untrusted");
            std::fs::write(&elsewhere, b"synthetic-not-a-program").unwrap();
            std::os::unix::fs::symlink(&elsewhere, dir.path().join("forma-lang")).unwrap();
            assert!(worker_at(&e).is_none());
        }
    }
    #[test]
    fn late_reply_not_applied_after_edit_or_away_and_back() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.py");
        std::fs::write(&p, b"x=1").unwrap();
        let mut m = Model::new();
        m.doc = Document::open(&p).unwrap();
        let now = Instant::now();
        let mut h = Hub::new(|_| {});
        h.observe(1, &m, now);
        let k = h.key.unwrap();
        let epoch = h.epoch;
        m.insert("#");
        assert!(!h.apply(
            Reply {
                key: k,
                epoch,
                result: None
            },
            1,
            &m,
            now
        ));
        let k = h.key.unwrap();
        let epoch = h.epoch;
        h.observe(2, &m, now);
        h.observe(1, &m, now);
        assert!(!h.apply(
            Reply {
                key: k,
                epoch,
                result: None
            },
            1,
            &m,
            now
        ));
        assert_eq!(h.view(1, &m).state, State::Pending);
    }
}
