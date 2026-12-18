//! One keyed byte-view worker operation, and explicit in-memory edit/copy UI.
use super::{ActiveEventLoop, Cmd, Field, Key, KeyEvent, NamedKey, Overlay, Shell, TabId};
use crate::{
    bytes::{self, Dialog, Page, Review, ReviewGeometry, Target, Work},
    model::Lang,
    render::Presentation,
    view::Frame,
};
use forma_text::{
    BoundedExportDurability, BoundedExportPath, BoundedExportReceipt, Error, PagedDocument,
    StagedByteEdit, MAX_BOUNDED_EXPORT_BYTES,
};
use std::{
    io,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

#[derive(Clone)]
struct Origin {
    tab: TabId,
    revision: u64,
    epoch: u64,
    address: u64,
    file: Arc<PagedDocument>,
}
impl Origin {
    fn same(&self, other: &Self) -> bool {
        self.tab == other.tab
            && self.revision == other.revision
            && self.epoch == other.epoch
            && self.address == other.address
            && Arc::ptr_eq(&self.file, &other.file)
    }

    fn eligible(&self) -> bool {
        cfg!(target_os = "linux")
            && self.file.len_bytes() <= MAX_BOUNDED_EXPORT_BYTES
            && self.address < self.file.len_bytes()
    }
}

enum Action {
    Read { top: u64, at: u64 },
    Edit { old: u8, new: u8 },
    History { redo: bool },
    Copy(PathBuf),
}
impl Action {
    fn work(&self) -> Option<Work> {
        match self {
            Self::Read { .. } => None,
            Self::Edit { .. } => Some(Work::Edit),
            Self::History { redo: false } => Some(Work::Undo),
            Self::History { redo: true } => Some(Work::Redo),
            Self::Copy(_) => Some(Work::Export),
        }
    }
}

pub(super) struct Job {
    id: u64,
    origin: Origin,
    top: u64,
    action: Action,
    cancel: Arc<AtomicBool>,
}
pub(super) struct Reply {
    id: u64,
    result: ResultKind,
}
enum ResultKind {
    Read(Result<Page, String>),
    Mutate(Mutation),
    Copy(Result<BoundedExportReceipt, Error>),
}
enum Mutation {
    Page(Page),
    Unchanged,
    EmptyHistory,
    Stale,
    Refused,
}
impl Job {
    pub(super) fn run(self) -> Reply {
        let Job {
            id,
            origin,
            top,
            action,
            cancel,
        } = self;
        let address = origin.address;
        let get_candidate = |file| match Page::window(file, top, address) {
            Ok(p) => Mutation::Page(p),
            Err(_) => Mutation::Refused,
        };
        let rejected = |e| match e {
            Error::ExternallyChanged(_) | Error::StaleEdit => Mutation::Stale,
            _ => Mutation::Refused,
        };
        let eligible = origin.eligible();
        let result = match action {
            Action::Read { top, at } => ResultKind::Read(Page::window(origin.file, top, at)),
            Action::Edit { old, new } => {
                ResultKind::Mutate(if eligible && !cancel.load(Ordering::Relaxed) {
                    match origin.file.stage_replace_byte(origin.address, old, new) {
                        Ok(StagedByteEdit::Changed(candidate)) => get_candidate(candidate),
                        Ok(StagedByteEdit::Unchanged) => Mutation::Unchanged,
                        Ok(StagedByteEdit::ExpectedMismatch { .. }) => Mutation::Stale,
                        Err(e) => rejected(e),
                    }
                } else {
                    Mutation::Refused
                })
            }
            Action::History { redo } => {
                ResultKind::Mutate(if eligible && !cancel.load(Ordering::Relaxed) {
                    let staged = if redo {
                        origin.file.stage_redo()
                    } else {
                        origin.file.stage_undo()
                    };
                    match staged {
                        Ok(Some(candidate)) => get_candidate(candidate),
                        Ok(None) => Mutation::EmptyHistory,
                        Err(e) => rejected(e),
                    }
                } else {
                    Mutation::Refused
                })
            }
            Action::Copy(destination) => ResultKind::Copy(if eligible && origin.file.is_dirty() {
                origin.file.export_new_bounded(destination, &cancel)
            } else {
                Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "bounded byte export is unavailable",
                )
                .into())
            }),
        };
        Reply { id, result }
    }
}

struct Pending {
    id: u64,
    origin: Origin,
    work: Option<Work>,
    cancel: Arc<AtomicBool>,
    copy_on_reap: bool,
}
impl Pending {
    fn accepts(&self, live: Option<&Origin>) -> bool {
        !self.cancel.load(Ordering::Relaxed) && live.is_some_and(|origin| self.origin.same(origin))
    }
}

#[derive(Default)]
pub(super) struct State {
    serial: u64,
    epoch: u64,
    draft: Option<Origin>,
    rejected_input: bool,
    pending: Option<Pending>,
}
impl State {
    fn next_key(&mut self) -> Option<u64> {
        self.serial = self.serial.checked_add(1)?;
        Some(self.serial)
    }

