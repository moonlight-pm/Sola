//! Kit UI: three-pane mail client (mailboxes · list · letter / compose).

mod bar;
mod chrome;
mod compose;
mod contacts;
mod edit;
mod flags;
mod format;
mod keys;
mod list;
mod list_sync;
mod moves;
mod reader;
mod sidebar;
mod style;
mod widgets;

use std::borrow::Cow;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use iced::widget::Id as ScrollId;
use iced::widget::scrollable::Viewport;
use iced::widget::{column, container, opaque, row};
use iced::{Element, Event, Length, Padding, Subscription, Task, Theme, event, keyboard};
use sola_bus::Message;
use sola_bus::topics::{MailConfig, Topic, mail_addr_key};
use sola_kit::app::{apply_theme_update, bus_subscription, is_self_quit};
use sola_kit::components::file_picker::{FilePicker, Message as PickerMsg, Outcome};
use sola_kit::components::style::{SPACE_LG, SPACE_MD, SPACE_SM};
use sola_kit::components::text as kit_text;
use sola_kit::components::text_input::{MenuEdit, MenuEdited};
use sola_kit::theme::default_theme;

use crate::bridge::{self, mail_send};
use crate::protocol::from::pick_from_for_reply;
use crate::protocol::types::folder_label;
use crate::protocol::{
    Account, Folder, FolderRef, MailAttachment, MailId, MessageSummary, attachments,
};
use crate::snapshot::{self, Snapshot};
use crate::worker::{CallBodyAction, Flag, LinkState, MailCmd, MailEvent, Op, Page, SendBy};
use chrome::Toast;
use compose::{Compose, Edit, Field};
use contacts::Contacts;
use flags::PendingFlags;
use list::{ListState, Load, SearchState};
use moves::{Confirmed, Moves};
use reader::{Letter, Reader};
use sidebar::AccountLink;

const APP_ID: &str = "sola-mail";
const PAGE: u32 = 50;
/// A quiet refresh re-fetches at most this many newest rows.
const REFRESH_MAX: u32 = 150;
/// Undo / status toast stays long enough to click Undo, then leaves.
const TOAST_TTL: Duration = Duration::from_secs(5);
/// How long the Copy raw email icon shows a check mark after copying.
pub(super) const COPY_FLASH: Duration = Duration::from_millis(1200);
/// Wait for rapid deletes to settle before fetching the next body.
const SETTLE_SELECT: Duration = Duration::from_millis(120);
/// Safety net when IDLE stays quiet (another client's expunge, other boxes).
const POLL: Duration = Duration::from_secs(45);
/// The mailboxes show beside the list from this window width (a half
/// tile is narrower: the list head's title picks the mailbox there).
const MAILBOXES_FROM: f32 = 1040.0;
/// An update or view slower than this is logged (UI felt frozen).
const SLOW: Duration = Duration::from_millis(150);

fn list_scroll_id() -> ScrollId {
    ScrollId::new("mail-message-list")
}

#[derive(Debug, Clone)]
pub enum Msg {
    Bus(Arc<Message>),
    /// A call: `send` (`solactl mail send`), or `open` from Sola's opener
    /// (a `mailto:` link).
    Call(sola_kit::sola_call::Incoming),
    Worker(MailEvent),
    WindowReady(Option<iced::window::Id>),
    WindowResized(f32),
    /// Keyboard focus entered or left this window.
    WindowFocus(bool),
    TitleDrag,
    TitleResize(iced::window::Direction),
    TitleClose,
    KeyPressed {
        key: keyboard::Key,
        physical: keyboard::key::Physical,
        mods: keyboard::Modifiers,
        captured: bool,
    },

    SelectFolder(FolderRef),
    SelectMessage(MailId),
    /// After rapid delete/advance, load the body of the row we landed on.
    SettleSelect {
        id: MailId,
        generation: u64,
    },
    /// Focus the bar's search field.
    SearchFocus,
    SearchChanged(String),
    SearchSubmit,
    SearchClear,
    /// The bar's mailbox menu (the mailboxes are not beside the list).
    MailboxMenu(bool),
    ListScrolled(Viewport),
    /// Quiet background re-fetch (IDLE + multi-client safety net).
    PollRefresh,
    /// Get New Mail: reconnect failed accounts and refresh now.
    Refresh,

    OpenUrl(String),
    /// Visible letter selection (None = caret / cleared).
    BodySelect(Option<String>),
    CopyBody,
    CopyRaw,
    /// Clear the Copy raw email check flash; ignored if a newer copy superseded it.
    CopyRawFlashDone {
        generation: u64,
    },
    RetryBody,
    /// Fetch the open letter's pictures from the web.
    LoadImages,
    OpenAttachment(usize),
    SaveAttachment(usize),

    MoveSelected(String),
    Undo,
    ToggleSeen,
    ToggleFlag,
    AskErase(String),
    ConfirmErase,
    CancelConfirm,

    Compose,
    Reply {
        all: bool,
    },
    Forward,
    EditDraft,
    Draft(Edit),
    Send,
    SaveDraft,
    CancelCompose,
    DiscardDraft,
    KeepEditing,
    Attach,
    RemoveAttach(usize),
    ClipboardPasted(Option<String>),
    /// An Edit menu command, and what the focused field did with it.
    MenuEdited(MenuEdit, Option<MenuEdited>),
    Picker(PickerMsg),
    /// Enter in a compose field: take the top suggestion, else move on.
    ComposeSubmit(Field),
    ComposeSuggest(Field, String),
    /// Tab / Shift+Tab, once we know which field has focus.
    TabFrom {
        from: Option<Field>,
        back: bool,
    },
    /// Swallows a click (the discard card's background).
    Noop,

    DismissToast,
    /// Auto-hide a toast after [`TOAST_TTL`]; ignored if a newer one replaced it.
    ToastExpired {
        generation: u64,
    },
}

#[derive(Debug, Clone, Copy)]
enum PickerKind {
    Attach,
    Save { index: usize },
}

/// Mail is usable only once a config with an IMAP account has arrived.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Setup {
    Unknown,
    Missing,
    Ready,
}

pub struct App {
    theme: Theme,
    float: sola_kit::FloatState,
    window_id: Option<iced::window::Id>,
    /// The window's width: the mailboxes show from [`MAILBOXES_FROM`].
    window_w: f32,
    /// Last keyboard-focus state. Focus re-lists only on the rising edge.
    window_focused: bool,
    config: MailConfig,
    setup: Setup,
    links: Vec<AccountLink>,
    folders: Vec<Folder>,
    smart: Vec<Folder>,
    list: ListState,
    search_input: String,
    /// The bar's mailbox menu is open.
    mailbox_menu: bool,
    selected: Option<MailId>,
    reader: Reader,
    compose: Option<Box<Compose>>,
    moves: Moves,
    /// Flags we set that the server's lists don't show yet.
    flags: PendingFlags,
    toast: Option<Toast>,
    /// Bumped on every toast so a late expiry cannot hide a newer one.
    toast_gen: u64,
    /// Bumped on every raw-email copy so a stale check-flash timer cannot
    /// clear a newer copy's feedback.
    raw_copy_gen: u64,
    /// Mailbox waiting on "Erase every message?".
    confirm: Option<String>,
    picker: Option<(PickerKind, FilePicker)>,
    last_picker_dir: Option<PathBuf>,
    /// Addresses seen in mail (To / Cc suggestions).
    contacts: Contacts,
    /// Last inbox unread we published on `Topic::MailStatus`.
    published_unread: Option<u32>,
    /// Bumped on every selection change so delayed body fetches can cancel.
    select_gen: u64,
}

fn empty_mailboxes() -> Vec<Folder> {
    crate::protocol::boxes::CANONICAL
        .iter()
        .map(|n| Folder {
            name: (*n).to_string(),
            unread: 0,
            total: 0,
        })
        .collect()
}

impl App {
    pub fn boot() -> (Self, Task<Msg>) {
        // Open on the last list instead of a blocking Connecting screen.
        let snap = snapshot::load();
        let mut contacts = Contacts::default();
        for m in snap.iter().flat_map(|s| &s.rows) {
            learn(&mut contacts, m);
        }
        let (list, folders) = match snap {
            Some(s) => (
                ListState::new(s.folder, s.rows, s.total),
                Some(s.folders)
                    .filter(|f| !f.is_empty())
                    .unwrap_or_else(empty_mailboxes),
            ),
            None => (
                ListState::new(FolderRef::inbox(), Vec::new(), 0),
                empty_mailboxes(),
            ),
        };
        let app = Self {
            theme: default_theme(),
            float: sola_kit::FloatState::new(APP_ID),
            window_id: None,
            window_w: 0.0,
            window_focused: false,
            config: MailConfig::default(),
            setup: Setup::Unknown,
            links: Vec::new(),
            folders,
            smart: Vec::new(),
            list,
            search_input: String::new(),
            mailbox_menu: false,
            selected: None,
            reader: Reader::Empty,
            compose: None,
            moves: Moves::default(),
            flags: PendingFlags::default(),
            toast: None,
            toast_gen: 0,
            raw_copy_gen: 0,
            confirm: None,
            picker: None,
            last_picker_dir: None,
            contacts,
            published_unread: None,
            select_gen: 0,
        };
        (app, sola_kit::window_ready_task(Msg::WindowReady))
    }

