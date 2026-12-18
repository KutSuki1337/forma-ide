//! Only an explicit fold command may launch a parser. A retired worker cannot
//! apply its region or move the caret, even after quickly returning to a tab.
use crate::{
    folding::{FoldMap, Revision, Ticket},
    highlights,
};
use forma_text::Document;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::thread::{self, JoinHandle};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Fold,
    Unfold,
    Toggle,
}
#[derive(Clone, Copy)]
pub struct Intent {
    pub action: Action,
    pub row: u64,
    pub cursor: u64,
    pub anchor: u64,
}
struct Request {
    sequence: u64,
    revision: Revision,
    ticket: Ticket,
    doc: Document,
    intent: Intent,
}
pub struct Reply {
    sequence: u64,
    pub revision: Revision,
    pub ticket: Ticket,
    pub map: Option<FoldMap>,
    pub intent: Intent,
}
struct Flight {
    sequence: u64,
    cancel: Arc<AtomicBool>,
    handle: JoinHandle<()>,
}
pub struct Jobs {
    sequence: u64,
    current: Option<Revision>,
    active: Option<Flight>,
    next: Option<Request>,
    send: Arc<dyn Fn(Reply) + Send + Sync>,
}
impl Jobs {
    pub fn new(send: impl Fn(Reply) + Send + Sync + 'static) -> Self {
        Self {
            sequence: 0,
            current: None,
            active: None,
            next: None,
            send: Arc::new(send),
        }
    }
    pub fn cancel(&mut self) {
        if let Some(f) = &self.active {
            f.cancel.store(true, Ordering::Release);
        }
        self.next = None;
        self.current = None;
        self.sequence = self.sequence.wrapping_add(1);
    }
    pub fn observe(&mut self, revision: Revision) {
        if self.current.is_some_and(|c| c != revision) {
            self.cancel();
        }
    }
    pub fn request(&mut self, revision: Revision, ticket: Ticket, doc: Document, intent: Intent) {
        self.cancel();
        self.current = Some(revision);
        let r = Request {
            sequence: self.sequence,
            revision,
            ticket,
            doc,
            intent,
        };
        if self.active.is_some() {
            self.next = Some(r);
        } else {
            self.spawn(r);
        }
    }
    fn spawn(&mut self, r: Request) {
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&cancel);
        let send = self.send.clone();
        let sequence = r.sequence;
        let revision = r.revision;
        let ticket = r.ticket;
        let intent = r.intent;
        match thread::Builder::new()
            .name("forma-folds".into())
            .spawn(move || {
                let current = || !flag.load(Ordering::Acquire);
                let map = revision
                    .language
                    .and_then(|lang| highlights::analyze_folds(&r.doc, lang, current));
                send(Reply {
                    sequence,
                    revision,
                    ticket,
                    map,
                    intent,
                });
            }) {
            Ok(handle) => {
                self.active = Some(Flight {
                    sequence,
                    cancel,
                    handle,
                })
            }
            Err(_) => (self.send)(Reply {
                sequence,
                revision,
                ticket,
                map: None,
                intent,
            }),
        }
    }
    pub fn accept(&mut self, r: Reply, current: Revision) -> Option<Reply> {
        self.observe(current);
        if self
            .active
            .as_ref()
            .is_some_and(|f| f.sequence == r.sequence)
        {
            self.active.take();
        }
        if let Some(req) = self.next.take() {
            self.spawn(req);
            return None;
        }
        if self.current == Some(current) && r.revision == current && self.sequence == r.sequence {
            self.current = None;
            Some(r)
        } else {
            None
        }
    }
}
impl Drop for Jobs {
    fn drop(&mut self) {
        self.cancel();
        if let Some(f) = self.active.take() {
            let _ = f.handle.join();
        }
    }
}