    fn ready_job(&mut self, origin: Origin, top: u64, action: Action) -> Option<(Job, Pending)> {
        if self.pending.is_some() {
            return None;
        }
        let id = self.next_key()?;
        let cancel = Arc::new(AtomicBool::new(false));
        let pending = Pending {
            id,
            origin: origin.clone(),
            work: action.work(),
            cancel: cancel.clone(),
            copy_on_reap: false,
        };
        Some((
            Job {
                id,
                origin,
                top,
                action,
                cancel,
            },
            pending,
        ))
    }

    fn take(&mut self, id: u64) -> Option<Pending> {
        if self.pending.as_ref()?.id != id {
            return None;
        }
        self.pending.take()
    }

    pub(super) fn signal_cancel(&self) -> bool {
        let Some(p) = self.pending.as_ref().filter(|p| p.work.is_some()) else {
            return false;
        };
        p.cancel.store(true, Ordering::Relaxed);
        true
    }

    pub(super) fn moved(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
    }

    pub(super) fn switched(&mut self) {
        self.signal_cancel();
        self.draft = None;
        self.rejected_input = false;
        self.moved();
    }
}

impl Shell {
    fn hex_origin(&self) -> Option<Origin> {
        let page = self.m.page.as_ref()?;
        Some(Origin {
            tab: self.tabs.active(),
            revision: self.m.generation,
            epoch: self.hex.epoch,
            address: page.selected,
            file: page.file.clone(),
        })
    }

    fn hex_geometry(&self) -> ReviewGeometry {
        ReviewGeometry::new(self.layout(), self.scale(), self.m.lang)
    }

    pub(super) fn hex_reflow(&mut self, reset: bool) {
        let layout = self.layout();
        let geometry = self.hex_geometry();
        let l = self.m.lang;
        let focus = match &mut self.m.overlay {
            Some(Overlay::Hex(Dialog::Review { target, review })) => {
                let pages = bytes::review_last(layout, l, target) + 1;
                review.bind(geometry, pages, reset).then_some(Cmd::Cancel)
            }
            Some(Overlay::Hex(Dialog::Outcome { .. })) if reset => Some(Cmd::ByteDone),
            _ => None,
        };
        if let Some(focus) = focus {
            self.interaction.focus = Some(focus);
            self.interaction.pressed = None;
            self.frame = None;
            self.notify();
        }
    }

    /// Keep actionable hit regions only from a successfully presented frame.
    /// A recoverable GPU retry never counts as seeing a review page or receipt.
    pub(super) fn hex_frame_ready(&mut self, f: &Frame, rendered: Presentation) -> bool {
        if !matches!(
            self.m.overlay,
            Some(Overlay::Hex(Dialog::Review { .. } | Dialog::Outcome { .. }))
        ) {
            return true;
        }
        if rendered != Presentation::Presented {
            return false;
        }
        self.hex_reflow(false);
        let l = self.m.lang;
        if ReviewGeometry::new(f.layout, f.scene.scale, l) != self.hex_geometry() {
            return false;
        }
        if let Some(Overlay::Hex(Dialog::Review { review, .. })) = &mut self.m.overlay {
            if f.hex_review
                .is_some_and(|stamp| !review.matches_frame(stamp))
            {
                return false;
            }
            if credit_review(review, f.hex_review, rendered) {
                // Now navigation/approval may be drawn as enabled.
                self.notify();
            }
        }
        true
    }

    fn hex_set(&mut self, dialog: Dialog, focus: Option<Cmd>) {
        self.m.preedit.clear();
        self.m.overlay = Some(Overlay::Hex(dialog));
        self.interaction.focus = focus;
        self.interaction.pressed = None;
        self.frame = None;
        self.notify();
    }

    fn hex_enqueue(&mut self, origin: Origin, action: Action) -> bool {
        if self.m.busy {
            return false;
        }
        let Some(top) = self.m.page.as_ref().map(|p| p.top) else {
            return false;
        };
        let Some((job, pending)) = self.hex.ready_job(origin, top, action) else {
            self.m.err(self.m.lang.t(
                "A byte operation is already active",
                "Операция с байтами уже выполняется",
                "已有字节操作正在进行",
            ));
            return false;
        };
        if !self.submit(super::Job::Hex(job)) {
            return false;
        }
        let work = pending.work;
        self.hex.pending = Some(pending);
        self.m.busy = true;
        self.m.notice = None;
        if let Some(work) = work {
            self.hex.draft = None;
            self.hex_set(
                Dialog::Working {
                    work,
                    cancelling: false,
                },
                Some(Cmd::Cancel),
            );
        }
        true
    }

    pub(super) fn hex_seek(&mut self, top: u64, at: u64) {
        if let Some(origin) = self.hex_origin() {
            self.hex_enqueue(origin, Action::Read { top, at });
        }
    }

    pub(super) fn hex_copy_selected(&mut self) {
        if let Some(pending) = &mut self.hex.pending {
            if pending.work.is_none() {
                pending.copy_on_reap = true;
            }
        } else {
            self.copy_byte();
        }
    }

