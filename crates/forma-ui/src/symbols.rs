//! Explicit declaration navigation in the active immutable document only.
//! Responses are untrusted: verify identities, grammar, exact identifier bytes,
//! and all one-based scalar coordinates before exposing a jump to the editor.
use crate::{
    highlights,
    lexical::{Language, MAX_INPUT_BYTES, MAX_REPLY_BYTES},
    model::Model,
    tabs::TabId,
};
use forma_text::Document;
use serde::Deserialize;
use std::{
    ops::Range,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread::{self, JoinHandle},
};
const COORDS: &str = "normalized-utf8-bytes;half-open;one-based-lines-and-scalar-columns";
const KINDS: &[&str] = &[
    "module",
    "function",
    "async_function",
    "method",
    "async_method",
    "associated_function",
    "struct",
    "enum",
    "variant",
    "field",
    "union",
    "trait",
    "type",
    "const",
    "static",
    "macro",
    "class",
    "variable",
];
#[derive(Copy, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Point {
    byte: u64,
    line: u32,
    column: u32,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Span {
    start: Point,
    end: Point,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Decl {
    name: String,
    qualified: String,
    kind: String,
    name_range: Span,
    declaration_range: Span,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Diag {
    code: String,
    severity: String,
    message: String,
    range: Span,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Wire {
    coordinate_system: String,
    language: Language,
    symbols: Vec<Decl>,
    diagnostics: Vec<Diag>,
}
pub struct Symbol {
    pub qualified: String,
    pub kind: String,
    pub name_range: Range<u64>,
    pub line: u32,
    pub column: u32,
    folded: String,
}
#[derive(Debug, PartialEq, Eq)]
pub struct SyntaxLocation {
    pub line: u32,
    pub column: u32,
    range: Range<u64>,
}
struct Catalog {
    rows: Vec<Symbol>,
    diagnostic: Option<SyntaxLocation>,
}
fn display(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_control()
                || matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
            { ' ' } else { c }
        })
        .collect()
}
fn identifier(s: &str) -> bool {
    let mut chars = s.chars();
    chars
        .next()
        .is_some_and(|c| c == '_' || unicode_ident::is_xid_start(c))
        && chars.all(unicode_ident::is_xid_continue)
}
fn parse(lang: Language, text: &str, bytes: &[u8]) -> Option<Catalog> {
    if !lang.supports_structure()
        || text.len() > MAX_INPUT_BYTES
        || bytes.len() > MAX_REPLY_BYTES
        || text.contains('\r')
        || text.starts_with('\u{feff}')
    {
        return None;
    }
    let wire: Wire = serde_json::from_slice(bytes).ok()?;
    if wire.coordinate_system != COORDS
        || wire.language != lang
        || wire.symbols.len() > 8192
        || wire.diagnostics.len() > 16
        || !wire.symbols.is_empty() && !wire.diagnostics.is_empty()
    {
        return None;
    }
    let mut points = Vec::with_capacity(wire.symbols.len() * 4 + wire.diagnostics.len() * 2);
    let mut rows = Vec::with_capacity(wire.symbols.len());
    let mut used = 0usize;
    for d in &wire.symbols {
        let n = &d.name_range;
        let decl = &d.declaration_range;
        if !identifier(&d.name)
            || d.name.len() > 4096
            || d.qualified.len() > 4096
            || !KINDS.contains(&d.kind.as_str())
            || !(decl.start.byte <= n.start.byte
                && n.start.byte < n.end.byte
                && n.end.byte <= decl.end.byte
                && decl.end.byte <= text.len() as u64)
        {
            return None;
        }
        let actual = text.get(n.start.byte as usize..n.end.byte as usize)?;
        if actual != d.name
            && !(lang == Language::Rust && actual.strip_prefix("r#") == Some(d.name.as_str()))
        {
            return None;
        }
        let sep = if lang == Language::Rust { "::" } else { "." };
        if d.qualified != d.name
            && !d
                .qualified
                .strip_suffix(&d.name)
                .is_some_and(|p| p.ends_with(sep))
        {
            return None;
        }
        used = used.checked_add(d.qualified.len())?;
        if used > MAX_INPUT_BYTES {
            return None;
        }
        points.extend([n.start, n.end, decl.start, decl.end]);
        let qualified = display(&d.qualified);
        let folded = qualified.to_lowercase();
        rows.push(Symbol {
            qualified,
            folded,
            kind: d.kind.clone(),
            name_range: n.start.byte..n.end.byte,
            line: n.start.line,
            column: n.start.column,
        });
    }
    let code = if lang == Language::Rust {
        "RS-SYNTAX"
    } else {
        "PY-SYNTAX"
    };
    for d in &wire.diagnostics {
        if d.code != code
            || d.severity != "error"
            || d.message.chars().count() > 240
            || d.range.start.byte > d.range.end.byte
            || d.range.end.byte > text.len() as u64
        {
            return None;
        }
        points.extend([d.range.start, d.range.end]);
    }
    // Compare every requested byte/line/column tuple in one linear Unicode
    // pass after sorting, including end-of-buffer and repeated positions.
    points.sort_unstable_by_key(|p| p.byte);
    let mut at = 0;
    let (mut row, mut col) = (1, 1);
    for (byte, ch) in text
        .char_indices()
        .map(|(i, c)| (i, Some(c)))
        .chain(std::iter::once((text.len(), None)))
    {
        while let Some(p) = points.get(at) {
            if p.byte > byte as u64 {
                break;
            }
            if p.byte != byte as u64 || p.line != row || p.column != col {
                return None;
            }
            at += 1;
        }
        if ch == Some('\n') {
            row += 1;
            col = 1;
        } else {
            col += 1;
        }
    }
    if at != points.len() {
        return None;
    }
    rows.sort_by_key(|s| s.name_range.start);
    if rows
        .windows(2)
        .any(|p| p[0].name_range.end > p[1].name_range.start)
    {
        return None;
    }
    let diagnostic = wire.diagnostics.first().map(|d| SyntaxLocation {
        line: d.range.start.line,
        column: d.range.start.column,
        range: d.range.start.byte..d.range.end.byte,
    });
    Some(Catalog { rows, diagnostic })
}
#[derive(Clone, Copy, Eq, PartialEq, Debug)]
struct Key {
    tab: TabId,
    revision: u64,
    language: Language,
}
impl Key {
    fn get(tab: TabId, m: &Model) -> Option<Self> {
        if m.page.is_some() {
            return None;
        }
        Some(Self {
            tab,
            revision: m.generation,
            language: Language::for_structure_path(m.doc.path()?)?,
        })
    }
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Closed,
    Reading,
    Ready,
    Unavailable,
    Unsupported,
    Large,
    Stale,
}
struct Request {
    key: Key,
    epoch: u64,
    doc: Document,
}
pub struct Reply {
    key: Key,
    epoch: u64,
    rows: Option<Catalog>,
}
struct Flight {
    epoch: u64,
    cancel: Arc<AtomicBool>,
    handle: JoinHandle<()>,
}
pub struct Picker {
    epoch: u64,
    key: Option<Key>,
    flight: Option<Flight>,
    queued: Option<Request>,
    notify: Arc<dyn Fn(Reply) + Send + Sync>,
    pub phase: Phase,
    rows: Vec<Symbol>,
    pub matches: Vec<usize>,
    pub selected: usize,
    last_query: Option<String>,
    pub diagnostic: Option<SyntaxLocation>,
}
impl Picker {
    pub fn new(notify: impl Fn(Reply) + Send + Sync + 'static) -> Self {
        Self {
            epoch: 0,
            key: None,
            flight: None,
            queued: None,
            notify: Arc::new(notify),
            phase: Phase::Closed,
            rows: Vec::new(),
            matches: Vec::new(),
            selected: 0,
            last_query: None,
            diagnostic: None,
        }
    }
    fn cancel(&mut self) {
        if let Some(f) = &self.flight {
            f.cancel.store(true, Ordering::Release);
        }
        self.queued = None;
    }
    pub fn close(&mut self) {
        if self.phase == Phase::Closed {
            return;
        }
        self.cancel();
        self.epoch = self.epoch.wrapping_add(1);
        self.key = None;
        self.phase = Phase::Closed;
        self.rows.clear();
        self.matches.clear();
        self.selected = 0;
        self.last_query = None;
        self.diagnostic = None;
    }
    pub fn open(&mut self, tab: TabId, m: &Model) {
        self.close();
        self.epoch = self.epoch.wrapping_add(1);
        self.key = Key::get(tab, m);
        self.phase = match self.key {
            None => Phase::Unsupported,
            Some(_) if m.doc.len_bytes() > MAX_INPUT_BYTES as u64 => Phase::Large,
            Some(k) => {
                let r = Request {
                    key: k,
                    epoch: self.epoch,
                    doc: m.doc.clone(),
                };
                if self.flight.is_some() {
                    self.phase = Phase::Reading;
                    self.queued = Some(r);
                } else {
                    self.spawn(r);
                }
                return;
            }
        };
    }
    fn spawn(&mut self, r: Request) {
        let epoch = r.epoch;
        let cancel = Arc::new(AtomicBool::new(false));
        let cancelled = cancel.clone();
        let send = self.notify.clone();
        let handle = thread::Builder::new()
            .name("forma-document-symbols".into())
            .spawn(move || {
                let current = || !cancelled.load(Ordering::Acquire);
                let rows = highlights::analyze_symbols(&r.doc, r.key.language, current).and_then(
                    |(src, bytes)| {
                        if current() {
                            parse(r.key.language, &src, &bytes)
                        } else {
                            None
                        }
                    },
                );
                send(Reply {
                    key: r.key,
                    epoch: r.epoch,
                    rows,
                });
            });
        match handle {
            Ok(handle) => {
                self.flight = Some(Flight {
                    epoch,
                    cancel,
                    handle,
                });
                self.phase = Phase::Reading;
            }
            Err(_) => self.phase = Phase::Unavailable,
        }
    }
    pub fn validate_current(&mut self, tab: TabId, m: &Model) {
        if !matches!(self.phase, Phase::Closed | Phase::Stale) && self.key != Key::get(tab, m) {
            self.cancel();
            self.key = None;
            self.rows.clear();
            self.matches.clear();
            self.diagnostic = None;
            self.phase = Phase::Stale;
        }
    }
    pub fn accept(&mut self, reply: Reply, tab: TabId, m: &Model) {
        self.validate_current(tab, m);
        if self.flight.as_ref().is_some_and(|f| f.epoch == reply.epoch) {
            self.flight.take();
        }
        if let Some(next) = self.queued.take() {
            self.spawn(next);
            return;
        }
        if self.phase == Phase::Closed || reply.epoch != self.epoch || self.key != Some(reply.key) {
            return;
        }
        match reply.rows {
            Some(v) => {
                self.rows = v.rows;
                self.diagnostic = v.diagnostic;
                self.last_query = None;
                self.phase = Phase::Ready;
            }
            None => self.phase = Phase::Unavailable,
        }
    }
    pub fn filter(&mut self, query: &str) {
        if self.last_query.as_deref() == Some(query) {
            return;
        }
        let q = query.to_lowercase();
        self.matches = self
            .rows
            .iter()
            .enumerate()
            .filter(|(_, r)| r.folded.contains(&q))
            .map(|(i, _)| i)
            .collect();
        self.selected = 0;
        self.last_query = Some(query.to_owned());
    }
    pub fn row(&self, i: usize) -> Option<&Symbol> {
        self.matches.get(i).and_then(|&j| self.rows.get(j))
    }
    pub fn total(&self) -> usize {
        self.rows.len()
    }
    pub fn step(&mut self, n: i64) {
        self.selected = (self.selected as u64)
            .saturating_add_signed(n)
            .min(self.matches.len().saturating_sub(1) as u64) as usize;
    }
    pub fn jump(&self, i: usize, tab: TabId, m: &Model) -> Option<Range<u64>> {
        if self.phase != Phase::Ready || self.key != Key::get(tab, m) {
            return None;
        }
        self.row(i).map(|s| s.name_range.clone())
    }

    pub fn diagnostic_jump(&self, tab: TabId, m: &Model) -> Option<Range<u64>> {
        if self.phase != Phase::Ready || self.key != Key::get(tab, m) || !self.rows.is_empty() {
            return None;
        }
        self.diagnostic
            .as_ref()
            .map(|location| location.range.clone())
    }
}
impl Drop for Picker {
    fn drop(&mut self) {
        self.cancel();
        if let Some(f) = self.flight.take() {
            let _ = f.handle.join();
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn point(text: &str, at: usize) -> Value {
        let prefix = &text[..at];
        json!({"byte":at, "line":prefix.matches('\n').count() + 1,
               "column":prefix.rsplit('\n').next().unwrap().chars().count() + 1})
    }
    fn span(text: &str, lo: usize, hi: usize) -> Value {
        json!({"start":point(text,lo),"end":point(text,hi)})
    }
    fn decl(text: &str, raw: &str, name: &str, full: &str) -> Value {
        let lo = text.find(raw).unwrap();
        json!({"name":name, "qualified":full,"kind":"function","name_range":span(text,lo,lo+raw.len()),
         "declaration_range":span(text,0,text.len())})
    }
    fn frame(lang: &str, symbols: Vec<Value>) -> Value {
        json!({"coordinate_system":COORDS,"language":lang,"symbols":symbols,"diagnostics":[]})
    }
    fn read(lang: Language, text: &str, value: &Value) -> Option<Catalog> {
        parse(lang, text, &serde_json::to_vec(value).unwrap())
    }
    #[test]
    fn exact_unicode_and_raw_declaration_ranges_are_projected_in_source_order() {
        let text = "// 中😀\nmod café { fn r#type() {} fn étoile() {} }";
        let f = frame(
            "rust",
            vec![
                decl(text, "étoile", "étoile", "café::étoile"),
                decl(text, "r#type", "type", "café::type"),
            ],
        );
        let got = read(Language::Rust, text, &f).unwrap();
        let r = &got.rows[0];
        assert_eq!(
            (&r.qualified, r.line, r.column),
            (&"café::type".to_string(), 2, 15)
        );
        assert_eq!(
            &text[r.name_range.start as usize..r.name_range.end as usize],
            "r#type"
        );
        let p = "class 同:\n    def café(self):\n        return '𐀀'\n";
        let v = read(
            Language::Python,
            p,
            &frame("python", vec![decl(p, "café", "café", "同.café")]),
        )
        .unwrap();
        assert_eq!((v.rows[0].line, v.rows[0].column), (2, 9));
    }
    #[test]
    fn unrecognized_or_forged_positions_names_kinds_and_qualifications_never_navigate() {
        let source = "def café():\n    pass\n";
        let row = decl(source, "café", "café", "café");
        let good = frame("python", vec![row]);
        for (path, bad) in [
            ("/coordinate_system", json!("utf16")),
            ("/language", json!("rust")),
            ("/symbols/0/name_range/start/column", json!(6)),
            ("/symbols/0/name_range/end/byte", json!(8)),
            ("/symbols/0/declaration_range/start/byte", json!(8)),
            ("/symbols/0/declaration_range/end/byte", json!(19000)),
            ("/symbols/0/declaration_range/end/line", json!(1)),
            ("/symbols/0/name", json!("different")),
            ("/symbols/0/qualified", json!("pretendcafé")),
            ("/symbols/0/kind", json!("reference")),
        ] {
            let mut forgery = good.clone();
            *forgery.pointer_mut(path).unwrap() = bad;
            assert!(read(Language::Python, source, &forgery).is_none(), "{path}");
        }
        let false_id = "fake()";
        assert!(read(
            Language::Python,
            false_id,
            &frame("python", vec![decl(false_id, false_id, false_id, false_id)])
        )
        .is_none());
        let row = good["symbols"][0].clone();
        assert!(read(
            Language::Python,
            source,
            &frame("python", vec![row.clone(), row])
        )
        .is_none());
        let raw = "r#built";
        assert!(read(
            Language::Python,
            raw,
            &frame("python", vec![decl(raw, raw, "built", "built")])
        )
        .is_none());
        assert_eq!(display("a\u{202e}b\t\n\u{2069}c"), "a b   c");
        assert!(parse(Language::Python, &" ".repeat(MAX_INPUT_BYTES + 1), &[]).is_none());
        assert!(parse(Language::Python, source, &vec![b' '; MAX_REPLY_BYTES + 1]).is_none());
        assert!(parse(
            Language::Python,
            "\u{feff}x",
            &serde_json::to_vec(&good).unwrap()
        )
        .is_none());
    }
    #[test]
    fn diagnostic_without_rows_is_distinct_from_an_empty_or_unavailable_index() {
        let s = "def bad(:\n";
        let mut v = frame("python", vec![]);
        assert!(read(Language::Python, s, &v).unwrap().diagnostic.is_none());
        v["diagnostics"] = json!([{"code":"PY-SYNTAX","severity":"error","message":"fixture","range":span(s,8,8)}]);
        let c = read(Language::Python, s, &v).unwrap();
        assert_eq!(
            c.diagnostic,
            Some(SyntaxLocation {
                line: 1,
                column: 9,
                range: 8..8,
            })
        );
        assert!(c.rows.is_empty());
        v["symbols"] = json!([decl(s, "bad", "bad", "bad")]);
        assert!(read(Language::Python, s, &v).is_none());
        v["symbols"] = json!([]);
        v["diagnostics"][0]["range"]["start"]["byte"] = json!(9);
        assert!(read(Language::Python, s, &v).is_none());
    }
    #[test]
    fn stale_request_serial_tab_and_revision_reject_same_length_updates() {
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("source.py");
        let text = "def target(): pass\n";
        std::fs::write(&path, text).unwrap();
        let mut m = Model::new();
        m.doc = Document::open(path).unwrap();
        let mut picker = Picker::new(|_| {});
        assert!(picker.flight.is_none() && picker.queued.is_none());
        let k = Key::get(2, &m).unwrap();
        let catalog = || {
            read(
                Language::Python,
                text,
                &frame("python", vec![decl(text, "target", "target", "target")]),
            )
        };
        let reply = |epoch| Reply {
            key: k,
            epoch,
            rows: catalog(),
        };
        picker.epoch = 5;
        picker.key = Some(k);
        picker.phase = Phase::Reading;
        picker.accept(reply(4), 2, &m);
        assert!(picker.rows.is_empty());
        picker.accept(reply(5), 2, &m);
        picker.filter("TARG");
        assert_eq!(picker.jump(0, 2, &m), Some(4..10));
        assert!(picker.jump(0, 3, &m).is_none());
        m.select_to(4, false);
        m.select_to(10, true);
        m.insert("retarg");
        assert_eq!(m.doc.len_bytes(), text.len() as u64);
        picker.validate_current(2, &m);
        picker.accept(reply(5), 2, &m);
        assert!(picker.rows.is_empty() && picker.jump(0, 2, &m).is_none());
        // Returning to the original tab/revision is not authorization for an old reply either.
        picker.close();
        picker.accept(reply(5), 2, &m);
        assert!(picker.rows.is_empty());
    }

    #[test]
    fn diagnostic_jump_uses_validated_utf8_and_rejects_stale_results() {
        let dir = tempfile::tempdir().unwrap();
        for (name, language, code, text, target, column) in [
            (
                "fixture.py",
                Language::Python,
                "PY-SYNTAX",
                "print(\"😀e\u{301}Ж中\", , 1)",
                ",",
                16,
            ),
            (
                "fixture.rs",
                Language::Rust,
                "RS-SYNTAX",
                "fn main() { let _ = \"😀e\u{301}Ж中\"; let x = ; }",
                ";",
                38,
            ),
        ] {
            let at = if language == Language::Python {
                text.find(", ,").unwrap() + 2
            } else {
                text.rfind(target).unwrap()
            };
            assert_eq!(at, if language == Language::Python { 22 } else { 44 });
            let path = dir.path().join(name);
            std::fs::write(&path, text).unwrap();
            let mut model = Model::new();
            model.doc = Document::open(&path).unwrap();
            let key = Key::get(2, &model).unwrap();
            let mut picker = Picker::new(|_| {});
            let mut wire = frame(language.arg(), vec![]);
            wire["diagnostics"] = json!([{
                "code":code, "severity":"error", "message":"fixture",
                "range":span(text,at,at+1)
            }]);
            let rows = read(language, text, &wire).unwrap();
            assert_eq!(rows.diagnostic.as_ref().unwrap().column, column);
            picker.phase = Phase::Reading;
            picker.key = Some(key);
            picker.epoch = 5;
            picker.accept(
                Reply {
                    key,
                    epoch: 5,
                    rows: Some(rows),
                },
                2,
                &model,
            );
            assert_eq!(
                picker.diagnostic_jump(2, &model),
                Some(at as u64..at as u64 + 1),
            );
            assert!(picker.jump(0, 2, &model).is_none());
            assert!(picker.diagnostic_jump(3, &model).is_none());
            model.select_to(1, false);
            model.select_to(0, true);
            model.insert("X");
            assert_eq!(model.doc.len_bytes(), text.len() as u64);
            picker.validate_current(2, &model);
            picker.accept(
                Reply {
                    key,
                    epoch: 5,
                    rows: read(language, text, &wire),
                },
                2,
                &model,
            );
            assert!(picker.diagnostic.is_none() && picker.diagnostic_jump(2, &model).is_none());
        }
    }

    #[test]
    fn diagnostic_jump_preserves_zero_width_and_wide_normalized_ranges() {
        let dir = tempfile::tempdir().unwrap();
        for (i, text) in ["α😀\n中", "α😀\n中\n"].into_iter().enumerate() {
            let path = dir.path().join(format!("case-{i}.py"));
            let physical = text.replace('\n', "\r\n");
            let mut raw = vec![0xfe, 0xff];
            for unit in physical.encode_utf16() {
                raw.extend_from_slice(&unit.to_be_bytes());
            }
            std::fs::write(&path, raw).unwrap();
            let mut model = Model::new();
            model.doc = Document::open(&path).unwrap();
            let key = Key::get(2, &model).unwrap();
            for expected in [text.len()..text.len(), "α".len()..text.len()] {
                let mut wire = frame("python", vec![]);
                wire["diagnostics"] = json!([{
                    "code":"PY-SYNTAX", "severity":"error", "message":"fixture",
                    "range":span(text,expected.start,expected.end)
                }]);
                let mut picker = Picker::new(|_| {});
                picker.phase = Phase::Reading;
                picker.key = Some(key);
                picker.epoch = 12;
                let reply = |epoch| Reply {
                    key,
                    epoch,
                    rows: read(Language::Python, text, &wire),
                };
                picker.accept(reply(11), 2, &model);
                assert!(picker.diagnostic_jump(2, &model).is_none());
                picker.accept(reply(12), 2, &model);
                assert_eq!(
                    picker.diagnostic_jump(2, &model),
                    Some(expected.start as u64..expected.end as u64),
                );
                picker.validate_current(3, &model);
                picker.accept(reply(12), 2, &model);
                assert!(picker.diagnostic_jump(2, &model).is_none());
            }
        }
    }

    #[test]
    fn lexical_only_languages_never_open_a_symbol_job_or_accept_a_frame() {
        let dir = tempfile::tempdir().unwrap();
        let text = "function name() {}";
        for (language, name) in [
            (Language::JavaScript, "one.js"),
            (Language::TypeScript, "one.ts"),
            (Language::C, "one.c"),
            (Language::Cpp, "one.cpp"),
        ] {
            let path = dir.path().join(name);
            std::fs::write(&path, text).unwrap();
            let mut model = Model::new();
            model.doc = Document::open(&path).unwrap();
            let mut picker = Picker::new(|_| {});
            picker.open(1, &model);
            assert!(picker.phase == Phase::Unsupported);
            assert!(picker.flight.is_none() && picker.queued.is_none());
            assert!(read(language, text, &frame(language.arg(), vec![])).is_none());
        }
    }
}