    /// The window's name (the shell's bar lists it).
    pub fn title(&self) -> String {
        "Mail".into()
    }

    /// The titlebar's title, as Next's: the mailbox and its unread, or the
    /// search.
    fn frame_title(&self) -> String {
        match &self.list.search {
            Some(s) => format!("Search · “{}”", s.query),
            None => mailbox_title(&self.list_title(), self.list_unread()),
        }
    }

    pub fn theme(&self) -> Theme {
        sola_kit::theme_for(self.float.chrome_any(), &self.theme)
    }

    pub fn subscription(&self) -> Subscription<Msg> {
        let poll = if self.any_ready() {
            iced::time::every(POLL).map(|_| Msg::PollRefresh)
        } else {
            Subscription::none()
        };
        Subscription::batch([
            bus_subscription().map(Msg::Bus),
            sola_kit::call_subscription().map(Msg::Call),
            bridge::mail_subscription().map(Msg::Worker),
            if self.picker.is_some() {
                FilePicker::keys().map(Msg::Picker)
            } else {
                Subscription::none()
            },
            event::listen_with(|event, status, _id| match event {
                Event::Keyboard(keyboard::Event::KeyPressed {
                    key,
                    physical_key,
                    modifiers,
                    ..
                }) => {
                    Some(Msg::KeyPressed {
                        key,
                        physical: physical_key,
                        mods: modifiers,
                        captured: status == event::Status::Captured,
                    })
                }
                Event::Window(iced::window::Event::Resized(size)) => {
                    Some(Msg::WindowResized(size.width))
                }
                Event::Window(iced::window::Event::Focused) => Some(Msg::WindowFocus(true)),
                Event::Window(iced::window::Event::Unfocused) => Some(Msg::WindowFocus(false)),
                _ => None,
            }),
            poll,
        ])
    }