    pub(super) fn hex_begin(&mut self, copy: bool) {
        let Some(origin) = self.hex_origin() else {
            return;
        };
        let Some(page) = self.m.page.as_ref().filter(|p| p.editable()) else {
            return;
        };
        let Some(old) = page.byte(origin.address) else {
            return;
        };
        if self.m.busy || self.m.overlay.is_some() || (copy && !page.file.is_dirty()) {
            return;
        }
        let dialog = if copy {
            Dialog::Folder(Field::default())
        } else {
            Dialog::Edit {
                address: origin.address,
                old,
                field: Field::default(),
            }
        };
        self.hex.draft = Some(origin);
        self.hex.rejected_input = false;
        self.m.notice = None;
        self.hex_set(dialog, None);
    }

    pub(super) fn hex_history(&mut self, redo: bool) {
        if let Some(origin) = self.hex_origin().filter(Origin::eligible) {
            self.hex_enqueue(origin, Action::History { redo });
        }
    }

    pub(super) fn hex_cancel_wait(&mut self) -> bool {
        if !self.hex.signal_cancel() {
            return false;
        }
        if let Some(Overlay::Hex(Dialog::Working { cancelling, .. })) = &mut self.m.overlay {
            *cancelling = true;
        }
        self.interaction.focus = None;
        self.notify();
        true
    }

    fn hex_close_panel(&mut self) {
        self.hex.draft = None;
        self.hex.rejected_input = false;
        self.m.overlay = None;
        self.m.preedit.clear();
        self.interaction.focus = None;
        self.interaction.pressed = None;
        self.frame = None;
        self.notify();
    }

    fn hex_draft_origin(&mut self) -> Option<Origin> {
        let live = self.hex_origin();
        if let Some(draft) = self
            .hex
            .draft
            .as_ref()
            .filter(|draft| live.as_ref().is_some_and(|now| draft.same(now)))
        {
            return Some(draft.clone());
        }
        self.hex_close_panel();
        self.m.err(self.m.lang.t(
            "The byte selection changed. Nothing applied.",
            "Выбранный байт изменился. Операция не выполнена.",
            "选中的字节已改变，未应用操作。",
        ));
        None
    }

    pub(super) fn hex_input(&mut self, s: &str) -> bool {
        let Some(Overlay::Hex(dialog)) = &mut self.m.overlay else {
            return false;
        };
        let editing = matches!(dialog, Dialog::Edit { .. });
        let naming = matches!(dialog, Dialog::Name { .. });
        let Some((field, max)) = dialog.field_mut() else {
            return true;
        };
        let bad = s.chars().any(char::is_control)
            || (editing && !s.bytes().all(|b| b.is_ascii_hexdigit()))
            || (naming && s.contains('/'))
            || field
                .value
                .len()
                .saturating_sub(field.range().len())
                .saturating_add(s.len())
                > max;
        self.hex.rejected_input = bad;
        if bad {
            let l = self.m.lang;
            self.m.err(if editing {
                l.t(
                    "Use exactly two ASCII hex digits.",
                    "Введите ровно две шестнадцатеричные цифры ASCII.",
                    "请输入两位 ASCII 十六进制数字。",
                )
            } else {
                l.t(
                    "That input is not valid for this field.",
                    "Этот ввод недопустим для поля.",
                    "此输入不适用于该字段。",
                )
            });
        } else {
            // Field's usual newline trimming cannot change anything here.
            field.insert(s);
            self.m.notice = None;
        }
        self.interaction.focus = None;
        self.notify();
        true
    }

    fn hex_submit(&mut self) {
        if self.hex.rejected_input {
            return;
        }
        let Some(origin) = self.hex_draft_origin() else {
            return;
        };
        let Some(Overlay::Hex(dialog)) = self.m.overlay.take() else {
            return;
        };
        let l = self.m.lang;
        match dialog {
            Dialog::Edit {
                address,
                old,
                field,
            } => {
                if address == origin.address {
                    if let Some(new) = bytes::edit_value(&field.value) {
                        if self.hex_enqueue(origin, Action::Edit { old, new }) {
                            return;
                        }
                    } else {
                        self.m.err(l.t(
                            "Use exactly two ASCII hex digits.",
                            "Введите ровно две шестнадцатеричные цифры ASCII.",
                            "请输入两位 ASCII 十六进制数字。",
                        ));
                    }
                }
                self.hex_set(
                    Dialog::Edit {
                        address,
                        old,
                        field,
                    },
                    None,
                );
            }
            Dialog::Folder(field) => {
                if bytes::valid_folder(&field.value) {
                    self.m.notice = None;
                    self.hex_set(
                        Dialog::Name {
                            folder: field.value,
                            field: Field::default(),
                        },
                        None,
                    );
                } else {
                    self.m.err(l.t(
                        "Choose an existing absolute folder path.",
                        "Укажите абсолютный путь к существующей папке.",
                        "请选择已存在文件夹的绝对路径。",
                    ));
                    self.hex_set(Dialog::Folder(field), None);
                }
            }
            Dialog::Name { folder, field } => {
                if let Some(target) = Target::new(&folder, &field.value) {
                    if let Some(key) = self.hex.next_key() {
                        self.m.notice = None;
                        self.hex_set(
                            Dialog::Review {
                                target,
                                review: Review::new(key),
                            },
                            Some(Cmd::Cancel),
                        );
                        self.hex_reflow(false);
                    } else {
                        self.hex_set(Dialog::Name { folder, field }, None);
                    }
                } else {
                    self.m.err(l.t(
                        "Enter one new filename, not a path.",
                        "Введите новое имя файла, а не путь.",
                        "请输入新的文件名，而不是路径。",
                    ));
                    self.hex_set(Dialog::Name { folder, field }, None);
                }
            }
            other => self.hex_set(other, Some(Cmd::Cancel)),
        }
    }

