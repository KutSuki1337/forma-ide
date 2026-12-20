#[path = "shell_db_schema.rs"]
mod database_io;
#[path = "shell_form_design.rs"]
mod form_io;
#[path = "shell_hex.rs"]
mod hex_io;
#[path = "shell_minimap.rs"]
mod minimap_io;
#[path = "shell_project_find.rs"]
mod project_io;
#[path = "shell_terminal.rs"]
mod terminal_io;
use crate::bytes::{self, Grid};
use crate::db_schema;
use crate::definition::{self, Operation as LocalNavigation};
use crate::fold_jobs::{self, Action as FoldAction, Intent as FoldIntent};
use crate::folding::{SourcePosition, Status as FoldStatus};
use crate::highlights::{self, Hub};
use crate::lexical::Language as SourceLanguage;
use crate::minimap;
use crate::project_find;
use crate::regex_find::{Direction as RxDirection, Finder as RxFinder};
use crate::symbols::{self, Picker};
use crate::tabs::{Strip, TabId, Tabs};
use crate::tasks::{self, Tasks};
use crate::terminal_panel;
use crate::{
    layout::Layout,
    model::{self, Cmd, Field, Loaded, Menu, Model, Next, Overlay, Prompt},
    render::{raster, Presentation, Presenter},
    text::Text,
    view::{self, Frame, Interact},
};
use forma_recovery::Journal;
use forma_text::Document;
use std::{
    error::Error,
    fs::File,
    io::BufWriter,
    path::{Path, PathBuf},
    sync::{mpsc, Arc},
    thread,
    time::{Duration, Instant},
};
use terminal_io::Composition;
use winit::{
    application::ApplicationHandler,
    dpi::{LogicalSize, PhysicalPosition, PhysicalSize},
    event::{ElementState, Ime, KeyEvent, MouseButton, MouseScrollDelta, WindowEvent},
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy},
    keyboard::{Key, ModifiersState, NamedKey},
    window::{CursorIcon, Window, WindowId},
};