    pub fn update(&mut self, msg: Msg) -> Task<Msg> {
        let what: Cow<'static, str> = match &msg {
            Msg::Worker(ev) => Cow::Borrowed(worker_label(ev)),
            Msg::Bus(_) => Cow::Borrowed("bus"),
            other => Cow::Owned(format::truncate(&format!("{other:?}"), 80)),
        };
        let started = Instant::now();
        let task = self.handle(msg);
        let took = started.elapsed();
        if took > SLOW {
            tracing::warn!(took_ms = took.as_millis() as u64, msg = %what, "slow update");
        }
        task
    }

    fn handle(&mut self, msg: Msg) -> Task<Msg> {
        let needs_letter = matches!(msg, Msg::Reply { .. } | Msg::Forward | Msg::EditDraft);
        if needs_letter && self.reader.body().is_none() {
            return Task::none();
        }
        match msg {
            Msg::Bus(message) => return self.on_bus(&message),
            Msg::Call(inc) => return self.on_call(inc),
            Msg::Worker(ev) => return self.on_worker(ev),
            Msg::WindowReady(id) => {
                self.window_id = id;
                if let Some(id) = id {
                    return iced::window::size(id).map(|s| Msg::WindowResized(s.width));
                }
            }
            Msg::WindowResized(w) => {
                self.window_w = w;
                if self.mailboxes_beside() {
                    self.mailbox_menu = false;
                }
            }
            Msg::WindowFocus(focused) => {
                let rising = focused && !self.window_focused;
                self.window_focused = focused;
                // Switching to Mail checks now instead of waiting for IDLE
                // or the poll. A page already in flight is that check.
                if rising {
                    self.refresh(false);
                }
            }
            Msg::TitleDrag => return sola_kit::drag(self.window_id),
            Msg::TitleResize(dir) => return sola_kit::drag_resize(self.window_id, dir),
            Msg::TitleClose => sola_kit::close_app(APP_ID),
            Msg::KeyPressed {
                key,
                physical,
                mods,
                captured,
            } => return self.on_key(key, physical, mods, captured),

            Msg::SelectFolder(folder) => {
                self.mailbox_menu = false;
                self.open_folder(folder);
            }
            Msg::MailboxMenu(open) => self.mailbox_menu = open,
            Msg::SelectMessage(id) => self.request_select(id),
            Msg::SettleSelect { id, generation } => {
                if generation == self.select_gen && self.selected.as_ref() == Some(&id) {
                    self.open_message(id);
                }
            }
            Msg::SearchFocus => {
                self.mailbox_menu = false;
                return iced::widget::operation::focus(bar::search_id());
            }
            Msg::SearchChanged(q) => self.search_input = q,
            Msg::SearchSubmit => self.submit_search(),
            Msg::SearchClear => self.clear_search(),
            Msg::ListScrolled(vp) => self.on_scroll(vp),
            Msg::PollRefresh => self.refresh(false),
            Msg::Refresh => {
                mail_send(MailCmd::Retry);
                self.refresh(true);
            }

            Msg::OpenUrl(url) => sola_kit::open(&url),
            Msg::BodySelect(sel) => {
                if let Some(l) = self.reader.letter_mut() {
                    l.selection = sel;
                }
            }
            Msg::CopyBody => return self.copy_letter(),
            Msg::CopyRaw => return self.copy_raw(),
            Msg::CopyRawFlashDone { generation } => {
                if let Some(letter) = self.reader.letter_mut()
                    && letter.raw_copied == Some(generation)
                {
                    letter.raw_copied = None;
                }
            }
            Msg::RetryBody => {
                if let Some(id) = self.selected.clone() {
                    self.reader = Reader::Loading;
                    mail_send(MailCmd::FetchBody(id));
                }
            }
            Msg::LoadImages => {
                if let Some(letter) = self.reader.letter_mut()
                    && letter.web == reader::Web::Hidden
                {
                    letter.web = reader::Web::Loading;
                    mail_send(MailCmd::FetchImages {
                        id: letter.body.id.clone(),
                        urls: letter.body.remote_images.clone(),
                    });
                }
            }
            Msg::OpenAttachment(i) => return self.open_attachment(i),
            Msg::SaveAttachment(i) => self.begin_save_attachment(i),

            // Toolbar moves act on the selected row even while composing
            // (the draft stays); the single-letter keys stay off then.
            Msg::MoveSelected(dest) => {
                if let Some(id) = self.selected.clone() {
                    return self.move_and_advance(id, dest);
                }
            }
            Msg::Undo => return self.undo(),
            Msg::ToggleSeen => self.toggle_flag(Flag::Seen),
            Msg::ToggleFlag => self.toggle_flag(Flag::Flagged),
            Msg::AskErase(folder) => self.confirm = Some(folder),
            Msg::ConfirmErase => {
                if let Some(folder) = self.confirm.take() {
                    return self.erase(folder);
                }
            }
            Msg::CancelConfirm => self.confirm = None,

            Msg::Compose => {
                return self.start_compose(|app| compose::blank(app.default_from()));
            }
            Msg::Reply { all } => {
                return self.start_compose(|app| {
                    let body = app.reader.body().expect("guarded in update");
                    let from = app.reply_from(body);
                    compose::reply(body, from, all, &|a| app.is_self(a))
                });
            }
            Msg::Forward => {
                return self.start_compose(|app| {
                    let body = app.reader.body().expect("guarded in update");
                    compose::forward(body, app.reply_from(body))
                });
            }
            Msg::EditDraft => {
                return self.start_compose(|app| {
                    let body = app.reader.body().expect("guarded in update");
                    let from = app
                        .identities()
                        .into_iter()
                        .find(|i| mail_addr_key(i) == mail_addr_key(&body.from))
                        .unwrap_or_else(|| app.default_from());
                    compose::reopen(body, from)
                });
            }
            Msg::Draft(edit) => {
                if let Some(c) = self.compose.as_mut() {
                    c.apply(edit);
                }
            }
            Msg::Send => return self.send(),
            Msg::SaveDraft => self.save_draft(),
            Msg::CancelCompose => {
                if let Some(c) = self.compose.as_mut() {
                    if c.dirty() {
                        c.confirm_discard = true;
                    } else {
                        self.close_compose();
                    }
                }
            }
            Msg::DiscardDraft => self.close_compose(),
            Msg::KeepEditing => {
                if let Some(c) = self.compose.as_mut() {
                    c.confirm_discard = false;
                    c.then_open = None;
                }
            }
            Msg::Attach => self.begin_attach(),
            Msg::RemoveAttach(i) => {
                if let Some(c) = self.compose.as_mut()
                    && i < c.draft.attachments.len()
                {
                    c.draft.attachments.remove(i);
                    c.touch();
                }
            }
            Msg::ClipboardPasted(Some(t)) => return self.menu_edit(MenuEdit::Paste(t)),
            Msg::ClipboardPasted(None) => {}
            Msg::MenuEdited(edit, done) => return self.on_menu_edited(edit, done),
            Msg::Picker(m) => return self.on_picker(m),

            Msg::ComposeSubmit(field) => return self.compose_submit(field),
            Msg::ComposeSuggest(field, chosen) => {
                if let Some(c) = self.compose.as_mut() {
                    c.complete(field, &chosen);
                }
                return field.focus();
            }
            Msg::TabFrom { from, back } => {
                let next = match from {
                    Some(field) => field.step(back),
                    None if back => Field::Subject,
                    None => Field::To,
                };
                if let Some(c) = self.compose.as_mut() {
                    c.active = None;
                }
                return next.focus();
            }
            Msg::Noop => {}
            Msg::DismissToast => self.clear_toast(),
            Msg::ToastExpired { generation } => {
                if self.toast_gen == generation {
                    self.clear_toast();
                }
            }
        }
        Task::none()
    }

    // ── Bus ───────────────────────────────────────────────────────────

    fn on_bus(&mut self, message: &Message) -> Task<Msg> {
        self.float.update(message);
        apply_theme_update(message, &mut self.theme);
        if is_self_quit(message, APP_ID) {
            return self.quit();
        }
        match Topic::parse(message) {
            Some(Topic::MenuAction(p)) if p.app_id == APP_ID => self.on_menu_action(&p.action_id),
            Some(Topic::MailConfig(cfg)) => {
                self.apply_config(cfg);
                Task::none()
            }
            _ => Task::none(),
        }
    }

    fn apply_config(&mut self, cfg: MailConfig) {
        let accounts = Account::imap_accounts(&cfg);
        if accounts.is_empty() {
            self.setup = Setup::Missing;
            self.links.clear();
        } else {
            self.setup = Setup::Ready;
            self.links = accounts
                .iter()
                .map(|a| {
                    let id = a.id();
                    let state = self
                        .links
                        .iter()
                        .find(|l| l.id == id)
                        .map(|l| l.state.clone())
                        .unwrap_or(LinkState::Connecting);
                    AccountLink {
                        id,
                        email: a.email.clone(),
                        state,
                    }
                })
                .collect();
            // Rows of accounts that are gone (or from a snapshot of another
            // account set) must not linger.
            let ids: Vec<String> = accounts.iter().map(Account::id).collect();
            self.list.rows.retain(|m| ids.contains(&m.id.account));
        }
        self.config = cfg.clone();
        mail_send(MailCmd::Reconfigure(cfg));
    }

    fn on_menu_action(&mut self, action: &str) -> Task<Msg> {
        let msg = match action {
            "undo" => return self.menu_edit(MenuEdit::Undo),
            "redo" => return self.menu_edit(MenuEdit::Redo),
            "cut" => return self.menu_edit(MenuEdit::Cut),
            "copy" => return self.menu_edit(MenuEdit::Copy),
            "paste" => return self.edit_paste(),
            "select_all" => return self.menu_edit(MenuEdit::SelectAll),
            "quit" => return self.quit(),
            "refresh" => Msg::Refresh,
            "compose" => Msg::Compose,
            "save_draft" => Msg::SaveDraft,
            "attach" => Msg::Attach,
            "reply" => Msg::Reply { all: false },
            "reply_all" => Msg::Reply { all: true },
            "forward" => Msg::Forward,
            "toggle_seen" => Msg::ToggleSeen,
            "toggle_flag" => Msg::ToggleFlag,
            "archive" => Msg::MoveSelected("Archive".into()),
            "trash" => Msg::MoveSelected("Trash".into()),
            "junk" => Msg::MoveSelected("Junk".into()),
            "inbox" => Msg::MoveSelected("INBOX".into()),
            "undo_move" => Msg::Undo,
            "copy_message" => Msg::CopyBody,
            "copy_raw" => Msg::CopyRaw,
            "empty_junk" => Msg::AskErase("Junk".into()),
            "empty_trash" => Msg::AskErase("Trash".into()),
            other if other.starts_with("box:") => {
                Msg::SelectFolder(FolderRef::Mailbox(other["box:".len()..].to_string()))
            }
            "find" => Msg::SearchFocus,
            "next" => return self.select_next(true),
            "prev" => return self.select_prev(true),
            _ => return Task::none(),
        };
        self.update(msg)
    }

    fn quit(&mut self) -> Task<Msg> {
        self.retract_mail_status();
        mail_send(MailCmd::Shutdown);
        iced::exit()
    }

    // ── Worker events ─────────────────────────────────────────────────

    fn on_worker(&mut self, ev: MailEvent) -> Task<Msg> {
        match ev {
            MailEvent::AccountLink {
                account,
                email,
                state,
            } => match self.links.iter_mut().find(|l| l.id == account) {
                Some(link) => link.state = state,
                None => self.links.push(AccountLink {
                    id: account,
                    email,
                    state,
                }),
            },
            MailEvent::Changed => self.refresh(true),
            MailEvent::NewMail => self.refresh(true),
            MailEvent::MarkedRead(id) => self.mark_seen_locally(&id),
            MailEvent::NotConfigured => {
                self.setup = Setup::Missing;
                self.links.clear();
                self.folders = empty_mailboxes();
                self.smart.clear();
                self.list.rows.clear();
                self.list.total = 0;
                self.selected = None;
                self.reader = Reader::Empty;
                self.publish_inbox_unread();
            }
            MailEvent::Folders { folders, smart } => {
                self.folders = folders;
                self.smart = smart;
                if let FolderRef::Smart(name) = &self.list.folder
                    && !self.smart.iter().any(|f| f.name == *name)
                {
                    self.open_folder(FolderRef::inbox());
                }
                self.publish_inbox_unread();
            }
            MailEvent::Messages {
                epoch,
                folder,
                page,
                rows,
                total,
                failed,
            } => {
                for m in &rows {
                    learn(&mut self.contacts, m);
                }
                self.on_messages(epoch, folder, page, rows, total, failed);
            }
            MailEvent::SearchResults {
                epoch,
                rows,
                capped,
            } => {
                if epoch != self.list.epoch {
                    return Task::none();
                }
                for m in &rows {
                    learn(&mut self.contacts, m);
                }
                if let Some(search) = self.list.search.as_mut() {
                    search.capped = capped;
                    let mut rows = rows;
                    self.flags.settle(&mut rows);
                    let gone = self.moves.gone();
                    self.list.rows = rows.into_iter().filter(|m| !gone.contains(&m.id)).collect();
                    self.list.load = Load::Idle;
                }
            }
            MailEvent::Body(body) => {
                for addr in std::iter::once(&body.from)
                    .chain(&body.reply_to)
                    .chain(&body.to)
                    .chain(&body.cc)
                {
                    self.contacts.add(addr);
                }
                if self.selected.as_ref() == Some(&body.id) {
                    tracing::debug!(
                        uid = body.id.uid,
                        blocks = body.blocks.len(),
                        attachments = body.attachments.len(),
                        "opened message body"
                    );
                    self.reader = Reader::Open(Box::new(Letter::new(*body)));
                }
            }
            MailEvent::Image { id, image } => {
                if let Some(letter) = self.reader.letter_mut()
                    && letter.body.id == id
                {
                    letter.add_image(*image);
                }
            }
            MailEvent::ImagesDone(id) => {
                if let Some(letter) = self.reader.letter_mut()
                    && letter.body.id == id
                {
                    letter.web = reader::Web::None;
                }
            }
            MailEvent::Moved { id, dest, dest_uid } => {
                match self.moves.confirmed(&id, &dest, dest_uid) {
                    Confirmed::Nothing => {}
                    Confirmed::Reverse(id, dest) => mail_send(MailCmd::Move { id, dest }),
                    Confirmed::Restored { old, new } => self.rewrite_id(&old, new),
                    Confirmed::UndoImpossible => {
                        return self
                            .show_toast("Couldn’t undo: the moved copy wasn’t found", false);
                    }
                }
            }
            MailEvent::MoveFailed { id, message } => {
                if let Some((summary, dest)) = self.moves.failed(&id) {
                    self.restore_row(summary, &dest);
                }
                return self.show_toast(format!("Couldn’t move the message: {message}"), false);
            }
            MailEvent::Emptied { folder, failed } => {
                mail_send(MailCmd::ListFolders);
                if self.list.folder.is(&folder) {
                    self.open_folder(self.list.folder.clone());
                }
                let label = folder_label(&folder);
                let text = if failed.is_empty() {
                    format!("{label} erased")
                } else {
                    format!("{label} erased, except {}", failed.join("; "))
                };
                return self.show_toast(text, false);
            }
            MailEvent::Sent => {
                self.compose = None;
                self.picker = None;
                // A reopened draft was just deleted; Sent has a new row.
                if self.list.folder.is("Drafts") || self.list.folder.is("Sent") {
                    self.refresh(true);
                } else {
                    mail_send(MailCmd::ListFolders);
                }
                return self.show_toast("Message sent", false);
            }
            MailEvent::DraftSaved => {
                let then = self.compose.take().and_then(|c| c.then_open);
                self.picker = None;
                if self.list.folder.is("Drafts") {
                    self.refresh(true);
                }
                if let Some(id) = then {
                    self.open_message(id);
                }
                return self.show_toast("Draft saved", false);
            }
            MailEvent::Failed { op, message } => return self.on_failed(op, message),
        }
        Task::none()
    }

    fn on_messages(
        &mut self,
        epoch: u64,
        folder: FolderRef,
        page: Page,
        mut rows: Vec<MessageSummary>,
        total: u32,
        failed: Vec<String>,
    ) {
        if epoch != self.list.epoch || folder != self.list.folder || self.list.search.is_some() {
            return;
        }
        self.flags.settle(&mut rows);
        self.list.load = Load::Idle;
        let mailbox = folder.mailbox().to_string();
        match page {
            Page::Replace | Page::Refresh => {
                self.moves.prune(&mailbox, &rows, &failed);
                let gone = self.moves.gone();
                self.list.rows = if page == Page::Replace {
                    rows.into_iter().filter(|m| !gone.contains(&m.id)).collect()
                } else {
                    list_sync::merge_refresh(&self.list.rows, rows, total, gone, &failed)
                };
            }
            Page::More => {
                self.list.exhausted = rows.is_empty();
                list_sync::append_more(&mut self.list.rows, rows, self.moves.gone());
            }
        }
        // The server still counts our not-yet-confirmed moves.
        let pending = self
            .moves
            .gone()
            .iter()
            .filter(|id| id.folder.eq_ignore_ascii_case(&mailbox))
            .count() as u32;
        self.list.total = total.saturating_sub(pending);
        if self
            .selected
            .as_ref()
            .is_some_and(|id| self.list.index_of(id).is_none())
            && self.compose.is_none()
            && page != Page::More
        {
            // Moved / expunged elsewhere.
            self.selected = None;
            self.reader = Reader::Empty;
        }
        self.persist_snapshot();
    }

    fn on_failed(&mut self, op: Op, message: String) -> Task<Msg> {
        match op {
            Op::List => {
                tracing::debug!("list: {message}");
                self.list.load = Load::Idle;
                Task::none()
            }
            Op::Search => {
                self.list.load = Load::Idle;
                self.show_toast(format!("Search failed: {message}"), false)
            }
            Op::Open(id) => {
                if self.selected.as_ref() == Some(&id) {
                    self.reader = Reader::Failed(message);
                }
                Task::none()
            }
            Op::Flag(id) => {
                self.flags.failed(&id);
                self.refresh(true);
                self.show_toast(format!("Couldn’t update the message: {message}"), false)
            }
            Op::Erase => {
                if self.list.erasable().is_some() {
                    self.open_folder(self.list.folder.clone());
                }
                self.show_toast(format!("Couldn’t erase: {message}"), false)
            }
            Op::Send => {
                if let Some(c) = self.compose.as_mut() {
                    c.busy = None;
                }
                self.show_toast(format!("Couldn’t send: {message}"), false)
            }
            Op::SaveDraft => {
                if let Some(c) = self.compose.as_mut() {
                    c.busy = None;
                }
                self.show_toast(format!("Couldn’t save the draft: {message}"), false)
            }
        }
    }

    // ── List ──────────────────────────────────────────────────────────

    fn open_folder(&mut self, folder: FolderRef) {
        self.list.folder = folder;
        self.list.search = None;
        self.search_input.clear();
        self.list.rows.clear();
        self.list.scroll_y = 0.0;
        if self.compose.is_none() {
            self.selected = None;
            self.reader = Reader::Empty;
        }
        self.select_gen += 1;
        self.request(Page::Replace);
    }

    /// Ask for a page of the current list.
    fn request(&mut self, page: Page) {
        let (limit, cursors) = match page {
            Page::Replace => {
                self.list.epoch += 1;
                self.list.load = Load::Replacing;
                self.list.exhausted = false;
                (PAGE, Vec::new())
            }
            Page::Refresh => {
                self.list.load = Load::Refreshing;
                let loaded = self.list.rows.len() as u32;
                (loaded.clamp(PAGE, REFRESH_MAX), Vec::new())
            }
            Page::More => {
                self.list.load = Load::More;
                (PAGE, list_sync::cursors(&self.list.rows))
            }
        };
        mail_send(MailCmd::List {
            epoch: self.list.epoch,
            folder: self.list.folder.clone(),
            page,
            cursors,
            limit,
        });
    }

    /// Folder counts + the newest rows. `force` supersedes a page in
    /// flight (new mail, accounts changed); the poll waits its turn.
    fn refresh(&mut self, force: bool) {
        if self.setup != Setup::Ready || !self.any_ready() {
            return;
        }
        mail_send(MailCmd::ListFolders);
        if self.list.search.is_some() {
            return;
        }
        if self.list.load != Load::Idle {
            if !force {
                return;
            }
            self.list.epoch += 1;
        }
        self.request(if self.list.rows.is_empty() {
            Page::Replace
        } else {
            Page::Refresh
        });
    }

    fn on_scroll(&mut self, vp: Viewport) {
        let y = vp.absolute_offset().y;
        let scrolled_down = y > self.list.scroll_y + 1.0;
        self.list.scroll_y = y;
        let remain = vp.content_bounds().height - vp.bounds().height - y;
        let list = &self.list;
        if scrolled_down
            && remain < 280.0
            && list.load == Load::Idle
            && list.search.is_none()
            && !list.exhausted
            && (list.rows.len() as u32) < list.total
        {
            self.request(Page::More);
        }
    }

    fn submit_search(&mut self) {
        let query = self.search_input.trim().to_string();
        if query.is_empty() {
            return;
        }
        self.list.search = Some(SearchState {
            query: query.clone(),
            capped: false,
        });
        self.list.epoch += 1;
        self.list.load = Load::Replacing;
        self.list.rows.clear();
        self.list.scroll_y = 0.0;
        let also = match &self.list.folder {
            FolderRef::Mailbox(name) if matches!(name.as_str(), "Junk" | "Trash") => {
                Some(name.clone())
            }
            _ => None,
        };
        mail_send(MailCmd::Search {
            epoch: self.list.epoch,
            query,
            also,
        });
    }

    fn clear_search(&mut self) {
        self.search_input.clear();
        if self.list.search.is_some() {
            self.open_folder(self.list.folder.clone());
        }
    }

    // ── Selection ─────────────────────────────────────────────────────

    /// A click on a row. A draft with edits asks first.
    fn request_select(&mut self, id: MailId) {
        if let Some(c) = self.compose.as_mut() {
            if c.dirty() {
                c.confirm_discard = true;
                c.then_open = Some(id);
                return;
            }
            self.close_compose();
        }
        self.open_message(id);
    }

    fn open_message(&mut self, id: MailId) {
        self.select_gen += 1;
        self.selected = Some(id.clone());
        if self.reader.body().is_none_or(|b| b.id != id) {
            self.reader = Reader::Loading;
        }
        mail_send(MailCmd::FetchBody(id.clone()));
        let unread = self
            .list
            .row_mut(&id)
            .filter(|m| !m.seen)
            .map(|m| m.seen = true);
        if unread.is_some() {
            self.flags.set(&id, Flag::Seen, true);
            mail_send(MailCmd::SetFlag {
                id: id.clone(),
                flag: Flag::Seen,
                on: true,
            });
            self.bump_unread(&id, -1);
        }
    }

    fn select_prev(&mut self, from_end: bool) -> Task<Msg> {
        let target = match self.selected.as_ref().map(|id| self.list.index_of(id)) {
            Some(Some(i)) if i > 0 => Some(self.list.rows[i - 1].id.clone()),
            None if from_end => self.list.rows.last().map(|m| m.id.clone()),
            _ => None,
        };
        if let Some(id) = target {
            self.open_message(id);
        }
        Task::none()
    }

    fn select_next(&mut self, from_start: bool) -> Task<Msg> {
        let target = match self.selected.as_ref().map(|id| self.list.index_of(id)) {
            Some(Some(i)) => self.list.rows.get(i + 1).map(|m| m.id.clone()),
            None if from_start => self.list.rows.first().map(|m| m.id.clone()),
            _ => None,
        };
        if let Some(id) = target {
            self.open_message(id);
        }
        Task::none()
    }

    fn toggle_flag(&mut self, flag: Flag) {
        let Some(id) = self.selected.clone() else {
            return;
        };
        let Some(m) = self.list.row_mut(&id) else {
            return;
        };
        let on = match flag {
            Flag::Seen => {
                m.seen = !m.seen;
                m.seen
            }
            Flag::Flagged => {
                m.flagged = !m.flagged;
                m.flagged
            }
        };
        self.flags.set(&id, flag, on);
        mail_send(MailCmd::SetFlag {
            id: id.clone(),
            flag,
            on,
        });
        if flag == Flag::Seen {
            self.bump_unread(&id, if on { -1 } else { 1 });
        }
    }

    // ── Moves ─────────────────────────────────────────────────────────

    fn move_and_advance(&mut self, id: MailId, dest: String) -> Task<Msg> {
        if id.folder.eq_ignore_ascii_case(&dest) {
            return Task::none();
        }
        let idx = self.list.index_of(&id);
        let summary = idx.map(|i| self.list.rows[i].clone());
        self.moves.begin(id.clone(), dest.clone(), summary.clone());
        if let Some(s) = &summary {
            self.adjust_counts(s, &id.folder, &dest, true);
            self.list.total = self.list.total.saturating_sub(1);
            self.list.rows.retain(|m| m.id != id);
        }
        mail_send(MailCmd::Move {
            id,
            dest: dest.clone(),
        });
        let toast = self.show_toast(format!("Moved to {}", folder_label(&dest)), true);
        self.select_gen += 1;
        let Some(i) = idx.filter(|_| !self.list.rows.is_empty()) else {
            self.selected = None;
            self.reader = Reader::Empty;
            return toast;
        };
        let next = self.list.rows[i.saturating_sub(1).min(self.list.rows.len() - 1)]
            .id
            .clone();
        self.selected = Some(next.clone());
        self.reader = Reader::Loading;
        let generation = self.select_gen;
        Task::batch([
            toast,
            Task::perform(tokio::time::sleep(SETTLE_SELECT), move |_| {
                Msg::SettleSelect {
                    id: next,
                    generation,
                }
            }),
        ])
    }

    fn undo(&mut self) -> Task<Msg> {
        let Some(undo) = self.moves.undo() else {
            return Task::none();
        };
        if let Some(summary) = undo.summary {
            self.restore_row(summary, &undo.to);
        }
        if let Some((id, dest)) = undo.reverse {
            mail_send(MailCmd::Move { id, dest });
        }
        self.show_toast("Move undone", false)
    }

    /// Put a row back after a failed move / undo (counts too).
    fn restore_row(&mut self, summary: MessageSummary, moved_to: &str) {
        let from = summary.id.folder.clone();
        self.adjust_counts(&summary, &from, moved_to, false);
        let shown =
            self.list.search.is_some() || self.list.folder.mailbox().eq_ignore_ascii_case(&from);
        if shown {
            self.list.total = self.list.total.saturating_add(1);
            list_sync::insert(&mut self.list.rows, summary);
        }
    }

    /// The undone message now lives under a new UID.
    fn rewrite_id(&mut self, old: &MailId, new: MailId) {
        if let Some(m) = self.list.row_mut(old) {
            m.id = new.clone();
        }
        if self.selected.as_ref() == Some(old) {
            self.selected = Some(new.clone());
        }
        if let Some(l) = self.reader.letter_mut()
            && l.body.id == *old
        {
            l.body.id = new;
        }
        self.list.rows.sort_by(MessageSummary::cmp_recency);
    }

    fn adjust_counts(&mut self, m: &MessageSummary, from: &str, dest: &str, leaving: bool) {
        let unread = i32::from(!m.seen);
        let sign = if leaving { -1 } else { 1 };
        if let FolderRef::Smart(name) = &self.list.folder {
            bump(&mut self.smart, name, sign, sign * unread);
        } else {
            bump(&mut self.folders, from, sign, sign * unread);
        }
        bump(&mut self.folders, dest, -sign, -sign * unread);
        self.publish_inbox_unread();
    }

    fn bump_unread(&mut self, id: &MailId, delta: i32) {
        match &self.list.folder {
            FolderRef::Smart(name) => bump(&mut self.smart, name, 0, delta),
            FolderRef::Mailbox(_) => bump(&mut self.folders, &id.folder, 0, delta),
        }
        self.publish_inbox_unread();
    }

    fn erase(&mut self, folder: String) -> Task<Msg> {
        if self.list.folder.is(&folder) {
            self.list.rows.clear();
            self.list.load = Load::Replacing;
            self.moves.clear();
            self.selected = None;
            self.reader = Reader::Empty;
        }
        let toast = self.show_toast(format!("Erasing {}…", folder_label(&folder)), false);
        mail_send(MailCmd::Empty { folder });
        toast
    }

    // ── Compose ───────────────────────────────────────────────────────

    /// Open the compose pane with `make(self)`. Reply / forward / edit
    /// need an open letter; an edited draft is never replaced silently.
    /// `open` from Sola's opener: a `mailto:` link becomes a new letter, in
    /// front.
    fn on_call(&mut self, inc: sola_kit::sola_call::Incoming) -> Task<Msg> {
        match inc.method.as_str() {
            crate::calls::MAILBOXES => {
                self.mailboxes_for_call(inc);
                return Task::none();
            }
            crate::calls::LIST => {
                self.list_for_call(inc);
                return Task::none();
            }
            crate::calls::SEARCH => {
                self.search_for_call(inc);
                return Task::none();
            }
            crate::calls::READ => {
                self.read_for_call(inc);
                return Task::none();
            }
            crate::calls::DOWNLOAD => {
                self.download_for_call(inc);
                return Task::none();
            }
            crate::calls::SEND => {
                self.send_for_call(inc);
                return Task::none();
            }
            _ => {}
        }
        let Some(target) = sola_kit::opener::open_target(&inc) else {
            inc.reply.err(format!("unknown method {}", inc.method));
            return Task::none();
        };
        let Some(link) = crate::mailto::parse(&target) else {
            inc.reply.err(format!("not a mailto: link: {target}"));
            return Task::none();
        };
        if !link.bcc.is_empty() {
            tracing::info!(bcc = link.bcc.len(), "mailto: Bcc left out (Mail has no Bcc)");
        }
        tracing::info!(to = ?link.to, "open: a mailto: link from Sola's opener");
        inc.reply.ok(serde_json::json!({ "opened": true }));
        if let Some(window_id) = self.float.any_window_id() {
            sola_kit::show_window(window_id);
        }
        self.start_compose(|app| compose::from_mailto(&link, app.default_from()))
    }

    /// `solactl mail send`: straight to the worker; the window and any
    /// draft in it are left alone.
    fn send_for_call(&self, inc: sola_kit::sola_call::Incoming) {
        let mut identities = self.identities();
        if identities.is_empty() {
            identities.push(self.config.primary_from_address());
            identities.retain(|s| !s.is_empty());
        }
        match crate::calls::outgoing(&inc.params, &identities) {
            Ok(msg) => {
                tracing::info!(
                    from = msg.from.as_str(),
                    to = msg.to.as_str(),
                    attachments = msg.attachments.len(),
                    "send: a message from a call"
                );
                mail_send(MailCmd::Send(msg, SendBy::Call(inc.reply)));
            }
            Err(e) => inc.reply.err(e),
        }
    }

    fn ready_account_ids(&self) -> Vec<String> {
        self.links
            .iter()
            .filter(|l| l.state == LinkState::Ready)
            .map(|l| l.id.clone())
            .collect()
    }

    fn accounts_json(&self) -> serde_json::Value {
        let items: Vec<serde_json::Value> = self
            .links
            .iter()
            .map(|l| match &l.state {
                LinkState::Ready => serde_json::json!({
                    "id": l.id,
                    "email": l.email,
                    "state": "ready",
                }),
                LinkState::Connecting => serde_json::json!({
                    "id": l.id,
                    "email": l.email,
                    "state": "connecting",
                }),
                LinkState::Failed(err) => serde_json::json!({
                    "id": l.id,
                    "email": l.email,
                    "state": "failed",
                    "error": err,
                }),
            })
            .collect();
        serde_json::Value::Array(items)
    }

    fn account_unavailable_reason(&self, account: &str) -> String {
        if self.setup == Setup::Missing {
            return "mail is not set up".into();
        }
        let key = mail_addr_key(account);
        if let Some(link) = self.links.iter().find(|l| l.id == key || l.id == account) {
            return match &link.state {
                LinkState::Ready => format!("account {} is not connected", link.id),
                LinkState::Connecting => format!("account {} is still connecting", link.id),
                LinkState::Failed(err) => {
                    format!("account {} is not connected: {err}", link.id)
                }
            };
        }
        let ready = self.ready_account_ids();
        if ready.is_empty() {
            "no account is connected yet".into()
        } else {
            format!(
                "unknown account {account:?} (connected: {})",
                ready.join(", ")
            )
        }
    }

    fn mark_seen_locally(&mut self, id: &MailId) {
        if let Some(m) = self.list.row_mut(id)
            && !m.seen
        {
            m.seen = true;
            self.flags.set(id, Flag::Seen, true);
            self.bump_unread(id, -1);
        }
    }

    /// `solactl mail mailboxes`: accounts, mailbox counts, and selected message.
    fn mailboxes_for_call(&self, inc: sola_kit::sola_call::Incoming) {
        let refresh = match crate::calls::mailboxes_refresh(&inc.params) {
            Ok(r) => r,
            Err(e) => return inc.reply.err(e),
        };
        let accounts = self.accounts_json();
        if refresh && self.any_ready() {
            mail_send(MailCmd::CallCounts {
                accounts,
                selected: self.selected.clone(),
                reply: inc.reply,
            });
            return;
        }
        inc.reply.ok(crate::calls::format_mailboxes(
            accounts,
            &self.folders,
            &self.smart,
            self.selected.as_ref(),
        ));
    }

    /// `solactl mail list`: fetch mailbox rows straight to the caller.
    fn list_for_call(&self, inc: sola_kit::sola_call::Incoming) {
        if self.setup == Setup::Missing {
            return inc.reply.err("mail is not set up");
        }
        let ready = self.ready_account_ids();
        if ready.is_empty() {
            return inc.reply.err("no account is connected yet");
        }
        let req = match crate::calls::list_request(&inc.params, &self.config.rules, &ready) {
            Ok(r) => r,
            Err(e) => return inc.reply.err(e),
        };
        mail_send(MailCmd::CallList {
            folder: req.folder,
            account: req.account,
            limit: req.limit,
            unread: req.unread,
            before: req.before,
            reply: inc.reply,
        });
    }

    /// `solactl mail search`: search mailboxes straight to the caller.
    fn search_for_call(&self, inc: sola_kit::sola_call::Incoming) {
        if self.setup == Setup::Missing {
            return inc.reply.err("mail is not set up");
        }
        let ready = self.ready_account_ids();
        if ready.is_empty() {
            return inc.reply.err("no account is connected yet");
        }
        let req = match crate::calls::search_request(&inc.params, &ready) {
            Ok(r) => r,
            Err(e) => return inc.reply.err(e),
        };
        mail_send(MailCmd::CallSearch {
            query: req.query,
            folders: req.folders,
            account: req.account,
            limit: req.limit,
            reply: inc.reply,
        });
    }

    /// `solactl mail read`: return headers, body text, and attachment metadata.
    fn read_for_call(&mut self, inc: sola_kit::sola_call::Incoming) {
        if self.setup == Setup::Missing {
            return inc.reply.err("mail is not set up");
        }
        let ready = self.ready_account_ids();
        let req = match crate::calls::read_request(&inc.params, self.selected.as_ref(), &ready) {
            Ok(r) => r,
            Err(e) => return inc.reply.err(e),
        };
        // Fast path when the open letter already holds this message.
        if let Some(body) = self.reader.body().filter(|b| b.id == req.id) {
            if req.mark_read && !ready.iter().any(|a| a == &req.id.account) {
                return inc.reply.err(self.account_unavailable_reason(&req.id.account));
            }
            let data = crate::calls::format_body(body, req.include_raw, req.include_html);
            if req.mark_read {
                self.mark_seen_locally(&req.id);
                mail_send(MailCmd::SetFlag {
                    id: req.id,
                    flag: Flag::Seen,
                    on: true,
                });
            }
            inc.reply.ok(data);
            return;
        }
        if !ready.iter().any(|a| a == &req.id.account) {
            return inc.reply.err(self.account_unavailable_reason(&req.id.account));
        }
        mail_send(MailCmd::CallFetchBody {
            id: req.id,
            mark_read: req.mark_read,
            action: CallBodyAction::Read {
                include_raw: req.include_raw,
                include_html: req.include_html,
            },
            reply: inc.reply,
        });
    }

    /// `solactl mail download`: save one or all attachments of a message to disk.
    fn download_for_call(&self, inc: sola_kit::sola_call::Incoming) {
        if self.setup == Setup::Missing {
            return inc.reply.err("mail is not set up");
        }
        let ready = self.ready_account_ids();
        let req = match crate::calls::download_request(&inc.params, self.selected.as_ref(), &ready)
        {
            Ok(r) => r,
            Err(e) => return inc.reply.err(e),
        };
        // Fast path when the open letter already holds this message (write off UI thread).
        if let Some(body) = self.reader.body().filter(|b| b.id == req.id) {
            let id = body.id.clone();
            let atts = body.attachments.clone();
            let plan = req.plan;
            let reply_err = inc.reply.clone();
            let reply = inc.reply;
            if let Err(e) = std::thread::Builder::new()
                .name("sola-mail-dl".into())
                .spawn(move || match crate::calls::download::save_attachments(&id, &atts, &plan) {
                    Ok(data) => reply.ok(data),
                    Err(e) => reply.err(e),
                })
            {
                reply_err.err(format!("couldn't start download: {e}"));
            }
            return;
        }
        if !ready.iter().any(|a| a == &req.id.account) {
            return inc.reply.err(self.account_unavailable_reason(&req.id.account));
        }
        mail_send(MailCmd::CallFetchBody {
            id: req.id,
            mark_read: false,
            action: CallBodyAction::Download(req.plan),
            reply: inc.reply,
        });
    }

    fn start_compose(&mut self, make: impl FnOnce(&Self) -> compose::Draft) -> Task<Msg> {
        if let Some(c) = self.compose.as_mut() {
            // Never swap out a draft that is mid-send or has edits.
            if c.busy.is_some() {
                return Task::none();
            }
            if c.dirty() {
                c.confirm_discard = true;
                return Task::none();
            }
        }
        let compose = Compose::new(make(self));
        // New / forward: To. Reply / reopened draft: the body.
        let first = compose.first_field();
        self.compose = Some(Box::new(compose));
        first.focus()
    }

    /// Enter in To / Cc takes the top suggestion; otherwise (and in
    /// Subject) the cursor moves to the next field.
    fn compose_submit(&mut self, field: Field) -> Task<Msg> {
        let Some(c) = self.compose.as_mut() else {
            return Task::none();
        };
        if c.active == Some(field)
            && let Some(top) = self.contacts.suggest(c.field_text(field), 1).pop()
        {
            c.complete(field, &top);
            return Task::none();
        }
        c.active = None;
        field.step(false).focus()
    }

    fn close_compose(&mut self) {
        let then = self.compose.take().and_then(|c| c.then_open);
        self.picker = None;
        if let Some(id) = then {
            self.open_message(id);
        }
    }

    fn send(&mut self) -> Task<Msg> {
        let Some(c) = self.compose.as_mut() else {
            return Task::none();
        };
        if c.busy.is_some() {
            return Task::none();
        }
        if let Some(problem) = c.send_problem() {
            return self.show_toast(problem, false);
        }
        c.busy = Some(compose::Busy::Sending);
        c.confirm_discard = false;
        mail_send(MailCmd::Send(c.outgoing(), SendBy::Compose));
        Task::none()
    }

    fn save_draft(&mut self) {
        let Some(c) = self.compose.as_mut() else {
            return;
        };
        if c.busy.is_some() {
            return;
        }
        c.busy = Some(compose::Busy::Saving);
        c.confirm_discard = false;
        mail_send(MailCmd::SaveDraft(c.outgoing()));
    }

    fn begin_attach(&mut self) {
        if self.compose.is_none() {
            self.compose = Some(Box::new(Compose::new(compose::blank(self.default_from()))));
        }
        let picker = FilePicker::open()
            .multiple()
            .title("Attach files")
            .action("Attach")
            .start_dir(self.picker_start_dir());
        self.picker = Some((PickerKind::Attach, picker));
    }

    fn attach_path(&mut self, path: PathBuf) -> Task<Msg> {
        let bytes = match std::fs::read(&path) {
            Ok(b) => b,
            Err(e) => return self.show_toast(format!("Can’t attach: {e}"), false),
        };
        let Some(c) = self.compose.as_mut() else {
            return Task::none();
        };
        let filename = attachments::sanitize_filename(
            &path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "attachment".into()),
        );
        c.draft.attachments.push(MailAttachment {
            mime: attachments::mime_from_filename(&filename),
            filename,
            size: bytes.len() as u64,
            bytes: Arc::from(bytes),
        });
        c.touch();
        Task::none()
    }

    fn identities(&self) -> Vec<String> {
        self.config.from_addresses()
    }

    fn default_from(&self) -> String {
        self.identities()
            .into_iter()
            .find(|s| !s.is_empty())
            .unwrap_or_else(|| self.config.primary_from_address())
    }

    fn reply_from(&self, body: &crate::protocol::MessageBody) -> String {
        pick_from_for_reply(&self.identities(), &body.to, &body.cc)
            .unwrap_or_else(|| self.default_from())
    }

    /// One of our own addresses (identities or IMAP accounts).
    fn is_self(&self, addr: &str) -> bool {
        let key = mail_addr_key(addr);
        !key.is_empty()
            && (self.identities().iter().any(|i| mail_addr_key(i) == key)
                || self.links.iter().any(|l| mail_addr_key(&l.email) == key))
    }

    // ── Attachments ───────────────────────────────────────────────────

    fn picker_start_dir(&self) -> PathBuf {
        self.last_picker_dir
            .clone()
            .unwrap_or_else(attachments::downloads_dir)
    }

    fn attachment(&self, index: usize) -> Option<&MailAttachment> {
        self.reader.body().and_then(|b| b.attachments.get(index))
    }

    fn open_attachment(&mut self, index: usize) -> Task<Msg> {
        let Some(att) = self.attachment(index) else {
            return Task::none();
        };
        match attachments::write_open_temp(&att.filename, &att.bytes) {
            Ok(path) => {
                attachments::open_path(&path);
                Task::none()
            }
            Err(e) => self.show_toast(e, false),
        }
    }

    fn begin_save_attachment(&mut self, index: usize) {
        let Some(att) = self.attachment(index) else {
            return;
        };
        let picker = FilePicker::save()
            .title("Save attachment")
            .start_dir(self.picker_start_dir())
            .suggested_name(att.filename.clone());
        self.picker = Some((PickerKind::Save { index }, picker));
    }

    fn on_picker(&mut self, msg: PickerMsg) -> Task<Msg> {
        let Some((kind, picker)) = self.picker.as_mut() else {
            return Task::none();
        };
        let kind = *kind;
        let outcome = picker.update(msg);
        let follow = picker.scroll_task().map(Msg::Picker);
        match outcome {
            Some(Outcome::Cancelled) => {
                self.picker = None;
                Task::none()
            }
            Some(Outcome::PickedMany(paths)) => {
                if let Some(parent) = paths.first().and_then(|p| p.parent()) {
                    self.last_picker_dir = Some(parent.to_path_buf());
                }
                self.picker = None;
                Task::batch(paths.into_iter().map(|path| self.attach_path(path)).collect::<Vec<_>>())
            }
            Some(Outcome::Picked(path)) => {
                if let Some(parent) = path.parent() {
                    self.last_picker_dir = Some(parent.to_path_buf());
                }
                self.picker = None;
                match kind {
                    PickerKind::Attach => self.attach_path(path),
                    PickerKind::Save { index } => {
                        let result = self.attachment(index).map(|att| {
                            (
                                att.filename.clone(),
                                std::fs::write(&path, att.bytes.as_ref()),
                            )
                        });
                        match result {
                            Some((name, Ok(()))) => self.show_toast(format!("Saved {name}"), false),
                            Some((_, Err(e))) => self.show_toast(format!("Can’t save: {e}"), false),
                            None => self.show_toast("That letter is no longer open", false),
                        }
                    }
                }
            }
            None => follow,
        }
    }

    // ── Toast ─────────────────────────────────────────────────────────

    fn show_toast(&mut self, text: impl Into<String>, undo: bool) -> Task<Msg> {
        self.toast = Some(Toast {
            text: text.into(),
            undo,
        });
        self.toast_gen += 1;
        let generation = self.toast_gen;
        Task::perform(tokio::time::sleep(TOAST_TTL), move |_| Msg::ToastExpired {
            generation,
        })
    }

    fn clear_toast(&mut self) {
        self.toast = None;
        self.toast_gen += 1;
    }

    // ── Accounts / status ─────────────────────────────────────────────

    fn any_ready(&self) -> bool {
        self.links.iter().any(|l| l.state == LinkState::Ready)
    }

    fn connected_accounts(&self) -> usize {
        self.links
            .iter()
            .filter(|l| l.state == LinkState::Ready)
            .count()
    }

    fn account_addresses(&self) -> Vec<String> {
        self.links.iter().map(|l| l.email.clone()).collect()
    }

    fn publish_inbox_unread(&mut self) {
        let n = self
            .folders
            .iter()
            .find(|f| f.name == "INBOX")
            .map_or(0, |f| f.unread);
        if self.published_unread == Some(n) {
            return;
        }
        self.published_unread = Some(n);
        if let Some(Ok(mut bus)) = sola_kit::app::try_bus().map(|b| b.lock()) {
            let _ = bus.emit(Topic::MailStatus(sola_bus::topics::MailStatus {
                inbox_unread: n,
            }));
        }
    }

    fn retract_mail_status(&mut self) {
        self.published_unread = None;
        if let Some(Ok(mut bus)) = sola_kit::app::try_bus().map(|b| b.lock()) {
            let _ = bus.retract(Topic::MailStatus(sola_bus::topics::MailStatus {
                inbox_unread: 0,
            }));
        }
    }

    fn persist_snapshot(&self) {
        if self.list.rows.is_empty() || self.list.search.is_some() || self.setup != Setup::Ready {
            return;
        }
        snapshot::save(&Snapshot {
            version: snapshot::VERSION,
            folder: self.list.folder.clone(),
            folders: self.folders.clone(),
            rows: self.list.rows.clone(),
            total: self.list.total,
        });
    }

    // ── View ──────────────────────────────────────────────────────────

    pub fn view(&self) -> Element<'_, Msg> {
        let started = Instant::now();
        let view = self.build_view();
        let took = started.elapsed();
        if took > SLOW {
            tracing::warn!(
                took_ms = took.as_millis() as u64,
                rows = self.list.rows.len(),
                "slow view"
            );
        }
        view
    }

    fn build_view(&self) -> Element<'_, Msg> {
        let content: Element<'_, Msg> = if self.setup == Setup::Missing {
            container(
                column![
                    kit_text::heading("Mail is not set up"),
                    kit_text::caption("Add an account in Settings → Mail.").style(kit_text::muted),
                ]
                .spacing(SPACE_SM),
            )
            .width(Length::Fill)
            .height(Length::Fill)
            .center_x(Length::Fill)
            .center_y(Length::Fill)
            .style(style::canvas)
            .into()
        } else {
            let pane = match &self.compose {
                Some(c) => c.view(&self.identities(), &self.contacts),
                None => self.view_reader(),
            };
            // The bar runs over the list and the letter; the mailboxes,
            // when there is room for them, take the full height beside.
            let beside = self.mailboxes_beside();
            let main = column![
                self.view_bar(beside),
                widgets::h_hairline(),
                row![self.view_list(), widgets::v_hairline(), pane].height(Length::Fill),
            ]
            .width(Length::Fill)
            .height(Length::Fill);
            if beside {
                row![self.view_sidebar(), widgets::v_hairline(), main]
                    .height(Length::Fill)
                    .into()
            } else {
                main.into()
            }
        };

        // Accounts still connecting (or failed) float over the panes'
        // bottom-right corner rather than taking a band under them (the
        // toast floats over the foot of the list: `view_list`). Keep the
        // `Stack` unconditional so showing or hiding the card never changes
        // the widget tree shape and resets inner scroll/editor state.
        let mut layered = iced::widget::stack![content]
            .width(Length::Fill)
            .height(Length::Fill);
        if self.setup == Setup::Ready && self.show_link_card() {
            layered = layered.push(
                container(opaque(self.view_link_card()))
                    .width(Length::Fill)
                    .height(Length::Fill)
                    .align_x(iced::Alignment::End)
                    .align_y(iced::Alignment::End)
                    .padding(Padding::from([SPACE_MD, SPACE_LG])),
            );
        }
        let body: Element<'_, Msg> = container(layered)
            .width(Length::Fill)
            .height(Length::Fill)
            .style(style::canvas)
            .into();

        let framed = sola_kit::window_frame(
            self.float.chrome_any(),
            self.frame_title(),
            Msg::TitleDrag,
            Msg::TitleClose,
            Msg::TitleResize,
            body,
        );
        let mut root = iced::widget::stack![framed]
            .width(Length::Fill)
            .height(Length::Fill);
        if let Some((_, picker)) = &self.picker {
            root = root.push(picker.overlay().map(Msg::Picker));
        }
        root.into()
    }
}