    fn hex_approve(&mut self) {
        let Some(origin) = self.hex_draft_origin() else {
            return;
        };
        let Some(Overlay::Hex(Dialog::Review { target, review })) = &self.m.overlay else {
            return;
        };
        let presented = self.frame.as_ref().and_then(|f| f.hex_review);
        if !review.can_create() || !review.current_is_presented(presented) {
            return;
        }
        let target_path = target.path();
        self.hex_enqueue(origin, Action::Copy(target_path));
    }

    pub(super) fn hex_modal_command(&mut self, c: Cmd) -> bool {
        if !matches!(self.m.overlay, Some(Overlay::Hex(_))) {
            return false;
        }
        self.hex_reflow(false);
        if !self.m.can(c) {
            return true;
        }
        match c {
            Cmd::Submit => self.hex_submit(),
            Cmd::ByteApprove => self.hex_approve(),
            Cmd::ByteDone => {
                let presented = self.frame.as_ref().and_then(|f| f.hex_receipt);
                if self.m.acknowledge_hex_receipt(presented) {
                    self.hex_close_panel();
                }
            }
            Cmd::Cancel => {
                if !self.hex_cancel_wait() {
                    self.hex_close_panel();
                }
            }
            Cmd::ByteBack => {
                let dialog = self.m.overlay.take();
                let mut field = Field::default();
                match dialog {
                    Some(Overlay::Hex(Dialog::Name { folder, .. })) => {
                        field.insert(&folder);
                        self.m.notice = None;
                        self.hex_set(Dialog::Folder(field), None);
                    }
                    Some(Overlay::Hex(Dialog::Review { target, .. })) => {
                        field.insert(target.name());
                        self.m.notice = None;
                        self.hex_set(
                            Dialog::Name {
                                folder: target.folder().to_owned(),
                                field,
                            },
                            None,
                        );
                    }
                    _ => self.m.overlay = dialog,
                }
            }
            Cmd::ByteReviewPrev | Cmd::ByteReviewNext => {
                let presented = self.frame.as_ref().and_then(|f| f.hex_review);
                if let Some(Overlay::Hex(Dialog::Review { review, .. })) = &mut self.m.overlay {
                    if review.current_is_presented(presented)
                        && review.step(c == Cmd::ByteReviewNext)
                    {
                        self.interaction.focus = Some(Cmd::Cancel);
                        self.interaction.pressed = None;
                        self.frame = None;
                        self.notify();
                    }
                }
            }
            _ => {}
        }
        true
    }