type ResultBox<T> = Result<T, Box<dyn Error>>;
enum Job {
    Hex(hex_io::Job),
    Open(PathBuf, bool),
    Save(Document, Option<PathBuf>, Vec<PathBuf>, bool),
    Journal(Document, Arc<[u8]>, u64, TabId),
    Clear(Vec<PathBuf>),
}
struct Saved {
    doc: Document,
    base: Arc<[u8]>,
    warning: Option<String>,
}
enum Complete {
    Project(project_find::Reply),
    Database(db_schema::Reply),
    Regex(crate::regex_find::Reply),
    Replace(crate::replace::Reply),
    Folds(fold_jobs::Reply),
    Symbols(symbols::Reply),
    Definition(definition::Reply),
    Highlight(highlights::Reply),
    Minimap(minimap::Reply),
    Hex(hex_io::Reply),
    Open(Result<Loaded, String>),
    Save(Result<Saved, String>),
    Journal(u64, TabId, Result<(), String>),
    Warning(String),
}
fn save_path_reserved(path: &Path, other_paths: &[PathBuf]) -> bool {
    let Some(name) = path.file_name() else {
        return false;
    };
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    parent
        .canonicalize()
        .is_ok_and(|p| other_paths.contains(&p.join(name)))
}
fn worker(rx: mpsc::Receiver<Job>, proxy: EventLoopProxy<Complete>) {
    for job in rx {
        let msg = match job {
            Job::Hex(job) => Complete::Hex(job.run()),
            Job::Open(path, recover) => Complete::Open(model::load_file(&path, recover)),
            Job::Save(mut doc, path, other_paths, clear) => {
                let old = doc.path().map(Path::to_owned);
                let result = (|| -> Result<Saved, String> {
                    let base = doc.to_bytes().map_err(|e| e.to_string())?.into();
                    if let Some(path) = path {
                        // Reserve an inactive tab's canonical path even if its file
                        // was removed externally. Do not assign two tabs to it.
                        if !other_paths.is_empty() && save_path_reserved(&path, &other_paths) {
                            return Err("Destination is open in another tab".into());
                        }
                        doc.save_as(path)
                    } else {
                        doc.save()
                    }
                    .map_err(|e| e.to_string())?;
                    let warning = if clear {
                        old.and_then(|p| {
                            Journal::for_document(p)
                                .and_then(|j| j.clear())
                                .err()
                                .map(|e| e.to_string())
                        })
                    } else {
                        None
                    };
                    Ok(Saved { doc, base, warning })
                })();
                Complete::Save(result)
            }
            Job::Journal(doc, base, ver, tab) => {
                let result = (|| -> Result<(), String> {
                    let p = doc.path().ok_or("missing file path")?;
                    let j = Journal::for_document(p).map_err(|e| e.to_string())?;
                    if doc.is_dirty() {
                        let bytes = doc.to_bytes().map_err(|e| e.to_string())?;
                        j.capture(&base, &bytes)
                    } else {
                        j.clear()
                    }
                    .map_err(|e| e.to_string())
                })();
                Complete::Journal(ver, tab, result)
            }
            Job::Clear(paths) => {
                let mut failed = false;
                for p in paths {
                    if Journal::for_document(p).and_then(|j| j.clear()).is_err() {
                        failed = true;
                    }
                }
                if failed {
                    Complete::Warning("Could not clear a recovery snapshot".into())
                } else {
                    continue;
                }
            }
        };
        // Finish queued writes/clears even if the native event loop already exited.
        let _ = proxy.send_event(msg);
    }
}
/// Render the same Carbon scene without a display; no window or GPU is implied.
/// Snapshot export does not replay recovery files or modify the source document.
pub fn snapshot(
    path: Option<&Path>,
    out: &Path,
    width: u32,
    height: u32,
    scale: f32,
) -> ResultBox<()> {
    if width == 0
        || height == 0
        || u64::from(width) * u64::from(height) > 33_177_600
        || !scale.is_finite()
        || !(0.75..=3.).contains(&scale)
    {
        return Err("invalid snapshot size or scale".into());
    }
    let mut m = Model::new();
    if let Some(p) = path {
        m.load(model::load_file(p, false).map_err(|_| "could not open snapshot input")?);
    }
    let mut t = Text::new();
    let mut interaction = Interact::default();
    let (lexical, state) = highlights::for_export(&m);
    let f = view::build(
        &m,
        view::Workspace {
            tabs: &Strip::single(&m),
            tasks: &Tasks::default(),
            terminal: &terminal_panel::Panel::default(),
            database: None,
            project: None,
            minimap: minimap::Paint::Pending,
            form: None,
            picker: None,
            regex: None,
            replace: None,
            paint: highlights::Paint {
                lexical: lexical.as_ref(),
                state,
            },
        },
        &mut interaction,
        &mut t,
        width,
        height,
        scale,
    );
    let mut pixels = vec![0u32; (u64::from(width) * u64::from(height)) as usize];
    raster(&f.scene, &t.atlas, &mut pixels);
    let mut rgb = Vec::with_capacity(pixels.len() * 3);
    for p in pixels {
        rgb.extend_from_slice(&[(p >> 16) as u8, (p >> 8) as u8, p as u8]);
    }
    // Avoid clobbering source or an existing unrelated file via an export.
    let mut encoder = png::Encoder::new(
        BufWriter::new(
            File::create_new(out).map_err(|_| "snapshot needs an unused writable destination")?,
        ),
        width,
        height,
    );
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder
        .write_header()
        .map_err(|_| "could not start PNG output")?;
    writer
        .write_image_data(&rgb)
        .map_err(|_| "could not write image pixels")?;
    writer.finish().map_err(|_| "could not finish PNG output")?;
    Ok(())
}
pub fn run(path: Option<PathBuf>) -> ResultBox<()> {
    let events = EventLoop::<Complete>::with_user_event()
        .build()
        .map_err(|_| "cannot start the native window loop; check the display session")?;
    events.set_control_flow(ControlFlow::Wait);
    let (tx, rx) = mpsc::sync_channel(6);
    let proxy = events.create_proxy();
    let io = thread::Builder::new()
        .name("forma-file-io".into())
        .spawn(move || worker(rx, proxy))
        .map_err(|_| "cannot start the file worker")?;
    let event_proxy = events.create_proxy();
    let highlighter = Hub::new(move |result| {
        let _ = event_proxy.send_event(Complete::Highlight(result));
    });
    let symbol_proxy = events.create_proxy();
    let picker = Picker::new(move |result| {
        let _ = symbol_proxy.send_event(Complete::Symbols(result));
    });
    let definition_proxy = events.create_proxy();
    let definition = definition::Jobs::new(move |result| {
        let _ = definition_proxy.send_event(Complete::Definition(result));
    });
    let fold_proxy = events.create_proxy();
    let fold_jobs = fold_jobs::Jobs::new(move |result| {
        let _ = fold_proxy.send_event(Complete::Folds(result));
    });
    let replace_proxy = events.create_proxy();
    let replace = crate::replace::Panel::new(move |result| {
        let _ = replace_proxy.send_event(Complete::Replace(result));
    });
    let rx_proxy = events.create_proxy();
    let rx = RxFinder::new(move |result| {
        let _ = rx_proxy.send_event(Complete::Regex(result));
    });
    let db_proxy = events.create_proxy();
    let db_viewer = db_schema::Viewer::new(move |result| {
        let _ = db_proxy.send_event(Complete::Database(result));
    });
    let search_proxy = events.create_proxy();
    let project = project_find::Panel::new(move |result| {
        let _ = search_proxy.send_event(Complete::Project(result));
    });
    let minimap_proxy = events.create_proxy();
    let minimap = minimap::Hub::new(move |result| {
        let _ = minimap_proxy.send_event(Complete::Minimap(result));
    });
    let mut app = Shell::new(
        tx,
        path,
        highlighter,
        picker,
        definition,
        fold_jobs,
        replace,
        rx,
        db_viewer,
        project,
        minimap,
    );
    let result = events.run_app(&mut app);
    let error = app.fatal.take();
    // Normal window close waits in the event loop. This is only the bounded
    // fallback after native destruction or a fatal renderer/event-loop error.
    app.hex.signal_cancel();
    app.terminal.finish_after_loop();
    drop(app);
    io.join()
        .map_err(|_| "file worker terminated unexpectedly")?;
    result.map_err(|_| "native event loop failed")?;
    if let Some(e) = error {
        Err(e.into())
    } else {
        Ok(())
    }
}
struct Shell {
    m: Model,
    t: Option<Text>,
    interaction: Interact,
    window: Option<Arc<Window>>,
    renderer: Option<Presenter>,
    frame: Option<Frame>,
    initial: Option<PathBuf>,
    jobs: mpsc::SyncSender<Job>,
    tabs: Tabs,
    tasks: Tasks,
    terminal: terminal_panel::Panel,
    db_viewer: db_schema::Viewer,
    project: project_find::Panel,
    term_ime: Composition,
    resume_terminal_after_close_cancel: bool,
    highlighter: Hub,
    minimap: minimap::Hub,
    form: Option<crate::form_design::Panel>,
    non_editor_ime_pending: bool,
    picker: Picker,
    suppress_symbol_enter_repeat: [bool; 2],
    definition: definition::Jobs,
    definition_occluded: bool,
    fold_jobs: fold_jobs::Jobs,
    replace: crate::replace::Panel,
    rx: RxFinder,
    find_drag: bool,
    journal_pending: bool,
    hex: hex_io::State,
    mods: ModifiersState,
    drag: bool,
    scroll_drag: bool,
    block_drag: bool,
    extra_drag: Option<usize>,
    clipboard: Option<arboard::Clipboard>,
    forced_scale: Option<f32>,
    anim_at: Option<Instant>,
    fatal: Option<String>,
    pixel_scroll: f32,
}
impl Shell {
    #[allow(clippy::too_many_arguments)]
    fn new(
        jobs: mpsc::SyncSender<Job>,
        path: Option<PathBuf>,
        highlighter: Hub,
        picker: Picker,
        definition: definition::Jobs,
        fold_jobs: fold_jobs::Jobs,
        replace: crate::replace::Panel,
        rx: RxFinder,
        db_viewer: db_schema::Viewer,
        project: project_find::Panel,
        minimap: minimap::Hub,
    ) -> Self {
        Self {
            m: Model::new(),
            t: None,
            interaction: Default::default(),
            window: None,
            renderer: None,
            frame: None,
            initial: path,
            jobs,
            tabs: Tabs::new(),
            tasks: Tasks::default(),
            terminal: terminal_panel::Panel::default(),
            db_viewer,
            project,
            term_ime: Composition::default(),
            resume_terminal_after_close_cancel: false,
            highlighter,
            minimap,
            form: None,
            non_editor_ime_pending: false,
            picker,
            suppress_symbol_enter_repeat: [false; 2],
            definition,
            definition_occluded: false,
            fold_jobs,
            replace,
            rx,
            find_drag: false,
            journal_pending: false,
            hex: hex_io::State::default(),
            mods: ModifiersState::empty(),
            drag: false,
            scroll_drag: false,
            block_drag: false,
            extra_drag: None,
            clipboard: None,
            forced_scale: std::env::var("FORMA_SCALE")
                .ok()
                .and_then(|v| v.parse::<f32>().ok())
                .filter(|v| v.is_finite() && (0.75..=3.).contains(v)),
            anim_at: None,
            fatal: None,
            pixel_scroll: 0.,
        }
    }
    fn scale(&self) -> f32 {
        self.forced_scale
            .unwrap_or_else(|| self.window.as_ref().map_or(1., |v| v.scale_factor() as f32))
    }
    fn layout(&self) -> Layout {
        let scale = self.scale();
        let (w, h) = self.window.as_ref().map_or((1180, 720), |w| {
            (w.inner_size().width, w.inner_size().height)
        });
        Layout::new(
            w as f32 / scale,
            h as f32 / scale,
            self.m.sidebar,
            self.m.doc.line_count(),
        )
        .with_tasks(
            self.tasks.open
                || self.terminal.open
                || matches!(self.m.overlay, Some(Overlay::Replace)),
        )
        .with_minimap(self.m.show_minimap())
    }
    fn notify(&self) {
        if let Some(w) = &self.window {
            w.request_redraw();
        }
    }
    fn title(&self) {
        if let Some(w) = &self.window {
            let name = self.m.title();
            let star = if self.m.unsaved() { "*" } else { "" };
            w.set_title(&format!("{name}{star} · Forma IDE"));
        }
    }
    fn submit(&mut self, job: Job) -> bool {
        match self.jobs.try_send(job) {
            Ok(()) => true,
            Err(mpsc::TrySendError::Full(_)) => {
                self.m.err(self.m.lang.t(
                    "File queue is busy, try again",
                    "Очередь файлов занята, повторите действие",
                    "文件队列繁忙，请重试",
                ));
                false
            }
            Err(mpsc::TrySendError::Disconnected(_)) => {
                self.m.err("File worker stopped");
                false
            }
        }
    }
    fn switched(&mut self) {
        self.hex.switched();
        self.definition.cancel();
        self.form = None;
        self.minimap.observe(Instant::now(), None);
        self.project_close();
        self.db_close();
        self.terminal_focus(false);
        self.terminal.discard_setup();
        self.rx.close();
        self.find_drag = false;
        self.replace.close();
        self.picker.close();
        self.fold_jobs.cancel();
        self.m.fold_tab = self.tabs.active();
        let rev = self.m.fold_revision();
        self.m.folds.observe(rev);
        if self.m.folds.cancel_pending(rev) {
            self.m.notice = None;
        }
        self.highlighter
            .observe(self.tabs.active(), &self.m, Instant::now());
        self.interaction.focus = None;
        self.interaction.pressed = None;
        self.drag = false;
        self.scroll_drag = false;
        self.extra_drag = None;
        self.block_drag = false;
        self.find_drag = false;
        self.frame = None;
        self.title();
        self.notify();
    }
    fn tabs_full(&mut self) {
        self.m.err(self.m.lang.t(
            "16 tabs are open. Close a tab to open another.",
            "Открыто 16 вкладок. Сначала закройте одну из них.",
            "已打开 16 个标签页。请先关闭一个标签页。",
        ));
    }
    fn start_next(&mut self, this: Next, el: &ActiveEventLoop, discard: bool) {
        if self.m.hex_receipt_waiting() {
            // A close request may have raced an export's publication. Do
            // not dismiss the resulting notice or queue a second close.
            self.interaction.focus = Some(Cmd::ByteDone);
            self.interaction.pressed = None;
            self.notify();
            return;
        }
        if matches!(this, Next::Exit | Next::CloseTab(_)) && self.hex_cancel_wait() {
            return;
        }
        if matches!(self.m.overlay, Some(Overlay::Hex(_))) {
            if !matches!(this, Next::Exit | Next::CloseTab(_)) {
                return;
            }
            self.hex.switched();
        }
        if matches!(self.m.overlay, Some(Overlay::TerminalClosing)) {
            return;
        }
        if self.m.busy {
            self.m.err(self.m.lang.t(
                "A file operation is still running",
                "Дождитесь окончания операции с файлом",
                "文件操作仍在进行",
            ));
            return;
        }
        self.project_close();
        self.db_close();
        if matches!(this, Next::Exit) && !discard {
            if !matches!(self.m.overlay, Some(Overlay::Confirm(Next::Exit))) {
                self.resume_terminal_after_close_cancel = self.in_terminal();
            }
        } else {
            self.resume_terminal_after_close_cancel = false;
        }
        self.terminal_focus(false);
        self.terminal.discard_setup();
        self.m.overlay = None;
        self.interaction.focus = None;
        self.m.preedit.clear();
        match this {
            Next::Open(p) => {
                if let Some(id) = self.tabs.matching(&self.m, &p) {
                    self.tabs.select(&mut self.m, id);
                    self.switched();
                    return;
                }
                if self.submit(Job::Open(p, true)) {
                    self.m.busy = true;
                    self.m.notice = None;
                }
            }
            Next::New => {
                if self.tabs.add(&mut self.m, Model::new(), false) {
                    self.switched();
                } else {
                    self.tabs_full();
                }
            }
            Next::CloseTab(id) => {
                let Some(tab) = self.tabs.get_mut(&mut self.m, id) else {
                    return;
                };
                if tab.unsaved() && !discard {
                    self.tabs.select(&mut self.m, id);
                    self.switched();
                    self.m.overlay = Some(Overlay::Confirm(Next::CloseTab(id)));
                    self.interaction.focus = Some(Cmd::Cancel);
                    return;
                }
                if let Some(p) = tab.journal_to_clear() {
                    if !self.submit(Job::Clear(vec![p])) {
                        return;
                    }
                }
                self.tabs.remove(&mut self.m, id);
                self.switched();
            }
            Next::Exit => {
                if (self.tabs.has_dirty(&self.m) || self.tasks.busy() || self.terminal.busy())
                    && !discard
                {
                    self.m.overlay = Some(Overlay::Confirm(Next::Exit));
                    self.interaction.focus = Some(Cmd::Cancel);
                    return;
                }
                if self.terminal.busy() {
                    self.show_terminal();
                    self.terminal.stop();
                    self.m.overlay = Some(Overlay::TerminalClosing);
                    self.interaction.focus = Some(Cmd::Cancel);
                    self.notify();
                    return;
                }
                let paths = self.tabs.cleared_paths(&self.m);
                if !paths.is_empty() && !self.submit(Job::Clear(paths)) {
                    return;
                }
                el.exit();
            }
        }
    }
    fn save(&mut self, to: Option<PathBuf>) {
        if self.m.busy || self.m.page.is_some() {
            return;
        }
        if to.is_none() && self.m.doc.path().is_none() {
            self.prompt(Prompt::SaveAs);
            return;
        }
        let other_paths = if to.is_some() {
            self.tabs.parked_paths()
        } else {
            Vec::new()
        };
        let clear_our_journal = self.m.journal_ok && self.m.owns_recovery;
        if self.submit(Job::Save(
            self.m.doc.clone(),
            to,
            other_paths,
            clear_our_journal,
        )) {
            self.m.busy = true;
            self.m.notice = None;
        }
    }
    fn seek_page(&mut self, target: u64, anchor_top: bool) {
        if self.m.busy {
            return;
        }
        let layout = self.layout();
        let Some(p) = self.m.page.as_mut() else {
            return;
        };
        let at = target.min(p.len().saturating_sub(1));
        let g = Grid::new(layout, self.m.zoom, p.len());
        let top = g.view_for(p.top, at, anchor_top);
        let moved = p.selected != at || p.top != top;
        if p.set_cached(top, at, g.count()) {
            if moved {
                self.hex.moved();
            }
            self.m.notice = None;
            self.notify();
            return;
        }
        self.hex_seek(top, at);
    }
    fn relative_page(&mut self, delta: i64) {
        if let Some(p) = &self.m.page {
            let at = p.selected.saturating_add_signed(delta);
            self.seek_page(at, false);
        }
    }
    fn copy_byte(&mut self) {
        if let Some(b) = self.m.page.as_ref().and_then(|p| p.byte(p.selected)) {
            if let Err(e) = self
                .clipboard()
                .and_then(|c| c.set_text(format!("{b:02X}")).map_err(|e| e.to_string()))
            {
                self.m.err(e);
            }
        }
    }
    fn prompt(&mut self, p: Prompt) {
        self.m.preedit.clear();
        self.interaction.focus = None;
        self.m.overlay = Some(Overlay::Prompt(p, Field::default()));
    }
    fn seeded_prompt(&mut self, p: Prompt, value: String) {
        self.prompt(p);
        if let Some(Overlay::Prompt(_, f)) = &mut self.m.overlay {
            f.insert(&value);
            f.anchor = 0;
        }
    }
    fn task_field(&mut self, kind: Prompt, field: Field) {
        let input = &field.value;
        let lang = self.m.lang;
        let ok = match kind {
            Prompt::Program => tasks::path(input).map(|p| {
                self.tasks.draft.program = Some(p);
                self.seeded_prompt(Prompt::Arguments, "[]".into());
            }),
            Prompt::Arguments => tasks::arguments(input).map(|args| {
                self.tasks.draft.args = args;
                let cwd = self
                    .m
                    .path()
                    .and_then(Path::parent)
                    .and_then(Path::to_str)
                    .unwrap_or("")
                    .to_owned();
                self.seeded_prompt(Prompt::WorkingDir, cwd);
            }),
            Prompt::WorkingDir => tasks::path(input)
                .and_then(|cwd| {
                    Some(tasks::Plan {
                        kind: tasks::Kind::Program,
                        program: self.tasks.draft.program.clone()?,
                        args: self.tasks.draft.args.clone(),
                        cwd,
                        manifest: None,
                    })
                })
                .map(|p| {
                    self.tasks.plan = Some(p);
                    self.m.overlay = Some(Overlay::TaskReview);
                }),
            Prompt::Manifest => tasks::path(input)
                .filter(|p| p.file_name() == Some(std::ffi::OsStr::new("Cargo.toml")))
                .map(|p| {
                    self.tasks.draft.manifest = Some(p);
                    self.prompt(Prompt::Cargo);
                }),
            Prompt::Cargo => tasks::path(input)
                .and_then(|p| tasks::cargo_plan(p, self.tasks.draft.manifest.clone()?))
                .map(|p| {
                    self.tasks.plan = Some(p);
                    self.m.overlay = Some(Overlay::TaskReview);
                }),
            _ => return,
        };
        if ok.is_some() {
            self.m.notice = None;
            self.tasks.review = 0;
        } else {
            self.m.err(if kind == Prompt::Arguments {
                lang.t(
                    "Use a JSON array of literal arguments (up to 48)",
                    "Введите JSON-массив аргументов (до 48)",
                    "请输入 JSON 字符串数组（最多 48 项）",
                )
            } else {
                lang.t(
                    "Enter a valid absolute path for this field",
                    "Введите подходящий абсолютный путь",
                    "请输入有效的绝对路径",
                )
            });
            self.m.overlay = Some(Overlay::Prompt(kind, field));
        }
    }
    fn sync_rx(&mut self) {
        if !self.rx.on() {
            return;
        }
        let tab = self.tabs.active();
        if !self.rx.same(tab, &self.m) {
            self.rx.close();
            return;
        }
        if let Some(Overlay::Prompt(Prompt::Find, ref field)) = self.m.overlay {
            self.rx.update(tab, &self.m, &field.value, false);
        } else if matches!(self.m.overlay, Some(Overlay::Menu(_, _))) {
            // Menus are a transient focus scope, not an explicit switch
            // from regex to literal semantics.
        } else if self.m.overlay.is_some() || !self.rx.retained() {
            self.rx.close();
        }
    }
    fn rx_go(&mut self, dir: RxDirection) {
        self.sync_rx();
        let tab = self.tabs.active();
        if let Some((r, note)) = self.rx.go(tab, &self.m, dir) {
            self.apply_rx(r, note);
        }
        self.notify();
    }
    fn apply_rx(&mut self, r: std::ops::Range<u64>, note: String) {
        self.m.overlay = None;
        self.m.preedit.clear();
        self.interaction.focus = None;
        self.select_match(r);
        self.m.notice = Some((note, false));
    }
    fn find_hit(&mut self, x: f32, y: f32, extend: bool) -> bool {
        let Some((rect, left, run)) = self.frame.as_ref().and_then(|f| f.find_field.as_ref())
        else {
            return false;
        };
        let scale = self.scale();
        if !extend && !rect.contains(x, y) {
            return false;
        }
        if let Some(Overlay::Prompt(Prompt::Find, field)) = &mut self.m.overlay {
            let scalar = run.hit((x - *left) * scale) as usize;
            let at = field
                .value
                .char_indices()
                .nth(scalar)
                .map_or(field.value.len(), |(i, _)| i);
            field.go(at, extend);
            self.interaction.focus = None;
            return true;
        }
        false
    }
    fn sync_replace(&mut self) {
        self.sync_rx();
        if matches!(self.m.overlay, Some(Overlay::Replace)) {
            self.replace.ensure(self.tabs.active(), &self.m);
        } else if !self.replace.keep_quick(self.tabs.active(), &self.m) {
            self.replace.close();
        }
    }
    fn select_match(&mut self, r: std::ops::Range<u64>) {
        self.m.clear_extra();
        self.m.select_to(r.end, false);
        self.m.select_to(r.start, true);
        self.m.expose_selection();
        self.m.reveal(self.layout());
        self.notify();
    }
    fn replace_cmd(&mut self, c: Cmd) -> bool {
        use Cmd::*;
        if !matches!(
            c,
            ReplaceNeedle
                | ReplaceText
                | ReplacePrev
                | ReplaceNext
                | ReplaceOne
                | ReplaceAll
                | ReplaceBack
                | ReplaceConfirm
        ) {
            return false;
        }
        if !matches!(self.m.overlay, Some(Overlay::Replace)) {
            return true;
        }
        self.sync_replace();
        if !self.replace.can(c) {
            return true;
        }
        match c {
            ReplaceNeedle | ReplaceText => {
                self.replace.focus = c;
            }
            ReplacePrev | ReplaceNext => {
                self.replace
                    .navigate(self.tabs.active(), &self.m, c == ReplacePrev)
            }
            ReplaceAll => self.replace.confirm(),
            ReplaceBack => {
                self.replace.back();
                self.replace.note = crate::replace::Note::Discarded;
            }
            ReplaceConfirm => self.replace.prepare(self.tabs.active(), &self.m),
            ReplaceOne => {
                if let Some(r) = self.replace.selected.clone() {
                    let needle = &self.replace.needle.value;
                    if self.m.doc.slice(r.clone()).as_deref().ok() != Some(needle.as_str()) {
                        self.replace.note = crate::replace::Note::Stale;
                    } else if needle == &self.replace.replacement.value {
                        self.replace.after_edit(&self.m, 1, false);
                    } else {
                        self.m.select_to(r.end, false);
                        self.m.select_to(r.start, true);
                        let before = self.m.generation;
                        self.m.insert(&self.replace.replacement.value);
                        if self.m.generation != before {
                            self.replace.after_edit(&self.m, 1, true);
                        } else {
                            self.replace.note = crate::replace::Note::Stale;
                        }
                    }
                }
            }
            _ => {}
        }
        self.m.preedit.clear();
        self.sync_replace();
        self.title();
        self.notify();
        true
    }
    fn replace_key(&mut self, e: &KeyEvent, el: &ActiveEventLoop, cmd: bool, shift: bool) {
        use Cmd::*;
        let k = e.logical_key.as_ref();
        if k == Key::Named(NamedKey::Escape) {
            self.command(
                if self.replace.review {
                    ReplaceBack
                } else {
                    Cancel
                },
                el,
            );
            return;
        }
        if !self.m.preedit.is_empty() {
            return;
        }
        if k == Key::Named(NamedKey::Tab) || k == Key::Named(NamedKey::F6) {
            self.replace.tab(shift);
            self.notify();
            return;
        }
        if self.replace.review {
            match k {
                Key::Named(NamedKey::ArrowRight | NamedKey::ArrowLeft) => self.replace.tab(false),
                Key::Named(NamedKey::Enter | NamedKey::Space) if !cmd => {
                    self.command(self.replace.focus, el)
                }
                _ => {}
            }
            return;
        }
        if k == Key::Named(NamedKey::F3) {
            self.command(if shift { ReplacePrev } else { ReplaceNext }, el);
            return;
        }
        if k == Key::Named(NamedKey::Enter) {
            let action = if cmd && shift {
                ReplaceAll
            } else if cmd {
                ReplaceOne
            } else {
                match self.replace.focus {
                    ReplaceNeedle => {
                        if shift {
                            ReplacePrev
                        } else {
                            ReplaceNext
                        }
                    }
                    ReplaceText => ReplaceOne,
                    other => other,
                }
            };
            self.command(action, el);
            return;
        }
        if cmd {
            if let Key::Character(c) = k {
                if self.replace.field().is_some() {
                    self.clip_key(&c.to_lowercase());
                }
            }
            return;
        }
        let Some(f) = self.replace.field_mut() else {
            if k == Key::Named(NamedKey::Space) {
                self.command(self.replace.focus, el);
            }
            return;
        };
        match k {
            Key::Named(NamedKey::Backspace) => {
                f.backspace(true);
                self.replace.note = crate::replace::Note::None;
            }
            Key::Named(NamedKey::Delete) => {
                f.backspace(false);
                self.replace.note = crate::replace::Note::None;
            }
            Key::Named(NamedKey::ArrowLeft) => f.go(f.left(), shift),
            Key::Named(NamedKey::ArrowRight) => f.go(f.right(), shift),
            Key::Named(NamedKey::Home) => f.go(0, shift),
            Key::Named(NamedKey::End) => f.go(f.value.len(), shift),
            _ => {
                if let Some(s) = e
                    .text
                    .as_deref()
                    .filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
                {
                    self.replace.insert_input(s);
                }
            }
        }
        self.sync_replace();
        self.notify();
    }
    fn sync_picker(&mut self) {
        if let Some(Overlay::Prompt(Prompt::Symbols, field)) = &self.m.overlay {
            self.picker.validate_current(self.tabs.active(), &self.m);
            self.picker.filter(&field.value);
        } else {
            self.picker.close();
        }
    }
    fn pick(&mut self, idx: usize) {
        self.sync_picker();
        if let Some(r) = self.picker.jump(idx, self.tabs.active(), &self.m) {
            self.follow_picker_range(r);
        }
    }
    fn follow_picker_range(&mut self, range: std::ops::Range<u64>) {
        self.m.preedit.clear();
        self.m.overlay = None;
        self.picker.close();
        self.interaction.focus = None;
        self.select_source_name(range);
    }
    fn select_source_name(&mut self, r: std::ops::Range<u64>) {
        self.m.select_to(r.end, false);
        self.m.select_to(r.start, true);
        let lay = self.layout();
        self.m.expose_selection();
        let (row, _) = self.m.pos();
        self.m.first_row = self
            .m
            .display_for(row)
            .saturating_sub((lay.rows(self.m.zoom) / 3) as u64);
        self.m.first_col = 0;
        self.m.reveal(lay);
        self.notify();
    }
    fn definition_editor_active(&self) -> bool {
        self.window.as_ref().is_some_and(|w| w.has_focus())
            && !self.definition_occluded
            && self.m.overlay.is_none()
            && self.interaction.focus.is_none()
            && self.interaction.pressed.is_none()
            && !self.terminal.capture
            && !self.drag
            && !self.scroll_drag
            && !self.block_drag
            && self.extra_drag.is_none()
            && !self.find_drag
    }
    fn definition_key(&self) -> Option<definition::Key> {
        if !self.definition_editor_active() {
            return None;
        }
        definition::Key::model(self.tabs.active(), &self.m)
    }
    fn observe_definition(&mut self) {
        if self.definition.pending() {
            let key = self.definition_key();
            self.definition.observe(key);
        }
    }
    fn jump_to_local_name(&mut self, language: SourceLanguage, operation: LocalNavigation) {
        if !operation.supports(language) || !self.definition_editor_active() {
            return;
        }
        if self.m.doc.len_bytes() > crate::lexical::MAX_INPUT_BYTES as u64 {
            let note = if operation == LocalNavigation::NextPythonUse {
                self.m.lang.t(
                    "Next Python local use supports files up to 1 MiB",
                    "Переход к следующему локальному использованию Python доступен в файлах до 1 МиБ",
                    "查找 Python 局部用法支持最大 1 MiB 的文件",
                )
            } else if language == SourceLanguage::Rust {
                self.m.lang.t(
                    "Rust local binding supports files up to 1 MiB",
                    "Переход к локальной привязке Rust доступен в файлах до 1 МиБ",
                    "Rust 本地绑定支持最大 1 MiB 的文件",
                )
            } else {
                self.m.lang.t(
                    "Python local definition supports files up to 1 MiB",
                    "Переход к определению Python доступен в файлах до 1 МиБ",
                    "Python 本地定义支持最大 1 MiB 的文件",
                )
            };
            self.m.notice = Some((note.into(), false));
        } else if let Some(key) = self
            .definition_key()
            .filter(|key| key.language() == language)
        {
            self.m.notice = None;
            if !self.definition.start(key, operation, self.m.doc.clone()) {
                self.accept_definition_outcome(
                    language,
                    operation,
                    definition::Outcome::Unavailable,
                );
            }
        }
    }
    fn accept_definition_outcome(
        &mut self,
        language: SourceLanguage,
        operation: LocalNavigation,
        outcome: definition::Outcome,
    ) {
        match outcome {
            definition::Outcome::Jump(range) => {
                self.m.notice = None;
                self.frame = None;
                self.select_source_name(range);
            }
            other => {
                self.m.notice = other
                    .note(self.m.lang, language, operation)
                    .map(|note| (note.into(), false))
            }
        }
        self.notify();
    }
    fn sync_folding(&mut self) {
        self.m.fold_tab = self.tabs.active();
        let rev = self.m.fold_revision();
        self.m.folds.observe(rev);
        self.fold_jobs.observe(rev);
    }
    fn fold_note(&mut self, en: &'static str, ru: &'static str, zh: &'static str) {
        self.m.notice = Some((self.m.lang.t(en, ru, zh).into(), false));
    }
    fn folding(&mut self, row: u64, action: FoldAction) {
        self.sync_folding();
        let rev = self.m.fold_revision();
        let intent = FoldIntent {
            action,
            row,
            cursor: self.m.cursor,
            anchor: self.m.anchor,
        };
        if matches!(
            self.m.fold_view().status(),
            FoldStatus::Ready | FoldStatus::Partial
        ) {
            self.fold_action(intent);
            return;
        }
        let Some(ticket) = self.m.folds.begin(rev) else {
            self.fold_note(
                "Folding supports Rust and Python files up to 1 MiB",
                "Сворачивание: Rust и Python, не более 1 МиБ",
                "支持最大 1 MiB 的 Rust 和 Python 文件折叠",
            );
            return;
        };
        self.fold_note(
            "Finding foldable regions…",
            "Поиск сворачиваемых областей…",
            "正在查找可折叠区域…",
        );
        self.fold_jobs
            .request(rev, ticket, self.m.doc.clone(), intent);
    }
    fn fold_action(&mut self, intent: FoldIntent) {
        let Some(header) = self.m.fold_view().foldable_at(intent.row) else {
            if self.m.fold_view().status() == FoldStatus::Partial {
                self.fold_note(
                    "Partial index: no fold begins on this line",
                    "Неполный индекс: на строке нет начала блока",
                    "部分索引：此行没有可折叠区域",
                );
            } else {
                self.fold_note(
                    "No fold begins on this line",
                    "На этой строке нет сворачиваемого блока",
                    "此行没有可折叠区域",
                );
            }
            return;
        };
        if (header.collapsed && intent.action == FoldAction::Fold)
            || (!header.collapsed && intent.action == FoldAction::Unfold)
        {
            self.fold_note(
                "Region already has this state",
                "Блок уже в этом состоянии",
                "区域已处于该状态",
            );
            return;
        }
        let hidden_count = u64::from(header.range.last - header.range.header);
        let top = self.m.source_at_top();
        let rev = self.m.fold_revision();
        let (caret, col) = self.m.pos();
        let anchor = self.m.doc.position(self.m.anchor).map_or(caret, |p| p.0);
        let Some(collapsed) = self.m.folds.toggle_source(rev, intent.row) else {
            return;
        };
        let moved_to = match self.m.fold_view().display_row(caret) {
            Some(SourcePosition::Hidden { anchor_source, .. }) => Some(anchor_source),
            _ => None,
        };
        if let Some(src) = moved_to {
            if let Some(at) = self.m.doc.offset_at(src, col) {
                self.m.select_to(at, false);
            }
        } else if matches!(
            self.m.fold_view().display_row(anchor),
            Some(SourcePosition::Hidden { .. })
        ) {
            self.m.select_to(self.m.cursor, false);
        }
        self.m.project_extras();
        self.m.first_row = self.m.display_for(top);
        let lay = self.layout();
        let max = self
            .m
            .visible_rows()
            .saturating_sub(lay.rows(self.m.zoom) as u64);
        self.m.first_row = self.m.first_row.min(max);
        if moved_to.is_some() {
            self.m.reveal(lay);
        }
        let msg = if collapsed {
            self.m.lang.t("Hidden rows", "Скрыто строк", "已隐藏行数")
        } else {
            self.m
                .lang
                .t("Region expanded", "Блок развёрнут", "已展开区域")
        };
        self.m.notice = Some((
            if collapsed {
                format!("{msg}: {hidden_count}")
            } else {
                msg.to_owned()
            },
            false,
        ));
        self.frame = None;
        self.interaction.focus = None;
        self.notify();
    }
    fn command(&mut self, c: Cmd, el: &ActiveEventLoop) {
        if self.hex_modal_command(c) {
            return;
        }
        if self.in_form() {
            self.form_command(c, el);
            return;
        }
        if matches!(c, Cmd::Save | Cmd::SaveAs)
            && self.m.page.as_ref().is_some_and(|p| p.editable())
        {
            self.m.err(self.m.lang.t(
                "Byte view never saves the original. Use Export New Copy.",
                "В режиме байтов исходник не сохраняется. Используйте экспорт новой копии.",
                "字节视图不会保存原文件。请导出新副本。",
            ));
            self.notify();
            return;
        }
        if c == Cmd::Find && self.m.page.is_some() {
            self.m.err(self.m.lang.t("Find is unavailable in the paged hex viewer. Use Go to byte.","Поиск текста недоступен в постраничном hex-просмотре. Используйте переход к байту.","分页十六进制视图不支持文本搜索。请跳转到字节。"));
            return;
        }
        if c == Cmd::ReplacePanel && self.rx.on() {
            let query = self.rx.query().to_owned();
            self.seeded_prompt(Prompt::Find, query);
            self.rx.find_only();
            self.notify();
            return;
        }
        if c == Cmd::ToggleMinimap && self.m.overlay.is_none() {
            self.toggle_minimap();
            return;
        }
        if !self.m.can(c) || !self.tasks.can(c) || !self.terminal.can(c) {
            return;
        }
        let project_submit = c == Cmd::Submit
            && matches!(
                self.m.overlay,
                Some(Overlay::Prompt(
                    Prompt::ProjectFolder | Prompt::ProjectLiteral,
                    _
                ))
            );
        use Cmd::*;
        if self.replace_cmd(c) {
            return;
        }
        match c {
            FindLiteral => {
                self.rx.close();
                self.interaction.focus = None;
            }
            FindRegex => {
                if let Some(Overlay::Prompt(Prompt::Find, field)) = &self.m.overlay {
                    self.replace.close();
                    self.rx.open(self.tabs.active(), &self.m, &field.value);
                    self.interaction.focus = None;
                }
            }
            RegexNext => self.rx_go(RxDirection::Next),
            RegexPrevious => self.rx_go(RxDirection::Previous),
            ColumnGrid => {
                self.m.toggle_block();
                self.m.reveal(self.layout());
            }
            ColumnPad => self.m.toggle_pad(),
            AddCaretAbove | AddCaretBelow => {
                if let Some(at) = self.m.add_vertical(if c == AddCaretAbove { -1 } else { 1 }) {
                    let l = self.layout();
                    self.m.reveal_offset(l, at);
                }
            }
            KeepCaret => self.m.clear_extra(),
            ReplaceNeedle | ReplaceText | ReplacePrev | ReplaceNext | ReplaceOne | ReplaceAll
            | ReplaceBack | ReplaceConfirm => {}
            ReplacePanel => {
                let from_literal =
                    if let Some(Overlay::Prompt(Prompt::Find, field)) = &self.m.overlay {
                        Some(field.value.clone())
                    } else {
                        None
                    };
                self.m.clear_extra();
                self.replace.open(self.tabs.active(), &self.m);
                if let Some(term) = from_literal {
                    self.replace.needle = Field::default();
                    self.replace.needle.insert(&term);
                    self.replace.needle.anchor = 0;
                }
                self.m.preedit.clear();
                self.m.overlay = Some(Overlay::Replace);
                self.interaction.focus = None;
                self.sync_replace();
            }
            Fold | Unfold => self.folding(
                self.m.pos().0,
                if c == Fold {
                    FoldAction::Fold
                } else {
                    FoldAction::Unfold
                },
            ),
            FoldRow(row) => self.folding(row, FoldAction::Toggle),
            Symbols => {
                self.m.clear_extra();
                self.prompt(Prompt::Symbols);
                self.picker.open(self.tabs.active(), &self.m);
            }
            LocalDefinition => {
                self.jump_to_local_name(SourceLanguage::Python, LocalNavigation::Definition)
            }
            RustLocalDefinition => {
                self.jump_to_local_name(SourceLanguage::Rust, LocalNavigation::Definition)
            }
            PythonNextUse => {
                self.jump_to_local_name(SourceLanguage::Python, LocalNavigation::NextPythonUse)
            }
            SymbolRow(i) => self.pick(i),
            ProjectFind => self.project_prompt(),
            ProjectRow(index) => {
                let rows = self.project_geometry().rows();
                self.project.select(index, rows);
            }
            DatabaseOpen => self.db_prompt(),
            DatabaseTable(_)
            | DatabaseColumn(_)
            | DatabasePreview
            | DatabaseRelationships
            | DatabaseBackToSchema
            | DatabasePreviousRow
            | DatabaseNextRow => self.db_click(c),
            TerminalPanel => {
                if self.terminal.open {
                    self.hide_terminal();
                } else {
                    self.show_terminal();
                }
            }
            TerminalPrepare => {
                self.show_terminal();
                self.terminal_focus(false);
                self.terminal.discard_setup();
                self.prompt(Prompt::TerminalProgram);
            }
            TerminalStop => {
                self.show_terminal();
                self.terminal.stop();
            }
            TerminalCapture => self.terminal_focus(!self.terminal.capture),
            TerminalApprove => self.terminal_start(),
            TerminalUp | TerminalDown => self.terminal_scroll(if c == TerminalUp { 1 } else { -1 }),
            TaskPanel => {
                if self.terminal.open {
                    self.hide_terminal();
                }
                self.tasks.open = !self.tasks.open;
                self.interaction.focus = None;
                self.frame = None;
            }
            RunTask => {
                if self.terminal.open {
                    self.hide_terminal();
                }
                self.tasks.open = true;
                self.tasks.quiet_draft();
                self.prompt(Prompt::Program);
            }
            TestTask => {
                if self.terminal.open {
                    self.hide_terminal();
                }
                self.tasks.open = true;
                self.tasks.quiet_draft();
                let path = self
                    .m
                    .path()
                    .filter(|p| p.file_name() == Some(std::ffi::OsStr::new("Cargo.toml")))
                    .and_then(Path::to_str)
                    .unwrap_or("")
                    .to_owned();
                self.seeded_prompt(Prompt::Manifest, path);
            }
            StopTask => self.tasks.stop(),
            ClearTask => self.tasks.clear(),
            CopyTask => {
                let text = self.tasks.copy(self.m.lang);
                if self
                    .clipboard()
                    .and_then(|c| c.set_text(text).map_err(|e| e.to_string()))
                    .is_err()
                {
                    self.m.err("Clipboard unavailable");
                }
            }
            ApproveTask => {
                if matches!(self.m.overlay, Some(Overlay::TaskReview)) {
                    self.m.overlay = None;
                    self.interaction.focus = None;
                    self.tasks.start();
                }
            }
            TaskUp | TaskDown => {
                if matches!(self.m.overlay, Some(Overlay::TaskReview)) {
                    self.tasks.review = if c == TaskUp {
                        self.tasks.review.saturating_sub(1)
                    } else {
                        self.tasks
                            .review
                            .saturating_add(1)
                            .min(self.frame.as_ref().map_or(0, |f| f.review_max))
                    };
                } else {
                    self.tasks.move_scroll(c == TaskUp, 4);
                }
            }
            SelectTab(id) => {
                self.tabs.select(&mut self.m, id);
                self.switched();
            }
            NextTab | PreviousTab => {
                let id = self.tabs.neighbor(c == NextTab);
                self.tabs.select(&mut self.m, id);
                self.switched();
            }
            CloseCurrent => self.start_next(Next::CloseTab(self.tabs.active()), el, false),
            CloseTab(id) => self.start_next(Next::CloseTab(id), el, false),
            New => self.start_next(Next::New, el, false),
            Open => self.prompt(Prompt::Open),
            Save => self.save(None),
            SaveAs => self.prompt(Prompt::SaveAs),
            Undo | Redo => {
                if self.m.page.is_some() {
                    self.hex_history(c == Redo);
                } else {
                    self.m.history(c == Undo);
                }
            }
            ByteEdit | ByteExport => self.hex_begin(c == ByteExport),
            ByteApprove | ByteBack | ByteReviewPrev | ByteReviewNext | ByteDone => {}
            Find => {
                self.rx.close();
                self.replace.close();
                self.m.clear_extra();
                self.prompt(Prompt::Find);
            }
            ByteGoto => self.prompt(Prompt::ByteOffset),
            BytePrev | ByteNext => {
                if let Some(p) = &self.m.page {
                    let count = Grid::new(self.layout(), self.m.zoom, p.len()).count() as i64;
                    self.relative_page(if c == BytePrev { -count } else { count });
                }
            }
            Sidebar => self.m.sidebar = !self.m.sidebar,
            ToggleMinimap => {}
            DesignForm => self.form_start(),
            NewFormStarter => self.form_new_starter(),
            ImportGeneratedHtml => self.form_import_html(),
            FormMode | FormUndo | FormRedo | FormExport | FormCreateHtml | FormFlipInner
            | FormClose | FormBack | FormDiscard => {
                self.form_command(c, el);
            }
            ToggleStickyScroll => {
                self.m.sticky_scroll = !self.m.sticky_scroll;
                let l = self.m.lang;
                self.m.notice = Some((
                    if self.m.sticky_scroll {
                        l.t(
                            "Sticky scroll on · requires a verified Rust or Python fold map",
                            "Закрепление включено · нужна проверенная карта сворачивания Rust или Python",
                            "已开启粘性滚动 · 需要经过验证的 Rust 或 Python 折叠区域",
                        )
                    } else {
                        l.t("Sticky scroll off", "Закрепление выключено", "已关闭粘性滚动")
                    }
                    .into(),
                    false,
                ));
            }
            MinimapFocus => self.focus_minimap(),
            Palette | FileMenu | EditMenu | ViewMenu => {
                if self.rx.on() && !self.rx.retained() {
                    // No delayed search may move the caret behind a menu.
                    self.rx.find_only();
                }
                let k = match c {
                    FileMenu => Menu::File,
                    EditMenu => Menu::Edit,
                    ViewMenu => Menu::View,
                    _ => Menu::All,
                };
                self.m.overlay = Some(Overlay::Menu(k, 0));
                self.interaction.focus = None;
            }
            ZoomIn => self.m.zoom = (self.m.zoom + 0.125).min(2.5),
            ZoomOut => self.m.zoom = (self.m.zoom - 0.125).max(0.75),
            ZoomReset => self.m.zoom = 1.,
            Language => self.m.lang = self.m.lang.next(),
            Motion => {
                self.m.reduced = !self.m.reduced;
                self.m.notice = Some((
                    if self.m.reduced {
                        self.m.lang.t(
                            "Reduced motion enabled",
                            "Анимация отключена",
                            "已启用减少动态效果",
                        )
                    } else {
                        self.m
                            .lang
                            .t("Motion enabled", "Анимация включена", "已启用动态效果")
                    }
                    .into(),
                    false,
                ));
            }
            Close => self.start_next(Next::Exit, el, false),
            OpenFile(idx) => {
                if let Some(p) = self.m.files.get(idx).cloned() {
                    if Some(p.as_path()) != self.m.path() {
                        self.start_next(Next::Open(p), el, false);
                    }
                }
            }
            Cancel => {
                self.project_close();
                self.db_close();
                let resume_terminal = matches!(self.m.overlay, Some(Overlay::Confirm(Next::Exit)))
                    && std::mem::take(&mut self.resume_terminal_after_close_cancel);
                if self.rx.on() {
                    self.rx.close();
                    self.m.notice = Some((
                        self.m
                            .lang
                            .t(
                                "Regex search cancelled",
                                "Поиск Regex отменён",
                                "已取消正则搜索",
                            )
                            .into(),
                        false,
                    ));
                }
                self.find_drag = false;
                self.replace.close();
                if self.m.folds.cancel_pending(self.m.fold_revision()) {
                    self.fold_jobs.cancel();
                    self.fold_note("Folding cancelled", "Сворачивание отменено", "已取消折叠");
                }
                self.picker.close();
                self.tasks.quiet_draft();
                self.terminal.discard_setup();
                self.m.overlay = None;
                self.m.preedit.clear();
                self.interaction.focus = None;
                if resume_terminal {
                    self.terminal_focus(true);
                }
            }
            Discard => {
                if let Some(Overlay::Confirm(n)) = self.m.overlay.take() {
                    self.start_next(n, el, true);
                }
            }
            MenuRow(n) => {
                if let Some(Overlay::Menu(menu, _)) = self.m.overlay.as_ref() {
                    if let Some(cmd) = menu.commands().get(n).copied() {
                        if self.m.can(cmd) && self.tasks.can(cmd) && self.terminal.can(cmd) {
                            self.m.overlay = None;
                            self.interaction.focus = None;
                            self.command(cmd, el);
                        }
                    }
                }
            }
            Submit => {
                if self.rx.on() && matches!(self.m.overlay, Some(Overlay::Prompt(Prompt::Find, _)))
                {
                    self.rx_go(RxDirection::Next);
                    return;
                }
                if matches!(self.m.overlay, Some(Overlay::Prompt(Prompt::Symbols, _))) {
                    self.sync_picker();
                    if let Some(range) = self.picker.diagnostic_jump(self.tabs.active(), &self.m) {
                        self.follow_picker_range(range);
                    } else {
                        self.pick(self.picker.selected);
                    }
                    return;
                }
                match self.m.overlay.take() {
                    Some(Overlay::Prompt(kind, field)) => {
                        self.m.preedit.clear();
                        if field.value.is_empty()
                            && !matches!(
                                kind,
                                Prompt::Arguments | Prompt::ProjectFolder | Prompt::ProjectLiteral
                            )
                        {
                            self.prompt(kind);
                            return;
                        }
                        match kind {
                            Prompt::Symbols => {}
                            Prompt::ProjectFolder | Prompt::ProjectLiteral => {
                                self.project_submit(kind, field)
                            }
                            Prompt::DatabaseFile => self.db_submit(field),
                            Prompt::TerminalProgram | Prompt::TerminalDirectory => {
                                self.term_field(kind, field)
                            }
                            Prompt::Program
                            | Prompt::Arguments
                            | Prompt::WorkingDir
                            | Prompt::Manifest
                            | Prompt::Cargo => self.task_field(kind, field),
                            Prompt::Open => {
                                self.start_next(Next::Open(PathBuf::from(field.value)), el, false)
                            }
                            Prompt::SaveAs => self.save(Some(PathBuf::from(field.value))),
                            Prompt::Find => {
                                self.replace
                                    .quick(self.tabs.active(), &self.m, &field.value)
                            }
                            Prompt::ByteOffset => {
                                if let Some(p) = &self.m.page {
                                    match bytes::parse_address(&field.value, p.len()) {
                                        Ok(at) => self.seek_page(at, true),
                                        Err(()) => {
                                            self.m.err(self.m.lang.t(
                                                "Offset must be inside the file",
                                                "Смещение должно быть внутри файла",
                                                "偏移必须在文件范围内",
                                            ));
                                            self.m.overlay = Some(Overlay::Prompt(kind, field));
                                        }
                                    }
                                }
                            }
                        }
                    }
                    Some(Overlay::FormDesigner) => self.m.overlay = Some(Overlay::FormDesigner),
                    Some(Overlay::Hex(dialog)) => self.m.overlay = Some(Overlay::Hex(dialog)),
                    Some(
                        Overlay::ProjectPreview
                        | Overlay::DatabaseSchema
                        | Overlay::Confirm(_)
                        | Overlay::TaskReview
                        | Overlay::TerminalReview
                        | Overlay::TerminalClosing
                        | Overlay::Replace,
                    ) => {}
                    Some(Overlay::Menu(k, n)) => {
                        if let Some(cmd) = k.commands().get(n) {
                            self.command(*cmd, el);
                        }
                    }
                    None => {}
                }
                self.interaction.focus = matches!(
                    self.m.overlay,
                    Some(Overlay::TaskReview | Overlay::TerminalReview)
                )
                .then_some(Cmd::Cancel);
            }
        }
        if !project_submit
            && self.m.page.is_none()
            && matches!(c, Undo | Redo | ZoomIn | ZoomOut | ZoomReset | Submit)
        {
            let l = self.layout();
            self.m.reveal(l);
        }
        self.title();
        self.notify();
    }
    fn clipboard(&mut self) -> Result<&mut arboard::Clipboard, String> {
        if self.clipboard.is_none() {
            self.clipboard = Some(arboard::Clipboard::new().map_err(|e| e.to_string())?);
        }
        self.clipboard
            .as_mut()
            .ok_or_else(|| "clipboard unavailable".into())
    }
    fn clip_key(&mut self, k: &str) -> bool {
        if !matches!(k, "x" | "v" | "c" | "a") {
            return false;
        }
        let replacing =
            matches!(self.m.overlay, Some(Overlay::Replace)) && self.replace.field().is_some();
        let field = replacing || matches!(self.m.overlay, Some(Overlay::Prompt(..)));
        if !field && self.m.overlay.is_some() {
            return false;
        }
        if !field && self.m.page.is_some() {
            if k == "c" {
                self.hex_copy_selected();
            }
            return true;
        }
        if k == "v" {
            match self
                .clipboard()
                .and_then(|c| c.get_text().map_err(|e| e.to_string()))
            {
                Ok(v) => self.input(&v),
                Err(e) => self.m.err(e),
            }
        } else if k == "a" {
            if replacing {
                if let Some(f) = self.replace.field_mut() {
                    f.anchor = 0;
                    f.cursor = f.value.len();
                }
            } else if let Some(Overlay::Prompt(_, f)) = &mut self.m.overlay {
                f.anchor = 0;
                f.cursor = f.value.len();
            } else {
                self.m.clear_extra();
                self.m.anchor = 0;
                self.m.cursor = self.m.doc.len_bytes();
            }
        } else {
            let value = if replacing {
                self.replace.field().map(|f| f.value[f.range()].to_owned())
            } else if let Some(Overlay::Prompt(_, f)) = &self.m.overlay {
                Some(f.value[f.range()].to_owned())
            } else if self.m.block.is_some() {
                self.m.block_copy()
            } else if !self.m.extras.is_empty() {
                self.m.copy_many()
            } else {
                self.m.doc.slice(self.m.range()).ok()
            };
            if !field
                && !self.m.extras.is_empty()
                && value.is_none()
                && self.m.carets().any(|c| !c.range().is_empty())
            {
                self.m.err(self.m.lang.t(
                    "Combined selection exceeds the clip limit; nothing copied or cut",
                    "Выделения превышают лимит буфера; ничего не скопировано и не вырезано",
                    "选区总量超出剪贴板上限；未复制或剪切",
                ));
                return true;
            }
            if let Some(v) = value.filter(|v| !v.is_empty()) {
                match self
                    .clipboard()
                    .and_then(|c| c.set_text(v).map_err(|e| e.to_string()))
                {
                    Ok(()) if k == "x" => self.input(""),
                    Err(e) => self.m.err(e),
                    _ => {}
                }
            }
        }
        true
    }
    fn input(&mut self, s: &str) {
        if self.hex_input(s) {
            return;
        }
        self.interaction.focus = None;
        if let Some(Overlay::Prompt(Prompt::ProjectLiteral, field)) = &self.m.overlay {
            if s.contains(['\n', '\r', '\0'])
                || field
                    .value
                    .len()
                    .saturating_sub(field.range().len())
                    .saturating_add(s.len())
                    > project_find::MAX_LITERAL
            {
                self.project.rejected_input = true;
                self.m.err(self.m.lang.t(
                    "Use a single-line literal up to 1024 bytes.",
                    "Введите одну строку буквального текста, до 1024 байт.",
                    "请输入不超过 1024 字节的单行字面文本。",
                ));
                return;
            }
            self.project.rejected_input = false;
            self.m.notice = None;
        }
        if self.rx.on() {
            if let Some(Overlay::Prompt(Prompt::Find, field)) = &self.m.overlay {
                let huge = field
                    .value
                    .len()
                    .saturating_sub(field.range().len())
                    .saturating_add(s.len())
                    > 16_384;
                if huge || s.contains(['\n', '\r', '\0']) {
                    self.rx.reject_input(huge);
                    return;
                }
            }
        }
        match &mut self.m.overlay {
            Some(Overlay::Replace) => self.replace.insert_input(s),
            Some(Overlay::Prompt(_, f)) => f.insert(s),
            Some(_) => {}
            None => self.m.insert(s),
        }
    }
    fn cycle_focus(&mut self, back: bool) {
        if let Some(f) = &self.frame {
            let cmds: Vec<_> = f.hits.iter().filter(|h| h.enabled).map(|h| h.cmd).collect();
            let index = self
                .interaction
                .focus
                .and_then(|c| cmds.iter().position(|v| *v == c));
            self.interaction.focus = if back {
                match index {
                    Some(0) => None,
                    Some(i) => cmds.get(i - 1).copied(),
                    None => cmds.last().copied(),
                }
            } else {
                match index {
                    Some(i) => cmds.get(i + 1).copied(),
                    None => cmds.first().copied(),
                }
            };
        }
    }
    fn key(&mut self, e: KeyEvent, el: &ActiveEventLoop) {
        if e.logical_key.as_ref() == Key::Named(NamedKey::Enter) {
            let keypad = matches!(
                e.physical_key,
                winit::keyboard::PhysicalKey::Code(winit::keyboard::KeyCode::NumpadEnter)
            );
            let slot = &mut self.suppress_symbol_enter_repeat[keypad as usize];
            let in_picker = matches!(self.m.overlay, Some(Overlay::Prompt(Prompt::Symbols, _)));
            if e.state == ElementState::Released {
                *slot = false;
            } else if e.repeat && (*slot || in_picker) {
                // A prior physical hold may already be repeating when the picker opens.
                *slot = true;
                return;
            } else if !e.repeat {
                *slot = in_picker;
            }
        }
        if e.state != ElementState::Pressed
            || self.hex_key(&e, el)
            || self.form_key(&e, el)
            || self.minimap_key(&e)
            || self.terminal_key(&e, el)
            || self.db_key(&e, el)
            || self.project_key(&e, el)
        {
            return;
        }
        let shift = self.mods.shift_key();
        let cmd = if cfg!(target_os = "macos") {
            self.mods.super_key()
        } else {
            self.mods.control_key() && !self.mods.alt_key()
        };
        let k = e.logical_key.as_ref();
        if !e.repeat
            && self.mods.is_empty()
            && k == Key::Named(NamedKey::F2)
            && self.m.can(Cmd::ByteEdit)
            && self.m.overlay.is_none()
        {
            self.command(Cmd::ByteEdit, el);
            return;
        }
        if matches!(
            self.m.overlay,
            Some(Overlay::TerminalReview | Overlay::TerminalClosing)
        ) {
            let review = matches!(self.m.overlay, Some(Overlay::TerminalReview));
            if !e.repeat {
                match k {
                    Key::Named(NamedKey::Escape) => self.command(Cmd::Cancel, el),
                    Key::Named(NamedKey::Tab | NamedKey::ArrowLeft | NamedKey::ArrowRight)
                        if review =>
                    {
                        self.interaction.focus =
                            Some(if self.interaction.focus == Some(Cmd::TerminalApprove) {
                                Cmd::Cancel
                            } else {
                                Cmd::TerminalApprove
                            });
                    }
                    Key::Named(NamedKey::Enter | NamedKey::Space) => {
                        self.command(self.interaction.focus.unwrap_or(Cmd::Cancel), el)
                    }
                    _ => {}
                }
            }
            return;
        }
        let find = matches!(self.m.overlay, Some(Overlay::Prompt(Prompt::Find, _)));
        let find_replace_shortcut = find
            && cmd
            && !shift
            && (if cfg!(target_os = "macos") {
                self.mods.alt_key()
                    && matches!(
                        e.physical_key,
                        winit::keyboard::PhysicalKey::Code(winit::keyboard::KeyCode::KeyF)
                    )
            } else {
                matches!(k,Key::Character(v) if v.eq_ignore_ascii_case("h"))
            });
        if find_replace_shortcut {
            self.command(Cmd::ReplacePanel, el);
            return;
        }
        if find
            && self.rx.on()
            && self.mods.alt_key()
            && !self.mods.control_key()
            && !self.mods.super_key()
            && matches!(
                e.physical_key,
                winit::keyboard::PhysicalKey::Code(winit::keyboard::KeyCode::KeyE)
            )
        {
            if let (Some(r), Some(Overlay::Prompt(_, field))) =
                (self.rx.error_span(), &mut self.m.overlay)
            {
                if field.value.get(r.clone()).is_some() {
                    field.go(r.start, false);
                    field.go(r.end, true);
                    self.interaction.focus = None;
                }
            }
            self.notify();
            return;
        }
        if find
            && self.mods.alt_key()
            && !self.mods.control_key()
            && !self.mods.super_key()
            && matches!(
                e.physical_key,
                winit::keyboard::PhysicalKey::Code(winit::keyboard::KeyCode::KeyR)
            )
        {
            self.command(
                if self.rx.on() {
                    Cmd::FindLiteral
                } else {
                    Cmd::FindRegex
                },
                el,
            );
            return;
        }
        if find && self.mods.control_key() && k == Key::Named(NamedKey::Tab) {
            self.rx.close();
            self.m.overlay = None;
            self.command(
                if shift {
                    Cmd::PreviousTab
                } else {
                    Cmd::NextTab
                },
                el,
            );
            return;
        }
        if self.rx.on() && (find || self.m.overlay.is_none()) {
            let mac_replace = cfg!(target_os = "macos")
                && cmd
                && self.mods.alt_key()
                && matches!(
                    e.physical_key,
                    winit::keyboard::PhysicalKey::Code(winit::keyboard::KeyCode::KeyF)
                );
            if (cmd && k == Key::Named(NamedKey::Enter)) || mac_replace {
                self.command(Cmd::ReplacePanel, el);
                return;
            }
            if k == Key::Named(NamedKey::F3) || (find && shift && k == Key::Named(NamedKey::Enter))
            {
                self.rx_go(if shift {
                    RxDirection::Previous
                } else {
                    RxDirection::Next
                });
                return;
            }
            if find && cmd && matches!(k,Key::Character(v) if v.eq_ignore_ascii_case("h")) {
                self.command(Cmd::ReplacePanel, el);
                return;
            }
        }
        if find && !cmd && !self.mods.alt_key() && k == Key::Named(NamedKey::Tab) {
            self.cycle_focus(shift);
            self.notify();
            return;
        }
        if self.m.overlay.is_none()
            && !shift
            && self.mods.alt_key()
            && (if cfg!(target_os = "macos") {
                self.mods.super_key() && !self.mods.control_key()
            } else {
                self.mods.control_key() && !self.mods.super_key()
            })
        {
            let cmd = match k {
                Key::Named(NamedKey::ArrowUp) => Some(Cmd::AddCaretAbove),
                Key::Named(NamedKey::ArrowDown) => Some(Cmd::AddCaretBelow),
                _ => None,
            };
            if let Some(c) = cmd {
                self.command(c, el);
                return;
            }
        }
        if self.m.overlay.is_none() && self.m.block.is_some() {
            if k == Key::Named(NamedKey::Escape) {
                self.command(Cmd::ColumnGrid, el);
                return;
            }
            if k == Key::Named(NamedKey::F8) && !cmd && !shift && !self.mods.alt_key() {
                self.command(Cmd::ColumnPad, el);
                return;
            }
        }
        if self.m.overlay.is_none()
            && !self.m.extras.is_empty()
            && k == Key::Named(NamedKey::Escape)
        {
            self.command(Cmd::KeepCaret, el);
            return;
        }
        if matches!(self.m.overlay, Some(Overlay::Replace)) {
            self.replace_key(&e, el, cmd, shift);
            return;
        }
        if self.mods.control_key() && k == Key::Named(NamedKey::Tab) && self.m.overlay.is_none() {
            self.command(
                if shift {
                    Cmd::PreviousTab
                } else {
                    Cmd::NextTab
                },
                el,
            );
            return;
        }
        if k == Key::Named(NamedKey::Escape) {
            self.command(Cmd::Cancel, el);
            return;
        }
        if !self.m.preedit.is_empty() {
            return;
        }
        if matches!(self.m.overlay, Some(Overlay::TaskReview)) {
            match k {
                Key::Named(NamedKey::Tab | NamedKey::ArrowLeft | NamedKey::ArrowRight) => {
                    self.interaction.focus =
                        Some(if self.interaction.focus == Some(Cmd::ApproveTask) {
                            Cmd::Cancel
                        } else {
                            Cmd::ApproveTask
                        })
                }
                Key::Named(NamedKey::ArrowUp | NamedKey::PageUp) => self.command(Cmd::TaskUp, el),
                Key::Named(NamedKey::ArrowDown | NamedKey::PageDown) => {
                    self.command(Cmd::TaskDown, el)
                }
                Key::Named(NamedKey::Enter | NamedKey::Space) => {
                    self.command(self.interaction.focus.unwrap_or(Cmd::Cancel), el)
                }
                _ => {}
            }
            self.notify();
            return;
        }
        if self.m.overlay.is_none() {
            if (self.mods.is_empty() || self.mods == ModifiersState::SHIFT)
                && k == Key::Named(NamedKey::F12)
            {
                if !e.repeat {
                    let action = if shift {
                        Cmd::PythonNextUse
                    } else if self
                        .m
                        .doc
                        .path()
                        .and_then(SourceLanguage::for_structure_path)
                        == Some(SourceLanguage::Rust)
                    {
                        Cmd::RustLocalDefinition
                    } else {
                        Cmd::LocalDefinition
                    };
                    self.command(action, el);
                }
                return;
            }
            if cmd && shift {
                let bracket = match e.physical_key {
                    winit::keyboard::PhysicalKey::Code(winit::keyboard::KeyCode::BracketLeft) => {
                        Some(Cmd::Fold)
                    }
                    winit::keyboard::PhysicalKey::Code(winit::keyboard::KeyCode::BracketRight) => {
                        Some(Cmd::Unfold)
                    }
                    _ => None,
                };
                if let Some(c) = bracket {
                    self.command(c, el);
                    return;
                }
            }
            if k == Key::Named(NamedKey::F5) && (shift || self.mods.control_key()) {
                self.command(if shift { Cmd::StopTask } else { Cmd::RunTask }, el);
                return;
            }
            if cmd && shift {
                let c = match k {
                    Key::Character(ch) => match ch.to_lowercase().as_str() {
                        "l" if !self.mods.alt_key() => Some(Cmd::ColumnGrid),
                        "r" => Some(Cmd::TaskPanel),
                        "t" => Some(Cmd::TestTask),
                        "c" if self.tasks.open => Some(Cmd::CopyTask),
                        _ => None,
                    },
                    Key::Named(NamedKey::ArrowUp) if self.tasks.open => Some(Cmd::TaskUp),
                    Key::Named(NamedKey::ArrowDown) if self.tasks.open => Some(Cmd::TaskDown),
                    _ => None,
                };
                if let Some(c) = c {
                    self.command(c, el);
                    return;
                }
            }
        }
        if k == Key::Named(NamedKey::F6) {
            self.cycle_focus(shift);
            self.notify();
            return;
        }
        if k == Key::Named(NamedKey::F1) {
            self.command(Cmd::Palette, el);
            return;
        }
        if let Key::Character(ch) = k {
            if cmd {
                let key = ch.to_lowercase();
                if self.clip_key(&key) {
                    return;
                }
                if self.m.overlay.is_some() {
                    return;
                }
                let c = match key.as_str() {
                    "h" if !cfg!(target_os = "macos") => Some(Cmd::ReplacePanel),
                    "f" if cfg!(target_os = "macos") && self.mods.alt_key() => {
                        Some(Cmd::ReplacePanel)
                    }
                    "o" if shift => Some(Cmd::Symbols),
                    "o" => Some(Cmd::Open),
                    "s" if shift => Some(Cmd::SaveAs),
                    "s" => Some(Cmd::Save),
                    "n" => Some(Cmd::New),
                    "w" => Some(Cmd::CloseCurrent),
                    "b" => Some(Cmd::Sidebar),
                    "z" if shift => Some(Cmd::Redo),
                    "z" => Some(Cmd::Undo),
                    "y" => Some(Cmd::Redo),
                    "f" => Some(Cmd::Find),
                    "g" => Some(Cmd::ByteGoto),
                    "k" => Some(Cmd::Palette),
                    "q" => Some(Cmd::Close),
                    "+" | "=" => Some(Cmd::ZoomIn),
                    "-" => Some(Cmd::ZoomOut),
                    "0" => Some(Cmd::ZoomReset),
                    _ => None,
                };
                if let Some(c) = c {
                    self.command(c, el);
                }
                return;
            }
        }
        if matches!(self.m.overlay, Some(Overlay::Prompt(Prompt::Symbols, _))) {
            self.sync_picker();
            let n = match k {
                Key::Named(NamedKey::ArrowUp) => Some(-1),
                Key::Named(NamedKey::ArrowDown) => Some(1),
                Key::Named(NamedKey::PageUp) => Some(-6),
                Key::Named(NamedKey::PageDown) => Some(6),
                Key::Named(NamedKey::Tab) => Some(if shift { -1 } else { 1 }),
                _ => None,
            };
            if let Some(n) = n {
                self.picker.step(n);
                self.interaction.focus = None;
                self.notify();
                return;
            }
        }
        if let Some(Overlay::Menu(menu, n)) = &mut self.m.overlay {
            match k {
                Key::Named(NamedKey::ArrowDown | NamedKey::Tab) => {
                    let l = menu.commands().len();
                    *n = if shift {
                        (*n + l - 1) % l
                    } else {
                        (*n + 1) % l
                    };
                }
                Key::Named(NamedKey::ArrowUp) => {
                    let l = menu.commands().len();
                    *n = (*n + l - 1) % l;
                }
                Key::Named(NamedKey::Enter) => {
                    let n = *n;
                    self.command(Cmd::MenuRow(n), el);
                }
                _ => {}
            }
            return;
        }
        if matches!(self.m.overlay, Some(Overlay::Confirm(_))) {
            match k {
                Key::Named(NamedKey::Tab | NamedKey::ArrowLeft | NamedKey::ArrowRight) => {
                    self.interaction.focus = Some(if self.interaction.focus == Some(Cmd::Discard) {
                        Cmd::Cancel
                    } else {
                        Cmd::Discard
                    })
                }
                Key::Named(NamedKey::Enter | NamedKey::Space) => {
                    self.command(self.interaction.focus.unwrap_or(Cmd::Cancel), el)
                }
                _ => {}
            }
            return;
        }
        if let Some(c) = self.interaction.focus {
            if matches!(k, Key::Named(NamedKey::Enter | NamedKey::Space)) {
                self.interaction.focus = None;
                self.command(c, el);
                return;
            }
        }
        if matches!(
            self.m.overlay,
            Some(Overlay::Prompt(Prompt::ProjectLiteral, _))
        ) && !cmd
            && matches!(k, Key::Character(_) | Key::Named(NamedKey::Space))
        {
            if let Some(text) = e
                .text
                .as_deref()
                .filter(|v| !v.chars().any(char::is_control))
            {
                self.input(text);
            }
            return;
        }
        let project_literal = matches!(
            self.m.overlay,
            Some(Overlay::Prompt(Prompt::ProjectLiteral, _))
        );
        if let Some(Overlay::Prompt(_, f)) = &mut self.m.overlay {
            match k {
                Key::Named(NamedKey::Enter) => self.command(Cmd::Submit, el),
                Key::Named(NamedKey::Backspace | NamedKey::Delete) => {
                    let before = f.value.len();
                    f.backspace(k == Key::Named(NamedKey::Backspace));
                    if project_literal && before != f.value.len() {
                        self.project.rejected_input = false;
                        self.m.notice = None;
                    }
                }
                Key::Named(NamedKey::ArrowLeft) => f.go(f.left(), shift),
                Key::Named(NamedKey::ArrowRight) => f.go(f.right(), shift),
                Key::Named(NamedKey::Home) => f.go(0, shift),
                Key::Named(NamedKey::End) => f.go(f.value.len(), shift),
                _ if !cmd => {
                    if let Some(s) = e
                        .text
                        .as_deref()
                        .filter(|s| !s.chars().any(char::is_control))
                    {
                        f.insert(s);
                    }
                }
                _ => {}
            }
            return;
        }
        if let Some(p) = &self.m.page {
            let g = Grid::new(self.layout(), self.m.zoom, p.len());
            match k {
                Key::Named(NamedKey::Home) => self.seek_page(0, false),
                Key::Named(NamedKey::End) => self.seek_page(p.len().saturating_sub(1), false),
                Key::Named(NamedKey::ArrowLeft) => self.relative_page(-1),
                Key::Named(NamedKey::ArrowRight) => self.relative_page(1),
                Key::Named(NamedKey::ArrowUp) => self.relative_page(-(g.cols as i64)),
                Key::Named(NamedKey::ArrowDown) => self.relative_page(g.cols as i64),
                Key::Named(NamedKey::PageUp) => self.command(Cmd::BytePrev, el),
                Key::Named(NamedKey::PageDown) => self.command(Cmd::ByteNext, el),
                _ => {}
            }
            return;
        }
        if self.m.block.is_some() {
            let step = match k {
                Key::Named(NamedKey::ArrowLeft) => Some((-1, 0)),
                Key::Named(NamedKey::ArrowRight) => Some((1, 0)),
                Key::Named(NamedKey::ArrowUp) => Some((0, -1)),
                Key::Named(NamedKey::ArrowDown) => Some((0, 1)),
                Key::Named(NamedKey::PageUp) => {
                    Some((0, -(self.layout().rows(self.m.zoom) as i64).max(1)))
                }
                Key::Named(NamedKey::PageDown) => Some((0, self.layout().rows(self.m.zoom) as i64)),
                _ => None,
            };
            if let Some((dx, dy)) = step {
                if !cmd && !self.mods.alt_key() {
                    self.m.block_step(dx, dy, shift);
                    self.m.reveal(self.layout());
                }
                return;
            }
            if k == Key::Named(NamedKey::Enter) {
                self.m.block_no_newline();
                return;
            }
            if matches!(k, Key::Named(NamedKey::Home | NamedKey::End)) {
                let b = self.m.block.as_ref().unwrap();
                let end = k == Key::Named(NamedKey::End);
                let row = if cmd {
                    if end {
                        self.m.doc.line_count().saturating_sub(1)
                    } else {
                        0
                    }
                } else {
                    b.mark.active.row
                };
                if let Some(col) = if end {
                    super::model::column::cell_at(&self.m.doc, row, u64::MAX)
                } else {
                    Some(0)
                } {
                    self.m
                        .block_to(forma_text::CellPoint { row, column: col }, shift);
                    self.m.reveal(self.layout());
                }
                return;
            }
        }
        match k {
            Key::Named(NamedKey::ArrowLeft) => self.m.move_h(true, shift),
            Key::Named(NamedKey::ArrowRight) => self.m.move_h(false, shift),
            Key::Named(NamedKey::ArrowUp) => self.m.move_v(-1, shift),
            Key::Named(NamedKey::ArrowDown) => self.m.move_v(1, shift),
            Key::Named(NamedKey::PageUp) => self
                .m
                .move_v(-(self.layout().rows(self.m.zoom) as i64).max(1), shift),
            Key::Named(NamedKey::PageDown) => {
                self.m.move_v(self.layout().rows(self.m.zoom) as i64, shift)
            }
            Key::Named(NamedKey::Home) => self.m.home_end(false, cmd, shift),
            Key::Named(NamedKey::End) => self.m.home_end(true, cmd, shift),
            Key::Named(NamedKey::Backspace) => self.m.erase(true),
            Key::Named(NamedKey::Delete) => self.m.erase(false),
            Key::Named(NamedKey::Enter) => self.input("\n"),
            Key::Named(NamedKey::Tab) if !shift => self.input("\t"),
            _ if !cmd && !self.mods.super_key() => {
                if let Some(s) = e
                    .text
                    .as_deref()
                    .filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
                {
                    self.input(s);
                }
            }
            _ => {}
        }
    }
    fn pointer_move(&mut self, x: f32, y: f32) {
        self.interaction.pointer = (x, y);
        if self.form_mouse_move((x, y)) {
            return;
        }
        if self.find_drag {
            self.find_hit(x, y, true);
        } else if self.block_drag {
            if let Some(p) = self
                .frame
                .as_ref()
                .and_then(|f| f.column_hit(x, y, &self.m))
            {
                self.m.block_to(p, true);
            }
        } else if let Some(i) = self.extra_drag {
            if let Some((r, c)) = self.frame.as_ref().and_then(|f| f.position(x, y)) {
                if let Some(p) = self.m.doc.offset_at(r, c) {
                    self.m.extend_extra(i, p);
                }
            }
        } else if self.scroll_drag {
            self.scroll_to(y);
        } else if self.drag {
            if let Some((r, c)) = self.frame.as_ref().and_then(|f| f.position(x, y)) {
                if let Some(p) = self.m.doc.offset_at(r, c) {
                    self.m.select_to(p, true);
                }
            }
        }
        let icon = if self.frame.as_ref().and_then(|f| f.hit((x, y))).is_some() {
            CursorIcon::Pointer
        } else if self.m.overlay.is_none() && self.layout().editor.contains(x, y) {
            CursorIcon::Text
        } else {
            CursorIcon::Default
        };
        if let Some(w) = &self.window {
            w.set_cursor(icon);
        }
        self.notify();
    }
    fn scroll_to(&mut self, y: f32) {
        let l = self.layout();
        let max = self
            .m
            .visible_rows()
            .saturating_sub(l.fully_visible_rows(self.m.zoom));
        self.m.first_row = (f64::from(((y - l.editor.y) / l.editor.h.max(1.)).clamp(0., 1.))
            * max as f64)
            .round() as u64;
    }
    fn pointer(&mut self, state: ElementState, el: &ActiveEventLoop) {
        if self.form_pointer(state, el) {
            return;
        }
        let p = self.interaction.pointer;
        let hit = self.frame.as_ref().and_then(|f| f.hit(p));
        if state == ElementState::Pressed {
            if self.m.overlay.is_none() && self.terminal.open {
                let zone = self.layout().tasks;
                if !zone.contains(p.0, p.1) {
                    self.terminal_focus(false);
                } else if hit.is_none() {
                    if self.terminal.busy() {
                        self.terminal_focus(true);
                    }
                    self.interaction.pressed = None;
                    self.notify();
                    return;
                }
            }
            if self.minimap_click(p) {
                return;
            }
            self.interaction.focus = None;
            self.interaction.pressed = hit.filter(|h| h.enabled).map(|h| h.cmd);
            if hit.is_none()
                && matches!(self.m.overlay, Some(Overlay::Prompt(Prompt::Find, _)))
                && self
                    .frame
                    .as_ref()
                    .and_then(|f| f.find_field.as_ref())
                    .is_some_and(|(r, _, _)| r.contains(p.0, p.1))
            {
                if self.find_hit(p.0, p.1, self.mods.shift_key()) {
                    self.find_drag = true;
                    self.notify();
                }
                return;
            }
            if hit.is_none()
                && self.m.overlay.is_none()
                && self.m.page.is_none()
                && !self.m.busy
                && !self.mods.control_key()
                && !self.mods.super_key()
                && ((self.mods.alt_key() && self.mods.shift_key())
                    || (self.m.block.is_some() && !self.mods.alt_key()))
            {
                if let Some(at) = self
                    .frame
                    .as_ref()
                    .and_then(|f| f.column_hit(p.0, p.1, &self.m))
                {
                    if self.m.block.is_some() && self.mods.shift_key() && !self.mods.alt_key() {
                        self.m.block_to(at, true);
                        self.block_drag = true;
                    } else {
                        self.block_drag = self.m.start_block(at);
                    }
                    self.notify();
                    return;
                }
            }
            if hit.is_none()
                && self.m.overlay.is_none()
                && self.m.page.is_none()
                && self.mods.alt_key()
                && self.layout().editor.contains(p.0, p.1)
            {
                if !self.mods.control_key()
                    && !self.mods.super_key()
                    && !self.mods.shift_key()
                    && !self.m.busy
                {
                    if let Some((r, c)) = self.frame.as_ref().and_then(|f| f.position(p.0, p.1)) {
                        if let Some(at) = self.m.doc.offset_at(r, c) {
                            self.m.block = None;
                            self.extra_drag = self.m.add_caret(at, true);
                        }
                    }
                }
                self.notify();
                return;
            }
            if hit.is_none() && self.m.overlay.is_none() && self.m.page.is_some() {
                if let Some(address) = self.frame.as_ref().and_then(|f| {
                    f.byte_cells
                        .iter()
                        .find(|(r, _)| r.contains(p.0, p.1))
                        .map(|(_, a)| *a)
                }) {
                    self.seek_page(address, false);
                }
            } else if hit.is_none() && self.m.overlay.is_none() {
                let l = self.layout();
                if l.editor.contains(p.0, p.1)
                    && p.0 >= l.editor.right() - 11.
                    && self.m.visible_rows() > l.rows(self.m.zoom) as u64
                {
                    self.scroll_drag = true;
                    self.scroll_to(p.1);
                } else if let Some((r, c)) = self.frame.as_ref().and_then(|f| f.position(p.0, p.1))
                {
                    if let Some(pos) = self.m.doc.offset_at(r, c) {
                        self.m.clear_extra();
                        self.m.select_to(pos, self.mods.shift_key());
                        self.drag = true;
                    }
                }
            }
        } else {
            self.drag = false;
            self.scroll_drag = false;
            self.extra_drag = None;
            self.block_drag = false;
            self.find_drag = false;
            let pressed = self.interaction.pressed.take();
            if let Some(cmd) = pressed {
                if hit.is_some_and(|h| h.cmd == cmd && h.enabled) {
                    self.command(cmd, el);
                }
            }
        }
        self.notify();
    }
    fn redraw(&mut self, el: &ActiveEventLoop) {
        self.sync_picker();
        self.sync_folding();
        self.sync_replace();
        if self.db_viewing() {
            let g = self.db_geometry();
            self.db_viewer.reflow(
                g.rows(db_schema::List::Tables),
                g.rows(db_schema::List::Columns),
                g.preview_fits(),
            );
        }
        if matches!(self.m.overlay, Some(Overlay::ProjectPreview)) {
            let rows = self.project_geometry().rows();
            self.project.select(self.project.selected, rows);
        }
        let Some(window) = self.window.clone() else {
            return;
        };
        let size = window.inner_size();
        if size.width == 0 || size.height == 0 {
            return;
        }
        let scale = self.scale();
        self.hex_reflow(false);
        let live_minimap = self.minimap_demand();
        let Some(text) = &mut self.t else { return };
        let f = view::build(
            &self.m,
            view::Workspace {
                tabs: &self.tabs.strip(&self.m),
                tasks: &self.tasks,
                terminal: &self.terminal,
                database: Some(&self.db_viewer),
                project: Some(&self.project),
                minimap: self.minimap.paint(live_minimap),
                form: self.form.as_ref(),
                regex: Some(&self.rx),
                picker: Some(&self.picker),
                replace: Some(&self.replace),
                paint: self.highlighter.view(self.tabs.active(), &self.m),
            },
            &mut self.interaction,
            text,
            size.width,
            size.height,
            scale,
        );
        if let Some(tty_size) = f.terminal_size {
            self.terminal.resize(tty_size);
        }
        let c = f.caret.scaled(scale);
        window.set_ime_cursor_area(
            PhysicalPosition::new(c.x.round() as i32, c.y.round() as i32),
            PhysicalSize::new(c.w.max(1.) as u32, c.h.max(1.) as u32),
        );
        let Some(renderer) = self.renderer.as_mut() else {
            return;
        };
        let rendered = match renderer.present(&f.scene, text, &window) {
            Ok(rendered) => rendered,
            Err(_) if matches!(renderer, Presenter::Gpu(_)) => {
                eprintln!("forma: GPU presentation unavailable: switching to software rendering");
                self.renderer = None;
                match Presenter::cpu(window.clone()) {
                    Ok(mut v) => match v.present(&f.scene, text, &window) {
                        Ok(rendered) => {
                            self.renderer = Some(v);
                            rendered
                        }
                        Err(_) => {
                            self.fatal = Some("software presentation unavailable".into());
                            el.exit();
                            Presentation::Retry
                        }
                    },
                    Err(_) => {
                        self.fatal = Some("software presentation unavailable".into());
                        el.exit();
                        Presentation::Retry
                    }
                }
            }
            Err(_) => {
                self.fatal = Some("software presentation unavailable".into());
                el.exit();
                Presentation::Retry
            }
        };
        self.anim_at = f
            .animating
            .then(|| Instant::now() + Duration::from_millis(12));
        if self.hex_frame_ready(&f, rendered) {
            self.frame = Some(f);
        }
    }
}
impl ApplicationHandler<Complete> for Shell {
    fn resumed(&mut self, el: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let attrs = Window::default_attributes()
            .with_title("Forma IDE")
            .with_inner_size(LogicalSize::new(1180., 740.))
            .with_min_inner_size(LogicalSize::new(280., 200.));
        let result = (|| -> ResultBox<()> {
            let window = Arc::new(el.create_window(attrs)?);
            window.set_ime_allowed(true);
            self.renderer = Some(Presenter::new(window.clone())?);
            self.window = Some(window);
            self.t = Some(Text::new());
            Ok(())
        })();
        if result.is_err() {
            self.fatal = Some("native window or graphics initialization failed".into());
            el.exit();
            return;
        }
        if let Some(p) = self.initial.take() {
            self.start_next(Next::Open(p), el, false);
        }
        self.title();
        self.notify();
    }
    fn user_event(&mut self, _: &ActiveEventLoop, msg: Complete) {
        match msg {
            Complete::Minimap(reply) => {
                let live = self.minimap_demand();
                if self.minimap.accept(live, reply) {
                    self.notify();
                }
                return;
            }
            Complete::Project(reply) => {
                if !matches!(self.m.overlay, Some(Overlay::ProjectPreview))
                    || !self.project.accept(self.tabs.active(), reply)
                {
                    return;
                }
            }
            Complete::Database(reply) => {
                if !self.db_viewing() || !self.db_viewer.accept(self.tabs.active(), reply) {
                    return;
                }
            }
            Complete::Open(v) => {
                self.m.busy = false;
                match v {
                    Ok(v) => {
                        let p = v
                            .page
                            .as_ref()
                            .map(|p| p.file.path())
                            .or_else(|| v.doc.path());
                        if let Some(id) = p.and_then(|p| self.tabs.matching(&self.m, p)) {
                            self.tabs.select(&mut self.m, id);
                            self.switched();
                        } else {
                            let mut next = Model::new();
                            next.load(v);
                            if self.tabs.add(&mut self.m, next, true) {
                                self.switched();
                            } else {
                                self.tabs_full();
                            }
                        }
                    }
                    Err(e) => self.m.err(e),
                }
            }
            Complete::Save(v) => {
                self.m.busy = false;
                match v {
                    Ok(v) => {
                        if self.m.doc.adopt_saved_baseline(&v.doc) {
                            self.m.base = v.base;
                            self.m.owns_recovery = self.m.doc.is_dirty() || v.warning.is_some();
                            if let Some(p) = self.m.doc.path().map(Path::to_owned) {
                                if !self.m.files.contains(&p) {
                                    self.m.files = vec![p];
                                }
                            }
                            self.m.journal_at = (self.m.journal_ok && self.m.doc.is_dirty())
                                .then(|| Instant::now() + Duration::from_millis(25));
                            self.m.notice = v.warning.map(|e| (e, true));
                        } else {
                            self.m
                                .err("The saved document no longer matches this buffer");
                        }
                    }
                    Err(e) => self.m.err(e),
                }
            }
            Complete::Journal(ver, tab, v) => {
                self.journal_pending = false;
                if let Some(m) = self.tabs.get_mut(&mut self.m, tab) {
                    if m.generation == ver {
                        match v {
                            Err(e) => m.err(e),
                            Ok(()) if !m.doc.is_dirty() => m.owns_recovery = false,
                            _ => {}
                        }
                    }
                }
            }
            Complete::Hex(reply) => self.hex_reap(reply),
            Complete::Regex(reply) => {
                self.sync_rx();
                if let Some((r, note)) = self.rx.accept(reply, self.tabs.active(), &self.m) {
                    self.apply_rx(r, note);
                }
                self.notify();
            }
            Complete::Replace(reply) => {
                self.sync_replace();
                match self.replace.accept(reply, self.tabs.active(), &self.m) {
                    crate::replace::Effect::Nothing => {}
                    crate::replace::Effect::Quick(Ok(Some(r))) => {
                        self.select_match(r);
                        self.m.notice = None;
                    }
                    crate::replace::Effect::Quick(Ok(None)) => self.m.err(self.m.lang.t(
                        "No match in this file",
                        "Совпадений нет",
                        "文件中没有匹配项",
                    )),
                    crate::replace::Effect::Quick(Err(())) => self.m.err(self.m.lang.t(
                        "Search could not finish within its limits",
                        "Поиск не завершён в пределах лимитов",
                        "查找未能在限制内完成",
                    )),
                    crate::replace::Effect::Select(r) => self.select_match(r),
                    crate::replace::Effect::Apply(p) => match self.m.apply_replacements(p) {
                        Ok((n, changed)) => self.replace.after_edit(&self.m, n, changed),
                        Err(_) => self.replace.note = crate::replace::Note::Stale,
                    },
                }
                self.sync_replace();
                self.title();
                self.notify();
            }
            Complete::Folds(reply) => {
                self.sync_folding();
                let rev = self.m.fold_revision();
                if let Some(r) = self.fold_jobs.accept(reply, rev) {
                    if self.m.folds.apply(r.ticket, rev, r.map) {
                        match self.m.fold_view().status() {
                            FoldStatus::Ready | FoldStatus::Partial
                                if self.m.anchor == r.intent.anchor
                                    && self.m.cursor == r.intent.cursor =>
                            {
                                self.fold_action(r.intent)
                            }
                            FoldStatus::Ready | FoldStatus::Partial => self.fold_note(
                                "Fold points ready",
                                "Точки сворачивания готовы",
                                "折叠点已就绪",
                            ),
                            _ => self.fold_note(
                                "Folding unavailable: worker or result limit",
                                "Сворачивание недоступно: анализатор или лимит",
                                "折叠不可用：工作进程不可用或超出限制",
                            ),
                        }
                    }
                }
                self.frame = None;
                self.notify();
            }
            Complete::Symbols(reply) => {
                self.sync_picker();
                self.picker.accept(reply, self.tabs.active(), &self.m);
                self.sync_picker();
            }
            Complete::Definition(reply) => {
                let active = self.definition_key();
                if let Some((language, operation, outcome)) = self.definition.accept(active, reply)
                {
                    self.accept_definition_outcome(language, operation, outcome);
                }
                return;
            }
            Complete::Highlight(r) => {
                if !self
                    .highlighter
                    .apply(r, self.tabs.active(), &self.m, Instant::now())
                {
                    return;
                }
            }
            Complete::Warning(v) => self.m.err(v),
        }
        self.observe_definition();
        self.title();
        self.notify();
    }
    fn window_event(&mut self, el: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        if self.window.as_ref().is_none_or(|w| w.id() != id) {
            return;
        }
        // A live-position check on reply is not enough: the user can move
        // away and back to the same caret/selection before the reply arrives.
        // Retire the ticket at input time; ignore held navigation keys and passive hover.
        let retire_definition = match &event {
            WindowEvent::KeyboardInput {
                event,
                is_synthetic: false,
                ..
            } => {
                event.state == ElementState::Pressed
                    && !(event.repeat
                        && (self.mods.is_empty() || self.mods == ModifiersState::SHIFT)
                        && event.logical_key.as_ref() == Key::Named(NamedKey::F12))
            }
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                ..
            }
            | WindowEvent::MouseWheel { .. }
            | WindowEvent::Ime(Ime::Preedit(..) | Ime::Commit(_) | Ime::Disabled)
            | WindowEvent::Focused(false)
            | WindowEvent::Occluded(true)
            | WindowEvent::CloseRequested
            | WindowEvent::Destroyed
            | WindowEvent::DroppedFile(_) => true,
            _ => false,
        };
        if retire_definition {
            self.definition.cancel();
        }
        match event {
            WindowEvent::CloseRequested => {
                if self.in_form() {
                    self.form_request_close(true, el);
                    return;
                }
                self.start_next(Next::Exit, el, false);
                self.notify();
            }
            WindowEvent::Destroyed => {
                self.hex.signal_cancel();
                el.exit();
            }
            WindowEvent::RedrawRequested => self.redraw(el),
            WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. } => {
                self.form_ungrab();
                if self.db_viewing() {
                    self.interaction.pressed = None;
                    self.frame = None;
                }
                self.hex_reflow(true);
                if self.m.minimap {
                    self.frame = None;
                    self.sync_minimap(Instant::now());
                }
                self.notify();
            }
            WindowEvent::ModifiersChanged(mods) => self.mods = mods.state(),
            WindowEvent::Occluded(value) => self.definition_occluded = value,
            WindowEvent::Focused(false) => {
                self.form_ungrab();
                if self.interaction.focus == Some(Cmd::MinimapFocus) {
                    self.interaction.focus = None;
                }
                self.mods = ModifiersState::empty();
                self.term_ime.invalidate();
                self.clear_preedit();
                self.drag = false;
                self.scroll_drag = false;
                self.extra_drag = None;
                self.block_drag = false;
                self.find_drag = false;
                self.interaction.pressed = None;
                self.notify();
            }
            WindowEvent::KeyboardInput {
                event,
                is_synthetic: false,
                ..
            } => {
                let active = self.tabs.active();
                let cursor = (self.m.cursor, self.m.anchor, self.m.generation);
                self.key(event, el);
                if self.tabs.active() == active
                    && cursor != (self.m.cursor, self.m.anchor, self.m.generation)
                    && self.m.overlay.is_none()
                {
                    let l = self.layout();
                    self.m.reveal(l);
                }
                self.title();
                self.notify();
            }
            WindowEvent::Ime(Ime::Commit(s)) => {
                if std::mem::take(&mut self.non_editor_ime_pending)
                    || self.in_form()
                    || self.db_viewing()
                    || self.minimap_focused()
                {
                    self.clear_preedit();
                    self.term_ime = Composition::default();
                    return;
                }
                self.commit_ime(&s);
                self.title();
                self.notify();
            }
            WindowEvent::Ime(Ime::Preedit(s, _)) => {
                if self.in_form() || self.db_viewing() || self.minimap_focused() {
                    self.non_editor_ime_pending |= !s.is_empty();
                    return;
                }
                if !s.is_empty() {
                    self.non_editor_ime_pending = false;
                }
                self.preedit(s);
                self.notify();
            }
            WindowEvent::Ime(Ime::Disabled) => {
                self.non_editor_ime_pending = false;
                self.term_ime = Composition::default();
                self.clear_preedit();
                self.notify();
            }
            WindowEvent::CursorMoved { position, .. } => {
                let s = self.scale();
                self.pointer_move(position.x as f32 / s, position.y as f32 / s);
            }
            WindowEvent::CursorLeft { .. } => {
                self.form_ungrab();
                self.interaction.pointer = (-100., -100.);
                self.notify();
            }
            WindowEvent::MouseInput {
                state,
                button: MouseButton::Left,
                ..
            } => self.pointer(state, el),
            WindowEvent::MouseWheel { delta, .. }
                if matches!(self.m.overlay, Some(Overlay::ProjectPreview)) =>
            {
                self.project_scroll(delta);
                self.notify();
            }
            WindowEvent::MouseWheel { delta, .. }
                if matches!(self.m.overlay, Some(Overlay::DatabaseSchema)) =>
            {
                self.db_scroll(delta);
                self.notify();
            }
            WindowEvent::MouseWheel { delta, .. }
                if matches!(self.m.overlay, Some(Overlay::Prompt(Prompt::Symbols, _))) =>
            {
                let rows = match delta {
                    MouseScrollDelta::LineDelta(_, y) => y * 3.,
                    MouseScrollDelta::PixelDelta(p) => p.y as f32 / (28. * self.scale()),
                };
                self.pixel_scroll -= rows;
                let step = self.pixel_scroll.trunc() as i64;
                self.pixel_scroll -= step as f32;
                self.sync_picker();
                self.picker.step(step);
                self.notify();
            }
            WindowEvent::MouseWheel { delta, .. } if self.m.overlay.is_none() => {
                let (dx, rows) = match delta {
                    MouseScrollDelta::LineDelta(x, y) => (x * 3., y * 3.),
                    MouseScrollDelta::PixelDelta(p) => (
                        p.x as f32 / (9. * self.scale()),
                        p.y as f32 / (crate::theme::LINE * self.m.zoom * self.scale()),
                    ),
                };
                if self
                    .layout()
                    .tasks
                    .contains(self.interaction.pointer.0, self.interaction.pointer.1)
                {
                    if self.terminal.open {
                        let visible = terminal_panel::Geometry::new(self.layout().tasks).rows();
                        self.terminal.scroll(
                            visible,
                            if rows < 0. {
                                rows.floor() as i64
                            } else {
                                rows.ceil() as i64
                            },
                        );
                    } else {
                        self.tasks
                            .move_scroll(rows > 0., rows.abs().ceil() as usize);
                    }
                    self.notify();
                    return;
                }
                self.pixel_scroll -= rows;
                let step = self.pixel_scroll.trunc() as i64;
                self.pixel_scroll -= step as f32;
                if let Some(p) = &self.m.page {
                    let g = Grid::new(self.layout(), self.m.zoom, p.len());
                    self.relative_page(step.saturating_mul(g.cols as i64));
                    self.notify();
                    return;
                }
                let l = self.layout();
                let max = self
                    .m
                    .visible_rows()
                    .saturating_sub(l.fully_visible_rows(self.m.zoom));
                self.m.first_row = self.m.first_row.saturating_add_signed(step).min(max);
                if l.minimap
                    .contains(self.interaction.pointer.0, self.interaction.pointer.1)
                {
                    self.notify();
                    return;
                }
                if let Some(b) = self.m.block.as_mut() {
                    b.mark.first_cell = b
                        .mark
                        .first_cell
                        .saturating_add_signed(-(dx.round() as i64))
                        .min(super::model::column::COLUMN_LIMIT);
                    self.notify();
                    return;
                }
                self.m.first_col = self
                    .m
                    .first_col
                    .saturating_add_signed(-(dx.round() as i64))
                    .min(self.m.doc.len_bytes());
                self.notify();
            }
            WindowEvent::DroppedFile(p) => {
                if !self.in_form() && !matches!(self.m.overlay, Some(Overlay::Hex(_))) {
                    self.start_next(Next::Open(p), el, false);
                    self.notify();
                }
            }
            _ => {}
        }
        self.observe_definition();
    }
    fn about_to_wait(&mut self, el: &ActiveEventLoop) {
        let now = Instant::now();
        self.sync_picker();
        self.sync_folding();
        self.sync_replace();
        self.sync_minimap(now);
        if self.highlighter.tick(self.tabs.active(), &self.m, now) {
            self.notify();
        }
        if self.tasks.poll() && self.tasks.open {
            self.notify();
        }
        let term = self.terminal.poll(now);
        if term.redraw {
            self.notify();
        }
        if let Some(verified) = term.closed {
            if matches!(self.m.overlay, Some(Overlay::TerminalClosing)) {
                self.m.overlay = None;
                self.interaction.focus = None;
                if verified {
                    self.start_next(Next::Exit, el, true);
                } else {
                    self.m.err(self.m.lang.t(
                        "Terminal stop could not be verified. Window left open.",
                        "Остановка терминала не подтверждена. Окно оставлено открытым.",
                        "未能确认终端已停止，窗口保持打开。",
                    ));
                }
                self.notify();
            }
        }
        if !self.journal_pending && !self.m.busy {
            if let Some((deadline, id)) = self.tabs.next_journal(&self.m) {
                if now >= deadline {
                    let job = self.tabs.get_mut(&mut self.m, id).and_then(|m| {
                        m.journal_at = None;
                        (m.journal_ok && m.doc.path().is_some())
                            .then(|| Job::Journal(m.doc.clone(), m.base.clone(), m.generation, id))
                    });
                    if let Some(job) = job {
                        if self.submit(job) {
                            self.journal_pending = true;
                        } else if let Some(m) = self.tabs.get_mut(&mut self.m, id) {
                            m.journal_at = Some(now + Duration::from_millis(180));
                        }
                    }
                }
            }
        }
        if self.anim_at.is_some_and(|d| now >= d) {
            self.anim_at = None;
            self.notify();
        }
        let journal = if self.journal_pending || self.m.busy {
            None
        } else {
            self.tabs.next_journal(&self.m).map(|p| p.0)
        };
        let task_check = self.tasks.busy().then_some(now + Duration::from_millis(32));
        let next = journal
            .into_iter()
            .chain(self.anim_at)
            .chain(task_check)
            .chain(self.terminal.deadline())
            .chain(self.highlighter.deadline())
            .chain(self.minimap.deadline())
            .min();
        el.set_control_flow(next.map_or(ControlFlow::Wait, ControlFlow::WaitUntil));
    }
}