impl App {
    /// The mailboxes beside the list (an unknown width counts as wide).
    fn mailboxes_beside(&self) -> bool {
        self.window_w <= 0.0 || self.window_w >= MAILBOXES_FROM
    }
}

/// `Inbox · 12 unread`, or the mailbox alone when it is read.
fn mailbox_title(mailbox: &str, unread: u32) -> String {
    if unread == 0 {
        mailbox.to_string()
    } else {
        format!("{mailbox} · {} unread", format::format_count(unread))
    }
}

fn bump(folders: &mut [Folder], name: &str, d_total: i32, d_unread: i32) {
    let Some(f) = folders
        .iter_mut()
        .find(|f| f.name.eq_ignore_ascii_case(name))
    else {
        return;
    };
    f.total = f.total.saturating_add_signed(d_total);
    f.unread = f.unread.saturating_add_signed(d_unread);
}

/// Senders and recipients of a list row, for suggestions.
fn learn(contacts: &mut Contacts, m: &MessageSummary) {
    contacts.add(&m.from);
    for addr in &m.to {
        contacts.add(addr);
    }
}

fn worker_label(ev: &MailEvent) -> &'static str {
    match ev {
        MailEvent::AccountLink { .. } => "worker:account-link",
        MailEvent::Changed => "worker:changed",
        MailEvent::NotConfigured => "worker:not-configured",
        MailEvent::Folders { .. } => "worker:folders",
        MailEvent::Messages { .. } => "worker:messages",
        MailEvent::SearchResults { .. } => "worker:search",
        MailEvent::Body(_) => "worker:body",
        MailEvent::Image { .. } => "worker:image",
        MailEvent::ImagesDone(_) => "worker:images-done",
        MailEvent::Moved { .. } => "worker:moved",
        MailEvent::MoveFailed { .. } => "worker:move-failed",
        MailEvent::Emptied { .. } => "worker:emptied",
        MailEvent::Sent => "worker:sent",
        MailEvent::DraftSaved => "worker:draft-saved",
        MailEvent::NewMail => "worker:new-mail",
        MailEvent::MarkedRead(_) => "worker:marked-read",
        MailEvent::Failed { .. } => "worker:failed",
    }
}