    pub(super) fn hex_key(&mut self, e: &KeyEvent, el: &ActiveEventLoop) -> bool {
        if !matches!(self.m.overlay, Some(Overlay::Hex(_))) {
            return false;
        }
        let k = e.logical_key.as_ref();
        if k == Key::Named(NamedKey::Escape) {
            if !e.repeat {
                self.command(Cmd::Cancel, el);
            }
            return true;
        }
        if matches!(self.m.overlay, Some(Overlay::Hex(Dialog::Working { .. }))) {
            return true;
        }
        if matches!(self.m.overlay, Some(Overlay::Hex(Dialog::Outcome { .. }))) {
            if !e.repeat && matches!(k, Key::Named(NamedKey::Enter | NamedKey::Space)) {
                self.command(Cmd::ByteDone, el);
            }
            return true;
        }
        if matches!(self.m.overlay, Some(Overlay::Hex(Dialog::Review { .. }))) {
            if e.repeat {
                return true;
            }
            self.hex_reflow(false);
            match k {
                Key::Named(NamedKey::PageDown) => self.command(Cmd::ByteReviewNext, el),
                Key::Named(NamedKey::PageUp) => self.command(Cmd::ByteReviewPrev, el),
                Key::Named(NamedKey::Tab) => {
                    let options: Vec<_> = [
                        Cmd::Cancel,
                        Cmd::ByteApprove,
                        Cmd::ByteReviewNext,
                        Cmd::ByteBack,
                        Cmd::ByteReviewPrev,
                    ]
                    .into_iter()
                    .filter(|&c| self.m.can(c))
                    .collect();
                    let at = options
                        .iter()
                        .position(|c| Some(*c) == self.interaction.focus)
                        .unwrap_or(0);
                    self.interaction.focus = Some(
                        options[if self.mods.shift_key() {
                            (at + options.len() - 1) % options.len()
                        } else {
                            (at + 1) % options.len()
                        }],
                    );
                    self.notify();
                }
                Key::Named(NamedKey::Enter | NamedKey::Space) => {
                    self.command(self.interaction.focus.unwrap_or(Cmd::Cancel), el);
                }
                _ => {}
            }
            return true;
        }
        if !self.m.preedit.is_empty() {
            return true;
        }
        let primary = self.mods.control_key() && !self.mods.alt_key() && !self.mods.super_key();
        if primary {
            if let Key::Character(c) = k {
                if c.eq_ignore_ascii_case("v") {
                    match self
                        .clipboard()
                        .and_then(|v| v.get_text().map_err(|e| e.to_string()))
                    {
                        Ok(s) => {
                            self.hex_input(&s);
                        }
                        Err(e) => self.m.err(e),
                    }
                } else if c.eq_ignore_ascii_case("a") {
                    if let Some((field, _)) = self.hex_field() {
                        field.anchor = 0;
                        field.cursor = field.value.len();
                    }
                } else if c.eq_ignore_ascii_case("c") {
                    let value = self.hex_field().map(|(f, _)| f.value[f.range()].to_owned());
                    if let Some(value) = value.filter(|v| !v.is_empty()) {
                        if let Err(e) = self
                            .clipboard()
                            .and_then(|v| v.set_text(value).map_err(|e| e.to_string()))
                        {
                            self.m.err(e);
                        }
                    }
                }
            }
            return true;
        }
        if matches!(k, Key::Named(NamedKey::Enter)) {
            if !e.repeat {
                self.command(Cmd::Submit, el);
            }
            return true;
        }
        if self.mods.alt_key() || self.mods.super_key() || self.mods.control_key() {
            return true;
        }
        let shift = self.mods.shift_key();
        if let Some((field, _)) = self.hex_field() {
            match k {
                Key::Named(NamedKey::Backspace | NamedKey::Delete) => {
                    field.backspace(k == Key::Named(NamedKey::Backspace));
                    self.hex.rejected_input = false;
                    self.m.notice = None;
                }
                Key::Named(NamedKey::ArrowLeft) => field.go(field.left(), shift),
                Key::Named(NamedKey::ArrowRight) => field.go(field.right(), shift),
                Key::Named(NamedKey::Home) => field.go(0, shift),
                Key::Named(NamedKey::End) => field.go(field.value.len(), shift),
                _ => {
                    if let Some(s) = &e.text {
                        self.hex_input(s);
                    }
                }
            }
        }
        true
    }

    fn hex_field(&mut self) -> Option<(&mut Field, usize)> {
        if let Some(Overlay::Hex(d)) = &mut self.m.overlay {
            d.field_mut()
        } else {
            None
        }
    }

    pub(super) fn hex_reap(&mut self, reply: Reply) {
        let Some(pending) = self.hex.take(reply.id) else {
            return;
        };
        let live = self.hex_origin();
        let applicable = pending.accepts(live.as_ref());
        let cancelled = pending.cancel.load(Ordering::Relaxed);
        if let Some(tab) = self.tabs.get_mut(&mut self.m, pending.origin.tab) {
            if tab.generation == pending.origin.revision
                && tab
                    .page
                    .as_ref()
                    .is_some_and(|p| Arc::ptr_eq(&p.file, &pending.origin.file))
            {
                tab.busy = false;
            }
        }
        let l = self.m.lang;
        match reply.result {
            ResultKind::Copy(result) if result.is_ok() || applicable || cancelled => {
                // Publication is not a stale UI update. Never hide a receipt
                // merely because cancellation was requested or focus changed.
                let notice = copy_notice(l, result, cancelled);
                self.m.notice = Some((notice.localized.to_owned(), notice.warning));
                self.hex_set(
                    Dialog::Outcome {
                        id: pending.id,
                        message: notice.localized,
                        ascii_message: notice.ascii,
                        warning: notice.warning,
                    },
                    Some(Cmd::ByteDone),
                );
            }
            ResultKind::Read(result) if applicable => match result {
                Ok(page) => {
                    self.m.page = Some(page);
                    self.hex.moved();
                    if pending.copy_on_reap {
                        self.copy_byte();
                    }
                }
                Err(e) => self.m.err(e),
            },
            ResultKind::Mutate(result) if applicable => {
                self.hex_close_panel();
                let message = |text: &'static str| (text.to_owned(), false);
                self.m.notice = match result {
                    Mutation::Page(page) => {
                        self.m.page = Some(page);
                        self.m.generation += 1;
                        self.hex.moved();
                        None
                    }
                    Mutation::Unchanged => Some(message(l.t(
                        "Byte unchanged",
                        "Байт не изменён",
                        "字节未改变",
                    ))),
                    Mutation::EmptyHistory => Some(message(l.t(
                        "No byte change to replay",
                        "Нет правки для отмены или повтора",
                        "没有可撤销或重做的字节更改",
                    ))),
                    Mutation::Stale => Some((
                        l.t(
                            "Source or selected byte changed. Nothing applied.",
                            "Исходник или выбранный байт изменился. Правка не применена.",
                            "源文件或选中的字节已改变，未应用更改。",
                        )
                        .into(),
                        true,
                    )),
                    Mutation::Refused => Some((
                        l.t(
                            "Byte operation could not finish. Nothing applied.",
                            "Операция с байтом не завершена. Правка не применена.",
                            "字节操作未能完成，未应用更改。",
                        )
                        .into(),
                        true,
                    )),
                };
            }
            _ => {
                if matches!(self.m.overlay, Some(Overlay::Hex(Dialog::Working { .. }))) {
                    self.hex_close_panel();
                    self.m.notice = Some((
                        l.t(
                            "Byte operation not applied",
                            "Операция с байтом не применена",
                            "未应用字节操作",
                        )
                        .into(),
                        false,
                    ));
                }
            }
        }
    }
}

