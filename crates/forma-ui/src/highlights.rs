//! One debounced, cancellable query at a time for the active text tab. Source
//! is a bounded immutable snapshot on a pipe, never a project path or tempfile.
use crate::{
    bundled::Sidecar,
    definition::{Operation, MAX_FRAME_BYTES},
    lexical::{Language, Lexical, MAX_INPUT_BYTES, MAX_REPLY_BYTES},
    model::Model,
    tabs::TabId,
};
use forma_text::Document;
use forma_tools::{CommandSpec, TaskRunner};
use std::{
    path::Path,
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
#[derive(Clone, Copy)]
enum Query {
    Folds,
    Highlight,
    Symbols,
    Navigation(Operation, u32),
}
fn response(
    mode: Query,
    doc: &Document,
    language: Language,
    worker: &Path,
    current: impl Fn() -> bool,
) -> Option<(String, Vec<u8>)> {
    let supported = match mode {
        Query::Highlight => true,
        Query::Navigation(operation, _) => operation.supports(language),
        Query::Symbols | Query::Folds => language.supports_structure(),
    };
    if !supported {
        return None;
    }
    if !current() || doc.len_bytes() > MAX_INPUT_BYTES as u64 {
        return None;
    }
    let text = doc.text();
    if text.len() > MAX_INPUT_BYTES || !current() {
        return None;
    }
    let (arg, limit) = match mode {
        Query::Folds => ("folds-stdin", MAX_REPLY_BYTES),
        Query::Highlight => ("highlight-stdin", MAX_REPLY_BYTES),
        Query::Symbols => ("analyze-stdin", MAX_REPLY_BYTES),
        Query::Navigation(operation, _) => (operation.arg(), MAX_FRAME_BYTES),
    };
    let spec = CommandSpec::new(worker).args([arg, language.arg()]);
    let spec = match mode {
        Query::Navigation(_, at) => spec.arg(at.to_string()),
        _ => spec,
    };
    let spec = spec
        .cwd(worker.parent()?)
        .stdin_bytes(text.as_bytes())
        .ok()?
        .capture_limit(limit)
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
    let worker = Sidecar::Language.installed()?;
    response(Query::Symbols, doc, language, &worker, current)
}
pub(super) fn local_navigation(
    doc: &Document,
    language: Language,
    operation: Operation,
    at: u32,
    current: &impl Fn() -> bool,
) -> Option<(String, Vec<u8>)> {
    if !operation.supports(language)
        || !current()
        || u64::from(at) > doc.len_bytes()
        || doc.path().and_then(Language::for_structure_path) != Some(language)
    {
        return None;
    }
    let worker = Sidecar::Language.installed()?;
    response(
        Query::Navigation(operation, at),
        doc,
        language,
        &worker,
        current,
    )
}
pub(super) fn analyze_folds(
    doc: &Document,
    language: Language,
    current: impl Fn() -> bool,
) -> Option<crate::folding::FoldMap> {
    let worker = Sidecar::Language.installed()?;
    let (src, bytes) = response(Query::Folds, doc, language, &worker, &current)?;
    if !current() {
        return None;
    }
    crate::folding::FoldMap::parse_json(language, &src, &bytes).ok()
}
fn drive(shared: Arc<Shared>, notify: Notify) {
    let worker = Sidecar::Language.installed();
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
    let value = Sidecar::Language
        .installed()
        .and_then(|w| execute(&m.doc, k.language, &w, || true));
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
    fn definition_transport_refuses_other_languages_before_work() {
        let doc = Document::from_bytes(b"def f(x): return x").unwrap();
        for language in [
            Language::JavaScript,
            Language::TypeScript,
            Language::C,
            Language::Cpp,
        ] {
            assert!(response(
                Query::Navigation(Operation::Definition, 17),
                &doc,
                language,
                Path::new("not an installed worker"),
                || panic!("wrong language reached transport work"),
            )
            .is_none());
        }
    }

    #[test]
    fn next_use_rejects_all_non_python_modes_before_read_or_launch() {
        let doc = Document::from_bytes(b"def f(x): return x").unwrap();
        for language in [
            Language::Rust,
            Language::JavaScript,
            Language::TypeScript,
            Language::C,
            Language::Cpp,
        ] {
            assert!(response(
                Query::Navigation(Operation::NextPythonUse, 17),
                &doc,
                language,
                Path::new("not an installed worker"),
                || panic!("wrong language reached transport work"),
            )
            .is_none());
        }
    }

    #[test]
    fn no_worker_is_taken_from_project_or_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let e = dir.path().join("ide");
        std::fs::write(&e, b"synthetic-app").unwrap();
        assert!(Sidecar::Language.at(&e).is_none());
        #[cfg(unix)]
        {
            let elsewhere = dir.path().join("untrusted");
            std::fs::write(&elsewhere, b"synthetic-not-a-program").unwrap();
            std::os::unix::fs::symlink(&elsewhere, dir.path().join("forma-lang")).unwrap();
            assert!(Sidecar::Language.at(&e).is_none());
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

    #[test]
    fn lexical_only_models_and_language_changes_retire_stale_replies() {
        let dir = tempfile::tempdir().unwrap();
        let mut m = Model::new();
        let now = Instant::now();
        let mut hub = Hub::new(|_| {});
        let mut old = None;
        for (name, language) in [
            ("demo.js", Language::JavaScript),
            ("demo.ts", Language::TypeScript),
            ("demo.c", Language::C),
            ("demo.cpp", Language::Cpp),
        ] {
            let file = dir.path().join(name);
            std::fs::write(&file, b"const x = 1;\n").unwrap();
            m.doc = Document::open(&file).unwrap();
            hub.observe(1, &m, now);
            let key = Key::model(1, &m).unwrap();
            assert_eq!(key.language, language);
            assert_eq!(m.fold_revision().language, None);
            for query in [Query::Folds, Query::Symbols] {
                assert!(response(query, &m.doc, language, &file, || panic!(
                    "unsupported structural request passed its early guard"
                ))
                .is_none());
            }
            if let Some(reply) = old.take() {
                assert!(!hub.apply(reply, 1, &m, now));
            } else {
                old = Some(Reply {
                    key,
                    epoch: hub.epoch,
                    result: None,
                });
            }
            assert_eq!(hub.view(1, &m).state, State::Pending);
        }
        for name in ["view.tsx", "lower.h", "upper.H", "ambiguous.C"] {
            let plain_file = dir.path().join(name);
            std::fs::write(&plain_file, b"const x = 1;\n").unwrap();
            m.doc = Document::open(&plain_file).unwrap();
            hub.observe(1, &m, now);
            assert_eq!(hub.view(1, &m).state, State::None, "{name}");
            assert!(hub.view(1, &m).lexical.is_none(), "{name}");
        }
    }
}