#[cfg(test)]
mod tests {
    use iced::advanced::widget::tree::{State, Tag, Tree};
    use iced::widget::{Space, container, stack};
    use iced::{Element, Length};

    use super::*;

    fn test_app(rows: usize) -> App {
        let rows: Vec<MessageSummary> = (1..=rows as u32)
            .rev()
            .map(|uid| MessageSummary {
                id: MailId::new("a@example.com", "INBOX", uid),
                from: format!("Sender {uid} <s{uid}@example.com>"),
                to: vec!["a@example.com".into()],
                subject: format!("Unread message {uid}"),
                date: uid as i64 * 60,
                seen: false,
                flagged: false,
                forwarded_for: None,
                has_attachment: false,
            })
            .collect();
        let total = rows.len() as u32;
        let selected = rows.last().map(|m| m.id.clone());
        App {
            theme: default_theme(),
            float: sola_kit::FloatState::new(APP_ID),
            window_id: None,
            window_w: 1200.0,
            window_focused: true,
            config: MailConfig::default(),
            setup: Setup::Ready,
            links: vec![AccountLink {
                id: "a@example.com".into(),
                email: "a@example.com".into(),
                state: LinkState::Ready,
            }],
            folders: empty_mailboxes(),
            smart: Vec::new(),
            list: ListState::new(FolderRef::inbox(), rows, total),
            search_input: String::new(),
            mailbox_menu: false,
            selected,
            reader: Reader::Empty,
            compose: None,
            moves: Moves::default(),
            flags: PendingFlags::default(),
            toast: None,
            toast_gen: 0,
            raw_copy_gen: 0,
            confirm: None,
            picker: None,
            last_picker_dir: None,
            contacts: Contacts::default(),
            published_unread: Some(0),
            select_gen: 0,
        }
    }

