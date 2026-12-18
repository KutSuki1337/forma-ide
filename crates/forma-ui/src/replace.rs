//! Current-buffer literal search. No filesystem, history file, subprocess or
//! global index. Only the current confirmed, exact in-memory transaction can
//! be applied; pending work is coalesced and cooperatively cancelled.
use crate::model::{Cmd, Field, Model};
use forma_text::{Document, ReplaceAllPlan, SearchDirection};
use std::ops::Range;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::thread::{self, JoinHandle};
use std::time::Duration;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Key {
    tab: u64,
    generation: u64,
}
impl Key {
    fn new(tab: u64, m: &Model) -> Self {
        Self {
            tab,
            generation: m.generation,
        }
    }
}
#[derive(Clone, Copy, Eq, PartialEq)]
pub enum Phase {
    Closed,
    Empty,
    Searching,
    Ready,
    Preparing,
    Failed,
}
#[derive(Clone, Copy)]
pub enum Note {
    None,
    Replaced(usize),
    Identical,
    Discarded,
    Stale,
    InputLimit,
}
enum Work {
    Quick(u64),
    Find {
        count: Option<usize>,
        from: u64,
        dir: SearchDirection,
        debounce: bool,
    },
    Prepare {
        replacement: String,
        expected: usize,
    },
}
struct Request {
    key: Key,
    serial: u64,
    doc: Document,
    needle: String,
    work: Work,
}
enum Value {
    Quick(Option<Range<u64>>),
    Matches(usize, Option<Range<u64>>),
    Plan(ReplaceAllPlan),
    Failed,
}
pub struct Reply {
    key: Key,
    serial: u64,
    value: Value,
}
struct Flight {
    serial: u64,
    cancel: Arc<AtomicBool>,
    handle: JoinHandle<()>,
}
pub enum Effect {
    Nothing,
    Quick(Result<Option<Range<u64>>, ()>),
    Select(Range<u64>),
    Apply(ReplaceAllPlan),
}
pub struct Panel {
    quick: Option<(u64, u64)>,
    pub needle: Field,
    pub replacement: Field,
    pub focus: Cmd,
    pub phase: Phase,
    pub count: usize,
    pub selected: Option<Range<u64>>,
    pub review: bool,
    pub note: Note,
    key: Option<Key>,
    seen: Option<String>,
    origin: u64,
    serial: u64,
    active: Option<Flight>,
    next: Option<Request>,
    send: Arc<dyn Fn(Reply) + Send + Sync>,
}
impl Panel {
    pub fn new(send: impl Fn(Reply) + Send + Sync + 'static) -> Self {
        Self {
            quick: None,
            needle: Field::default(),
            replacement: Field::default(),
            focus: Cmd::ReplaceNeedle,
            phase: Phase::Closed,
            count: 0,
            selected: None,
            review: false,
            note: Note::None,
            key: None,
            seen: None,
            origin: 0,
            serial: 0,
            active: None,
            next: None,
            send: Arc::new(send),
        }
    }
    fn cancel(&mut self) {
        if let Some(f) = &self.active {
            f.cancel.store(true, Ordering::Release);
        }
        self.next = None;
        self.serial = self.serial.wrapping_add(1);
    }
    pub fn close(&mut self) {
        if self.phase == Phase::Closed {
            return;
        }
        self.cancel();
        self.key = None;
        self.quick = None;
        self.seen = None;
        self.phase = Phase::Closed;
        self.count = 0;
        self.review = false;
        self.selected = None;
        self.note = Note::None;
        self.needle = Field::default();
        self.replacement = Field::default();
    }
    pub fn open(&mut self, tab: u64, m: &Model) {
        self.close();
        self.phase = Phase::Empty;
        self.focus = Cmd::ReplaceNeedle;
        self.key = Some(Key::new(tab, m));
        self.origin = m.range().start;
        let r = m.range();
        if !r.is_empty() && r.end - r.start <= 16_384 {
            if let Ok(v) = m.doc.slice(r) {
                if !v.contains(['\n', '\r', '\0']) {
                    self.needle.insert(&v);
                    self.needle.anchor = 0;
                }
            }
        }
    }
    pub fn quick(&mut self, tab: u64, m: &Model, needle: &str) {
        self.close();
        if needle.is_empty() || m.page.is_some() {
            return;
        }
        let key = Key::new(tab, m);
        self.phase = Phase::Searching;
        self.key = Some(key);
        self.quick = Some((m.cursor, m.anchor));
        self.needle.insert(needle);
        self.seen = Some(self.needle.value.clone());
        self.launch(key, m.doc.clone(), Work::Quick(m.range().end));
    }
    pub fn keep_quick(&self, tab: u64, m: &Model) -> bool {
        self.quick == Some((m.cursor, m.anchor))
            && self.key == Some(Key::new(tab, m))
            && m.overlay.is_none()
    }
    pub fn field(&self) -> Option<&Field> {
        if self.review || self.phase == Phase::Preparing {
            return None;
        }
        match self.focus {
            Cmd::ReplaceNeedle => Some(&self.needle),
            Cmd::ReplaceText => Some(&self.replacement),
            _ => None,
        }
    }
    pub fn field_mut(&mut self) -> Option<&mut Field> {
        if self.review || self.phase == Phase::Preparing {
            return None;
        }
        match self.focus {
            Cmd::ReplaceNeedle => Some(&mut self.needle),
            Cmd::ReplaceText => Some(&mut self.replacement),
            _ => None,
        }
    }
    pub fn insert_input(&mut self, s: &str) {
        let Some(f) = self.field_mut() else {
            return;
        };
        let v = s;
        if v.contains(['\r', '\n', '\0'])
            || f.value
                .len()
                .saturating_sub(f.range().len())
                .saturating_add(v.len())
                > 16_384
        {
            self.note = Note::InputLimit;
            return;
        }
        f.insert(s);
        self.note = Note::None;
    }
    pub fn can(&self, c: Cmd) -> bool {
        use Cmd::*;
        match c {
            ReplaceNeedle | ReplaceText => {
                !self.review && !matches!(self.phase, Phase::Closed | Phase::Preparing)
            }
            ReplacePrev | ReplaceNext | ReplaceOne | ReplaceAll => {
                !self.review
                    && self.phase == Phase::Ready
                    && !matches!(self.note, Note::InputLimit)
                    && self.count > 0
                    && self.selected.is_some()
            }
            ReplaceBack | ReplaceConfirm => self.review && self.phase == Phase::Ready,
            _ => true,
        }
    }
    pub fn tab(&mut self, reverse: bool) {
        use Cmd::*;
        let candidates: &[Cmd] = if self.review {
            &[ReplaceBack, ReplaceConfirm]
        } else {
            &[
                ReplaceNeedle,
                ReplaceText,
                ReplacePrev,
                ReplaceNext,
                ReplaceOne,
                ReplaceAll,
                Cancel,
            ]
        };
        let list: Vec<_> = candidates
            .iter()
            .copied()
            .filter(|&c| self.can(c))
            .collect();
        if list.is_empty() {
            return;
        }
        let i = list.iter().position(|&v| v == self.focus).unwrap_or(0);
        self.focus = list[if reverse {
            (i + list.len() - 1) % list.len()
        } else {
            (i + 1) % list.len()
        }];
    }
    fn launch(&mut self, key: Key, doc: Document, work: Work) {
        self.cancel();
        let req = Request {
            key,
            serial: self.serial,
            doc,
            needle: self.needle.value.clone(),
            work,
        };
        if self.active.is_some() {
            self.next = Some(req);
        } else {
            self.spawn(req);
        }
    }
    fn spawn(&mut self, req: Request) {
        let key = req.key;
        let serial = req.serial;
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&cancel);
        let notify = Arc::clone(&self.send);
        match thread::Builder::new()
            .name("forma-buffer-search".into())
            .spawn(move || {
                let value = match req.work {
                    Work::Quick(from) => match req.doc.find_literal(
                        &req.needle,
                        from,
                        SearchDirection::Forward,
                        true,
                        &flag,
                    ) {
                        Ok(r) => Value::Quick(r),
                        Err(_) => Value::Failed,
                    },
                    Work::Find {
                        count,
                        from,
                        dir,
                        debounce,
                    } => {
                        if debounce {
                            for _ in 0..6 {
                                if flag.load(Ordering::Acquire) {
                                    break;
                                }
                                thread::sleep(Duration::from_millis(8));
                            }
                        }
                        if flag.load(Ordering::Acquire) {
                            Value::Failed
                        } else {
                            let total = count.or_else(|| {
                                req.doc
                                    .count_literal(&req.needle, &flag)
                                    .ok()
                                    .map(|s| s.count)
                            });
                            match total {
                                Some(0) => Value::Matches(0, None),
                                Some(n) => {
                                    match req.doc.find_literal(&req.needle, from, dir, true, &flag)
                                    {
                                        Ok(Some(r)) => Value::Matches(n, Some(r)),
                                        _ => Value::Failed,
                                    }
                                }
                                None => Value::Failed,
                            }
                        }
                    }
                    Work::Prepare {
                        replacement,
                        expected,
                    } => match req
                        .doc
                        .prepare_replace_all_literal(&req.needle, &replacement, &flag)
                    {
                        Ok(p) if p.report().matches == expected => Value::Plan(p),
                        _ => Value::Failed,
                    },
                };
                notify(Reply { key, serial, value });
            }) {
            Ok(handle) => {
                self.active = Some(Flight {
                    serial,
                    cancel,
                    handle,
                })
            }
            Err(_) => (self.send)(Reply {
                key,
                serial,
                value: Value::Failed,
            }),
        }
    }
    pub fn ensure(&mut self, tab: u64, m: &Model) {
        if self.phase == Phase::Closed {
            return;
        }
        let key = Key::new(tab, m);
        let document_changed = self.key != Some(key);
        if !document_changed && self.seen.as_deref() == Some(&self.needle.value) {
            return;
        }
        self.review = false;
        self.selected = None;
        self.count = 0;
        if document_changed {
            self.key = Some(key);
            self.origin = m.range().end;
        }
        if !document_changed {
            self.note = Note::None;
        }
        self.seen = Some(self.needle.value.clone());
        if self.needle.value.is_empty() || m.page.is_some() {
            self.cancel();
            self.phase = Phase::Empty;
            return;
        }
        self.phase = Phase::Searching;
        self.launch(
            key,
            m.doc.clone(),
            Work::Find {
                count: None,
                from: self.origin.min(m.doc.len_bytes()),
                dir: SearchDirection::Forward,
                debounce: true,
            },
        );
    }
    pub fn navigate(&mut self, tab: u64, m: &Model, previous: bool) {
        if !self.can(Cmd::ReplaceNext) {
            return;
        }
        let Some(r) = self.selected.clone() else {
            return;
        };
        self.phase = Phase::Searching;
        self.note = Note::None;
        self.launch(
            Key::new(tab, m),
            m.doc.clone(),
            Work::Find {
                count: Some(self.count),
                from: if previous { r.start } else { r.end },
                dir: if previous {
                    SearchDirection::Backward
                } else {
                    SearchDirection::Forward
                },
                debounce: false,
            },
        );
    }
    pub fn confirm(&mut self) {
        if self.can(Cmd::ReplaceAll) {
            self.review = true;
            self.focus = Cmd::ReplaceBack;
        }
    }
    pub fn back(&mut self) {
        self.review = false;
        self.focus = Cmd::ReplaceText;
    }
    pub fn prepare(&mut self, tab: u64, m: &Model) {
        if !self.can(Cmd::ReplaceConfirm) {
            return;
        }
        self.review = false;
        self.phase = Phase::Preparing;
        self.focus = Cmd::Cancel;
        self.launch(
            Key::new(tab, m),
            m.doc.clone(),
            Work::Prepare {
                replacement: self.replacement.value.clone(),
                expected: self.count,
            },
        );
    }
    pub fn accept(&mut self, r: Reply, tab: u64, m: &Model) -> Effect {
        self.ensure(tab, m);
        if self.active.as_ref().is_some_and(|f| f.serial == r.serial) {
            self.active.take();
        }
        if let Some(next) = self.next.take() {
            self.spawn(next);
            return Effect::Nothing;
        }
        if self.phase == Phase::Closed
            || self.key != Some(r.key)
            || Key::new(tab, m) != r.key
            || self.serial != r.serial
        {
            return Effect::Nothing;
        }
        if self.quick.is_some() {
            let val = match r.value {
                Value::Quick(hit) => Ok(hit),
                _ => Err(()),
            };
            self.close();
            return Effect::Quick(val);
        }
        match r.value {
            Value::Quick(_) => Effect::Nothing,
            Value::Matches(n, hit) => {
                self.count = n;
                self.selected = hit.clone();
                self.phase = Phase::Ready;
                hit.map_or(Effect::Nothing, Effect::Select)
            }
            Value::Plan(p) => {
                self.phase = Phase::Ready;
                self.focus = Cmd::ReplaceText;
                Effect::Apply(p)
            }
            Value::Failed => {
                self.phase = Phase::Failed;
                self.selected = None;
                self.count = 0;
                Effect::Nothing
            }
        }
    }
    pub fn after_edit(&mut self, m: &Model, n: usize, changed: bool) {
        self.review = false;
        self.focus = Cmd::ReplaceText;
        self.origin = m.cursor;
        self.note = if changed {
            Note::Replaced(n)
        } else {
            Note::Identical
        };
    }
}
impl Drop for Panel {
    fn drop(&mut self) {
        self.cancel();
        if let Some(f) = self.active.take() {
            let _ = f.handle.join();
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn doc() -> Model {
        let mut m = Model::new();
        m.doc = Document::from_bytes(b"hit\r\nmid hit\rhit").unwrap();
        m
    }
    fn panel(m: &Model) -> Panel {
        let mut p = Panel::new(|_| {});
        p.open(2, m);
        p.needle.value = "hit".into();
        p.replacement.value = "tag".into();
        p.seen = Some("hit".into());
        p.phase = Phase::Ready;
        p.count = 3;
        p.selected = Some(0..3);
        p
    }
    #[test]
    fn exact_preview_is_required_and_confirmation_defaults_to_cancel() {
        let mut m = doc();
        let mut p = panel(&m);
        p.confirm();
        assert!(p.review);
        assert_eq!(p.focus, Cmd::ReplaceBack);
        assert!(p.can(Cmd::ReplaceConfirm) && !p.can(Cmd::ReplaceOne));
        p.back();
        assert!(!p.can(Cmd::ReplaceConfirm));
        let plan = m
            .doc
            .prepare_replace_all_literal("hit", "tag", &AtomicBool::new(false))
            .unwrap();
        p.confirm();
        p.prepare(2, &m);
        let serial = p.serial;
        p.close();
        let effect = p.accept(
            Reply {
                key: Key::new(2, &m),
                serial,
                value: Value::Plan(plan),
            },
            2,
            &m,
        );
        assert!(matches!(effect, Effect::Nothing));
        assert!(!m.doc.is_dirty());
        assert_eq!(m.doc.to_bytes().unwrap(), b"hit\r\nmid hit\rhit");
        m.insert("A");
        assert!(m.doc.is_dirty());
    }
    #[test]
    fn a_superseded_same_length_edit_cannot_apply_a_prepared_patch() {
        let mut m = doc();
        let mut p = panel(&m);
        let key = Key::new(2, &m);
        let old = p.serial;
        let plan = m
            .doc
            .prepare_replace_all_literal("hit", "tag", &AtomicBool::new(false))
            .unwrap();
        m.select_to(3, false);
        m.select_to(0, true);
        m.insert("hot");
        let v = p.accept(
            Reply {
                key,
                serial: old,
                value: Value::Plan(plan),
            },
            2,
            &m,
        );
        assert!(matches!(v, Effect::Nothing));
        assert_eq!(m.doc.text(), "hot\nmid hit\nhit");
        let other = m
            .doc
            .prepare_replace_all_literal("hit", "tag", &AtomicBool::new(false))
            .unwrap();
        p.close();
        p.open(7, &m);
        assert!(matches!(
            p.accept(
                Reply {
                    key,
                    serial: old,
                    value: Value::Plan(other)
                },
                7,
                &m
            ),
            Effect::Nothing
        ));
    }
    #[test]
    fn prepared_edit_preserves_encoding_and_all_cursor_history_as_one_step() {
        let mut m = doc();
        m.select_to(6, false);
        let source = m.doc.to_bytes().unwrap();
        let plan = m
            .doc
            .prepare_replace_all_literal("hit", "λ", &AtomicBool::new(false))
            .unwrap();
        assert_eq!(m.apply_replacements(plan).unwrap(), (3, true));
        assert_eq!(m.doc.to_bytes().unwrap(), "λ\r\nmid λ\rλ".as_bytes());
        m.history(true);
        assert_eq!(m.cursor, 6);
        assert_eq!(m.doc.to_bytes().unwrap(), source);
        assert!(!m.doc.is_dirty());
        m.history(false);
        assert_eq!(m.doc.text(), "λ\nmid λ\nλ");
    }
    #[test]
    fn fields_reject_unrepresentable_ui_input_without_mutation() {
        let m = doc();
        let mut p = panel(&m);
        p.focus = Cmd::ReplaceText;
        p.replacement.value.clear();
        p.insert_input("line\n");
        assert!(p.replacement.value.is_empty() && !p.can(Cmd::ReplaceAll));
        p.insert_input("two\nlines");
        assert!(p.replacement.value.is_empty() && matches!(p.note, Note::InputLimit));
        p.insert_input(&"a".repeat(16_385));
        assert!(p.replacement.value.is_empty());
        p.insert_input("é");
        assert_eq!(p.replacement.value, "é");
    }
}
