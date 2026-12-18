//! Single, explicitly launched window-local PTY. No history file, clipboard
//! bridge, shell inference or escape interpreter other than Tools sanitization.
use crate::{
    layout::Rect,
    model::{Cmd, Lang},
    tasks,
};
use forma_tools::terminal::{Key, TerminalExit, TerminalSession, TerminalSize, TerminalSpec};
use std::{
    collections::VecDeque,
    io::ErrorKind,
    ops::Range,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

pub const ROW: f32 = 17.;
pub const FONT: f32 = 12.5;
const POLL: Duration = Duration::from_millis(32);
const MAX_ROWS: usize = 256;
const MAX_BYTES: usize = 32 * 1024;
const MAX_LINE_BYTES: usize = 1024;

pub fn path(value: &str) -> Option<PathBuf> {
    tasks::path(value).filter(|path| local_shape(path))
}

#[cfg(not(windows))]
fn local_shape(_: &Path) -> bool {
    // POSIX does not distinguish mounted remote storage by path shape.
    true
}

#[cfg(windows)]
fn local_shape(path: &Path) -> bool {
    use std::path::{Component, Prefix};
    matches!(path.components().next(), Some(Component::Prefix(prefix))
        if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
}

pub struct Plan {
    pub program: PathBuf,
    pub cwd: PathBuf,
}

#[derive(Default)]
struct History {
    rows: VecDeque<String>,
    bytes: usize,
    scroll: usize,
    new_line: bool,
    line_cut: bool,
    trimmed: bool,
}
impl History {
    fn feed(&mut self, text: &str) {
        for (i, line) in text.split('\n').enumerate() {
            if i != 0 {
                // A newline completes the current line, including blank lines;
                // don't allocate a phantom empty row after a terminal newline.
                if self.rows.is_empty() || self.new_line {
                    self.push_row();
                }
                self.new_line = true;
            }
            if line.is_empty() {
                continue;
            }
            if self.rows.is_empty() || self.new_line {
                self.push_row();
                self.new_line = false;
            }
            if !self.line_cut {
                let dest = self.rows.back_mut().expect("row already initialized");
                if line.len() <= MAX_LINE_BYTES - dest.len() {
                    dest.push_str(line);
                    self.bytes += line.len();
                } else {
                    let n = dest.floor_char_boundary(dest.len().min(MAX_LINE_BYTES - 3));
                    self.bytes -= dest.len() - n;
                    dest.truncate(n);
                    let end = line.floor_char_boundary((MAX_LINE_BYTES - n - 3).min(line.len()));
                    dest.push_str(&line[..end]);
                    dest.push('…');
                    self.bytes += end + 3;
                    self.trimmed = true;
                    self.line_cut = true;
                }
            }
            self.prune();
        }
        self.prune();
    }
    fn push_row(&mut self) {
        self.rows.push_back(String::new());
        self.line_cut = false;
        if self.scroll != 0 {
            self.scroll = self.scroll.saturating_add(1);
        }
    }
    fn prune(&mut self) {
        while self.rows.len() > MAX_ROWS || self.bytes > MAX_BYTES {
            if let Some(first) = self.rows.pop_front() {
                self.bytes -= first.len();
                self.trimmed = true;
            }
        }
        self.scroll = self.scroll.min(self.rows.len().saturating_sub(1));
    }
    fn window(&self, count: usize) -> Range<usize> {
        let total = self.rows.len();
        let end = total - self.scroll.min(total.saturating_sub(count));
        end.saturating_sub(count)..end
    }
    fn scroll(&mut self, count: usize, delta: i64) {
        self.scroll = self
            .scroll
            .saturating_add_signed(delta as isize)
            .min(self.rows.len().saturating_sub(count));
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum Phase {
    #[default]
    Idle,
    Starting,
    Running(TerminalSize),
    Stopping,
    Exited(TerminalExit),
    Failed {
        kind: ErrorKind,
        during_stop: bool,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum InputIssue {
    NotRunning,
    Full,
    Invalid,
    Closed,
}

#[derive(Default)]
pub struct Poll {
    pub redraw: bool,
    /// Cleanly confirmed session completion (true), or unverified shutdown.
    pub closed: Option<bool>,
}

#[derive(Default)]
pub struct Panel {
    pub open: bool,
    pub capture: bool,
    pub preedit: String,
    pub program: Option<PathBuf>,
    pub review: Option<Plan>,
    session: Option<TerminalSession>,
    history: History,
    hidden_output: bool,
    output_loss: bool,
    phase: Phase,
    issue: Option<InputIssue>,
    size: Option<TerminalSize>,
    deadline: Option<Instant>,
}
impl Panel {
    pub fn busy(&self) -> bool {
        self.session.is_some()
    }
    pub fn accepting(&self) -> bool {
        matches!(self.phase, Phase::Running(_))
    }
    pub fn stopping(&self) -> bool {
        self.phase == Phase::Stopping
    }
    pub fn failed(&self) -> bool {
        matches!(self.phase, Phase::Failed { .. })
            || matches!(self.phase, Phase::Exited(exit) if !exit.stopped && !exit.success())
    }
    pub fn can(&self, c: Cmd) -> bool {
        match c {
            Cmd::TerminalPrepare => !self.busy(),
            Cmd::TerminalApprove => !self.busy() && self.review.is_some(),
            Cmd::TerminalStop => self.busy() && !self.stopping(),
            Cmd::TerminalCapture => self.open && (self.busy() || self.capture),
            Cmd::TerminalUp | Cmd::TerminalDown => self.open && !self.history.rows.is_empty(),
            _ => true,
        }
    }
    pub fn deadline(&self) -> Option<Instant> {
        self.deadline
    }
    pub fn discard_setup(&mut self) {
        self.review = None;
        self.program = None;
    }
    pub fn hide(&mut self) {
        self.open = false;
        self.capture = false;
        self.preedit.clear();
        self.hidden_output |= !self.history.rows.is_empty();
        self.history = History::default();
        self.issue = None;
    }
    pub fn start(&mut self, plan: Plan, size: TerminalSize, now: Instant) -> bool {
        if self.busy() {
            return false;
        }
        self.discard_setup();
        self.history = History::default();
        self.hidden_output = false;
        self.output_loss = false;
        self.issue = None;
        self.preedit.clear();
        self.open = true;
        match TerminalSession::launch(TerminalSpec::new(plan.program).cwd(plan.cwd).size(size)) {
            Ok(s) => {
                self.session = Some(s);
                self.phase = Phase::Starting;
                self.size = Some(size);
                self.deadline = Some(now);
                true
            }
            Err(e) => {
                self.phase = Phase::Failed {
                    kind: e.kind(),
                    during_stop: false,
                };
                false
            }
        }
    }
    pub fn stop(&mut self) {
        if let Some(s) = &self.session {
            s.stop();
            self.issue = None;
            self.preedit.clear();
            self.phase = Phase::Stopping;
            self.deadline = Some(Instant::now());
        }
    }
    pub fn resize(&mut self, next: TerminalSize) {
        if self.open && !self.stopping() && self.size != Some(next) {
            if let Some(s) = &self.session {
                if s.resize(next).is_ok() {
                    self.size = Some(next);
                }
            }
        }
    }
    pub fn poll(&mut self, now: Instant) -> Poll {
        let mut p = Poll::default();
        if self.deadline.is_none_or(|t| t > now) {
            return p;
        }
        let Some(s) = self.session.as_ref() else {
            self.deadline = None;
            return p;
        };
        let phase = self.phase;
        if !self.stopping() {
            if let Some(size) = s.actual_size() {
                self.phase = Phase::Running(size);
            }
        }
        for _ in 0..8 {
            let Some(row) = s.try_output() else { break };
            if self.open {
                self.history.feed(&row.text);
                p.redraw = true;
            } else {
                self.hidden_output = true;
            }
        }
        match s.try_exit() {
            Ok(None) => self.deadline = Some(now + POLL),
            result => {
                // Outcome is sent after the output worker joins. Drain its
                // remaining bounded queue before showing the final status.
                while let Some(row) = s.try_output() {
                    if self.open {
                        self.history.feed(&row.text);
                    } else {
                        self.hidden_output = true;
                    }
                }
                self.session = None;
                self.deadline = None;
                self.issue = None;
                self.preedit.clear();
                match result {
                    Ok(Some(exit)) => {
                        self.output_loss = exit.dropped_output > 0 || exit.incomplete_output;
                        self.phase = Phase::Exited(exit);
                        p.closed = Some(true);
                    }
                    Err(e) => {
                        self.phase = Phase::Failed {
                            kind: e.kind(),
                            during_stop: phase == Phase::Stopping,
                        };
                        p.closed = Some(false);
                    }
                    Ok(None) => unreachable!("pending handled above"),
                }
            }
        }
        p.redraw |= self.phase != phase;
        p
    }
    pub fn press(&mut self, key: Key) {
        self.send(|s| s.press(key));
    }
    pub fn text(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        if text.len() > forma_tools::terminal::MAX_INPUT_BYTES || text.chars().any(char::is_control)
        {
            self.issue = Some(InputIssue::Invalid);
            return;
        }
        self.send(|s| s.type_text(text));
    }
    fn send(&mut self, f: impl FnOnce(&TerminalSession) -> std::io::Result<()>) {
        if !self.open || !self.capture {
            return;
        }
        if !self.accepting() {
            self.issue = Some(InputIssue::NotRunning);
            return;
        }
        self.issue = self.session.as_ref().and_then(|s| {
            f(s).err().map(|e| match e.kind() {
                ErrorKind::WouldBlock => InputIssue::Full,
                ErrorKind::InvalidInput => InputIssue::Invalid,
                _ => InputIssue::Closed,
            })
        });
    }
    pub fn rows(&self) -> &VecDeque<String> {
        &self.history.rows
    }
    pub fn range(&self, count: usize) -> Range<usize> {
        self.history.window(count)
    }
    pub fn scroll(&mut self, count: usize, delta: i64) {
        self.history.scroll(count, delta);
    }
    pub fn finish_after_loop(&mut self) {
        let Some(s) = self.session.take() else { return };
        s.stop();
        let limit = Instant::now() + Duration::from_secs(2);
        while Instant::now() < limit {
            for _ in 0..8 {
                if s.try_output().is_none() {
                    break;
                }
            }
            if !matches!(s.try_exit(), Ok(None)) {
                break;
            }
            std::thread::sleep(Duration::from_millis(8));
        }
    }
    pub fn status(&self, l: Lang) -> String {
        match self.phase {
            Phase::Idle => l.t("No process", "Нет процесса", "没有进程").into(),
            Phase::Starting => l.t("Starting…", "Запуск…", "正在启动…").into(),
            Phase::Running(s) => format!(
                "{} · {} × {}",
                l.t("Running", "Работает", "运行中"),
                s.rows,
                s.cols
            ),
            Phase::Stopping => l.t("Stopping…", "Остановка…", "正在停止…").into(),
            Phase::Exited(exit) => {
                if exit.stopped {
                    l.t("Stopped", "Остановлен", "已停止").into()
                } else if exit.timed_out {
                    l.t("Timed out", "Время вышло", "已超时").into()
                } else if let Some(code) = exit.exit_code {
                    format!("{} {code}", l.t("Exit code", "Код выхода", "退出码"))
                } else if let Some(signal) = exit.signal {
                    format!("{} {signal}", l.t("Signal", "Сигнал", "信号"))
                } else {
                    l.t("Exited", "Завершён", "已退出").into()
                }
            }
            Phase::Failed {
                during_stop: true, ..
            } => l
                .t(
                    "Stop not verified",
                    "Остановка не подтверждена",
                    "未能确认已停止",
                )
                .into(),
            Phase::Failed { kind, .. } => match kind {
                ErrorKind::NotFound => l.t(
                    "Executable or directory not found",
                    "Не найден файл или рабочая папка",
                    "找不到可执行文件或目录",
                ),
                ErrorKind::PermissionDenied => l.t("Permission denied", "Нет доступа", "权限不足"),
                ErrorKind::Unsupported => l.t(
                    "Native terminal unavailable",
                    "Системный терминал недоступен",
                    "不支持原生终端",
                ),
                ErrorKind::InvalidInput => l.t(
                    "Invalid local executable or directory",
                    "Неподходящий файл или рабочая папка",
                    "无效的本地可执行文件或目录",
                ),
                ErrorKind::WouldBlock => l.t(
                    "Terminal limit reached",
                    "Достигнут лимит терминалов",
                    "已达终端上限",
                ),
                _ => l.t(
                    "Terminal session failed",
                    "Ошибка сеанса терминала",
                    "终端会话失败",
                ),
            }
            .into(),
        }
    }
    pub fn input_notice(&self, l: Lang) -> Option<&'static str> {
        match self.issue? {
            InputIssue::NotRunning => Some(l.t(
                "Input not sent: no running process",
                "Ввод не отправлен: нет активного процесса",
                "输入未发送：无运行中的进程",
            )),
            InputIssue::Full => Some(l.t(
                "Input queue full. Retry the last key.",
                "Очередь ввода заполнена. Повторите последнюю клавишу.",
                "输入队列已满，请重试最后一次按键。",
            )),
            InputIssue::Invalid => Some(l.t(
                "Input rejected (4 KiB or control limit)",
                "Ввод отклонён: 4 КиБ или управляющий символ",
                "输入已拒绝（4 KiB 或控制字符限制）",
            )),
            InputIssue::Closed => Some(l.t(
                "Input not sent: terminal closed",
                "Ввод не отправлен: терминал закрыт",
                "输入未发送：终端已关闭",
            )),
        }
    }
    pub fn output_notice(&self, l: Lang) -> Option<&'static str> {
        if self.output_loss || self.history.trimmed {
            Some(l.t("Output limited", "Вывод ограничен", "输出受限"))
        } else if self.hidden_output {
            Some(l.t(
                "Hidden output discarded",
                "Скрытый вывод удалён",
                "隐藏时的输出已丢弃",
            ))
        } else {
            None
        }
    }
}

#[derive(Clone, Copy)]
pub struct Geometry {
    pub status: Rect,
    pub output: Rect,
    pub footer: Rect,
}
impl Geometry {
    pub fn new(panel: Rect) -> Self {
        let header = 30f32.min(panel.h);
        let status_h = 22f32.min((panel.h - header).max(0.));
        let footer_h = if panel.h >= header + status_h + ROW + 22. {
            22.
        } else {
            0.
        };
        Self {
            status: Rect::new(panel.x, panel.y + header, panel.w, status_h),
            output: Rect::new(
                panel.x + 7.,
                panel.y + header + status_h,
                panel.w - 14.,
                panel.h - header - status_h - footer_h,
            ),
            footer: Rect::new(panel.x, panel.bottom() - footer_h, panel.w, footer_h),
        }
    }
    pub fn rows(self) -> usize {
        ((self.output.h / ROW).floor() as usize).max(1)
    }
    pub fn device(self, mono_advance: f32) -> TerminalSize {
        TerminalSize {
            rows: self.rows().min(512) as u16,
            cols: ((self.output.w - 8.) / mono_advance.max(1.))
                .floor()
                .clamp(1., 1024.) as u16,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_reads_and_newlines_keep_real_blank_rows() {
        let mut h = History::default();
        for s in ["\n", "λ", "人\n\n", "one\ntwo", "\n"] {
            h.feed(s);
        }
        assert_eq!(h.rows, ["", "λ人", "", "one", "two"]);
        assert_eq!(h.bytes, "λ人onetwo".len());
        assert!(!h.trimmed);
    }

    #[test]
    fn history_limits_and_scrolling_do_not_split_utf8_or_grow() {
        let mut h = History::default();
        h.feed(&"😀".repeat(500));
        let line = h.rows[0].clone();
        h.feed("a");
        assert_eq!(h.rows[0], line);
        assert!(line.len() <= MAX_LINE_BYTES && line.ends_with('…'));
        for _ in 0..4 * MAX_ROWS {
            h.feed("\nx");
        }
        assert_eq!(h.rows.len(), MAX_ROWS);
        h.scroll(6, i64::MAX);
        assert_eq!(h.window(6), 0..6);
        h.scroll(6, i64::MIN);
        assert_eq!(h.window(6), MAX_ROWS - 6..MAX_ROWS);
        for _ in 0..80 {
            h.feed(&format!("\n{}", "λ".repeat(450)));
        }
        assert!(h.bytes <= MAX_BYTES);
        assert_eq!(h.bytes, h.rows.iter().map(String::len).sum::<usize>());
        assert!(h.trimmed);
    }

    #[test]
    fn host_size_uses_the_same_visible_output_geometry() {
        let small = Geometry::new(Rect::new(0., 0., 260., 120.)).device(7.5);
        let large = Geometry::new(Rect::new(50., 20., 1000., 240.)).device(7.5);
        assert_eq!(small, TerminalSize::new(2, 31).unwrap());
        assert_eq!(large, TerminalSize::new(9, 130).unwrap());
    }
}