    fn scrollable_tag() -> Tag {
        let el: Element<'static, Msg> =
            sola_kit::components::scroll::scrollable(Space::new()).into();
        Tree::new(&el).tag
    }

    fn collect_state_ptrs(tree: &Tree, tag: Tag, out: &mut Vec<usize>) {
        if tree.tag == tag
            && let State::Some(boxed) = &tree.state
        {
            out.push(std::ptr::from_ref(boxed.as_ref()) as *const () as usize);
        }
        for child in &tree.children {
            collect_state_ptrs(child, tag, out);
        }
    }

    fn scroll_ptrs(tree: &Tree) -> Vec<usize> {
        let mut ptrs = Vec::new();
        collect_state_ptrs(tree, scrollable_tag(), &mut ptrs);
        ptrs
    }

    fn single_scroll_ptr(tree: &Tree) -> usize {
        let ptrs = scroll_ptrs(tree);
        assert_eq!(ptrs.len(), 1, "expected exactly one Scrollable");
        ptrs[0]
    }

    #[test]
    fn title_names_the_mailbox_and_its_unread() {
        assert_eq!(mailbox_title("Inbox", 12), "Inbox · 12 unread");
        assert_eq!(mailbox_title("Sent", 0), "Sent");
        assert_eq!(mailbox_title("Inbox", 1234), "Inbox · 1,234 unread");
    }