fn credit_review(
    review: &mut Review,
    frame: Option<bytes::ReviewFrame>,
    rendered: Presentation,
) -> bool {
    rendered == Presentation::Presented && frame.is_some_and(|stamp| review.present(stamp))
}

struct CopyNotice {
    localized: &'static str,
    ascii: &'static str,
    warning: bool,
}

fn copy_notice(
    l: Lang,
    result: Result<BoundedExportReceipt, Error>,
    cancelled: bool,
) -> CopyNotice {
    // The full ASCII fallback comes from the same typed outcome branch as
    // the localized receipt. It is not a shortened or generic success.
    let notice = |en, ru, zh, warning| CopyNotice {
        localized: l.t(en, ru, zh),
        ascii: en,
        warning,
    };
    match result {
        Ok(receipt) => {
            let synced = matches!(receipt.durability, BoundedExportDurability::Synced);
            if receipt.path_status == BoundedExportPath::Unverified {
                if synced {
                    notice(
                        "Copy published, but its path cannot be verified. Do not retry until you locate it.",
                        "Копия создана, но её путь не подтверждён. Не повторяйте экспорт, пока не найдёте копию.",
                        "副本已发布，但无法验证路径。找到副本前请勿重试。", true)
                } else {
                    notice(
                        "Copy published, but its path and directory sync could not be verified. Do not retry blindly.",
                        "Копия создана, но путь и синхронизация папки не подтверждены. Не повторяйте экспорт вслепую.",
                        "副本已发布，但无法确认路径和目录同步。请勿盲目重试。", true)
                }
            } else if !synced {
                notice(
                    "Copy published, but syncing its directory failed. Check the copy before relying on it.",
                    "Копия создана, но папку не удалось синхронизировать. Проверьте копию, прежде чем полагаться на неё.",
                    "副本已发布，但同步目录失败。使用前请检查副本。", true)
            } else if cancelled {
                notice(
                    "Copy was already published when cancellation was requested. Original unchanged.",
                    "К моменту запроса отмены копия уже была создана. Исходник не изменён.",
                    "请求取消时副本已发布。原文件未改变。", false)
            } else {
                notice("Copy created. Original unchanged.", "Копия создана. Исходник не изменён.", "已创建副本。原文件未改变。", false)
            }
        }
        Err(Error::Cancelled) => notice(
            "Export cancelled. No copy created.",
            "Экспорт отменён. Копия не создана.",
            "导出已取消，未创建副本。", false),
        Err(Error::WouldOverwrite(_)) => notice(
            "That destination already exists. Nothing overwritten.",
            "По этому пути уже есть файл. Ничего не перезаписано.",
            "目标已存在，未覆盖任何文件。", true),
        Err(Error::ExternallyChanged(_)) => notice(
            "The source or chosen folder changed. No copy created.",
            "Исходник или выбранная папка изменились. Копия не создана.",
            "源文件或选定文件夹已改变，未创建副本。", true),
        Err(Error::Io(e)) if e.kind() == io::ErrorKind::StorageFull => notice(
            "Not enough space for the copy plus reserve. No copy created.",
            "Не хватает места для копии с резервом. Копия не создана.",
            "没有足够空间容纳副本和预留空间，未创建副本。", true),
        Err(Error::Io(e)) if e.kind() == io::ErrorKind::Unsupported => notice(
            "This destination does not support guarded export. No copy created.",
            "Папка не поддерживает защищённый экспорт. Копия не создана.",
            "目标不支持受保护导出，未创建副本。", true),
        Err(Error::Io(e)) if matches!(e.kind(), io::ErrorKind::InvalidInput | io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied) => notice(
            "Choose an existing owner-only folder without symlinks. No copy created.",
            "Выберите существующую папку только для владельца, без символических ссылок. Копия не создана.",
            "请选择仅所有者可访问且没有符号链接的现有文件夹。未创建副本。", true),
        Err(Error::CommittedButNotSynced(_) | Error::CommittedButChanged(_)) => notice(
            "Copy may already be published. Verify before retrying.",
            "Копия могла быть создана. Проверьте перед повтором.",
            "副本可能已发布。重试前请验证。", true),
        Err(_) => notice(
            "Could not publish the copy. Original unchanged.",
            "Создать копию не удалось. Исходник не изменён.",
            "无法发布副本。原文件未改变。", true),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn fixture() -> (tempfile::TempDir, Origin) {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("bytes.bin");
        fs::write(&file, [0xFF, 0xA6, 0x00, 0x10]).unwrap();
        let origin = Origin {
            tab: 4,
            revision: 6,
            epoch: 8,
            address: 1,
            file: Arc::new(PagedDocument::open(file).unwrap()),
        };
        (temp, origin)
    }

    #[test]
    fn one_pending_ticket_owner_and_no_accept_after_away_and_back() {
        let (_temp, origin) = fixture();
        let mut state = State::default();
        let (job, pending) = state
            .ready_job(origin.clone(), 0, Action::Read { top: 0, at: 2 })
            .unwrap();
        state.pending = Some(pending);
        assert!(state
            .ready_job(origin.clone(), 0, Action::History { redo: false })
            .is_none());
        assert!(state.take(job.id + 1).is_none());
        let pending = state.take(job.id).unwrap();
        assert!(state.take(job.id).is_none());
        assert!(pending.accepts(Some(&origin)));

        let mut away_back = origin.clone();
        away_back.epoch += 2;
        assert!(!pending.accepts(Some(&away_back)));
        away_back = origin.clone();
        away_back.revision += 1;
        assert!(!pending.accepts(Some(&away_back)));
        away_back = origin.clone();
        away_back.tab += 1;
        assert!(!pending.accepts(Some(&away_back)));
        away_back = origin.clone();
        away_back.address += 1;
        assert!(!pending.accepts(Some(&away_back)));
        away_back = origin.clone();
        away_back.file = Arc::new(PagedDocument::open(origin.file.path()).unwrap());
        assert!(!pending.accepts(Some(&away_back)));
        pending.cancel.store(true, Ordering::Relaxed);
        assert!(!pending.accepts(Some(&origin)));
    }

    #[test]
    fn cancel_does_not_release_ticket_until_reaped() {
        let (_temp, origin) = fixture();
        let mut state = State::default();
        let (job, pending) = state
            .ready_job(
                origin.clone(),
                0,
                Action::Edit {
                    old: 0xA6,
                    new: 0x0F,
                },
            )
            .unwrap();
        let token = job.cancel.clone();
        state.pending = Some(pending);
        assert!(state.signal_cancel());
        assert!(token.load(Ordering::Relaxed));
        assert!(state
            .ready_job(origin.clone(), 0, Action::History { redo: false })
            .is_none());
        let reply = job.run();
        assert!(matches!(
            reply.result,
            ResultKind::Mutate(Mutation::Refused)
        ));
        assert!(!state.take(reply.id).unwrap().accepts(Some(&origin)));
        assert!(state
            .ready_job(origin, 0, Action::History { redo: false })
            .is_some());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn real_worker_builds_detached_window_for_exact_edit_undo_and_redo() {
        let (_temp, mut origin) = fixture();
        let run = |origin: &Origin, action| {
            State::default()
                .ready_job(origin.clone(), 0, action)
                .unwrap()
                .0
                .run()
                .result
        };
        let ResultKind::Mutate(Mutation::Page(edited)) = run(
            &origin,
            Action::Edit {
                old: 0xA6,
                new: 0xD4,
            },
        ) else {
            panic!("real worker did not stage the byte");
        };
        assert_eq!(edited.byte(1), Some(0xD4));
        assert_eq!(
            fs::read(edited.file.path()).unwrap(),
            [0xFF, 0xA6, 0x00, 0x10]
        );
        origin.file = edited.file.clone();
        assert!(matches!(
            run(
                &origin,
                Action::Edit {
                    old: 0xD4,
                    new: 0xD4
                }
            ),
            ResultKind::Mutate(Mutation::Unchanged)
        ));
        assert!(matches!(
            run(
                &origin,
                Action::Edit {
                    old: 0x01,
                    new: 0x01
                }
            ),
            ResultKind::Mutate(Mutation::Stale)
        ));
        let ResultKind::Mutate(Mutation::Page(undone)) =
            run(&origin, Action::History { redo: false })
        else {
            panic!("one history step not available");
        };
        assert_eq!(undone.byte(1), Some(0xA6));
        assert!(!undone.file.is_dirty());
        origin.file = undone.file.clone();
        let ResultKind::Mutate(Mutation::Page(redone)) =
            run(&origin, Action::History { redo: true })
        else {
            panic!("redo not available");
        };
        assert_eq!(redone.byte(1), Some(0xD4));
        assert!(redone.file.is_dirty());
        let mut model = crate::model::Model::new();
        model.page = Some(redone);
        assert!(model.unsaved());
        assert!(model.can(Cmd::ByteExport));
        assert!(!model.can(Cmd::Save));
        assert!(!model.can(Cmd::SaveAs));
    }

    #[test]
    fn renderer_retry_does_not_make_a_review_page_actionable() {
        let layout = crate::layout::Layout::new(360., 260., true, 1);
        let geometry = ReviewGeometry::new(layout, 1., Lang::En);
        let mut review = Review::new(7);
        review.bind(geometry, 1, false);
        let built = review.stamp(geometry, 1);
        assert!(built.is_some());
        assert!(!credit_review(&mut review, built, Presentation::Retry));
        assert!(!review.can_create());
        assert!(credit_review(&mut review, built, Presentation::Presented));
        assert!(review.can_create());
    }

    #[test]
    fn receipt_after_cancel_stays_until_the_displayed_receipt_is_acknowledged() {
        let notice = copy_notice(
            Lang::En,
            Ok(BoundedExportReceipt {
                destination: PathBuf::from("new-copy.bin"),
                durability: BoundedExportDurability::CommittedButNotSynced(io::Error::other(
                    "synthetic directory sync outcome",
                )),
                path_status: BoundedExportPath::Verified,
                cleanup_warning: None,
            }),
            true,
        );
        assert!(notice.warning && notice.localized.contains("published"));
        let mut model = crate::model::Model::new();
        model.overlay = Some(Overlay::Hex(Dialog::Outcome {
            id: 8,
            message: notice.localized,
            ascii_message: notice.ascii,
            warning: notice.warning,
        }));
        assert!(model.hex_receipt_waiting());
        assert!(!model.can(Cmd::Cancel));
        assert!(!model.can(Cmd::Close));
        assert!(!model.can(Cmd::CloseCurrent));
        assert!(!model.can(Cmd::Save));
        assert!(!model.acknowledge_hex_receipt(None));
        assert!(!model.acknowledge_hex_receipt(Some(7)));
        assert!(model.hex_receipt_waiting());
        assert!(model.can(Cmd::ByteDone));
        assert!(model.acknowledge_hex_receipt(Some(8)));
        assert!(!model.hex_receipt_waiting());
    }

    #[test]
    fn copy_notice_keeps_committed_outcomes_distinct_from_cancel() {
        let receipt = |durability, path_status| BoundedExportReceipt {
            destination: PathBuf::from("synthetic-new-copy"),
            durability,
            path_status,
            cleanup_warning: None,
        };
        let CopyNotice {
            localized: raced,
            warning,
            ..
        } = copy_notice(
            Lang::En,
            Ok(receipt(
                BoundedExportDurability::Synced,
                BoundedExportPath::Verified,
            )),
            true,
        );
        assert!(!warning);
        assert!(raced.contains("already published") && !raced.contains("No copy"));
        let CopyNotice {
            localized: unsynced,
            warning,
            ..
        } = copy_notice(
            Lang::En,
            Ok(receipt(
                BoundedExportDurability::CommittedButNotSynced(io::Error::other(
                    "synthetic sync outcome",
                )),
                BoundedExportPath::Verified,
            )),
            true,
        );
        assert!(warning && unsynced.contains("published") && unsynced.contains("syncing"));
        let CopyNotice {
            localized: unverified,
            warning,
            ..
        } = copy_notice(
            Lang::En,
            Ok(receipt(
                BoundedExportDurability::Synced,
                BoundedExportPath::Unverified,
            )),
            true,
        );
        assert!(warning && unverified.contains("published") && unverified.contains("Do not retry"));
        let CopyNotice {
            localized: cancelled,
            warning,
            ..
        } = copy_notice(Lang::En, Err(Error::Cancelled), true);
        assert!(!warning && cancelled.contains("No copy created"));
    }

    #[test]
    fn ascii_receipt_preserves_every_typed_commit_outcome() {
        let cases = [
            (
                true,
                true,
                false,
                &["Copy created", "Original unchanged"][..],
            ),
            (
                true,
                true,
                true,
                &["already published", "cancellation", "Original unchanged"],
            ),
            (
                true,
                false,
                false,
                &[
                    "published",
                    "syncing its directory failed",
                    "Check the copy",
                ],
            ),
            (
                false,
                true,
                false,
                &["published", "path cannot be verified", "Do not retry"],
            ),
            (
                false,
                false,
                true,
                &[
                    "published",
                    "path and directory sync could not be verified",
                    "Do not retry",
                ],
            ),
        ];
        for (verified, synced, raced, phrases) in cases {
            let receipt = || BoundedExportReceipt {
                destination: PathBuf::from("synthetic-new-copy"),
                durability: if synced {
                    BoundedExportDurability::Synced
                } else {
                    BoundedExportDurability::CommittedButNotSynced(io::Error::other("synthetic"))
                },
                path_status: if verified {
                    BoundedExportPath::Verified
                } else {
                    BoundedExportPath::Unverified
                },
                cleanup_warning: None,
            };
            let en = copy_notice(Lang::En, Ok(receipt()), raced);
            for locale in [Lang::Ru, Lang::Zh] {
                let shown = copy_notice(locale, Ok(receipt()), raced);
                assert!(shown.ascii.is_ascii());
                assert_eq!(shown.ascii, en.localized);
                assert_eq!(shown.warning, !verified || !synced);
                assert!(
                    phrases.iter().all(|p| shown.ascii.contains(*p)),
                    "{:?}",
                    shown.ascii
                );
                assert!(!shown.ascii.contains("No copy created"));
            }
        }
    }
}
