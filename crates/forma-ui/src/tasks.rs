//! Explicit, window-scoped jobs. There is no workspace autorun or saved history.
//! File validation, child creation, stream drains and temporary builds stay off
//! the native event thread. Only inert, bounded text reaches the Carbon panel.
use crate::model::{Cmd, Lang};
use forma_tools::{terminal::OutputText, CommandSpec, OutputChunk, RunResult, Stream, TaskRunner};
use std::{
    io,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver},
        Arc,
    },
    thread::{self, JoinHandle},
    time::Duration,
};
const CAP: usize = 32 * 1024;
const ROW_CAP: usize = 320;
const COL_CAP: usize = 240;
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Program,
    Tests,
}
#[derive(Clone)]
pub struct Plan {
    pub kind: Kind,
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub manifest: Option<PathBuf>,
}
impl Plan {
    pub fn caption(&self, l: Lang) -> &'static str {
        match self.kind {
            Kind::Program => l.t("Run program", "Запуск программы", "运行程序"),
            Kind::Tests => l.t("Cargo tests", "Тесты Cargo", "Cargo 测试"),
        }
    }
    pub fn display_args(&self) -> String {
        serde_json::to_string(&self.args).unwrap_or_default()
    }
    fn execution(&self) -> io::Result<(CommandSpec, Option<tempfile::TempDir>)> {
        if !self.program.is_absolute()
            || !self.program.is_file()
            || !self.cwd.is_absolute()
            || !self.cwd.is_dir()
        {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "executable or working directory is unavailable",
            ));
        }
        let mut cmd = CommandSpec::new(&self.program)
            .cwd(&self.cwd)
            .args(&self.args)
            .capture_limit(CAP)
            .timeout(Duration::from_secs(300));
        let tmp = if self.kind == Kind::Tests {
            let mp = self.manifest.as_deref().ok_or_else(invalid)?;
            if !mp.is_file() || mp.file_name() != Some(std::ffi::OsStr::new("Cargo.toml")) {
                return Err(invalid());
            }
            let parent = std::env::temp_dir().canonicalize()?;
            if parent.starts_with(self.cwd.canonicalize()?) {
                return Err(invalid());
            }
            let t = tempfile::Builder::new()
                .prefix("forma-test-build-")
                .tempdir_in(parent)?;
            cmd = cmd.arg("--target-dir").arg(t.path());
            Some(t)
        } else {
            None
        };
        Ok((cmd, tmp))
    }
}
fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, "invalid task")
}
fn safe_text(s: &str) -> bool {
    !s.chars().any(|c|c.is_control()||matches!(c,'\u{061c}'|'\u{200e}'|'\u{200f}'|'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}'))
}
pub fn path(s: &str) -> Option<PathBuf> {
    (s.len() <= 4096 && safe_text(s) && Path::new(s).is_absolute()).then(|| PathBuf::from(s))
}
pub fn arguments(s: &str) -> Option<Vec<String>> {
    if s.len() > 8192 {
        return None;
    }
    let v: Vec<String> = if s.trim().is_empty() {
        Vec::new()
    } else {
        serde_json::from_str(s).ok()?
    };
    (v.len() <= 48 && v.iter().all(|a| a.len() <= 2048 && safe_text(a))).then_some(v)
}
pub fn cargo(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|s| s == "cargo" || s.eq_ignore_ascii_case("cargo.exe"))
}
pub fn cargo_plan(program: PathBuf, manifest: PathBuf) -> Option<Plan> {
    if !cargo(&program)
        || !program.is_absolute()
        || manifest.file_name()? != "Cargo.toml"
        || !manifest.is_absolute()
    {
        return None;
    }
    let cwd = manifest.parent()?.to_owned();
    let args = vec![
        "test".into(),
        "--offline".into(),
        "--locked".into(),
        "--color".into(),
        "never".into(),
        "--manifest-path".into(),
        manifest.to_str()?.into(),
    ];
    Some(Plan {
        kind: Kind::Tests,
        program,
        args,
        cwd,
        manifest: Some(manifest),
    })
}
#[derive(Default)]
pub struct Draft {
    pub program: Option<PathBuf>,
    pub args: Vec<String>,
    pub manifest: Option<PathBuf>,
}
#[derive(Default)]
struct Captured {
    clean: OutputText,
    text: String,
    used: usize,
}
impl Captured {
    fn feed(&mut self, raw: &[u8]) {
        let n = raw.len().min(CAP.saturating_sub(self.used));
        self.used += n;
        for block in raw[..n].chunks(OutputText::MAX_FEED_BYTES) {
            if let Ok(s) = self.clean.feed(block) {
                self.text.push_str(&s);
            }
        }
    }
}
struct Job {
    stop: Arc<AtomicBool>,
    preview: Receiver<OutputChunk>,
    done: Receiver<io::Result<RunResult>>,
    thread: Option<JoinHandle<()>>,
}
impl Job {
    fn new(plan: Plan) -> io::Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let cancel = Arc::clone(&stop);
        let (live, preview) = mpsc::sync_channel(8);
        let (tx, done) = mpsc::sync_channel(1);
        let thread = thread::Builder::new()
            .name("forma-panel-task".into())
            .spawn(move || {
                let result = (|| -> io::Result<RunResult> {
                    let (spec, _tmp) = plan.execution()?;
                    if cancel.load(Ordering::Acquire) {
                        return Ok(RunResult {
                            cancelled: true,
                            ..Default::default()
                        });
                    }
                    let h = TaskRunner::new(1).start(spec)?;
                    loop {
                        if cancel.load(Ordering::Acquire) {
                            h.cancel();
                        }
                        for _ in 0..8 {
                            let Some(e) = h.try_event() else { break };
                            let _ = live.try_send(e);
                        }
                        if let Some(result) = h.try_result()? {
                            return Ok(result);
                        }
                        thread::sleep(Duration::from_millis(12));
                    }
                })();
                // Temporary compiler files have already been dropped here.
                let _ = tx.send(result);
            })?;
        Ok(Self {
            stop,
            preview,
            done,
            thread: Some(thread),
        })
    }
}
impl Drop for Job {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}
#[derive(Default)]
enum Phase {
    #[default]
    Ready,
    Running,
    Stopping,
    Done {
        code: Option<i32>,
        signal: Option<i32>,
        cancelled: bool,
        timeout: bool,
        cut: bool,
    },
    Failed(io::ErrorKind),
}
pub struct Line {
    pub stream: Stream,
    pub text: String,
}
#[derive(Default)]
pub struct Tasks {
    pub open: bool,
    pub draft: Draft,
    pub plan: Option<Plan>,
    kind: Option<Kind>,
    phase: Phase,
    live: Option<Job>,
    out: Captured,
    err: Captured,
    pub lines: Vec<Line>,
    pub scroll: usize,
    excerpt: bool,
    pub review: usize,
}
impl Tasks {
    pub fn is_ready(&self) -> bool {
        matches!(self.phase, Phase::Ready)
    }
    pub fn busy(&self) -> bool {
        self.live.is_some()
    }
    pub fn can(&self, c: Cmd) -> bool {
        match c {
            Cmd::RunTask | Cmd::TestTask => !self.busy(),
            Cmd::ApproveTask => self.plan.is_some() && !self.busy(),
            Cmd::StopTask => matches!(self.phase, Phase::Running),
            Cmd::CopyTask => self.open && !matches!(self.phase, Phase::Ready),
            Cmd::ClearTask => self.open && !self.busy() && !matches!(self.phase, Phase::Ready),
            Cmd::TaskUp | Cmd::TaskDown => {
                self.open && (self.plan.is_some() || !self.lines.is_empty())
            }
            _ => true,
        }
    }
    pub fn quiet_draft(&mut self) {
        self.draft = Draft::default();
        self.plan = None;
    }
    pub fn start(&mut self) {
        if self.busy() {
            return;
        };
        let Some(plan) = self.plan.take() else { return };
        self.kind = Some(plan.kind);
        self.draft = Draft::default();
        self.clear_text();
        self.open = true;
        match Job::new(plan) {
            Ok(job) => {
                self.live = Some(job);
                self.phase = Phase::Running;
            }
            Err(e) => self.phase = Phase::Failed(e.kind()),
        }
    }
    pub fn stop(&mut self) {
        if let Some(h) = &self.live {
            h.stop.store(true, Ordering::Release);
            self.phase = Phase::Stopping;
        }
    }
    fn clear_text(&mut self) {
        self.out = Default::default();
        self.err = Default::default();
        self.lines.clear();
        self.scroll = 0;
        self.excerpt = false;
    }
    pub fn clear(&mut self) {
        if !self.busy() {
            self.clear_text();
            self.kind = None;
            self.phase = Phase::Ready;
        }
    }
    pub fn status(&self, l: Lang) -> String {
        let mut p = match self.phase {
            Phase::Ready => l.t("Ready", "Готово к запуску", "就绪").into(),
            Phase::Running => l.t("Running", "Выполняется", "运行中").into(),
            Phase::Stopping => l.t("Stopping…", "Остановка…", "正在停止…").into(),
            Phase::Failed(k) => format!(
                "{} ({k:?})",
                l.t("Could not run", "Не удалось запустить", "无法运行")
            ),
            Phase::Done {
                code,
                signal,
                cancelled,
                timeout,
                cut,
            } => {
                let mut p = if cancelled {
                    l.t("Cancelled", "Отменено", "已取消").into()
                } else if timeout {
                    l.t("Timed out", "Превышено время", "已超时").into()
                } else if let Some(c) = code {
                    format!("{} {c}", l.t("Exit", "Код выхода", "退出码"))
                } else if let Some(c) = signal {
                    format!("{} {c}", l.t("Signal", "Сигнал", "信号"))
                } else {
                    l.t(
                        "Exited without a code",
                        "Завершено без кода",
                        "已退出，无退出码",
                    )
                    .into()
                };
                if cut {
                    p.push_str(l.t(" · output limited", " · вывод ограничен", " · 输出已截断"));
                }
                p
            }
        };
        if self.excerpt {
            p.push_str(l.t(" · display excerpt", " · показан фрагмент", " · 显示节选"));
        }
        match self.kind {
            None => p,
            Some(Kind::Program) => format!("{} · {p}", l.t("Run", "Запуск", "运行")),
            Some(Kind::Tests) => {
                format!("{} · {p}", l.t("Cargo tests", "Тесты Cargo", "Cargo 测试"))
            }
        }
    }
    pub fn failed(&self) -> bool {
        matches!(
            self.phase,
            Phase::Failed(_)
                | Phase::Done { code: None, .. }
                | Phase::Done { timeout: true, .. }
                | Phase::Done {
                    cancelled: true,
                    ..
                }
        ) || matches!(self.phase,Phase::Done{code:Some(c),..}if c!=0)
    }
    fn rebuild(&mut self) {
        let mut rows = std::collections::VecDeque::with_capacity(ROW_CAP);
        self.excerpt = false;
        for (stream, s) in [
            (Stream::Stdout, &self.out.text),
            (Stream::Stderr, &self.err.text),
        ] {
            for line in s.lines() {
                if rows.len() == ROW_CAP {
                    self.excerpt = true;
                    rows.pop_front();
                }
                let mut chars = line.chars();
                let mut text: String = chars
                    .by_ref()
                    .take(COL_CAP)
                    .map(|v| if v == '\t' { ' ' } else { v })
                    .collect();
                if chars.next().is_some() {
                    self.excerpt = true;
                    text.push('…');
                }
                rows.push_back(Line { stream, text });
            }
        }
        self.lines = rows.into();
        self.scroll = self.scroll.min(self.lines.len().saturating_sub(1));
    }
    pub fn move_scroll(&mut self, up: bool, n: usize) {
        let max = self.lines.len().saturating_sub(1);
        self.scroll = if up {
            self.scroll.saturating_add(n).min(max)
        } else {
            self.scroll.saturating_sub(n)
        };
    }
    pub fn copy(&self, l: Lang) -> String {
        format!(
            "{}\n[stdout]\n{}\n[stderr]\n{}",
            self.status(l),
            self.out.text,
            self.err.text
        )
    }
    pub fn poll(&mut self) -> bool {
        let Some(job) = self.live.as_ref() else {
            return false;
        };
        let mut changed = false;
        for _ in 0..8 {
            let Ok(e) = job.preview.try_recv() else { break };
            match e.stream {
                Stream::Stdout => self.out.feed(&e.bytes),
                Stream::Stderr => self.err.feed(&e.bytes),
            };
            changed = true;
        }
        let end = match job.done.try_recv() {
            Ok(r) => Some(r),
            Err(mpsc::TryRecvError::Disconnected) => {
                Some(Err(io::Error::other("task worker stopped")))
            }
            Err(mpsc::TryRecvError::Empty) => None,
        };
        if let Some(r) = end {
            self.live.take();
            changed = true;
            match r {
                Err(e) => self.phase = Phase::Failed(e.kind()),
                Ok(r) => {
                    self.out = Default::default();
                    self.err = Default::default();
                    self.out.feed(&r.stdout);
                    self.err.feed(&r.stderr);
                    self.phase = Phase::Done {
                        code: r.exit_code,
                        signal: r.signal,
                        cancelled: r.cancelled,
                        timeout: r.timed_out,
                        cut: r.stdout_truncated || r.stderr_truncated,
                    };
                }
            }
        }
        if changed {
            self.rebuild();
        }
        changed
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn literal_args_are_never_shell_tokens() {
        assert_eq!(
            arguments(r#"["one two", "", "λ", "*.rs", "$NO_EVAL"]"#).unwrap(),
            ["one two", "", "λ", "*.rs", "$NO_EVAL"]
        );
        assert!(arguments(r#"["a\n"]"#).is_none());
        assert!(arguments("one --two").is_none());
        assert!(path("relative/program").is_none());
    }
    #[test]
    fn inert_bounded_separate_streams() {
        let mut t = Tasks::default();
        t.out.feed(b"out\x1b]52;c;private");
        t.out.feed(b"\x07one\n");
        t.err.feed(b"err\x1b[31mred\n");
        t.rebuild();
        assert_eq!(t.lines[0].text, "outone");
        assert_eq!(t.lines[1].text, "errred");
        assert!(!t.copy(Lang::En).contains("private"));
        t.out.feed(&vec![b'a'; CAP * 2]);
        assert!(t.out.used <= CAP);
    }
}