    #[test]
    fn conditional_stack_wrapper_would_recreate_scrollable_state() {
        // Sanity check that our state-pointer check catches the old bug:
        // wrapping a Scrollable in a Stack only when an overlay shows changes
        // the child tag and discards the Scrollable's internal state.
        let bare: Element<'static, Msg> = container(
            sola_kit::components::scroll::scrollable(Space::new())
                .width(Length::Fill)
                .height(Length::Fill),
        )
        .into();
        let mut tree = Tree::new(&bare);
        let before = single_scroll_ptr(&tree);

        let wrapped: Element<'static, Msg> = container(stack![
            sola_kit::components::scroll::scrollable(Space::new())
                .width(Length::Fill)
                .height(Length::Fill),
            Space::new(),
        ])
        .into();
        tree.diff(&wrapped);
        let after = single_scroll_ptr(&tree);
        assert_ne!(before, after, "conditional stack must recreate Scrollable");
    }

    #[test]
    fn delete_toast_and_overlays_preserve_list_scroll_state() {
        for window_w in [800.0, 1200.0] {
            let mut app = test_app(120);
            app.window_w = window_w;
            let mut tree = Tree::new(&app.view());
            let initial_ptrs = scroll_ptrs(&tree);
            assert!(
                !initial_ptrs.is_empty(),
                "view must contain the list Scrollable"
            );
            // In narrow mode (no sidebar, empty reader) the list Scrollable
            // is the only Scrollable in the tree.
            if window_w < MAILBOXES_FROM {
                assert_eq!(initial_ptrs.len(), 1);
            }

            let assert_kept = |tree: &Tree, step: &str| {
                let now = scroll_ptrs(tree);
                for ptr in &initial_ptrs {
                    assert!(
                        now.contains(ptr),
                        "Scrollable state lost on {step} (window_w={window_w})"
                    );
                }
            };

            // Delete a message near the bottom while a letter is open: row
            // leaves, previous row selected, reader switches to Loading, and
            // the "Moved to Trash" undo toast floats over the list's foot.
            let doomed = app.list.rows[118].id.clone();
            app.selected = Some(doomed.clone());
            app.reader = Reader::Open(Box::new(Letter::new(crate::protocol::MessageBody {
                id: doomed.clone(),
                from: "Sender <s@example.com>".into(),
                reply_to: Vec::new(),
                to: vec!["a@example.com".into()],
                cc: Vec::new(),
                subject: "Unread message".into(),
                date: 1000,
                text: "hello".into(),
                raw: Arc::from(
                    &b"From: Sender <s@example.com>\r\nSubject: Unread message\r\n\r\nhello\r\n"[..],
                ),
                message_id: None,
                in_reply_to: None,
                references: Vec::new(),
                attachments: Vec::new(),
                blocks: Vec::new(),
                images: Vec::new(),
                remote_images: Vec::new(),
            })));
            tree.diff(&app.view());
            assert_kept(&tree, "opening a letter");

            app.list.rows.retain(|m| m.id != doomed);
            let next_id = app.list.rows[117].id.clone();
            app.selected = Some(next_id.clone());
            app.reader = Reader::Loading;
            app.toast = Some(Toast {
                text: "Moved to Trash".into(),
                undo: true,
            });
            tree.diff(&app.view());
            assert_kept(&tree, "showing delete toast");

            // IDLE refresh runs and settles while the toast is up.
            app.list.load = Load::Refreshing;
            tree.diff(&app.view());
            assert_kept(&tree, "starting background refresh");
            app.list.load = Load::Idle;
            app.list.rows[117].seen = true;
            tree.diff(&app.view());
            assert_kept(&tree, "finishing background refresh");

            // Toast expires 5 s later: notice disappears, scroll must still stay.
            app.clear_toast();
            tree.diff(&app.view());
            assert_kept(&tree, "hiding delete toast");

            // Erase confirmation card appears and is cancelled.
            app.confirm = Some("Trash".into());
            tree.diff(&app.view());
            assert_kept(&tree, "showing erase confirm");
            app.confirm = None;
            tree.diff(&app.view());
            assert_kept(&tree, "hiding erase confirm");

            // Account reconnect card appears and disappears.
            app.links[0].state = LinkState::Connecting;
            tree.diff(&app.view());
            assert_kept(&tree, "showing link card");
            app.links[0].state = LinkState::Ready;
            tree.diff(&app.view());
            assert_kept(&tree, "hiding link card");

            // File picker opens and closes.
            app.picker = Some((
                PickerKind::Attach,
                FilePicker::open().start_dir(PathBuf::from("/tmp")),
            ));
            tree.diff(&app.view());
            assert_kept(&tree, "opening file picker");
            app.picker = None;
            tree.diff(&app.view());
            assert_kept(&tree, "closing file picker");
        }
    }

    #[test]
    fn copy_raw_flashes_check_and_ignores_stale_expiry() {
        let mut app = test_app(1);
        let id = app.list.rows[0].id.clone();
        app.selected = Some(id.clone());

        // No letter open: no-op.
        let _ = app.update(Msg::CopyRaw);
        assert_eq!(app.raw_copy_gen, 0);

        // Open a letter with raw RFC 5322 source.
        app.reader = Reader::Open(Box::new(Letter::new(crate::protocol::MessageBody {
            id: id.clone(),
            from: "Sender <s@example.com>".into(),
            reply_to: Vec::new(),
            to: vec!["a@example.com".into()],
            cc: Vec::new(),
            subject: "Raw test".into(),
            date: 1000,
            text: "hello".into(),
            raw: Arc::from(
                &b"Received: from mx.test\r\nFrom: Sender <s@example.com>\r\nSubject: Raw test\r\n\r\nhello\r\n"[..],
            ),
            message_id: None,
            in_reply_to: None,
            references: Vec::new(),
            attachments: Vec::new(),
            blocks: Vec::new(),
            images: Vec::new(),
            remote_images: Vec::new(),
        })));
        let mut tree = Tree::new(&app.view());
        let before_scrolls = scroll_ptrs(&tree);

        let _ = app.update(Msg::CopyRaw);
        assert_eq!(app.raw_copy_gen, 1);
        assert_eq!(app.reader.letter().unwrap().raw_copied, Some(1));
        tree.diff(&app.view());
        assert_eq!(scroll_ptrs(&tree), before_scrolls);

        // Second click supersedes generation 1; stale expiry must not clear it.
        let _ = app.update(Msg::CopyRaw);
        assert_eq!(app.raw_copy_gen, 2);
        assert_eq!(app.reader.letter().unwrap().raw_copied, Some(2));

        let _ = app.update(Msg::CopyRawFlashDone { generation: 1 });
        assert_eq!(app.reader.letter().unwrap().raw_copied, Some(2));

        let _ = app.update(Msg::CopyRawFlashDone { generation: 2 });
        assert_eq!(app.reader.letter().unwrap().raw_copied, None);
        tree.diff(&app.view());
        assert_eq!(scroll_ptrs(&tree), before_scrolls);
    }

    #[test]
    fn copy_raw_does_nothing_when_raw_is_empty() {
        let mut app = test_app(1);
        let id = app.list.rows[0].id.clone();
        app.selected = Some(id.clone());
        app.reader = Reader::Open(Box::new(Letter::new(crate::protocol::MessageBody {
            id,
            from: "Sender <s@example.com>".into(),
            reply_to: Vec::new(),
            to: vec!["a@example.com".into()],
            cc: Vec::new(),
            subject: "Empty raw".into(),
            date: 1000,
            text: "hello".into(),
            raw: Arc::from(&b""[..]),
            message_id: None,
            in_reply_to: None,
            references: Vec::new(),
            attachments: Vec::new(),
            blocks: Vec::new(),
            images: Vec::new(),
            remote_images: Vec::new(),
        })));

        let _ = app.update(Msg::CopyRaw);
        assert_eq!(app.raw_copy_gen, 0);
        assert_eq!(app.reader.letter().unwrap().raw_copied, None);
    }
}
