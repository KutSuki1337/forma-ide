#[path = "column.rs"]
pub(super) mod column;
#[path = "multicursor.rs"]
mod multi;
use crate::bytes::{Dialog as HexDialog, Page};
use crate::folding::{FoldState, FoldView, Revision, SourcePosition};
use crate::lexical::Language;
use crate::{layout::Layout, theme::LINE};
use forma_recovery::Journal;
use forma_text::Document;
pub(super) use multi::Caret;
use std::{
    fs,
    ops::Range,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

#[derive(Default, Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    #[default]
    En,
    Ru,
    Zh,
}
impl Lang {
    pub fn from_env() -> Self {
        let v = ["FORMA_LANG", "LC_ALL", "LC_MESSAGES", "LANG"]
            .iter()
            .find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty()))
            .unwrap_or_default()
            .to_ascii_lowercase();
        if v.starts_with("ru") {
            Self::Ru
        } else if v.starts_with("zh") {
            Self::Zh
        } else {
            Self::En
        }
    }
    pub fn t(self, en: &'static str, ru: &'static str, zh: &'static str) -> &'static str {
        match self {
            Self::En => en,
            Self::Ru => ru,
            Self::Zh => zh,
        }
    }
    pub fn next(self) -> Self {
        match self {
            Self::En => Self::Ru,
            Self::Ru => Self::Zh,
            Self::Zh => Self::En,
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Cmd {
    FindLiteral,
    FindRegex,
    RegexPrevious,
    RegexNext,
    ColumnGrid,
    ColumnPad,
    AddCaretAbove,
    AddCaretBelow,
    KeepCaret,
    ReplacePanel,
    ReplaceNeedle,
    ReplaceText,
    ReplacePrev,
    ReplaceNext,
    ReplaceOne,
    ReplaceAll,
    ReplaceBack,
    ReplaceConfirm,
    Fold,
    Unfold,
    FoldRow(u64),
    Symbols,
    LocalDefinition,
    PythonNextUse,
    RustLocalDefinition,
    SymbolRow(usize),
    New,
    Open,
    Save,
    SaveAs,
    Undo,
    Redo,
    Find,
    Sidebar,
    ToggleMinimap,
    ToggleStickyScroll,
    DesignForm,
    ImportGeneratedHtml,
    NewFormStarter,
    FormMode,
    FormUndo,
    FormRedo,
    FormExport,
    FormCreateHtml,
    FormFlipInner,
    FormClose,
    FormBack,
    FormDiscard,
    MinimapFocus,
    Palette,
    FileMenu,
    EditMenu,
    ViewMenu,
    ZoomIn,
    ZoomOut,
    ZoomReset,
    Language,
    Motion,
    Close,
    Submit,
    Cancel,
    Discard,
    ByteGoto,
    BytePrev,
    ByteNext,
    ByteEdit,
    ByteExport,
    ByteApprove,
    ByteBack,
    ByteReviewPrev,
    ByteReviewNext,
    ByteDone,
    ProjectFind,
    ProjectRow(usize),
    DatabaseOpen,
    DatabaseTable(usize),
    DatabaseColumn(usize),
    DatabasePreview,
    DatabaseRelationships,
    DatabaseBackToSchema,
    DatabasePreviousRow,
    DatabaseNextRow,
    TerminalPanel,
    TerminalPrepare,
    TerminalStop,
    TerminalCapture,
    TerminalApprove,
    TerminalUp,
    TerminalDown,
    TaskPanel,
    RunTask,
    TestTask,
    StopTask,
    CopyTask,
    ClearTask,
    ApproveTask,
    TaskUp,
    TaskDown,
    SelectTab(u64),
    CloseTab(u64),
    CloseCurrent,
    NextTab,
    PreviousTab,
    OpenFile(usize),
    MenuRow(usize),
}
impl Cmd {
    pub fn label(self, l: Lang) -> &'static str {
        use Cmd::*;
        match self {
            New => l.t("New file", "Создать файл", "新建文件"),
            Open => l.t("Open file", "Открыть файл", "打开文件"),
            Save => l.t("Save", "Сохранить", "保存"),
            SaveAs => l.t("Save as", "Сохранить как", "另存为"),
            Undo => l.t("Undo", "Отменить", "撤销"),
            Redo => l.t("Redo", "Повторить", "重做"),
            FindLiteral => l.t("Literal", "Текст", "字面量"),
            FindRegex => l.t(".* Regex", ".* Regex", ".* 正则"),
            RegexPrevious => l.t("Previous", "Назад", "上一个"),
            RegexNext => l.t("Next", "Вперёд", "下一个"),
            ColumnGrid => l.t(
                "Column selection grid",
                "Прямоугольное выделение",
                "矩形列选择",
            ),
            ColumnPad => l.t(
                "Toggle padding before column edits",
                "Переключить отступ перед правкой столбца",
                "切换列编辑前的空格填充",
            ),
            AddCaretAbove => l.t(
                "Add cursor above",
                "Добавить курсор сверху",
                "在上方添加光标",
            ),
            AddCaretBelow => l.t(
                "Add cursor below",
                "Добавить курсор снизу",
                "在下方添加光标",
            ),
            KeepCaret => l.t(
                "Keep primary cursor",
                "Оставить основной курсор",
                "保留主光标",
            ),
            ReplacePanel => l.t("Find and replace…", "Найти и заменить…", "查找和替换…"),
            ReplaceNeedle => l.t("Find", "Найти", "查找"),
            ReplaceText => l.t("Replace with", "Заменить на", "替换为"),
            ReplacePrev => l.t("Previous", "Назад", "上一个"),
            ReplaceNext => l.t("Next", "Далее", "下一个"),
            ReplaceOne => l.t("Replace", "Заменить", "替换"),
            ReplaceAll | ReplaceConfirm => l.t("Replace all", "Заменить все", "全部替换"),
            ReplaceBack => l.t("Cancel", "Отмена", "取消"),
            Find => l.t("Find in file", "Найти в файле", "在文件中查找"),
            Sidebar => l.t(
                "Toggle explorer",
                "Показать / скрыть проводник",
                "切换资源管理器",
            ),
            ToggleMinimap => l.t(
                "Toggle minimap",
                "Показать / скрыть миникарту",
                "切换缩略图",
            ),
            ToggleStickyScroll => l.t(
                "Toggle sticky scroll",
                "Закреплять заголовок блока",
                "切换粘性滚动",
            ),
            DesignForm => l.t(
                "Design Forma form…",
                "Конструктор формы Forma…",
                "设计 Forma 表单…",
            ),
            ImportGeneratedHtml => l.t(
                "Import generated HTML…",
                "Импорт HTML Forma…",
                "导入 Forma 生成的 HTML…",
            ),
            NewFormStarter => l.t(
                "New Forma form (v2)",
                "Новая форма Forma (v2)",
                "新建 Forma 表单（v2）",
            ),
            FormMode => l.t("Preview", "Предпросмотр", "预览"),
            FormUndo => l.t("Undo", "Отменить", "撤销"),
            FormRedo => l.t("Redo", "Повторить", "重做"),
            FormExport => l.t("Export JSON", "Экспорт JSON", "导出 JSON"),
            FormCreateHtml => l.t("Create HTML tab", "Новая вкладка HTML", "新建 HTML 标签页"),
            FormFlipInner => l.t("Change inner axis", "Ось вложенного стека", "切换内层方向"),
            FormClose => l.t("Close", "Закрыть", "关闭"),
            FormBack => l.t("Keep editing", "Продолжить правку", "继续编辑"),
            FormDiscard => l.t("Discard", "Сбросить", "放弃"),
            MinimapFocus => l.t("Minimap", "Миникарта", "缩略图"),
            Palette => l.t("Commands", "Команды", "命令"),
            FileMenu => l.t("File", "Файл", "文件"),
            EditMenu => l.t("Edit", "Правка", "编辑"),
            ViewMenu => l.t("View", "Вид", "视图"),
            ZoomIn => l.t(
                "Increase editor font",
                "Увеличить шрифт кода",
                "放大编辑器字体",
            ),
            ZoomOut => l.t(
                "Decrease editor font",
                "Уменьшить шрифт кода",
                "缩小编辑器字体",
            ),
            ZoomReset => l.t(
                "Reset editor font",
                "Сбросить размер шрифта",
                "重置编辑器字体",
            ),
            Language => l.t("Switch language", "Сменить язык", "切换语言"),
            Motion => l.t(
                "Toggle reduced motion",
                "Переключить анимацию",
                "切换减少动态效果",
            ),
            Close => l.t("Close window", "Закрыть окно", "关闭窗口"),
            Submit => l.t("Continue", "Продолжить", "继续"),
            Cancel => l.t("Cancel", "Отмена", "取消"),
            Discard => l.t("Discard changes", "Не сохранять", "放弃更改"),
            ByteGoto => l.t("Go to byte offset", "К смещению", "转到字节偏移"),
            BytePrev => l.t("Previous page", "Предыдущая страница", "上一页"),
            ByteNext => l.t("Next page", "Следующая страница", "下一页"),
            ByteEdit => l.t("Edit byte", "Изменить байт", "编辑字节"),
            ByteExport => l.t("Export new copy", "Экспорт новой копии", "导出新副本"),
            ByteApprove => l.t("Create copy", "Создать копию", "创建副本"),
            ByteBack => l.t("Back", "Назад", "返回"),
            ByteReviewPrev => l.t("Previous", "Назад", "上一页"),
            ByteReviewNext => l.t("Next", "Далее", "下一页"),
            ByteDone => l.t("OK", "ОК", "确定"),
            Symbols => l.t(
                "Go to document symbol…",
                "К объявлению в файле…",
                "转到文档符号…",
            ),
            LocalDefinition => l.t(
                "Go to Python local definition",
                "К локальному определению Python",
                "跳转到 Python 本地定义",
            ),
            PythonNextUse => l.t(
                "Next Python local use",
                "Следующее локальное использование Python",
                "下一个 Python 局部用法",
            ),
            RustLocalDefinition => l.t(
                "Go to explicit Rust local binding",
                "К явной локальной привязке Rust",
                "跳转到 Rust 显式本地绑定",
            ),
            Fold => l.t(
                "Fold from current line",
                "Свернуть с текущей строки",
                "折叠当前行",
            ),
            Unfold => l.t(
                "Unfold current line",
                "Развернуть текущую строку",
                "展开当前行",
            ),
            SymbolRow(_) | FoldRow(_) => "",
            ProjectFind => l.t("Find in Project…", "Найти в проекте…", "在项目中查找…"),
            ProjectRow(_) => "",
            DatabaseOpen => l.t("SQLite schema…", "Схема SQLite…", "SQLite 架构…"),
            DatabaseTable(_)
            | DatabaseColumn(_)
            | DatabasePreview
            | DatabaseRelationships
            | DatabaseBackToSchema
            | DatabasePreviousRow
            | DatabaseNextRow => "",
            TerminalPanel => l.t("Terminal panel", "Панель терминала", "终端面板"),
            TerminalPrepare => l.t("Set up terminal…", "Настроить терминал…", "设置终端…"),
            TerminalStop => l.t("Stop terminal", "Остановить терминал", "停止终端"),
            TerminalCapture => l.t(
                "Focus terminal input",
                "Фокус ввода терминала",
                "聚焦终端输入",
            ),
            TerminalApprove => l.t("Start terminal", "Запустить терминал", "启动终端"),
            TerminalUp => l.t(
                "Earlier terminal output",
                "Предыдущий вывод терминала",
                "较早终端输出",
            ),
            TerminalDown => l.t(
                "Later terminal output",
                "Следующий вывод терминала",
                "较晚终端输出",
            ),
            TaskPanel => l.t(
                "Run & Tests panel",
                "Панель запуска и тестов",
                "运行与测试面板",
            ),
            RunTask => l.t("Run program…", "Запустить программу…", "运行程序…"),
            TestTask => l.t("Cargo tests…", "Тесты Cargo…", "Cargo 测试…"),
            StopTask => l.t("Stop task", "Остановить задачу", "停止任务"),
            CopyTask => l.t("Copy output", "Скопировать вывод", "复制输出"),
            ClearTask => l.t("Clear output", "Очистить вывод", "清除输出"),
            ApproveTask => l.t("Run once", "Запустить один раз", "运行一次"),
            TaskUp => l.t("Earlier output", "Предыдущий вывод", "较早输出"),
            TaskDown => l.t("Later output", "Следующий вывод", "较晚输出"),
            SelectTab(_) | OpenFile(_) | MenuRow(_) => "",
            CloseTab(_) | CloseCurrent => l.t("Close tab", "Закрыть вкладку", "关闭标签页"),
            NextTab => l.t("Next tab", "Следующая вкладка", "下一个标签页"),
            PreviousTab => l.t("Previous tab", "Предыдущая вкладка", "上一个标签页"),
        }
    }
    pub fn shortcut(self) -> &'static str {
        use Cmd::*;
        let mac = cfg!(target_os = "macos");
        match (self, mac) {
            (ColumnGrid, true) => "⇧ ⌘ L",
            (ColumnGrid, false) => "Ctrl+Shift+L",
            (ColumnPad, _) => "F8",
            (AddCaretAbove, true) => "⌥ ⌘ ↑",
            (AddCaretBelow, true) => "⌥ ⌘ ↓",
            (AddCaretAbove, false) => "Ctrl+Alt+↑",
            (AddCaretBelow, false) => "Ctrl+Alt+↓",
            (KeepCaret, _) => "Esc",
            (ReplacePanel, true) => "⌥ ⌘ F",
            (ReplacePanel, false) => "Ctrl+H",
            (Fold, true) => "⇧ ⌘ [",
            (Fold, false) => "Ctrl+Shift+[",
            (Unfold, true) => "⇧ ⌘ ]",
            (Unfold, false) => "Ctrl+Shift+]",
            (Symbols, true) => "⇧ ⌘ O",
            (Symbols, false) => "Ctrl+Shift+O",
            (LocalDefinition | RustLocalDefinition, _) => "F12",
            (PythonNextUse, true) => "⇧ F12",
            (PythonNextUse, false) => "Shift+F12",
            (ProjectFind, true) => "⇧ ⌘ F",
            (ProjectFind, false) => "Ctrl+Shift+F",
            (DatabaseOpen, true) => "⇧ ⌘ D",
            (DatabaseOpen, false) => "Ctrl+Shift+D",
            (TerminalPanel, true) => "⇧ ⌘ J",
            (TerminalPanel, false) => "Ctrl+Shift+J",
            (TerminalPrepare, _) => "F9",
            (TerminalStop, _) => "Shift+F9",
            (TaskPanel, true) => "⇧ ⌘ R",
            (TaskPanel, false) => "Ctrl+Shift+R",
            (RunTask, _) => "Ctrl+F5",
            (TestTask, true) => "⇧ ⌘ T",
            (TestTask, false) => "Ctrl+Shift+T",
            (StopTask, _) => "Shift+F5",
            (CopyTask, true) => "⇧ ⌘ C",
            (CopyTask, false) => "Ctrl+Shift+C",
            (TaskUp, true) => "⇧ ⌘ ↑",
            (TaskDown, true) => "⇧ ⌘ ↓",
            (TaskUp, false) => "Ctrl+Shift+↑",
            (TaskDown, false) => "Ctrl+Shift+↓",
            (CloseCurrent, true) => "⌘ W",
            (CloseCurrent, false) => "Ctrl+W",
            (NextTab, _) => "Ctrl+Tab",
            (PreviousTab, _) => "Ctrl+Shift+Tab",
            (ByteGoto, true) => "⌘ G",
            (ByteGoto, false) => "Ctrl+G",
            (ByteEdit, false) if cfg!(target_os = "linux") => "F2",
            (BytePrev, _) => "PgUp",
            (ByteNext, _) => "PgDn",
            (New, true) => "⌘ N",
            (New, false) => "Ctrl+N",
            (Open, true) => "⌘ O",
            (Open, false) => "Ctrl+O",
            (Save, true) => "⌘ S",
            (Save, false) => "Ctrl+S",
            (SaveAs, true) => "⇧ ⌘ S",
            (SaveAs, false) => "Ctrl+Shift+S",
            (Undo, true) => "⌘ Z",
            (Undo, false) => "Ctrl+Z",
            (Redo, true) => "⇧ ⌘ Z",
            (Redo, false) => "Ctrl+Shift+Z",
            (Find, true) => "⌘ F",
            (Find, false) => "Ctrl+F",
            (Sidebar, true) => "⌘ B",
            (Sidebar, false) => "Ctrl+B",
            (ToggleMinimap, true) => "⇧ ⌘ M",
            (ToggleMinimap, false) => "Ctrl+Shift+M",
            (Palette, _) => "F1",
            (ZoomIn, true) => "⌘ +",
            (ZoomIn, false) => "Ctrl++",
            (ZoomOut, true) => "⌘ −",
            (ZoomOut, false) => "Ctrl+-",
            (ZoomReset, true) => "⌘ 0",
            (ZoomReset, false) => "Ctrl+0",
            (Close, _) => "Alt+F4",
            _ => "",
        }
    }
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Menu {
    File,
    Edit,
    View,
    All,
}
impl Menu {
    pub fn commands(self) -> &'static [Cmd] {
        use Cmd::*;
        match self {
            Self::File => &[
                New,
                Open,
                Save,
                SaveAs,
                #[cfg(target_os = "linux")]
                ByteExport,
                CloseCurrent,
                Close,
            ],
            Self::Edit => &[
                Undo,
                Redo,
                #[cfg(target_os = "linux")]
                ByteEdit,
                Find,
                ReplacePanel,
                Symbols,
                LocalDefinition,
                Fold,
                Unfold,
                AddCaretAbove,
                AddCaretBelow,
                KeepCaret,
                ColumnGrid,
                ColumnPad,
                ProjectFind,
                PythonNextUse,
                RustLocalDefinition,
            ],
            Self::View => &[
                Sidebar,
                ToggleMinimap,
                ToggleStickyScroll,
                DesignForm,
                ImportGeneratedHtml,
                TaskPanel,
                TerminalPanel,
                DatabaseOpen,
                ByteGoto,
                ZoomIn,
                ZoomOut,
                ZoomReset,
                Language,
                Motion,
                NewFormStarter,
            ],
            Self::All => &[
                Open,
                New,
                Save,
                SaveAs,
                Find,
                ReplacePanel,
                Symbols,
                LocalDefinition,
                Fold,
                Unfold,
                AddCaretAbove,
                AddCaretBelow,
                KeepCaret,
                ColumnGrid,
                ColumnPad,
                TaskPanel,
                RunTask,
                TestTask,
                StopTask,
                CopyTask,
                ClearTask,
                TerminalPanel,
                TerminalPrepare,
                TerminalStop,
                DatabaseOpen,
                ProjectFind,
                DesignForm,
                ImportGeneratedHtml,
                TaskUp,
                TaskDown,
                ByteGoto,
                #[cfg(target_os = "linux")]
                ByteEdit,
                #[cfg(target_os = "linux")]
                ByteExport,
                Undo,
                Redo,
                Sidebar,
                ToggleMinimap,
                ToggleStickyScroll,
                ZoomIn,
                ZoomOut,
                ZoomReset,
                Language,
                Motion,
                PythonNextUse,
                NewFormStarter,
                RustLocalDefinition,
            ],
        }
    }
}
#[derive(Clone)]
pub enum Next {
    CloseTab(u64),
    Open(PathBuf),
    New,
    Exit,
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Prompt {
    ProjectFolder,
    ProjectLiteral,
    DatabaseFile,
    TerminalProgram,
    TerminalDirectory,
    Symbols,
    Program,
    Arguments,
    WorkingDir,
    Manifest,
    Cargo,
    ByteOffset,
    Open,
    SaveAs,
    Find,
}
#[derive(Default, Clone)]
pub struct Field {
    pub value: String,
    pub cursor: usize,
    pub anchor: usize,
}
impl Field {
    pub fn range(&self) -> Range<usize> {
        self.cursor.min(self.anchor)..self.cursor.max(self.anchor)
    }
    pub fn insert(&mut self, s: &str) {
        let r = self.range();
        let s = s.trim_end_matches(['\r', '\n']);
        if s.contains(['\n', '\r', '\0'])
            || self
                .value
                .len()
                .saturating_sub(r.len())
                .saturating_add(s.len())
                > 16_384
        {
            return;
        }
        self.value.replace_range(r.clone(), s);
        self.cursor = r.start + s.len();
        self.anchor = self.cursor;
    }
    pub fn left(&self) -> usize {
        self.value[..self.cursor]
            .char_indices()
            .next_back()
            .map_or(0, |(i, _)| i)
    }
    pub fn right(&self) -> usize {
        self.value[self.cursor..]
            .chars()
            .next()
            .map_or(self.cursor, |c| self.cursor + c.len_utf8())
    }
    pub fn go(&mut self, pos: usize, extend: bool) {
        self.cursor = pos;
        if !extend {
            self.anchor = pos;
        }
    }
    pub fn backspace(&mut self, back: bool) {
        if self.range().is_empty() {
            self.anchor = if back { self.left() } else { self.right() };
        }
        self.insert("");
    }
}
pub enum Overlay {
    ProjectPreview,
    DatabaseSchema,
    FormDesigner,
    Replace,
    Hex(HexDialog),
    Menu(Menu, usize),
    Prompt(Prompt, Field),
    Confirm(Next),
    TaskReview,
    TerminalReview,
    TerminalClosing,
}
#[derive(Default, Clone)]
struct Selection {
    block: Option<column::Bookmark>,
    extras: Vec<Caret>,
    wanted: Option<u64>,
    cursor: u64,
    anchor: u64,
}

pub struct Loaded {
    pub page: Option<Page>,
    pub doc: Document,
    pub base: Arc<[u8]>,
    pub files: Vec<PathBuf>,
    pub warning: Option<String>,
    pub journal_ok: bool,
    pub recovered: bool,
}
fn list_files(path: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    if let Some(parent) = path.parent() {
        if let Ok(entries) = fs::read_dir(parent) {
            for e in entries.take(1024).flatten() {
                let name = e.file_name();
                if name.to_string_lossy().starts_with('.')
                    || !e.file_type().is_ok_and(|f| f.is_file())
                {
                    continue;
                }
                files.push(e.path());
                if files.len() >= 160 {
                    break;
                }
            }
        }
    }
    if !files.iter().any(|p| p == path) {
        files.push(path.to_owned());
    }
    files.sort_by_cached_key(|p| {
        p.file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_lowercase()
    });
    files
}
pub fn load_file(path: &Path, recover: bool) -> Result<Loaded, String> {
    let mut doc = match Document::open(path) {
        Ok(d) => d,
        Err(
            forma_text::Error::TooLarge { .. }
            | forma_text::Error::EncodingRequired
            | forma_text::Error::InvalidEncoding { .. },
        ) => {
            let page = Page::open(path)?;
            let files = list_files(page.file.path());
            return Ok(Loaded {
                doc: Document::untitled(),
                base: Arc::from([]),
                files,
                warning: None,
                journal_ok: false,
                recovered: false,
                page: Some(page),
            });
        }
        Err(e) => return Err(e.to_string()),
    };
    let base: Arc<[u8]> = doc.to_bytes().map_err(|e| e.to_string())?.into();
    let mut warning = None;
    let mut recovered = false;
    if recover {
        match Journal::for_document(path).and_then(|j| j.restore(&base)) {
            Ok(Some(saved)) => match doc.restore_bytes(&saved) {
                Ok(()) => recovered = doc.is_dirty(),
                Err(e) => warning = Some(e.to_string()),
            },
            Ok(None) => {}
            Err(e) => warning = Some(e.to_string()),
        }
    }
    let files = list_files(doc.path().unwrap_or(path));
    let journal_ok = warning.is_none();
    Ok(Loaded {
        page: None,
        doc,
        base,
        files,
        warning,
        journal_ok,
        recovered,
    })
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum FormStarter {
    None,
    Active,
    InRedo,
}

pub struct Model {
    pub block: Option<column::Block>,
    pub extras: Vec<Caret>,
    pub folds: FoldState,
    pub fold_tab: u64,
    pub owns_recovery: bool,
    pub page: Option<Page>,
    pub doc: Document,
    pub base: Arc<[u8]>,
    pub files: Vec<PathBuf>,
    pub journal_ok: bool,
    pub cursor: u64,
    pub anchor: u64,
    pub first_row: u64,
    pub first_col: u64,
    pub sidebar: bool,
    pub minimap: bool,
    pub sticky_scroll: bool,
    pub zoom: f32,
    pub lang: Lang,
    pub reduced: bool,
    pub overlay: Option<Overlay>,
    pub notice: Option<(String, bool)>,
    pub journal_at: Option<Instant>,
    pub generation: u64,
    pub busy: bool,
    pub preedit: String,
    // Per-document opt-in for the explicitly created, still-pathless starter.
    // Tab parking moves it with its Model; copying preferences never does.
    form_starter: FormStarter,
    undo: Vec<(Selection, Selection)>,
    redo: Vec<(Selection, Selection)>,
    wanted_col: Option<u64>,
}
impl Model {
    pub fn new() -> Self {
        Self {
            block: None,
            extras: Vec::new(),
            folds: FoldState::default(),
            fold_tab: 1,
            owns_recovery: false,
            doc: Document::untitled(),
            page: None,
            base: Arc::from([]),
            files: Vec::new(),
            journal_ok: true,
            cursor: 0,
            anchor: 0,
            first_row: 0,
            first_col: 0,
            sidebar: true,
            minimap: false,
            sticky_scroll: false,
            zoom: 1.,
            lang: Lang::from_env(),
            reduced: std::env::var_os("FORMA_REDUCED_MOTION").is_some(),
            overlay: None,
            notice: None,
            journal_at: None,
            generation: 0,
            busy: false,
            preedit: String::new(),
            form_starter: FormStarter::None,
            undo: Vec::new(),
            redo: Vec::new(),
            wanted_col: None,
        }
    }
    pub(crate) fn new_form_starter() -> Result<Self, crate::form_design::Error> {
        let json = crate::form_design::starter_json()?;
        let mut next = Self::new();
        next.insert(&json);
        if !next.doc.is_dirty() || next.doc.len_bytes() != json.len() as u64 {
            return Err(crate::form_design::Error::Wire);
        }
        next.form_starter = FormStarter::Active;
        next.select_to(0, false);
        Ok(next)
    }
    pub fn load(&mut self, v: Loaded) {
        self.form_starter = FormStarter::None;
        self.block = None;
        self.extras.clear();
        self.page = v.page;
        self.doc = v.doc;
        self.base = v.base;
        self.files = v.files;
        self.journal_ok = v.journal_ok;
        self.owns_recovery = v.recovered;
        self.cursor = 0;
        self.anchor = 0;
        self.first_row = 0;
        self.first_col = 0;
        self.wanted_col = None;
        self.undo.clear();
        self.redo.clear();
        self.journal_at = None;
        self.generation += 1;
        self.preedit.clear();
        self.overlay = None;
        self.notice = v.warning.map(|v| (v, true)).or_else(|| {
            v.recovered.then(|| {
                (
                    self.lang
                        .t(
                            "Recovered unsaved changes",
                            "Несохранённые изменения восстановлены",
                            "已恢复未保存的更改",
                        )
                        .to_owned(),
                    false,
                )
            })
        });
    }
    pub fn copy_preferences(&mut self, other: &Model) {
        self.lang = other.lang;
        self.reduced = other.reduced;
        self.sidebar = other.sidebar;
        self.minimap = other.minimap;
        self.sticky_scroll = other.sticky_scroll;
        self.zoom = other.zoom;
    }
    pub fn minimap_eligible(&self) -> bool {
        self.page.is_none() && crate::minimap::eligible(self.doc.len_bytes(), self.doc.line_count())
    }
    pub fn show_minimap(&self) -> bool {
        self.minimap && self.minimap_eligible()
    }
    pub fn journal_to_clear(&self) -> Option<PathBuf> {
        if self.owns_recovery && self.journal_ok {
            self.doc.path().map(Path::to_owned)
        } else {
            None
        }
    }
    pub fn fold_revision(&self) -> Revision {
        Revision {
            tab: self.fold_tab,
            generation: self.generation,
            language: self
                .doc
                .path()
                .filter(|_| self.page.is_none())
                .and_then(Language::for_structure_path),
            source_bytes: self.doc.len_bytes(),
            source_rows: self.doc.line_count(),
        }
    }
    pub fn fold_view(&self) -> FoldView<'_> {
        self.folds.view(self.fold_revision())
    }
    pub fn visible_rows(&self) -> u64 {
        self.fold_view().visible_rows()
    }
    pub fn source_at_top(&self) -> u64 {
        self.fold_view()
            .source_row(self.first_row)
            .unwrap_or(self.first_row)
    }
    pub fn display_for(&self, source: u64) -> u64 {
        match self.fold_view().display_row(source) {
            Some(SourcePosition::Visible(row)) => row,
            Some(SourcePosition::Hidden { anchor_display, .. }) => anchor_display,
            None => self.visible_rows().saturating_sub(1),
        }
    }
    pub fn expose_selection(&mut self) {
        let range = self.range();
        let rev = self.fold_revision();
        let top = self.source_at_top();
        if self.folds.reveal_bytes(rev, &self.doc, range) > 0 {
            self.first_row = self.display_for(top);
        }
    }
    fn expose_caret(&mut self) {
        let src = self.pos().0;
        let rev = self.fold_revision();
        let top = self.source_at_top();
        if self.folds.reveal_source(rev, src) > 0 {
            self.first_row = self.display_for(top);
        }
    }
    pub fn unsaved(&self) -> bool {
        self.doc.is_dirty() || self.page.as_ref().is_some_and(|p| p.file.is_dirty())
    }
    pub fn path(&self) -> Option<&Path> {
        self.page
            .as_ref()
            .map(|p| p.file.path())
            .or_else(|| self.doc.path())
    }
    pub fn title(&self) -> String {
        self.path()
            .and_then(Path::file_name)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.lang.t("Untitled", "Без имени", "无标题").into())
    }
    pub fn pos(&self) -> (u64, u64) {
        self.doc.position(self.cursor).unwrap_or_default()
    }
    fn selection(&self) -> Selection {
        Selection {
            block: self.block.as_ref().map(|b| b.mark),
            extras: self.extras.clone(),
            wanted: self.wanted_col,
            cursor: self.cursor,
            anchor: self.anchor,
        }
    }
    fn set_selection(&mut self, s: &Selection) {
        self.wanted_col = s.wanted;
        self.extras = s.extras.clone();
        self.cursor = s.cursor.min(self.doc.len_bytes());
        self.anchor = s.anchor.min(self.doc.len_bytes());
        self.restore_block(s.block);
    }
    pub fn range(&self) -> Range<u64> {
        self.cursor.min(self.anchor)..self.cursor.max(self.anchor)
    }
    pub fn select_to(&mut self, offset: u64, extend: bool) {
        self.cursor = offset.min(self.doc.len_bytes());
        if !extend {
            self.anchor = self.cursor;
        }
        self.wanted_col = None;
    }
    pub fn err(&mut self, msg: impl ToString) {
        self.notice = Some((msg.to_string(), true));
    }
    fn edited(&mut self, top_source: u64) {
        // If a starter was undone back to its original blank tab, any branch
        // that creates ordinary content retires that opt-in. The real Redo
        // path can restore it only when this was still its retained seed.
        if self.form_starter == FormStarter::InRedo {
            self.form_starter = FormStarter::None;
        }
        self.block = None;
        self.generation += 1;
        self.folds.observe(self.fold_revision());
        self.first_row = top_source.min(self.doc.line_count().saturating_sub(1));
        self.preedit.clear();
        self.wanted_col = None;
        self.notice = None;
        if self.journal_ok && self.doc.path().is_some() {
            self.owns_recovery = true;
            self.journal_at
                .get_or_insert_with(|| Instant::now() + Duration::from_millis(180));
        }
    }
    pub fn insert(&mut self, s: &str) {
        if self.block.is_some() {
            self.block_input(s);
            return;
        }
        if !self.extras.is_empty() {
            self.edit_many(s, None);
            return;
        }
        if self.page.is_some() {
            return;
        }
        let top_source = self.source_at_top();
        let before = self.selection();
        let r = self.range();
        // A no-op is not a document revision: adding selection history here
        // would desynchronize the next Undo from its multi-cursor snapshot.
        if r.is_empty() && s.is_empty() {
            return;
        }
        // A whole-document replacement creates a new coordinate space. Do
        // not leave a small new buffer scrolled past all of its leading text.
        let replaced_entire_buffer = r.start == 0 && r.end != 0 && r.end == self.doc.len_bytes();
        let delta =
            s.len() as u64 - s.as_bytes().windows(2).filter(|v| *v == b"\r\n").count() as u64;
        match self.doc.replace(r.clone(), s) {
            Ok(()) => {
                if replaced_entire_buffer {
                    self.first_col = 0;
                    self.first_row = 0;
                }
                self.select_to(r.start + delta, false);
                let after = self.selection();
                if self.undo.len() >= 256 {
                    self.undo.remove(0);
                }
                self.undo.push((before, after));
                self.redo.clear();
                self.edited(if replaced_entire_buffer {
                    0
                } else {
                    top_source
                });
            }
            Err(e) => self.err(e),
        }
    }
    pub fn apply_replacements(
        &mut self,
        plan: forma_text::ReplaceAllPlan,
    ) -> Result<(usize, bool), forma_text::Error> {
        let before = self.selection();
        let top = self.source_at_top();
        let result = self.doc.apply_replace_all(plan)?;
        if result.changed {
            self.select_to(result.caret.unwrap_or(self.cursor), false);
            if self.undo.len() >= 256 {
                self.undo.remove(0);
            }
            self.undo.push((before, self.selection()));
            self.redo.clear();
            self.edited(top);
        }
        Ok((result.matches, result.changed))
    }
    pub fn erase(&mut self, back: bool) {
        if self.block.is_some() {
            self.block_erase(back);
            return;
        }
        if !self.extras.is_empty() {
            self.edit_many("", Some(back));
            return;
        }
        if self.range().is_empty() {
            self.anchor = if back {
                self.doc.previous_offset(self.cursor)
            } else {
                self.doc.next_offset(self.cursor)
            }
            .unwrap_or(self.cursor);
        }
        if !self.range().is_empty() {
            self.insert("");
        }
    }
    pub fn history(&mut self, undo: bool) {
        if self.page.is_some() {
            return;
        }
        let top_source = self.source_at_top();
        let redo_starter = !undo
            && self.form_starter == FormStarter::InRedo
            && self.doc.path().is_none()
            && self.doc.len_bytes() == 0
            && !self.doc.is_dirty();
        if undo && self.doc.undo() {
            self.edited(top_source);
            if self.form_starter == FormStarter::Active
                && self.doc.path().is_none()
                && self.doc.len_bytes() == 0
                && !self.doc.is_dirty()
            {
                self.form_starter = FormStarter::InRedo;
            }
            if let Some((b, a)) = self.undo.pop() {
                self.set_selection(&b);
                self.redo.push((b, a));
            } else {
                self.set_selection(&self.selection());
            }
        } else if !undo && self.doc.redo() {
            self.edited(top_source);
            if redo_starter && self.doc.len_bytes() != 0 {
                self.form_starter = FormStarter::Active;
            }
            if let Some((b, a)) = self.redo.pop() {
                self.set_selection(&a);
                self.undo.push((b, a));
            } else {
                self.set_selection(&self.selection());
            }
        }
    }
    pub fn move_h(&mut self, left: bool, extend: bool) {
        if !self.extras.is_empty() {
            self.move_many(multi::Motion::Horizontal(left), extend);
            return;
        }
        let range = self.range();
        let next = if !extend && !range.is_empty() {
            Some(if left { range.start } else { range.end })
        } else if left {
            self.doc.previous_offset(self.cursor)
        } else {
            self.doc.next_offset(self.cursor)
        };
        if let Some(at) = next {
            let hidden = self
                .doc
                .position(at)
                .and_then(|(r, _)| self.fold_view().display_row(r));
            let at = if let Some(SourcePosition::Hidden {
                anchor_source,
                anchor_display,
            }) = hidden
            {
                if left {
                    self.doc.offset_at(anchor_source, u64::MAX)
                } else {
                    self.fold_view()
                        .source_row(anchor_display + 1)
                        .and_then(|r| self.doc.offset_at(r, 0))
                }
                .unwrap_or(self.cursor)
            } else {
                at
            };
            self.select_to(at, extend);
        }
    }
    pub fn move_v(&mut self, lines: i64, extend: bool) {
        if !self.extras.is_empty() {
            self.move_many(multi::Motion::Vertical(lines), extend);
            return;
        }
        let (row, col) = self.pos();
        let col = self.wanted_col.unwrap_or(col);
        let Some(row) = self.fold_view().move_visible(row, lines) else {
            return;
        };
        if let Some(at) = self.doc.offset_at(row, col) {
            self.select_to(at, extend);
            self.wanted_col = Some(col);
        }
    }
    pub fn home_end(&mut self, end: bool, whole: bool, extend: bool) {
        if !self.extras.is_empty() {
            self.move_many(multi::Motion::Edge { end, whole }, extend);
            return;
        }
        let (row, _) = self.pos();
        let at = if whole {
            if end {
                self.doc.len_bytes()
            } else {
                0
            }
        } else {
            self.doc
                .offset_at(row, if end { u64::MAX } else { 0 })
                .unwrap_or(self.cursor)
        };
        self.select_to(at, extend);
    }
    pub fn reveal(&mut self, l: Layout) {
        if let Some(b) = &self.block {
            let at = b.mark.active;
            let row = self.display_for(at.row);
            let visible = l.rows(self.zoom).max(1) as u64;
            if row < self.first_row {
                self.first_row = row;
            } else if row >= self.first_row + visible {
                self.first_row = row + 1 - visible;
            }
            let cells = ((l.editor.right() - l.code_x() - 16.) / (9.5 * self.zoom))
                .floor()
                .max(1.) as u64;
            let b = self.block.as_mut().unwrap();
            if at.column < b.mark.first_cell {
                b.mark.first_cell = at.column.saturating_sub(2);
            } else if at.column >= b.mark.first_cell + cells {
                b.mark.first_cell = at.column.saturating_sub(cells.saturating_sub(2));
            }
            return;
        }
        self.expose_caret();
        self.reveal_offset(l, self.cursor);
    }
    pub fn reveal_offset(&mut self, l: Layout, position: u64) {
        let Some((row, col)) = self.doc.position(position) else {
            return;
        };
        let row = self.display_for(row);
        let rows = (l.editor.h / (LINE * self.zoom)).floor().max(1.) as u64;
        if row < self.first_row {
            self.first_row = row;
        } else if row >= self.first_row.saturating_add(rows) {
            self.first_row = row + 1 - rows;
        }
        let cols = ((l.editor.right() - l.code_x() - 16.) / (9.5 * self.zoom))
            .floor()
            .max(1.) as u64;
        if col < self.first_col {
            self.first_col = col.saturating_sub(4);
        }
        if col >= self.first_col.saturating_add(cols) {
            self.first_col = col.saturating_sub(cols.saturating_sub(4));
        }
    }
    pub fn hex_receipt_waiting(&self) -> bool {
        matches!(self.overlay, Some(Overlay::Hex(HexDialog::Outcome { .. })))
    }
    pub fn acknowledge_hex_receipt(&mut self, presented: Option<u64>) -> bool {
        if let Some(Overlay::Hex(HexDialog::Outcome { id, .. })) = &self.overlay {
            if presented == Some(*id) {
                self.overlay = None;
                return true;
            }
        }
        false
    }
    pub fn can(&self, c: Cmd) -> bool {
        if let Some(Overlay::Hex(dialog)) = &self.overlay {
            return match dialog {
                HexDialog::Edit { .. } | HexDialog::Folder(_) => {
                    matches!(c, Cmd::Submit | Cmd::Cancel)
                }
                HexDialog::Name { .. } => matches!(c, Cmd::Submit | Cmd::Cancel | Cmd::ByteBack),
                HexDialog::Review { review, .. } => match c {
                    Cmd::ByteApprove => review.can_create(),
                    Cmd::ByteReviewPrev => review.can_step(false),
                    Cmd::ByteReviewNext => review.can_step(true),
                    Cmd::ByteBack | Cmd::Cancel => true,
                    _ => false,
                },
                HexDialog::Working { cancelling, .. } => c == Cmd::Cancel && !cancelling,
                HexDialog::Outcome { .. } => c == Cmd::ByteDone,
            };
        }
        if self.busy
            && matches!(
                c,
                Cmd::SelectTab(_)
                    | Cmd::CloseTab(_)
                    | Cmd::CloseCurrent
                    | Cmd::NextTab
                    | Cmd::PreviousTab
                    | Cmd::Close
            )
        {
            return false;
        }
        match (self.page.as_ref(), c) {
            (Some(_), Cmd::Save | Cmd::SaveAs | Cmd::Find | Cmd::ReplacePanel) => return false,
            (Some(p), Cmd::ByteEdit | Cmd::Undo | Cmd::Redo) => return !self.busy && p.editable(),
            (Some(p), Cmd::ByteExport) => return !self.busy && p.editable() && p.file.is_dirty(),
            (None, Cmd::ByteEdit | Cmd::ByteExport) => return false,
            _ => {}
        }
        if matches!(c, Cmd::ByteGoto | Cmd::BytePrev | Cmd::ByteNext) {
            return self.page.is_some() && !self.busy;
        }
        match c {
            Cmd::FindLiteral | Cmd::FindRegex | Cmd::RegexPrevious | Cmd::RegexNext => {
                self.page.is_none()
                    && matches!(self.overlay, Some(Overlay::Prompt(Prompt::Find, _)))
            }
            Cmd::ToggleMinimap => self.minimap || self.minimap_eligible(),
            Cmd::DesignForm => {
                !self.busy
                    && self.page.is_none()
                    && match self.doc.path() {
                        Some(path) => crate::form_design::supports_path(Some(path)),
                        None => {
                            self.form_starter == FormStarter::Active && self.doc.len_bytes() != 0
                        }
                    }
            }
            Cmd::NewFormStarter | Cmd::ImportGeneratedHtml => !self.busy && self.page.is_none(),
            Cmd::MinimapFocus => self.show_minimap() && !self.busy,
            Cmd::ColumnGrid => self.page.is_none() && !self.busy,
            Cmd::ColumnPad => self.block.is_some(),
            Cmd::LocalDefinition | Cmd::PythonNextUse | Cmd::RustLocalDefinition => {
                !self.busy
                    && self.page.is_none()
                    && self.preedit.is_empty()
                    && self.block.is_none()
                    && self.extras.is_empty()
                    && self.doc.path().and_then(Language::for_structure_path)
                        == Some(if c == Cmd::RustLocalDefinition {
                            Language::Rust
                        } else {
                            Language::Python
                        })
            }
            Cmd::Fold | Cmd::Unfold | Cmd::FoldRow(_) if self.block.is_some() => false,
            Cmd::KeepCaret => !self.extras.is_empty(),
            Cmd::AddCaretAbove | Cmd::AddCaretBelow => {
                self.page.is_none() && !self.busy && self.block.is_none()
            }
            Cmd::Undo => !self.undo.is_empty() || self.doc.is_dirty(),
            Cmd::Redo => !self.redo.is_empty(),
            Cmd::Open
            | Cmd::Save
            | Cmd::SaveAs
            | Cmd::New
            | Cmd::ReplacePanel
            | Cmd::DatabaseOpen
            | Cmd::ProjectFind
            | Cmd::OpenFile(_) => !self.busy,
            _ => true,
        }
    }
}

#[cfg(test)]
mod viewport_tests {
    use super::*;
    #[test]
    fn full_replacement_does_not_hide_a_short_new_buffer() {
        let mut m = Model::new();
        m.insert(&"1234567890".repeat(60));
        m.first_col = 548;
        m.first_row = 8;
        m.select_to(0, false);
        m.select_to(m.doc.len_bytes(), true);
        m.insert("short");
        assert_eq!((m.first_row, m.first_col), (0, 0));
        assert_eq!(m.pos(), (0, 5));
        m.first_col = 3;
        m.select_to(4, false);
        m.insert("!");
        assert_eq!(m.first_col, 3);
    }
}
