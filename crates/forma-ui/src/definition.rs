//! An explicit local-definition request against one immutable text snapshot.
//! Structural analysis stays in the already-installed language worker.
use crate::{
    highlights,
    lexical::{Language, MAX_INPUT_BYTES},
    model::{Cmd, Lang, Model},
    tabs::TabId,
};
use forma_text::Document;
use serde::Deserialize;
use std::{
    ops::Range,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Condvar, Mutex,
    },
    thread::{self, JoinHandle},
};

pub(super) const MAX_FRAME_BYTES: usize = 4096;
const COORDS: &str = "normalized-utf8-bytes;half-open";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Key {
    tab: TabId,
    generation: u64,
    cursor: u32,
    anchor: u32,
    bytes: u32,
    language: Language,
}
impl Key {
    pub fn model(tab: TabId, m: &Model) -> Option<Self> {
        let bytes = m.doc.len_bytes();
        let language = m.doc.path().and_then(Language::for_structure_path)?;
        let command = match language {
            Language::Python => Cmd::LocalDefinition,
            Language::Rust => Cmd::RustLocalDefinition,
            _ => return None,
        };
        if !m.can(command) || bytes > MAX_INPUT_BYTES as u64 || m.cursor > bytes || m.anchor > bytes
        {
            return None;
        }
        Some(Self {
            tab,
            generation: m.generation,
            cursor: m.cursor as u32,
            anchor: m.anchor as u32,
            bytes: bytes as u32,
            language,
        })
    }

    pub fn language(self) -> Language {
        self.language
    }

