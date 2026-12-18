//! Opt-in, bounded read-only search on the current document. No patterns,
//! snapshots or results are logged or sent outside this process.
use super::model::{Lang, Model};
use forma_text::{
    Document, RegexError, RegexMatches, RegexOptions, RegexPattern, RegexSyntaxIssue,
    MAX_REGEX_PATTERN_BYTES, MAX_REGEX_SNAPSHOT_BYTES,
};
use std::{
    ops::Range,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
    time::Duration,
};
pub const PREFIX: usize = 2048;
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
struct Request {
    key: Key,
    serial: u64,
    doc: Document,
    pattern: String,
}
pub struct Reply {
    key: Key,
    serial: u64,
    result: Result<RegexMatches, RegexError>,
}
enum Phase {
    Empty,
    Searching,
    Ready(RegexMatches),
    Error(RegexError),
    Input,
    SingleLine,
    FindOnly,
}
#[derive(Clone, Copy, Eq, PartialEq)]
pub enum Direction {
    Next,
    Previous,
}
pub struct Finder {
    key: Option<Key>,
    serial: u64,
    query: String,
    phase: Phase,
    current: Option<usize>,
    retained: bool,
    intent: Option<Direction>,
    active: Option<(u64, Arc<AtomicBool>)>,
    next: Option<Request>,
    send: Arc<dyn Fn(Reply) + Send + Sync>,
}
impl Finder {
    pub fn new(send: impl Fn(Reply) + Send + Sync + 'static) -> Self {
        Self {
            key: None,
            serial: 0,
            query: String::new(),
            phase: Phase::Empty,
            current: None,
            retained: false,
            intent: None,
            active: None,
            next: None,
            send: Arc::new(send),
        }
    }
    pub fn on(&self) -> bool {
        self.key.is_some()
    }
    pub fn retained(&self) -> bool {
        self.retained
    }
    pub fn query(&self) -> &str {
        &self.query
    }
    fn revoke(&mut self) {
        self.serial = self.serial.wrapping_add(1);
        self.intent = None;
        self.current = None;
        self.next = None;
        if let Some((_, flag)) = &self.active {
            flag.store(true, Ordering::Release);
        }
    }
    pub fn close(&mut self) {
        self.revoke();
        self.key = None;
        self.query.clear();
        self.retained = false;
        self.phase = Phase::Empty;
    }
    pub fn open(&mut self, tab: u64, m: &Model, text: &str) {
        self.close();
        if m.page.is_some() {
            return;
        }
        self.key = Some(Key::new(tab, m));
        self.update(tab, m, text, true);
    }
    pub fn update(&mut self, tab: u64, m: &Model, text: &str, force: bool) {
        if self.key != Some(Key::new(tab, m)) || m.page.is_some() {
            self.close();
            return;
        }
        if !force && self.query == text {
            return;
        }
        self.revoke();
        self.retained = false;
        self.query.clear();
        self.query.push_str(text);
        if m.doc.len_bytes() > MAX_REGEX_SNAPSHOT_BYTES {
            self.phase = Phase::Error(RegexError::DocumentTooLarge {
                bytes: m.doc.len_bytes(),
            });
            return;
        }
        if text.is_empty() {
            self.phase = Phase::Empty;
            return;
        }
        if text.len() > MAX_REGEX_PATTERN_BYTES {
            self.phase = Phase::Error(RegexError::PatternTooLarge { bytes: text.len() });
            return;
        }
        self.phase = Phase::Searching;
        self.next = Some(Request {
            key: Key::new(tab, m),
            serial: self.serial,
            doc: m.doc.clone(),
            pattern: text.to_owned(),
        });
        self.pump();
    }
    pub fn reject_input(&mut self, too_big: bool) {
        self.revoke();
        self.retained = false;
        self.phase = if too_big {
            Phase::Input
        } else {
            Phase::SingleLine
        };
    }
    pub fn find_only(&mut self) {
        // Reopening never changes the source and does not silently reinterpret
        // a regex as a literal replacement query.
        self.revoke();
        self.retained = false;
        self.phase = Phase::FindOnly;
    }
    fn pump(&mut self) {
        if self.active.is_some() {
            return;
        }
        let Some(req) = self.next.take() else {
            return;
        };
        let serial = req.serial;
        let flag = Arc::new(AtomicBool::new(false));
        let cancelled = flag.clone();
        let send = self.send.clone();
        let launch = thread::Builder::new()
            .name("forma-regex-find".into())
            .spawn(move || {
                for _ in 0..6 {
                    if cancelled.load(Ordering::Acquire) {
                        break;
                    }
                    thread::sleep(Duration::from_millis(8));
                }
                let result =
                    RegexPattern::compile(&req.pattern, RegexOptions::default(), &cancelled)
                        .and_then(|p| req.doc.find_regex(&p, PREFIX, &cancelled));
                send(Reply {
                    key: req.key,
                    serial: req.serial,
                    result,
                });
            });
        if launch.is_ok() {
            self.active = Some((serial, flag));
        } else {
            self.phase = Phase::Error(RegexError::Engine);
        }
    }
    pub fn same(&self, tab: u64, m: &Model) -> bool {
        self.key == Some(Key::new(tab, m)) && m.page.is_none()
    }
    pub fn accept(&mut self, reply: Reply, tab: u64, m: &Model) -> Option<(Range<u64>, String)> {
        let own = self
            .active
            .as_ref()
            .is_some_and(|(id, _)| *id == reply.serial);
        if own {
            self.active = None;
        }
        let eligible =
            own && self.same(tab, m) && Some(reply.key) == self.key && self.serial == reply.serial;
        if eligible {
            self.phase = match reply.result {
                Ok(data) if data.is_current(&m.doc) => Phase::Ready(data),
                Ok(_) | Err(RegexError::Cancelled) => {
                    self.intent = None;
                    Phase::Empty
                }
                Err(e) => Phase::Error(e),
            };
        }
        self.pump();
        if eligible {
            self.intent.take().and_then(|d| self.go(tab, m, d))
        } else {
            None
        }
    }
    pub fn go(&mut self, tab: u64, m: &Model, dir: Direction) -> Option<(Range<u64>, String)> {
        if !self.same(tab, m) {
            self.close();
            return None;
        }
        if matches!(self.phase, Phase::Searching) {
            self.intent = Some(dir);
            return None;
        }
        if matches!(self.phase, Phase::FindOnly) {
            let text = self.query.clone();
            self.update(tab, m, &text, true);
            self.intent = Some(dir);
            return None;
        }
        let Phase::Ready(data) = &self.phase else {
            return None;
        };
        if !data.is_current(&m.doc) {
            self.close();
            return None;
        }
        let ranges = data.ranges();
        let n = ranges.len();
        if n == 0 {
            return None;
        }
        let existing = m.range();
        let current = self.current.filter(|i| ranges.get(*i) == Some(&existing));
        let j = match (current, dir) {
            (Some(i), Direction::Next) => (i + 1) % n,
            (Some(i), Direction::Previous) => (i + n - 1) % n,
            (None, Direction::Next) => {
                let i = ranges.partition_point(|r| r.start < existing.end);
                if i == n {
                    0
                } else {
                    i
                }
            }
            (None, Direction::Previous) => ranges
                .partition_point(|r| r.end <= existing.start)
                .checked_sub(1)
                .unwrap_or(n - 1),
        };
        let found = ranges[j].clone();
        self.current = Some(j);
        self.retained = true;
        let note = if data.truncated() {
            format!(
                "Regex: {} / {} · {}",
                j + 1,
                n,
                m.lang.t(
                    "shown prefix only",
                    "только первые совпадения",
                    "仅已显示的前缀"
                )
            )
        } else {
            format!("Regex: {} / {}", j + 1, n)
        };
        Some((found, note))
    }
    pub fn error_span(&self) -> Option<Range<usize>> {
        match &self.phase {
            Phase::Error(RegexError::Syntax { pattern_bytes, .. }) => Some(pattern_bytes.clone()),
            _ => None,
        }
    }
    pub fn message(&self, l: Lang) -> (String, bool) {
        fn fixed(s: &str, err: bool) -> (String, bool) {
            (s.to_owned(), err)
        }
        let too_long = l.t(
            "Pattern exceeds 4 KiB. Shorten it.",
            "Выражение длиннее 4 КиБ. Сократите его.",
            "表达式超过 4 KiB，请缩短。",
        );
        let complex = l.t(
            "Pattern is too complex. Simplify it.",
            "Выражение слишком сложное. Упростите его.",
            "表达式过于复杂，请简化。",
        );
        let (mut text, err) = match &self.phase {
            Phase::Empty => fixed(
                l.t(
                    "Enter a regular expression",
                    "Введите регулярное выражение",
                    "输入正则表达式",
                ),
                false,
            ),
            Phase::Searching => fixed(
                l.t(
                    "Searching this buffer…",
                    "Поиск в текущем буфере…",
                    "正在搜索当前缓冲区…",
                ),
                false,
            ),
            Phase::Input | Phase::Error(RegexError::PatternTooLarge { .. }) => {
                fixed(too_long, true)
            }
            Phase::SingleLine => fixed(
                l.t(
                    "Use a single-line pattern; write \\n for a newline.",
                    "Одна строка выражения; для переноса введите \\n.",
                    "请使用单行表达式；换行请填写 \\n。",
                ),
                true,
            ),
            Phase::FindOnly => fixed(
                l.t(
                    "Find only. Choose Literal to use Replace.",
                    "Только поиск. Для замены выберите «Текст».",
                    "仅查找。请切换为字面量再替换。",
                ),
                true,
            ),
            Phase::Ready(r) if r.ranges().is_empty() => {
                fixed(l.t("No matches", "Совпадений нет", "没有匹配项"), false)
            }
            Phase::Ready(r) if r.truncated() => (
                format!(
                    "{} {}",
                    l.t("Showing first", "Показаны первые", "仅显示前"),
                    r.ranges().len()
                ),
                false,
            ),
            Phase::Ready(r) => (
                format!(
                    "{}: {}",
                    l.t("Matches", "Совпадений", "匹配数"),
                    r.ranges().len()
                ),
                false,
            ),
            Phase::Error(e) => fixed(
                match e {
                    RegexError::Syntax { issue, .. } => match issue {
                        RegexSyntaxIssue::LookAround => l.t(
                            "Look-around is not supported.",
                            "Проверки (?=…), (?!…), (?<=…), (?<!…) не поддерживаются.",
                            "不支持前后查找断言。",
                        ),
                        RegexSyntaxIssue::Backreference => l.t(
                            "Backreferences are not supported.",
                            "Ссылки на группы не поддерживаются.",
                            "不支持反向引用。",
                        ),
                        RegexSyntaxIssue::InvalidUtf8 => l.t(
                            "This pattern can split a UTF-8 character.",
                            "Выражение может совпасть с частью символа UTF‑8.",
                            "表达式可能匹配半个 UTF-8 字符。",
                        ),
                        RegexSyntaxIssue::NestingLimit => complex,
                        _ => l.t(
                            "Invalid regular expression.",
                            "Синтаксическая ошибка в выражении.",
                            "正则表达式语法错误。",
                        ),
                    },
                    RegexError::DocumentTooLarge { .. } => l.t(
                        "Regex Find supports buffers up to 4 MiB. Use Literal.",
                        "Для Regex доступен текст до 4 МиБ. Выберите «Текст».",
                        "仅支持不超过 4 MiB 的文本；请使用字面量。",
                    ),
                    RegexError::ProgramTooLarge => complex,
                    RegexError::WorkLimit => l.t(
                        "Search work limit reached. Simplify the pattern.",
                        "Достигнут лимит поиска. Упростите выражение.",
                        "已达到搜索工作量上限，请简化表达式。",
                    ),
                    RegexError::EmptyPattern => l.t(
                        "Enter a regular expression",
                        "Введите выражение",
                        "输入正则表达式",
                    ),
                    RegexError::Cancelled => l.t("Search cancelled", "Поиск отменён", "已取消搜索"),
                    _ => l.t(
                        "Regex search was not completed.",
                        "Поиск не выполнен.",
                        "未完成正则搜索。",
                    ),
                },
                true,
            ),
        };
        if let Some(span) = self.error_span() {
            if let Some(prefix) = self.query.get(..span.start) {
                text.push_str(&format!(
                    "  {} {}",
                    l.t("Pattern column", "Столбец выражения", "表达式列"),
                    prefix.chars().count() + 1
                ));
            }
        }
        (text, err)
    }
}
impl Drop for Finder {
    fn drop(&mut self) {
        self.revoke();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::{self, Receiver};
    fn setup(bytes: &[u8]) -> (Finder, Model, Receiver<Reply>) {
        let (tx, rx) = mpsc::channel();
        let finder = Finder::new(move |r| {
            let _ = tx.send(r);
        });
        let mut m = Model::new();
        m.doc = Document::from_bytes(bytes).unwrap();
        (finder, m, rx)
    }
    fn receive(rx: &Receiver<Reply>) -> Reply {
        rx.recv_timeout(Duration::from_secs(8)).unwrap()
    }
    fn apply(m: &mut Model, r: &Range<u64>) {
        m.select_to(r.end, false);
        m.select_to(r.start, true);
    }
    #[test]
    fn exact_normalized_unicode_ranges_match_core_and_never_mutate() {
        let wire: Vec<_> = [0xfe, 0xff]
            .into_iter()
            .chain("α\r\nββ\r👩‍💻\nβ".encode_utf16().flat_map(u16::to_be_bytes))
            .collect();
        let (mut f, mut m, rx) = setup(&wire);
        let pat = "(?m)^β+|👩‍💻";
        let flag = AtomicBool::new(false);
        let p = RegexPattern::compile(pat, RegexOptions::default(), &flag).unwrap();
        let expected = m.doc.find_regex(&p, PREFIX, &flag).unwrap();
        assert_eq!(expected.ranges().len(), 3);
        f.open(3, &m, pat);
        assert!(f.go(3, &m, Direction::Next).is_none());
        let (first, _) = f.accept(receive(&rx), 3, &m).unwrap();
        assert_eq!(&first, &expected.ranges()[0]);
        apply(&mut m, &first);
        for r in &expected.ranges()[1..] {
            let (found, _) = f.go(3, &m, Direction::Next).unwrap();
            assert_eq!(&found, r);
            apply(&mut m, &found);
        }
        let (previous, _) = f.go(3, &m, Direction::Previous).unwrap();
        assert_eq!(previous, expected.ranges()[1]);
        assert_eq!(m.doc.to_bytes().unwrap(), wire);
        assert!(!m.doc.can_undo());
    }
    #[test]
    fn zero_width_moves_by_index_in_both_directions_including_wrap() {
        let (mut f, mut m, rx) = setup("α\nβ\n".as_bytes());
        f.open(1, &m, "(?m)^");
        f.accept(receive(&rx), 1, &m);
        for expected in [0, 3, 6, 0] {
            let (r, _) = f.go(1, &m, Direction::Next).unwrap();
            assert_eq!(r, expected..expected);
            apply(&mut m, &r);
        }
        assert_eq!(f.go(1, &m, Direction::Previous).unwrap().0, 6..6);
    }
    #[test]
    fn late_reply_cannot_retarget_after_cancel_tab_or_same_size_edit() {
        let (mut f, mut m, rx) = setup(b"AAA BBB");
        f.open(1, &m, "AAA");
        f.go(1, &m, Direction::Next);
        let stale = receive(&rx);
        f.close();
        f.open(2, &m, "BBB");
        assert!(f.accept(stale, 2, &m).is_none());
        f.go(2, &m, Direction::Next);
        let pending = receive(&rx);
        m.doc.replace(0..3, "CCC").unwrap();
        m.generation += 1;
        assert!(f.accept(pending, 2, &m).is_none());
        assert!(f.go(2, &m, Direction::Next).is_none());
        assert_eq!(m.range(), 0..0);
    }
    #[test]
    fn syntax_span_is_pattern_relative_and_rejected_paste_disarms_results() {
        let (mut f, m, rx) = setup(b"aaa b");
        f.open(1, &m, "(?=a)");
        f.accept(receive(&rx), 1, &m);
        assert!(f.message(Lang::En).0.contains("Look-around"));
        let span = f.error_span().unwrap();
        assert!("(?=a)".get(span).is_some());
        f.update(1, &m, "(a)\\1", false);
        f.accept(receive(&rx), 1, &m);
        assert!(f.message(Lang::En).0.contains("Backreferences"));
        f.update(1, &m, "aaa", false);
        f.accept(receive(&rx), 1, &m);
        assert!(f.go(1, &m, Direction::Next).is_some());
        f.reject_input(true);
        f.update(1, &m, "aaa", false);
        assert!(f.go(1, &m, Direction::Next).is_none());
        assert!(f.message(Lang::En).1);
    }
    #[test]
    fn actual_truncation_and_snapshot_cap_do_not_claim_total_or_leak_partial_results() {
        let (mut f, mut m, rx) = setup(&vec![b'x'; PREFIX + 30]);
        f.open(1, &m, "x");
        f.accept(receive(&rx), 1, &m);
        assert_eq!(f.message(Lang::En).0, "Showing first 2048");
        let (r, note) = f.go(1, &m, Direction::Next).unwrap();
        assert_eq!(r, 0..1);
        assert!(note.contains("prefix"));
        f.update(1, &m, &"p".repeat(MAX_REGEX_PATTERN_BYTES + 1), true);
        assert!(f.message(Lang::En).0.contains("4 KiB"));
        m.doc = Document::from_bytes(&vec![b'x'; MAX_REGEX_SNAPSHOT_BYTES as usize + 1]).unwrap();
        m.generation += 1;
        f.open(1, &m, "x");
        assert!(f.message(Lang::En).0.contains("4 MiB"));
        assert!(f.go(1, &m, Direction::Next).is_none());
    }
}
#[cfg(test)]
mod diagnostic_classes {
    use super::*;
    #[test]
    fn work_limit_compile_limit_cancel_and_unsupported_are_distinct_and_not_navigable() {
        let mut m = Model::new();
        m.doc = Document::from_bytes(b"synthetic").unwrap();
        let mut f = Finder::new(|_| {});
        f.key = Some(Key::new(1, &m));
        for (error, phrase) in [
            (RegexError::WorkLimit, "work limit"),
            (RegexError::ProgramTooLarge, "too complex"),
            (RegexError::Cancelled, "cancelled"),
            (RegexError::DocumentTooLarge { bytes: 5000000 }, "4 MiB"),
            (RegexError::InvalidMatchLimit { limit: 0 }, "not completed"),
        ] {
            f.phase = Phase::Error(error);
            let (s, is_error) = f.message(Lang::En);
            assert!(is_error && s.contains(phrase));
            assert!(f.go(1, &m, Direction::Next).is_none());
        }
    }
}