    fn query(self) -> u32 {
        self.cursor.min(self.anchor)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Ticket {
    serial: u64,
    key: Key,
}
#[derive(Default)]
struct Gate {
    serial: u64,
    pending: Option<Ticket>,
}
impl Gate {
    fn issue(&mut self, key: Key) -> Option<Ticket> {
        self.serial = self.serial.checked_add(1)?;
        let ticket = Ticket {
            serial: self.serial,
            key,
        };
        self.pending = Some(ticket);
        Some(ticket)
    }
    fn stale(&self, active: Option<Key>) -> bool {
        self.pending
            .is_some_and(|ticket| active != Some(ticket.key))
    }
    fn consume(&mut self, active: Option<Key>, ticket: Ticket) -> bool {
        if self.pending != Some(ticket) || active != Some(ticket.key) {
            return false;
        }
        self.pending = None;
        true
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
struct Span {
    start: u32,
    end: u32,
}
impl Span {
    fn valid(self, source: &str) -> bool {
        self.start < self.end
            && source.is_char_boundary(self.start as usize)
            && source.is_char_boundary(self.end as usize)
    }
    fn contains(self, inner: Span) -> bool {
        self.start <= inner.start && inner.end <= self.end
    }
    fn whole_identifier(self, source: &str) -> Option<&str> {
        let (a, b) = (self.start as usize, self.end as usize);
        let id = source.get(a..b)?;
        let mut bytes = id.bytes();
        if !bytes
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
            || !bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
            || source[..a]
                .chars()
                .next_back()
                .is_some_and(unicode_ident::is_xid_continue)
            || source[b..]
                .chars()
                .next()
                .is_some_and(unicode_ident::is_xid_continue)
        {
            return None;
        }
        Some(id)
    }

    fn rust_identifier(self, source: &str) -> Option<&str> {
        let name = self.whole_identifier(source)?;
        let head = source[..self.start as usize].trim_end();
        let tail = source[self.end as usize..].trim_start();
        if !matches!(name.as_bytes()[0], b'a'..=b'z' | b'_')
            || matches!(name, "_" | "gen" | "self" | "super" | "crate")
            || head.ends_with(['#', '.', ':'])
            || tail.starts_with("::")
            || (tail.starts_with('!') && !tail.starts_with("!="))
        {
            return None;
        }
        Some(name)
    }

    fn has_explicit_mut(self, source: &str) -> bool {
        let head = &source[..self.start as usize];
        let before = head.trim_end_matches([' ', '\t', '\n']);
        before.len() < head.len()
            && before.strip_suffix("mut").is_some_and(|prefix| {
                !prefix
                    .chars()
                    .next_back()
                    .is_some_and(|c| c == '#' || unicode_ident::is_xid_continue(c))
            })
    }
}
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Parameter,
    Assignment,
}
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(super) enum Reason {
    NotAReference,
    NoLocalBinding,
    AmbiguousBinding,
    BeforeBinding,
    UnsupportedScope,
    ParseError,
}
#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
enum Answer {
    Found {
        reference: Span,
        definition: Span,
        scope: Span,
        binding: Kind,
    },
    NotFound {
        reason: Reason,
    },
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Frame<'a> {
    schema_version: u8,
    language: &'a str,
    coordinate_system: &'a str,
    source_bytes: u32,
    query_byte: u32,
    result: Answer,
}

#[derive(Debug, Eq, PartialEq)]
pub(super) enum Outcome {
    Jump(Range<u64>),
    Refused(Reason),
    Unavailable,
}
impl Outcome {
    pub fn note(&self, l: Lang, language: Language) -> Option<&'static str> {
        if language == Language::Rust {
            return Some(match self {
                Self::Jump(_) => return None,
                Self::Refused(Reason::NotAReference) => l.t(
                    "Place the caret in a Rust name use or select the whole name",
                    "Поставьте курсор внутри используемого имени Rust или выделите имя целиком",
                    "将光标置于 Rust 名称的使用处，或选中整个名称",
                ),
                Self::Refused(Reason::NoLocalBinding | Reason::BeforeBinding) => l.t(
                    "No earlier explicit mut binding for this name",
                    "Нет предшествующей явной mut-привязки с этим именем",
                    "未找到同名的较早显式 mut 绑定",
                ),
                Self::Refused(Reason::AmbiguousBinding) => l.t(
                    "More than one Rust binding for this name",
                    "В Rust найдено несколько привязок с этим именем",
                    "此名称有多个 Rust 绑定",
                ),
                Self::Refused(Reason::UnsupportedScope) => l.t(
                    "Only explicit mut bindings in simple top-level Rust functions are supported",
                    "Поддерживаются только явные mut-привязки в простых функциях верхнего уровня Rust",
                    "仅支持简单 Rust 顶层函数中的显式 mut 绑定",
                ),
                Self::Refused(Reason::ParseError) => l.t(
                    "Fix the Rust syntax before jumping to a local binding",
                    "Исправьте синтаксис Rust перед переходом к локальной привязке",
                    "跳转到本地绑定前，请修正 Rust 语法",
                ),
                Self::Unavailable => l.t(
                    "Explicit Rust local binding unavailable",
                    "Переход к явной локальной привязке Rust недоступен",
                    "Rust 显式本地绑定不可用",
                ),
            });
        }
        if language != Language::Python {
            return None;
        }
        Some(match self {
            Self::Jump(_) => return None,
            Self::Refused(Reason::NotAReference) => l.t(
                "Place the caret inside a Python name or select the whole name",
                "Поставьте курсор внутри имени Python или выделите имя целиком",
                "将光标置于 Python 名称内，或选择整个名称",
            ),
            Self::Refused(Reason::NoLocalBinding | Reason::BeforeBinding) => l.t(
                "No earlier local definition for this name",
                "У этого имени нет предшествующего локального определения",
                "此名称没有更早的本地定义",
            ),
            Self::Refused(Reason::AmbiguousBinding) => l.t(
                "More than one local binding for this name",
                "У этого имени несколько локальных привязок",
                "此名称有多个本地绑定",
            ),
            Self::Refused(Reason::UnsupportedScope) => l.t(
                "Local definition supports simple Python functions only",
                "Переход поддерживается только в простых функциях Python",
                "本地定义仅支持简单的 Python 函数",
            ),
            Self::Refused(Reason::ParseError) => l.t(
                "Fix the Python syntax before jumping to a local definition",
                "Исправьте синтаксис Python перед переходом к определению",
                "跳转到本地定义前，请修正 Python 语法",
            ),
            Self::Unavailable => l.t(
                "Python local definition unavailable",
                "Локальное определение Python недоступно",
                "Python 本地定义不可用",
            ),
        })
    }
}

fn read(key: Key, normalized: &str, data: &[u8]) -> Option<Outcome> {
    if normalized.len() > MAX_INPUT_BYTES
        || data.len() > MAX_FRAME_BYTES
        || normalized.len() != key.bytes as usize
        || normalized.starts_with('\u{feff}')
        || normalized.contains('\r')
        || !normalized.is_char_boundary(key.cursor as usize)
        || !normalized.is_char_boundary(key.anchor as usize)
    {
        return None;
    }
    let wire: Frame<'_> = serde_json::from_slice(data).ok()?;
    if wire.schema_version != 1
        || wire.language != key.language.arg()
        || wire.coordinate_system != COORDS
        || wire.source_bytes != key.bytes
        || wire.query_byte != key.query()
    {
        return None;
    }
    let (reference, definition, scope) = match wire.result {
        Answer::NotFound { reason } => return Some(Outcome::Refused(reason)),
        Answer::Found {
            reference,
            definition,
            scope,
            binding: Kind::Parameter | Kind::Assignment,
        } => (reference, definition, scope),
    };
    if !scope.valid(normalized)
        || !reference.valid(normalized)
        || !definition.valid(normalized)
        || !scope.contains(reference)
        || !scope.contains(definition)
        || reference.start > wire.query_byte
        || wire.query_byte >= reference.end
        || definition.end > reference.start
    {
        return None;
    }
    let scope_text = normalized.get(scope.start as usize..scope.end as usize)?;
    match key.language {
        Language::Python => {
            if scope_text
                .strip_prefix("def")?
                .chars()
                .next()
                .is_none_or(unicode_ident::is_xid_continue)
            {
                return None;
            }
            if definition.whole_identifier(normalized)? != reference.whole_identifier(normalized)? {
                return None;
            }
        }
        Language::Rust => {
            if scope_text
                .strip_prefix("fn")?
                .chars()
                .next()
                .is_none_or(unicode_ident::is_xid_continue)
                || normalized[..scope.start as usize]
                    .chars()
                    .next_back()
                    .is_some_and(unicode_ident::is_xid_continue)
                || !scope_text.ends_with('}')
                || !definition.has_explicit_mut(normalized)
                || definition.rust_identifier(normalized)?
                    != reference.rust_identifier(normalized)?
            {
                return None;
            }
        }
        _ => return None,
    }
    if key.cursor != key.anchor
        && (reference.start != key.query() || reference.end != key.cursor.max(key.anchor))
    {
        return Some(Outcome::Refused(Reason::NotAReference));
    }
    Some(Outcome::Jump(
        u64::from(definition.start)..u64::from(definition.end),
    ))
}

pub(super) struct Reply {
    ticket: Ticket,
    outcome: Outcome,
}
struct Request {
    ticket: Ticket,
    doc: Document,
}
#[derive(Default)]
struct Slot {
    stop: bool,
    latest: Option<Request>,
}
#[derive(Default)]
struct Shared {
    active: AtomicU64,
    slot: Mutex<Slot>,
    ready: Condvar,
}
type Notify = Box<dyn Fn(Reply) + Send>;

pub(super) struct Jobs {
    gate: Gate,
    shared: Arc<Shared>,
    worker: Option<JoinHandle<()>>,
    notify: Option<Notify>,
}
impl Jobs {
    pub fn new(notify: impl Fn(Reply) + Send + 'static) -> Self {
        Self {
            gate: Gate::default(),
            shared: Arc::default(),
            worker: None,
            notify: Some(Box::new(notify)),
        }
    }

    pub fn pending(&self) -> bool {
        self.gate.pending.is_some()
    }

    pub fn start(&mut self, key: Key, doc: Document) -> bool {
        self.cancel();
        if self.worker.is_none() {
            let Some(notify) = self.notify.take() else {
                return false;
            };
            let shared = Arc::clone(&self.shared);
            let Ok(handle) = thread::Builder::new()
                .name("forma-local-definition".into())
                .spawn(move || drive(shared, notify))
            else {
                return false;
            };
            self.worker = Some(handle);
        }
        let Some(ticket) = self.gate.issue(key) else {
            return false;
        };
        let mut slot = self.shared.slot.lock().unwrap_or_else(|e| e.into_inner());
        self.shared.active.store(ticket.serial, Ordering::Release);
        slot.latest = Some(Request { ticket, doc });
        self.shared.ready.notify_one();
        true
    }

    pub fn cancel(&mut self) {
        if self.gate.pending.take().is_none() {
            return;
        }
        self.shared.active.store(0, Ordering::Release);
        self.shared
            .slot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .latest = None;
    }

    pub fn observe(&mut self, active: Option<Key>) {
        if self.gate.stale(active) {
            self.cancel();
        }
    }

    pub fn accept(&mut self, active: Option<Key>, reply: Reply) -> Option<(Language, Outcome)> {
        self.observe(active);
        if !self.gate.consume(active, reply.ticket) {
            return None;
        }
        self.shared.active.store(0, Ordering::Release);
        Some((reply.ticket.key.language, reply.outcome))
    }
}
impl Drop for Jobs {
    fn drop(&mut self) {
        self.cancel();
        {
            let mut slot = self.shared.slot.lock().unwrap_or_else(|e| e.into_inner());
            slot.stop = true;
        }
        self.shared.ready.notify_all();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn drive(shared: Arc<Shared>, notify: Notify) {
    loop {
        let request = {
            let mut slot = shared.slot.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if slot.stop {
                    return;
                }
                if let Some(request) = slot.latest.take() {
                    break request;
                }
                slot = shared.ready.wait(slot).unwrap_or_else(|e| e.into_inner());
            }
        };
        let t = request.ticket;
        let current = || t.serial == shared.active.load(Ordering::Acquire);
        let outcome =
            highlights::local_definition(&request.doc, t.key.language, t.key.query(), &current)
                .and_then(|(source, output)| read(t.key, &source, &output))
                .unwrap_or(Outcome::Unavailable);
        if current() {
            notify(Reply { ticket: t, outcome });
        }
    }
}

#[cfg(test)]
mod tests;
