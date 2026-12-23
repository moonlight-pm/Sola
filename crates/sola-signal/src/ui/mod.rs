//! The window: conversations beside the open one, drawn as Mail is. It
//! reads the store itself and asks the engine for everything else.

mod audio_bar;
pub mod bridge;
mod compose;
mod lightbox;
mod list;
mod pdf_viewer;
mod style;
mod thread;
mod video_surface;
mod video_viewer;
mod when;

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use iced::widget::scrollable::Viewport;
use iced::widget::{Id as WidgetId, Space, Stack, column, container, image, row, text_editor};
use iced::{Element, Event as IcedEvent, Length, Size, Subscription, Task, Theme, event, keyboard, window};
use sola_bus::Message;
use sola_bus::topics::{AppNotification, AppUnread, NotificationDismiss, Topic};
use sola_kit::app::{apply_theme_update, bus_subscription, is_self_quit};
use sola_kit::clipboard::Offer;
use sola_kit::components::file_picker::{FilePicker, Message as PickerMsg, Outcome};
use sola_kit::components::style::{BAR_H, SPACE_LG, SPACE_MD, SPACE_SM};
use sola_kit::components::text as kit_text;
use sola_kit::components::text_input::{self, MenuEdit, MenuEdited};
use sola_kit::components::window_frame::{Chrome, HEIGHT as FRAME_H};
use sola_kit::theme::default_theme;

use crate::engine::{Command, Event, lookup};
use crate::media::audio::AudioPlayer;
use crate::media::pdf::PdfSession;
use crate::media::video::VideoPlayer;
use crate::media::{self, FetchError, MediaKind, MediaSource};
use crate::store::chats::{Bubble, Chat, Fetch, Id, Recipient};
use audio_bar::{ActiveAudio, AudioState};
use bridge::{store, tell};
use compose::{Compose, LookupState};
use lightbox::Lightbox;
use pdf_viewer::{PdfDocState, PdfState, PdfViewer};
use video_viewer::{VideoState, VideoViewer};

pub const APP_ID: &str = "sola-signal";
/// Messages of a thread shown at first, and added by "Earlier messages".
const PAGE: u32 = 200;
/// How long "is typing" stays after the last `STARTED` signal.
/// Signal senders only re-send `STARTED` every 10 s and send `STOPPED` after a
/// 3 s pause, so holding it for 30 s keeps it steady while someone composes.
const TYPING: Duration = Duration::from_secs(30);
/// How often typing expiry is checked while someone is typing.
const TYPING_CHECK: Duration = Duration::from_secs(1);
/// How often what changed is read again from the store.
const SETTLE: Duration = Duration::from_millis(120);
/// Video presentation refresh cadence while playing (zero ticks when paused).
const VIDEO_TICK: Duration = Duration::from_millis(16);
/// Audio scrubber refresh cadence while playing (zero ticks when paused).
const AUDIO_TICK: Duration = Duration::from_millis(100);
/// The name this device goes by on the phone's list of linked devices.
const DEVICE_NAME: &str = "Sola";

/// One-shot container carrying a non-`Clone` worker handle across an Iced `Msg`.
pub struct Handover<T>(Arc<Mutex<Option<T>>>);

impl<T> Clone for Handover<T> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl<T> Handover<T> {
    pub fn new(value: T) -> Self {
        Self(Arc::new(Mutex::new(Some(value))))
    }

    pub fn take(&self) -> Option<T> {
        self.0.lock().ok()?.take()
    }
}

impl<T> std::fmt::Debug for Handover<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Handover(..)")
    }
}

#[derive(Debug, Clone)]
pub enum LoadError {
    HtmlPage,
    Message(String),
}

impl LoadError {
    fn from_fetch(err: FetchError) -> Self {
        match err {
            FetchError::HtmlPage => LoadError::HtmlPage,
            other => LoadError::Message(other.to_string()),
        }
    }

    fn into_parts(self) -> (String, bool) {
        match self {
            LoadError::HtmlPage => (FetchError::HtmlPage.to_string(), true),
            LoadError::Message(msg) => (msg, false),
        }
    }
}

#[derive(Debug, Clone)]
pub enum Msg {
    WindowReady(Option<window::Id>),
    WindowResized(Size),
    WindowFocus(bool),
    TitleDrag,
    TitleClose,
    TitleResize(window::Direction),
    Bus(Arc<Message>),
    Engine(Event),
    /// Read again from the store what the engine said changed.
    Settle,
    /// Expire stale typing indicators.
    TypingTick,
    Escape,

    Search(String),
    Open(Id),
    /// Open the conversation with someone, making it if there is none.
    OpenPerson(Id),
    NewChat,
    NewGroup,
    ComposeClose,
    ComposeQuery(String),
    ComposeSubmit,
    ComposeLookup,
    GroupName(String),
    GroupFilter(String),
    GroupFilterSubmit,
    GroupToggleMember(Id),
    GroupCreate,
    Draft(text_editor::Action),
    Send,
    /// Pick a message (or put it down): its actions show under it.
    Pick(Id),
    React(Id, String),
    Reply(Id),
    Edit(Id),
    Copy(Id),
    DeleteHere(Id),
    Retract(Id),
    Retry(Id),
    /// Leave the reply or the edit under way.
    Cancel,
    Attach,
    Picker(PickerMsg),
    Unattach(usize),
    Fetch(Id),
    FetchAndOpen { attachment: Id, kind: MediaKind },
    ViewImage { path: String, name: Option<String> },
    ViewVideo { path: String, name: Option<String> },
    ViewPdf { path: String, name: Option<String> },
    PlayAudio { path: String, name: Option<String> },
    CloseViewer,
    StepImage(isize),
    CopyViewedImage,
    ImageCopied(Result<(), String>),
    SaveViewed,
    SaveActiveAudio,
    OpenFile(String),
    OpenLink(String),
    /// Always hand a URL to the external browser (bypassing in-app media handling).
    OpenExternal(String),
    VideoReady {
        request_id: u64,
        downloaded: Option<PathBuf>,
        result: Result<Handover<VideoPlayer>, LoadError>,
    },
    VideoTick,
    VideoToggle,
    VideoSeek(f64),
    VideoSeekRelative(f64),
    VideoVolume(f32),
    VideoToggleMute,
    PdfReady {
        request_id: u64,
        downloaded: Option<PathBuf>,
        result: Result<Handover<PdfSession>, LoadError>,
    },
    PdfPageReady {
        request_id: u64,
        rendered: Option<(usize, u64, image::Handle)>,
    },
    PdfScrolled(Viewport),
    PdfStepPage(isize),
    PdfZoomStep(isize),
    PdfZoomReset,
    AudioReady {
        request_id: u64,
        downloaded: Option<PathBuf>,
        result: Result<Handover<AudioPlayer>, LoadError>,
    },
    AudioTick,
    AudioToggle,
    AudioSeek(f64),
    AudioToggleMute,
    AudioClose,
    Earlier,
    Relink,
    /// Write our own name for whoever the open conversation is with.
    Alias,
    AliasInput(String),
    AliasKeep,
    /// Take what the clipboard holds: text into the field with the
    /// cursor, a picture among the files to send.
    Paste,
    Pasted(Offer),
    MenuEdited(MenuEdit, Option<MenuEdited>),
}

/// Whether there is an account, as far as the window knows.
enum Linked {
    Yes,
    /// Not linked: the code to scan once the engine has it, or why not.
    No { code: Option<image::Handle>, failed: Option<String> },
}

enum Wire {
    Connecting,
    Online,
    Offline,
}

enum SaveTarget {
    Viewer,
    Audio,
}

enum Picker {
    Attach(FilePicker),
    Save { picker: FilePicker, source: PathBuf, target: SaveTarget },
}

enum Viewer {
    Image(Lightbox),
    Video(VideoViewer),
    Pdf(PdfViewer),
}

impl Viewer {
    fn is_video_playing(&self) -> bool {
        matches!(self, Viewer::Video(v) if v.is_playing())
    }

    fn save_info(&self) -> Option<(&'static str, PathBuf, String)> {
        match self {
            Viewer::Image(lb) => Some(("Save image", PathBuf::from(&lb.path), lb.suggested_name())),
            Viewer::Video(v) => Some(("Save video", v.source.local_path()?.to_path_buf(), v.suggested_name())),
            Viewer::Pdf(p) => Some(("Save PDF", p.source.local_path()?.to_path_buf(), p.suggested_name())),
        }
    }

    fn mark_saved(&mut self) {
        match self {
            Viewer::Image(lb) => lb.saved = true,
            Viewer::Video(v) => v.saved = true,
            Viewer::Pdf(p) => p.saved = true,
        }
    }
}

impl Picker {
    fn inner(&self) -> &FilePicker {
        match self {
            Picker::Attach(picker) | Picker::Save { picker, .. } => picker,
        }
    }

    fn inner_mut(&mut self) -> &mut FilePicker {
        match self {
            Picker::Attach(picker) | Picker::Save { picker, .. } => picker,
        }
    }
}

pub struct App {
    theme: Theme,
    float: sola_kit::FloatState,
    window_id: Option<window::Id>,
    window_size: Size,
    focused: bool,
    linked: Linked,
    wire: Wire,
    /// Our own row among the people.
    me: Id,
    chats: Vec<Chat>,
    people: Vec<Recipient>,
    search: String,
    open: Option<Id>,
    thread: Vec<Bubble>,
    limit: u32,
    draft: text_editor::Content,
    replying: Option<Id>,
    editing: Option<Id>,
    files: Vec<PathBuf>,
    picked: Option<Id>,
    /// The alias being written for whoever the open conversation is with.
    aliasing: Option<String>,
    /// Who is typing, by conversation and sender.
    typing: TypingState,
    stale_list: bool,
    stale_thread: bool,
    picker: Option<Picker>,
    last_dir: Option<PathBuf>,
    compose: Option<Compose>,
    viewer: Option<Viewer>,
    audio: Option<ActiveAudio>,
    media_volume: f32,
    media_muted: bool,
    pending_open: Option<(Id, MediaKind)>,
    request_seq: u64,
    /// Last unread count published on `Topic::AppUnread`.
    published_unread: Option<u32>,
    /// Conversations for which we emitted a desk notification since last focus.
    notified: BTreeSet<Id>,
}

fn editor_id() -> WidgetId {
    WidgetId::new("signal-composer")
}

fn thread_id() -> WidgetId {
    WidgetId::new("signal-thread")
}

fn search_id() -> WidgetId {
    WidgetId::new("signal-search")
}

fn alias_id() -> WidgetId {
    WidgetId::new("signal-alias")
}

impl App {
    pub fn boot() -> (Self, Task<Msg>) {
        let mut app = Self {
            theme: default_theme(),
            float: sola_kit::FloatState::new(APP_ID),
            window_id: None,
            window_size: Size::new(1100.0, 820.0),
            focused: true,
            linked: Linked::No { code: None, failed: None },
            wire: Wire::Connecting,
            me: 0,
            chats: Vec::new(),
            people: Vec::new(),
            search: String::new(),
            open: None,
            thread: Vec::new(),
            limit: PAGE,
            draft: text_editor::Content::new(),
            replying: None,
            editing: None,
            files: Vec::new(),
            picked: None,
            aliasing: None,
            typing: TypingState::default(),
            stale_list: false,
            stale_thread: false,
            picker: None,
            last_dir: None,
            compose: None,
            viewer: None,
            audio: None,
            media_volume: 1.0,
            media_muted: false,
            pending_open: None,
            request_seq: 0,
            published_unread: None,
            notified: BTreeSet::new(),
        };
        app.take_account();
        // Pictures pasted and never sent, plus on-demand link downloads from earlier runs.
        let _ = std::fs::remove_dir_all(pasted_dir());
        media::cleanup_link_cache();
        (app, sola_kit::window_ready_task(Msg::WindowReady))
    }

    /// Read who we are from the store, if anyone.
    fn take_account(&mut self) {
        match store().account() {
            Ok(Some(account)) => {
                self.linked = Linked::Yes;
                self.me = store().recipient_for(account.aci).unwrap_or(0);
                self.read_list();
            }
            Ok(None) => {}
            Err(e) => tracing::error!("reading the account: {e:#}"),
        }
    }

    pub fn title(&self) -> String {
        match unread_total(&self.chats) {
            0 => "Signal".into(),
            unread => format!("Signal · {unread}"),
        }
    }

    fn frame_title(&self) -> String {
        match &self.compose {
            Some(Compose::Chat { .. }) => "New Conversation".into(),
            Some(Compose::Group { .. }) => "New Group".into(),
            None => match self.open_chat() {
                Some(chat) => chat.title.clone(),
                None => "Signal".into(),
            },
        }
    }

    fn next_request_id(&mut self) -> u64 {
        self.request_seq += 1;
        self.request_seq
    }

    pub fn theme(&self) -> Theme {
        sola_kit::theme_for(self.float.chrome_any(), &self.theme)
    }

    fn open_chat(&self) -> Option<&Chat> {
        self.open.and_then(|open| self.chats.iter().find(|chat| chat.id == open))
    }

    /// Who the open conversation is with, if that is one person other
    /// than ourselves.
    fn open_person(&self) -> Option<Id> {
        self.open_chat().and_then(|chat| chat.recipient).filter(|person| *person != self.me)
    }

    pub fn subscription(&self) -> Subscription<Msg> {
        let settle = if self.stale_list || self.stale_thread {
            iced::time::every(SETTLE).map(|_| Msg::Settle)
        } else {
            Subscription::none()
        };
        let typing = if !self.typing.is_empty() {
            iced::time::every(TYPING_CHECK).map(|_| Msg::TypingTick)
        } else {
            Subscription::none()
        };
        let video_tick = if self.viewer.as_ref().is_some_and(Viewer::is_video_playing) {
            iced::time::every(VIDEO_TICK).map(|_| Msg::VideoTick)
        } else {
            Subscription::none()
        };
        let audio_tick = if self.audio.as_ref().is_some_and(ActiveAudio::is_playing) {
            iced::time::every(AUDIO_TICK).map(|_| Msg::AudioTick)
        } else {
            Subscription::none()
        };
        let viewer_keys = if self.picker.is_none() {
            match &self.viewer {
                Some(Viewer::Image(_)) => event::listen_with(|event, _status, _id| match event {
                    IcedEvent::Keyboard(keyboard::Event::KeyPressed {
                        key: keyboard::Key::Named(keyboard::key::Named::ArrowLeft),
                        ..
                    }) => Some(Msg::StepImage(-1)),
                    IcedEvent::Keyboard(keyboard::Event::KeyPressed {
                        key: keyboard::Key::Named(keyboard::key::Named::ArrowRight),
                        ..
                    }) => Some(Msg::StepImage(1)),
                    _ => None,
                }),
                Some(Viewer::Video(_)) => event::listen_with(|event, _status, _id| match event {
                    IcedEvent::Keyboard(keyboard::Event::KeyPressed { key, modifiers, .. })
                        if !modifiers.command() && !modifiers.control() && !modifiers.alt() =>
                    {
                        match key.as_ref() {
                            keyboard::Key::Named(keyboard::key::Named::Space) => Some(Msg::VideoToggle),
                            keyboard::Key::Named(keyboard::key::Named::ArrowLeft) => Some(Msg::VideoSeekRelative(-5.0)),
                            keyboard::Key::Named(keyboard::key::Named::ArrowRight) => Some(Msg::VideoSeekRelative(5.0)),
                            keyboard::Key::Character("m" | "M") => Some(Msg::VideoToggleMute),
                            _ => None,
                        }
                    }
                    _ => None,
                }),
                Some(Viewer::Pdf(_)) => event::listen_with(|event, _status, _id| match event {
                    IcedEvent::Keyboard(keyboard::Event::KeyPressed { key, modifiers, .. }) => match key.as_ref() {
                        keyboard::Key::Named(keyboard::key::Named::ArrowLeft | keyboard::key::Named::PageUp)
                            if !modifiers.command() =>
                        {
                            Some(Msg::PdfStepPage(-1))
                        }
                        keyboard::Key::Named(keyboard::key::Named::ArrowRight | keyboard::key::Named::PageDown)
                            if !modifiers.command() =>
                        {
                            Some(Msg::PdfStepPage(1))
                        }
                        keyboard::Key::Character("+" | "=") => Some(Msg::PdfZoomStep(1)),
                        keyboard::Key::Character("-" | "_") => Some(Msg::PdfZoomStep(-1)),
                        keyboard::Key::Character("0") => Some(Msg::PdfZoomReset),
                        _ => None,
                    },
                    _ => None,
                }),
                None => Subscription::none(),
            }
        } else {
            Subscription::none()
        };
        Subscription::batch([
            bus_subscription().map(Msg::Bus),
            bridge::events().map(Msg::Engine),
            if self.picker.is_some() { FilePicker::keys().map(Msg::Picker) } else { Subscription::none() },
            viewer_keys,
            event::listen_with(|event, _status, _id| match event {
                IcedEvent::Keyboard(keyboard::Event::KeyPressed {
                    key: keyboard::Key::Named(keyboard::key::Named::Escape),
                    ..
                }) => Some(Msg::Escape),
                IcedEvent::Window(window::Event::Opened { size, .. } | window::Event::Resized(size)) => {
                    Some(Msg::WindowResized(size))
                }
                IcedEvent::Window(window::Event::Focused) => Some(Msg::WindowFocus(true)),
                IcedEvent::Window(window::Event::Unfocused) => Some(Msg::WindowFocus(false)),
                _ => None,
            }),
            settle,
            typing,
            video_tick,
            audio_tick,
        ])
    }

    pub fn update(&mut self, msg: Msg) -> Task<Msg> {
        match msg {
            Msg::WindowReady(id) => {
                self.window_id = id;
                if let Some(id) = id {
                    return window::size(id).map(Msg::WindowResized);
                }
            }
            Msg::WindowResized(size) => {
                self.window_size = size;
                return self.sync_pdf_viewport();
            }
            Msg::WindowFocus(focused) => {
                self.focused = focused;
                if focused {
                    self.notified.clear();
                    self.mark_read();
                }
            }
            Msg::TitleDrag => return sola_kit::drag(self.window_id),
            Msg::TitleResize(direction) => return sola_kit::drag_resize(self.window_id, direction),
            Msg::TitleClose => sola_kit::close_app(APP_ID),
            Msg::Bus(message) => return self.on_bus(&message),
            Msg::Engine(event) => return self.on_engine(event),
            Msg::Settle => {
                if std::mem::take(&mut self.stale_list) {
                    self.read_list();
                }
                if std::mem::take(&mut self.stale_thread) {
                    self.read_thread();
                    return self.maybe_open_pending();
                }
            }
            Msg::TypingTick => self.typing.expire(Instant::now()),
            Msg::Escape => {
                if self.picker.is_some() {
                    return Task::none();
                }
                if self.viewer.take().is_some() {
                    return if self.open.is_some() && self.compose.is_none() {
                        iced::widget::operation::focus(editor_id())
                    } else {
                        Task::none()
                    };
                }
                if self.compose.take().is_some() {
                    return if self.open.is_some() {
                        iced::widget::operation::focus(editor_id())
                    } else {
                        Task::none()
                    };
                }
                if self.aliasing.take().is_some() {
                    return iced::widget::operation::focus(editor_id());
                }
                if self.replying.is_some() || self.editing.is_some() {
                    return self.update(Msg::Cancel);
                }
                self.picked = None;
            }

            Msg::Search(query) => {
                self.search = query;
                if !self.search.is_empty() && self.people.is_empty() {
                    self.people = store().recipients().unwrap_or_default();
                }
            }
            Msg::Open(conversation) => return self.open_conversation(conversation),
            Msg::OpenPerson(person) => {
                let opened = store().conversation_with(person).and_then(|conversation| {
                    store().open_conversation(conversation, crate::store::now())?;
                    Ok(conversation)
                });
                match opened {
                    Ok(conversation) => {
                        self.compose = None;
                        self.search.clear();
                        self.read_list();
                        return self.open_conversation(conversation);
                    }
                    Err(e) => tracing::warn!("opening a conversation: {e:#}"),
                }
            }
            Msg::NewChat => {
                if !matches!(self.linked, Linked::Yes) {
                    return Task::none();
                }
                self.viewer = None;
                self.aliasing = None;
                self.picked = None;
                self.people = store().recipients().unwrap_or_default();
                self.compose = Some(Compose::Chat { query: String::new(), lookup: LookupState::Idle });
                return iced::widget::operation::focus(compose::new_chat_query_id());
            }
            Msg::NewGroup => {
                if !matches!(self.linked, Linked::Yes) {
                    return Task::none();
                }
                self.viewer = None;
                self.aliasing = None;
                self.picked = None;
                self.people = store().recipients().unwrap_or_default();
                self.compose = Some(Compose::Group {
                    name: String::new(),
                    filter: String::new(),
                    members: Vec::new(),
                    lookup: LookupState::Idle,
                    creating: None,
                    error: None,
                });
                return iced::widget::operation::focus(compose::group_name_id());
            }
            Msg::ComposeClose => {
                self.compose = None;
                if self.open.is_some() {
                    return iced::widget::operation::focus(editor_id());
                }
            }
            Msg::ComposeQuery(text) => {
                if let Some(Compose::Chat { query, lookup }) = &mut self.compose {
                    *query = text;
                    *lookup = LookupState::Idle;
                }
            }
            Msg::ComposeSubmit => {
                let Some(Compose::Chat { query, .. }) = &self.compose else { return Task::none() };
                if lookup::parse_target(query).is_some() {
                    return self.update(Msg::ComposeLookup);
                }
                let matches = compose::filtered_contacts(&self.people, self.me, query, true);
                if matches.len() == 1 {
                    return self.update(Msg::OpenPerson(matches[0].id));
                }
            }
            Msg::ComposeLookup => {
                let raw = match &self.compose {
                    Some(Compose::Chat { query, lookup }) => {
                        if matches!(lookup, LookupState::Searching { .. }) {
                            return Task::none();
                        }
                        query.clone()
                    }
                    Some(Compose::Group { filter, lookup, creating: None, .. }) => {
                        if matches!(lookup, LookupState::Searching { .. }) {
                            return Task::none();
                        }
                        filter.clone()
                    }
                    _ => return Task::none(),
                };
                let Some(target) = lookup::parse_target(&raw) else { return Task::none() };
                let label = target.label();
                let request_id = self.next_request_id();
                match &mut self.compose {
                    Some(Compose::Chat { lookup, .. } | Compose::Group { lookup, .. }) => {
                        *lookup = LookupState::Searching { request_id, query: label.clone() };
                    }
                    None => return Task::none(),
                }
                tell(Command::Lookup { request_id, query: label });
            }
            Msg::GroupName(text) => {
                if let Some(Compose::Group { name, error, creating: None, .. }) = &mut self.compose {
                    *name = text;
                    *error = None;
                }
            }
            Msg::GroupFilter(text) => {
                if let Some(Compose::Group { filter, lookup, creating: None, .. }) = &mut self.compose {
                    *filter = text;
                    *lookup = LookupState::Idle;
                }
            }
            Msg::GroupFilterSubmit => {
                let Some(Compose::Group { filter, creating: None, .. }) = &self.compose else {
                    return Task::none();
                };
                if lookup::parse_target(filter).is_some() {
                    return self.update(Msg::ComposeLookup);
                }
                let matches = compose::filtered_contacts(&self.people, self.me, filter, false);
                if matches.len() == 1 {
                    let id = matches[0].id;
                    if let Some(Compose::Group { filter, members, error, .. }) = &mut self.compose {
                        if !members.contains(&id) {
                            members.push(id);
                        }
                        filter.clear();
                        *error = None;
                    }
                }
            }
            Msg::GroupToggleMember(id) => {
                if let Some(Compose::Group { members, error, creating: None, .. }) = &mut self.compose {
                    if let Some(index) = members.iter().position(|member| *member == id) {
                        members.remove(index);
                    } else if id != self.me {
                        members.push(id);
                    }
                    *error = None;
                }
            }
            Msg::GroupCreate => {
                let ready = match &self.compose {
                    Some(Compose::Group { name, members, creating: None, .. })
                        if !name.trim().is_empty() && !members.is_empty() =>
                    {
                        Some((name.trim().to_owned(), members.clone()))
                    }
                    _ => None,
                };
                let Some((title, members)) = ready else { return Task::none() };
                let request_id = self.next_request_id();
                if let Some(Compose::Group { creating, error, .. }) = &mut self.compose {
                    *creating = Some(request_id);
                    *error = None;
                }
                tell(Command::CreateGroup { request_id, title, members });
            }
            Msg::Draft(action) => self.draft.perform(action),
            Msg::Send => self.send(),
            Msg::Pick(message) => self.picked = (self.picked != Some(message)).then_some(message),
            Msg::React(message, emoji) => {
                let mine = self
                    .thread
                    .iter()
                    .find(|bubble| bubble.id == message)
                    .is_some_and(|bubble| bubble.reactions.iter().any(|(e, _, mine)| *mine && *e == emoji));
                tell(Command::React { message, emoji: (!mine).then_some(emoji) });
                self.picked = None;
            }
            Msg::Reply(message) => {
                self.replying = Some(message);
                self.editing = None;
                self.picked = None;
                return iced::widget::operation::focus(editor_id());
            }
            Msg::Edit(message) => {
                if let Some(bubble) = self.thread.iter().find(|bubble| bubble.id == message) {
                    self.draft = text_editor::Content::with_text(&bubble.body);
                    self.editing = Some(message);
                    self.replying = None;
                    self.picked = None;
                    return iced::widget::operation::focus(editor_id());
                }
            }
            Msg::Copy(message) => {
                self.picked = None;
                if let Some(bubble) = self.thread.iter().find(|bubble| bubble.id == message) {
                    return iced::clipboard::write(bubble.body.clone());
                }
            }
            Msg::DeleteHere(message) => {
                self.picked = None;
                tell(Command::Delete { message });
            }
            Msg::Retract(message) => {
                self.picked = None;
                tell(Command::Retract { message });
            }
            Msg::Retry(message) => tell(Command::Retry { message }),
            Msg::Cancel => {
                if self.editing.take().is_some() {
                    self.draft = text_editor::Content::new();
                }
                self.replying = None;
            }
            Msg::Attach => {
                let mut picker = FilePicker::open().multiple().title("Attach files").action("Attach");
                if let Some(dir) = self.last_dir.clone().or_else(|| std::env::var_os("HOME").map(PathBuf::from)) {
                    picker = picker.start_dir(dir);
                }
                self.picker = Some(Picker::Attach(picker));
            }
            Msg::Picker(msg) => return self.on_picker(msg),
            Msg::Unattach(index) => {
                if index < self.files.len() {
                    self.files.remove(index);
                }
            }
            Msg::Fetch(attachment) => tell(Command::Fetch { attachment }),
            Msg::FetchAndOpen { attachment, kind } => {
                self.pending_open = Some((attachment, kind));
                tell(Command::Fetch { attachment });
            }
            Msg::ViewImage { path, name } => {
                self.picked = None;
                self.viewer = Some(Viewer::Image(Lightbox::open(path, name)));
            }
            Msg::ViewVideo { path, name } => return self.open_local_video(PathBuf::from(path), name),
            Msg::ViewPdf { path, name } => return self.open_local_pdf(PathBuf::from(path), name),
            Msg::PlayAudio { path, name } => return self.open_local_audio(PathBuf::from(path), name),
            Msg::CloseViewer => {
                self.viewer = None;
                if self.open.is_some() && self.compose.is_none() {
                    return iced::widget::operation::focus(editor_id());
                }
            }
            Msg::StepImage(delta) => {
                if let Some(Viewer::Image(current)) = &self.viewer {
                    let images = lightbox::thread_images(&self.thread);
                    if let Some((path, name)) = lightbox::step(&images, &current.path, delta) {
                        self.viewer = Some(Viewer::Image(Lightbox::open(path, name)));
                    }
                }
            }
            Msg::CopyViewedImage => {
                if let Some(Viewer::Image(lightbox)) = &self.viewer {
                    let path = PathBuf::from(&lightbox.path);
                    return Task::perform(
                        async move {
                            tokio::task::spawn_blocking(move || {
                                sola_kit::clipboard::write_image_path(&path).map_err(|e| e.to_string())
                            })
                            .await
                            .unwrap_or_else(|e| Err(e.to_string()))
                        },
                        Msg::ImageCopied,
                    );
                }
            }
            Msg::ImageCopied(result) => match result {
                Ok(()) => {
                    if let Some(Viewer::Image(lightbox)) = &mut self.viewer {
                        lightbox.copied = true;
                    }
                }
                Err(e) => tracing::warn!("copying image to clipboard: {e}"),
            },
            Msg::SaveViewed => {
                if let Some((title, source, suggested)) = self.viewer.as_ref().and_then(Viewer::save_info) {
                    let mut picker = FilePicker::save().title(title).suggested_name(suggested);
                    if let Some(dir) = self.last_dir.clone().or_else(|| std::env::var_os("HOME").map(PathBuf::from)) {
                        picker = picker.start_dir(dir);
                    }
                    self.picker = Some(Picker::Save { picker, source, target: SaveTarget::Viewer });
                }
            }
            Msg::SaveActiveAudio => {
                if let Some(audio) = &self.audio
                    && let Some(source) = audio.source.local_path()
                {
                    let mut picker = FilePicker::save().title("Save audio").suggested_name(audio.suggested_name());
                    if let Some(dir) = self.last_dir.clone().or_else(|| std::env::var_os("HOME").map(PathBuf::from)) {
                        picker = picker.start_dir(dir);
                    }
                    self.picker = Some(Picker::Save {
                        picker,
                        source: source.to_path_buf(),
                        target: SaveTarget::Audio,
                    });
                }
            }
            Msg::OpenFile(path) => sola_kit::opener::open(&path),
            Msg::OpenExternal(url) => sola_kit::opener::open(&url),
            Msg::OpenLink(url) => match media::link_kind(&url) {
                Some(MediaKind::Audio) => return self.open_remote_audio(url),
                Some(MediaKind::Video) => return self.open_remote_video(url),
                Some(MediaKind::Pdf) => return self.open_remote_pdf(url),
                None => sola_kit::opener::open(&url),
            },
            Msg::VideoReady { request_id, downloaded, result } => {
                if let Some(Viewer::Video(viewer)) = &mut self.viewer
                    && viewer.request_id == request_id
                {
                    if let (Some(dl), MediaSource::Remote { path, .. }) = (downloaded, &mut viewer.source) {
                        *path = Some(dl);
                    }
                    match result {
                        Ok(handover) => {
                            if let Some(player) = handover.take() {
                                let snapshot = player.snapshot();
                                viewer.state = VideoState::Ready { player, snapshot };
                            }
                        }
                        Err(err) => {
                            let (message, is_html) = err.into_parts();
                            viewer.state = VideoState::Failed { message, is_html };
                        }
                    }
                }
            }
            Msg::VideoTick => {
                if let Some(Viewer::Video(viewer)) = &mut self.viewer {
                    viewer.tick();
                }
            }
            Msg::VideoToggle => {
                if let Some(Viewer::Video(viewer)) = &mut self.viewer
                    && let Some(player) = viewer.player()
                {
                    player.toggle();
                    viewer.tick();
                }
            }
            Msg::VideoSeek(secs) => {
                if let Some(Viewer::Video(viewer)) = &mut self.viewer
                    && let Some(player) = viewer.player()
                {
                    player.seek(secs);
                    viewer.tick();
                }
            }
            Msg::VideoSeekRelative(delta) => {
                if let Some(Viewer::Video(viewer)) = &mut self.viewer
                    && let (Some(player), Some(snap)) = (viewer.player(), viewer.snapshot())
                {
                    let target = (snap.position_secs + delta).clamp(0.0, snap.duration_secs.max(0.0));
                    player.seek(target);
                    viewer.tick();
                }
            }
            Msg::VideoVolume(vol) => {
                self.media_volume = vol.clamp(0.0, 1.0);
                if self.media_volume > 0.001 {
                    self.media_muted = false;
                }
                if let Some(Viewer::Video(viewer)) = &mut self.viewer
                    && let Some(player) = viewer.player()
                {
                    player.set_muted(self.media_muted);
                    player.set_volume(self.media_volume);
                    viewer.tick();
                }
            }
            Msg::VideoToggleMute => {
                self.media_muted = !self.media_muted;
                if let Some(Viewer::Video(viewer)) = &mut self.viewer
                    && let Some(player) = viewer.player()
                {
                    player.set_muted(self.media_muted);
                    viewer.tick();
                }
            }
            Msg::PdfReady { request_id, downloaded, result } => {
                let (vw, vh) = self.pdf_viewport_size();
                if let Some(Viewer::Pdf(viewer)) = &mut self.viewer
                    && viewer.request_id == request_id
                {
                    if let (Some(dl), MediaSource::Remote { path, .. }) = (downloaded, &mut viewer.source) {
                        *path = Some(dl);
                    }
                    match result {
                        Ok(handover) => {
                            if let Some(session) = handover.take() {
                                let mut doc = PdfDocState::new(session, vw, vh);
                                let task = doc.schedule_visible(request_id);
                                viewer.state = PdfState::Ready(doc);
                                return task;
                            }
                        }
                        Err(err) => {
                            let (message, is_html) = err.into_parts();
                            viewer.state = PdfState::Failed { message, is_html };
                        }
                    }
                }
            }
            Msg::PdfPageReady { request_id, rendered } => {
                if let Some((page_index, generation, handle)) = rendered
                    && let Some(Viewer::Pdf(viewer)) = &mut self.viewer
                    && viewer.request_id == request_id
                    && let PdfState::Ready(doc) = &mut viewer.state
                {
                    doc.in_flight.remove(&(page_index, generation));
                    if generation == doc.generation {
                        doc.cache.insert(page_index, generation, handle);
                    }
                }
            }
            Msg::PdfScrolled(viewport) => {
                if let Some(Viewer::Pdf(viewer)) = &mut self.viewer {
                    let request_id = viewer.request_id;
                    if let PdfState::Ready(doc) = &mut viewer.state {
                        return doc.on_scroll(request_id, viewport);
                    }
                }
            }
            Msg::PdfStepPage(delta) => {
                if let Some(Viewer::Pdf(viewer)) = &mut self.viewer {
                    let request_id = viewer.request_id;
                    if let PdfState::Ready(doc) = &mut viewer.state
                        && let Some(next) = doc.current_page.checked_add_signed(delta)
                        && next < doc.page_count()
                    {
                        return doc.jump_to(request_id, next);
                    }
                }
            }
            Msg::PdfZoomStep(delta) => {
                if let Some(Viewer::Pdf(viewer)) = &mut self.viewer {
                    let request_id = viewer.request_id;
                    if let PdfState::Ready(doc) = &mut viewer.state {
                        return doc.step_zoom(request_id, delta);
                    }
                }
            }
            Msg::PdfZoomReset => {
                if let Some(Viewer::Pdf(viewer)) = &mut self.viewer {
                    let request_id = viewer.request_id;
                    if let PdfState::Ready(doc) = &mut viewer.state {
                        return doc.set_zoom(request_id, 1.0);
                    }
                }
            }
            Msg::AudioReady { request_id, downloaded, result } => {
                if let Some(audio) = &mut self.audio
                    && audio.request_id == request_id
                {
                    if let (Some(dl), MediaSource::Remote { path, .. }) = (downloaded, &mut audio.source) {
                        *path = Some(dl);
                    }
                    match result {
                        Ok(handover) => {
                            if let Some(player) = handover.take() {
                                let snapshot = player.snapshot();
                                audio.state = AudioState::Ready { player, snapshot };
                            }
                        }
                        Err(err) => {
                            let (message, _) = err.into_parts();
                            audio.state = AudioState::Failed { message };
                        }
                    }
                }
            }
            Msg::AudioTick => {
                if let Some(audio) = &mut self.audio {
                    audio.tick();
                }
            }
            Msg::AudioToggle => {
                if let Some(audio) = &mut self.audio
                    && let Some(player) = audio.player()
                {
                    player.toggle();
                    audio.tick();
                }
            }
            Msg::AudioSeek(secs) => {
                if let Some(audio) = &mut self.audio
                    && let Some(player) = audio.player()
                {
                    player.seek(secs);
                    audio.tick();
                }
            }
            Msg::AudioToggleMute => {
                self.media_muted = !self.media_muted;
                if let Some(audio) = &mut self.audio
                    && let Some(player) = audio.player()
                {
                    player.set_muted(self.media_muted);
                    audio.tick();
                }
            }
            Msg::AudioClose => {
                self.audio = None;
            }
            Msg::Earlier => {
                self.limit += PAGE;
                self.read_thread();
            }
            Msg::Relink => {
                self.linked = Linked::No { code: None, failed: None };
                tell(Command::Link { device_name: DEVICE_NAME.into() });
            }
            Msg::Alias => {
                if let (Some(chat), Some(_)) = (self.open_chat(), self.open_person()) {
                    // The title is the alias when they have a name beside it.
                    self.aliasing = Some(chat.own_name.as_ref().map(|_| chat.title.clone()).unwrap_or_default());
                    return iced::widget::operation::focus(alias_id());
                }
            }
            Msg::AliasInput(alias) => {
                if let Some(aliasing) = self.aliasing.as_mut() {
                    *aliasing = alias;
                }
            }
            Msg::AliasKeep => {
                if let (Some(alias), Some(person)) = (self.aliasing.take(), self.open_person()) {
                    if let Err(e) = store().set_alias(person, &alias) {
                        tracing::error!("keeping an alias: {e:#}");
                    }
                    if !self.people.is_empty() {
                        self.people = store().recipients().unwrap_or_default();
                    }
                    self.read_list();
                    self.read_thread();
                    return iced::widget::operation::focus(editor_id());
                }
            }
            Msg::Paste => return paste(),
            Msg::Pasted(Offer::Text(text)) => return self.menu_edit(MenuEdit::Paste(text)),
            Msg::Pasted(Offer::Image { bytes, filename, .. }) => {
                // A picture goes with a new message, not into an edit of one.
                if self.viewer.is_none() && self.compose.is_none() && self.open.is_some() && self.editing.is_none() {
                    match keep_pasted(&bytes, &filename) {
                        Ok(path) => self.files.push(path),
                        Err(e) => tracing::error!("keeping a pasted picture: {e:#}"),
                    }
                    return iced::widget::operation::focus(editor_id());
                }
            }
            Msg::Pasted(Offer::Empty) => {}
            Msg::MenuEdited(edit, done) => return self.on_menu_edited(edit, done),
        }
        Task::none()
    }

    fn pause_audio_for_video(&mut self) {
        if let Some(audio) = &mut self.audio
            && let Some(player) = audio.player()
        {
            player.pause();
            audio.tick();
        }
    }

    fn open_local_video(&mut self, path: PathBuf, name: Option<String>) -> Task<Msg> {
        self.picked = None;
        self.pause_audio_for_video();
        let request_id = self.next_request_id();
        let volume = self.media_volume;
        let muted = self.media_muted;
        self.viewer = Some(Viewer::Video(VideoViewer::loading_local(request_id, path.clone(), name)));
        Task::perform(
            async move {
                let result = tokio::task::spawn_blocking(move || {
                    VideoPlayer::open(&path, true, volume, muted)
                        .map(Handover::new)
                        .map_err(|e| LoadError::Message(e.to_string()))
                })
                .await
                .unwrap_or_else(|e| Err(LoadError::Message(e.to_string())));
                (None, result)
            },
            move |(downloaded, result)| Msg::VideoReady { request_id, downloaded, result },
        )
    }

    fn open_remote_video(&mut self, url: String) -> Task<Msg> {
        self.picked = None;
        self.pause_audio_for_video();
        let request_id = self.next_request_id();
        let name = media::link_display_name(&url, MediaKind::Video);
        let volume = self.media_volume;
        let muted = self.media_muted;
        self.viewer = Some(Viewer::Video(VideoViewer::loading_remote(request_id, url.clone(), name)));
        Task::perform(
            async move {
                tokio::task::spawn_blocking(move || match media::fetch_url(&url, MediaKind::Video) {
                    Ok(fetched) => {
                        let path = fetched.path;
                        let opened = VideoPlayer::open(&path, true, volume, muted)
                            .map(Handover::new)
                            .map_err(|e| LoadError::Message(e.to_string()));
                        (Some(path), opened)
                    }
                    Err(err) => (None, Err(LoadError::from_fetch(err))),
                })
                .await
                .unwrap_or_else(|e| (None, Err(LoadError::Message(e.to_string()))))
            },
            move |(downloaded, result)| Msg::VideoReady { request_id, downloaded, result },
        )
    }

    fn open_local_pdf(&mut self, path: PathBuf, name: Option<String>) -> Task<Msg> {
        self.picked = None;
        let request_id = self.next_request_id();
        self.viewer = Some(Viewer::Pdf(PdfViewer::loading_local(request_id, path.clone(), name)));
        Task::perform(
            async move {
                let result = tokio::task::spawn_blocking(move || {
                    PdfSession::open_path(&path)
                        .map(Handover::new)
                        .map_err(|e| LoadError::Message(e.to_string()))
                })
                .await
                .unwrap_or_else(|e| Err(LoadError::Message(e.to_string())));
                (None, result)
            },
            move |(downloaded, result)| Msg::PdfReady { request_id, downloaded, result },
        )
    }

    fn open_remote_pdf(&mut self, url: String) -> Task<Msg> {
        self.picked = None;
        let request_id = self.next_request_id();
        let name = media::link_display_name(&url, MediaKind::Pdf);
        self.viewer = Some(Viewer::Pdf(PdfViewer::loading_remote(request_id, url.clone(), name)));
        Task::perform(
            async move {
                tokio::task::spawn_blocking(move || match media::fetch_url(&url, MediaKind::Pdf) {
                    Ok(fetched) => {
                        let path = fetched.path;
                        let opened = PdfSession::open_path(&path)
                            .map(Handover::new)
                            .map_err(|e| LoadError::Message(e.to_string()));
                        (Some(path), opened)
                    }
                    Err(err) => (None, Err(LoadError::from_fetch(err))),
                })
                .await
                .unwrap_or_else(|e| (None, Err(LoadError::Message(e.to_string()))))
            },
            move |(downloaded, result)| Msg::PdfReady { request_id, downloaded, result },
        )
    }

    fn open_local_audio(&mut self, path: PathBuf, name: Option<String>) -> Task<Msg> {
        let key = path.to_string_lossy().into_owned();
        if let Some(audio) = &mut self.audio
            && audio.key == key
            && let Some(player) = audio.player()
        {
            player.toggle();
            audio.tick();
            return Task::none();
        }
        let request_id = self.next_request_id();
        let volume = self.media_volume;
        let muted = self.media_muted;
        self.audio = Some(ActiveAudio::loading_local(request_id, path.clone(), name));
        Task::perform(
            async move {
                let result = tokio::task::spawn_blocking(move || {
                    AudioPlayer::open(&path, true, volume, muted)
                        .map(Handover::new)
                        .map_err(|e| LoadError::Message(e.to_string()))
                })
                .await
                .unwrap_or_else(|e| Err(LoadError::Message(e.to_string())));
                (None, result)
            },
            move |(downloaded, result)| Msg::AudioReady { request_id, downloaded, result },
        )
    }

    fn open_remote_audio(&mut self, url: String) -> Task<Msg> {
        if let Some(audio) = &mut self.audio
            && audio.key == url
            && let Some(player) = audio.player()
        {
            player.toggle();
            audio.tick();
            return Task::none();
        }
        let request_id = self.next_request_id();
        let name = media::link_display_name(&url, MediaKind::Audio);
        let volume = self.media_volume;
        let muted = self.media_muted;
        self.audio = Some(ActiveAudio::loading_remote(request_id, url.clone(), name));
        Task::perform(
            async move {
                tokio::task::spawn_blocking(move || match media::fetch_url(&url, MediaKind::Audio) {
                    Ok(fetched) => {
                        let path = fetched.path;
                        let opened = AudioPlayer::open(&path, true, volume, muted)
                            .map(Handover::new)
                            .map_err(|e| LoadError::Message(e.to_string()));
                        (Some(path), opened)
                    }
                    Err(err) => (None, Err(LoadError::from_fetch(err))),
                })
                .await
                .unwrap_or_else(|e| (None, Err(LoadError::Message(e.to_string()))))
            },
            move |(downloaded, result)| Msg::AudioReady { request_id, downloaded, result },
        )
    }

    fn maybe_open_pending(&mut self) -> Task<Msg> {
        let Some((att_id, kind)) = self.pending_open else { return Task::none() };
        let found = self
            .thread
            .iter()
            .flat_map(|b| b.attachments.iter())
            .find(|a| a.id == att_id);
        let Some(att) = found else { return Task::none() };
        match (att.state, att.path.clone()) {
            (Fetch::Here, Some(path)) => {
                let name = att.file_name.clone();
                self.pending_open = None;
                match kind {
                    MediaKind::Audio => self.open_local_audio(PathBuf::from(path), name),
                    MediaKind::Video => self.open_local_video(PathBuf::from(path), name),
                    MediaKind::Pdf => self.open_local_pdf(PathBuf::from(path), name),
                }
            }
            (Fetch::Failed, _) => {
                self.pending_open = None;
                Task::none()
            }
            _ => Task::none(),
        }
    }

    fn pdf_viewport_size(&self) -> (f32, f32) {
        let chrome_h = match self.float.chrome_any() {
            Chrome::Bare => 0.0,
            Chrome::Tiled | Chrome::Floating => FRAME_H,
        };
        let w = self.window_size.width.max(200.0);
        let h = (self.window_size.height - chrome_h - BAR_H - 1.0).max(200.0);
        (w, h)
    }

    fn sync_pdf_viewport(&mut self) -> Task<Msg> {
        let (vw, vh) = self.pdf_viewport_size();
        if let Some(Viewer::Pdf(viewer)) = &mut self.viewer {
            let request_id = viewer.request_id;
            if let PdfState::Ready(doc) = &mut viewer.state {
                return doc.set_viewport(request_id, vw, vh);
            }
        }
        Task::none()
    }

    fn on_bus(&mut self, message: &Message) -> Task<Msg> {
        let chrome_changed = self.float.update(message);
        apply_theme_update(message, &mut self.theme);
        if is_self_quit(message, APP_ID) {
            self.viewer = None;
            self.audio = None;
            self.keep_draft();
            self.retract_unread();
            return iced::exit();
        }
        let pdf_task = if chrome_changed { self.sync_pdf_viewport() } else { Task::none() };
        let menu_task = match Topic::parse(message) {
            Some(Topic::Replayed) => {
                if matches!(self.linked, Linked::Yes) {
                    self.published_unread = None;
                    self.publish_unread(unread_total(&self.chats));
                }
                Task::none()
            }
            Some(Topic::MenuAction(action)) if action.app_id == APP_ID => self.on_menu(&action.action_id),
            _ => Task::none(),
        };
        Task::batch([pdf_task, menu_task])
    }

    fn on_menu(&mut self, action: &str) -> Task<Msg> {
        match action {
            "quit" => {
                self.viewer = None;
                self.audio = None;
                self.keep_draft();
                self.retract_unread();
                iced::exit()
            }
            "cut" if self.viewer.is_none() || self.picker.is_some() => self.menu_edit(MenuEdit::Cut),
            "copy" if matches!(self.viewer, Some(Viewer::Image(_))) && self.picker.is_none() => {
                self.update(Msg::CopyViewedImage)
            }
            "copy" if self.viewer.is_none() || self.picker.is_some() => self.menu_edit(MenuEdit::Copy),
            "paste" if self.viewer.is_none() || self.picker.is_some() => paste(),
            "select_all" if self.viewer.is_none() || self.picker.is_some() => self.menu_edit(MenuEdit::SelectAll),
            "find" if self.viewer.is_none() => iced::widget::operation::focus(search_id()),
            "new_chat" => self.update(Msg::NewChat),
            "new_group" => self.update(Msg::NewGroup),
            "attach" if self.open.is_some() && self.compose.is_none() && self.viewer.is_none() => self.update(Msg::Attach),
            "alias" if self.compose.is_none() && self.viewer.is_none() => self.update(Msg::Alias),
            "connect" => {
                tell(Command::Connect);
                Task::none()
            }
            _ => match (
                action.strip_prefix("timer:").and_then(|s| s.parse().ok()),
                self.open,
                self.compose.is_none() && self.viewer.is_none(),
            ) {
                (Some(seconds), Some(conversation), true) => {
                    tell(Command::SetTimer { conversation, seconds });
                    Task::none()
                }
                _ => Task::none(),
            },
        }
    }

    /// An Edit menu command: to the search or alias field if one has the
    /// cursor, else to the composer.
    fn menu_edit(&self, edit: MenuEdit) -> Task<Msg> {
        text_input::edit_focused(edit.clone()).map(move |done| Msg::MenuEdited(edit.clone(), done))
    }

    fn on_menu_edited(&mut self, edit: MenuEdit, done: Option<MenuEdited>) -> Task<Msg> {
        let Some(done) = done else {
            if self.viewer.is_some() || self.compose.is_some() || self.open.is_none() {
                return Task::none();
            }
            return match edit {
                MenuEdit::Paste(text) => {
                    self.draft.perform(text_editor::Action::Edit(text_editor::Edit::Paste(Arc::new(text))));
                    Task::none()
                }
                MenuEdit::Copy => match self.draft.selection().filter(|selection| !selection.is_empty()) {
                    Some(selection) => iced::clipboard::write(selection),
                    None => Task::none(),
                },
                MenuEdit::Cut => match self.draft.selection().filter(|selection| !selection.is_empty()) {
                    Some(selection) => {
                        self.draft.perform(text_editor::Action::Edit(text_editor::Edit::Delete));
                        iced::clipboard::write(selection)
                    }
                    None => Task::none(),
                },
                MenuEdit::SelectAll => {
                    self.draft.perform(text_editor::Action::SelectAll);
                    Task::none()
                }
                MenuEdit::Undo | MenuEdit::Redo => Task::none(),
            };
        };
        if let Some(value) = done.value {
            if done.id == Some(alias_id()) {
                if let Some(alias) = self.aliasing.as_mut() {
                    *alias = value;
                }
            } else if done.id == Some(compose::new_chat_query_id()) {
                if let Some(Compose::Chat { query, lookup }) = &mut self.compose {
                    *query = value;
                    *lookup = LookupState::Idle;
                }
            } else if done.id == Some(compose::group_name_id()) {
                if let Some(Compose::Group { name, error, creating: None, .. }) = &mut self.compose {
                    *name = value;
                    *error = None;
                }
            } else if done.id == Some(compose::group_filter_id()) {
                if let Some(Compose::Group { filter, lookup, creating: None, .. }) = &mut self.compose {
                    *filter = value;
                    *lookup = LookupState::Idle;
                }
            } else {
                self.search = value;
                if !self.search.is_empty() && self.people.is_empty() {
                    self.people = store().recipients().unwrap_or_default();
                }
            }
        }
        match done.copied {
            Some(text) if !text.is_empty() => iced::clipboard::write(text),
            _ => Task::none(),
        }
    }

    fn on_engine(&mut self, event: Event) -> Task<Msg> {
        match event {
            Event::Unlinked => {
                self.linked = Linked::No { code: None, failed: None };
                self.chats.clear();
                self.open = None;
                self.compose = None;
                self.viewer = None;
                self.audio = None;
                self.pending_open = None;
                self.typing.clear();
                self.retract_unread();
                tell(Command::Link { device_name: DEVICE_NAME.into() });
            }
            Event::LinkCode(url) => self.linked = Linked::No { code: code(&url), failed: None },
            Event::LinkFailed(why) => self.linked = Linked::No { code: None, failed: Some(why) },
            Event::Linked => self.take_account(),
            Event::Connecting => self.wire = Wire::Connecting,
            Event::Online => self.wire = Wire::Online,
            Event::Offline(why) => {
                tracing::info!(%why, "offline");
                self.wire = Wire::Offline;
            }
            Event::Changed(conversation) => {
                self.stale_list = true;
                if self.open == Some(conversation) {
                    self.stale_thread = true;
                    self.mark_read();
                }
            }
            Event::People => {
                self.stale_list = true;
                self.stale_thread = true;
                if self.compose.is_some() || !self.search.is_empty() {
                    self.people = store().recipients().unwrap_or_default();
                } else {
                    self.people.clear();
                }
            }
            Event::Arrived { conversation, sender, title, text, muted } => {
                self.typing.on_arrived(conversation, sender);
                if !muted && !(self.focused && self.open == Some(conversation)) {
                    // Refresh unread count before emitting the notification so
                    // the shell has the new count in the same burst.
                    self.stale_list = false;
                    self.read_list();
                    self.notified.insert(conversation);
                    notify(conversation, &title, &text);
                }
            }
            Event::Typing { conversation, sender, who, started } => {
                self.typing.on_typing(conversation, sender, who, started, Instant::now());
            }
            Event::LookedUp { request_id, query, result } => {
                self.people = store().recipients().unwrap_or_default();
                match &mut self.compose {
                    Some(Compose::Chat { lookup, .. }) => {
                        if matches!(lookup, LookupState::Searching { request_id: active, .. } if *active == request_id) {
                            match result {
                                Ok(Some(id)) => return self.update(Msg::OpenPerson(id)),
                                Ok(None) => *lookup = LookupState::NotFound(query),
                                Err(why) => *lookup = LookupState::Failed(why),
                            }
                        }
                    }
                    Some(Compose::Group { filter, members, lookup, error, .. }) => {
                        if matches!(lookup, LookupState::Searching { request_id: active, .. } if *active == request_id) {
                            match result {
                                Ok(Some(id)) if id == self.me => {
                                    *lookup = LookupState::Failed("You are added to the group automatically.".into());
                                }
                                Ok(Some(id)) => {
                                    if !members.contains(&id) {
                                        members.push(id);
                                    }
                                    filter.clear();
                                    *lookup = LookupState::Idle;
                                    *error = None;
                                }
                                Ok(None) => *lookup = LookupState::NotFound(query),
                                Err(why) => *lookup = LookupState::Failed(why),
                            }
                        }
                    }
                    None => {}
                }
            }
            Event::GroupCreated { request_id, conversation } => {
                self.read_list();
                if matches!(&self.compose, Some(Compose::Group { creating: Some(active), .. }) if *active == request_id) {
                    self.compose = None;
                    return self.open_conversation(conversation);
                }
            }
            Event::GroupCreateFailed { request_id, why } => {
                if let Some(Compose::Group { creating, error, .. }) = &mut self.compose
                    && *creating == Some(request_id)
                {
                    *creating = None;
                    *error = Some(why);
                }
            }
        }
        Task::none()
    }

    fn read_list(&mut self) {
        match store().chats() {
            Ok(mut chats) => {
                // The conversation with ourselves is the notes we keep.
                for chat in chats.iter_mut().filter(|chat| chat.recipient == Some(self.me)) {
                    chat.title = "Note to Self".into();
                }
                let delta = unread_delta(&self.chats, &chats, &mut self.notified);
                self.chats = chats;
                if delta.dismiss_all {
                    dismiss_notification(None);
                } else {
                    for tag in delta.dismiss_tags {
                        dismiss_notification(Some(tag));
                    }
                }
                self.publish_unread(delta.total);
            }
            Err(e) => tracing::warn!("reading the conversations: {e:#}"),
        }
    }

    fn publish_unread(&mut self, unread: u32) {
        if self.published_unread == Some(unread) {
            return;
        }
        self.published_unread = Some(unread);
        if let Some(Ok(mut bus)) = sola_kit::app::try_bus().map(|b| b.lock()) {
            let _ = bus.emit(Topic::AppUnread(AppUnread { app_id: APP_ID.into(), unread }));
        }
    }

    fn retract_unread(&mut self) {
        self.notified.clear();
        self.published_unread = None;
        dismiss_notification(None);
        if let Some(Ok(mut bus)) = sola_kit::app::try_bus().map(|b| b.lock()) {
            let _ = bus.retract(Topic::AppUnread(AppUnread { app_id: APP_ID.into(), unread: 0 }));
        }
    }

    fn read_thread(&mut self) {
        let Some(open) = self.open else { return };
        match store().thread(open, self.limit, self.me) {
            Ok(thread) => self.thread = thread,
            Err(e) => tracing::warn!("reading the thread: {e:#}"),
        }
    }

    /// What is on screen has been read, if the window is in front.
    fn mark_read(&self) {
        if let (true, Some(conversation)) = (self.focused, self.open) {
            tell(Command::Read { conversation });
        }
    }

    fn keep_draft(&self) {
        if let (Some(open), None) = (self.open, self.editing) {
            let _ = store().set_draft(open, self.draft.text().trim_end());
        }
    }

    fn open_conversation(&mut self, conversation: Id) -> Task<Msg> {
        self.compose = None;
        self.viewer = None;
        if self.open == Some(conversation) {
            return iced::widget::operation::focus(editor_id());
        }
        self.keep_draft();
        self.open = Some(conversation);
        self.limit = PAGE;
        self.picked = None;
        self.pending_open = None;
        self.aliasing = None;
        self.replying = None;
        self.editing = None;
        self.files.clear();
        let draft = self.chats.iter().find(|chat| chat.id == conversation).map(|chat| chat.draft.clone());
        self.draft = text_editor::Content::with_text(draft.as_deref().unwrap_or_default());
        self.read_thread();
        self.mark_read();
        Task::batch([
            iced::widget::operation::snap_to(thread_id(), iced::widget::scrollable::RelativeOffset::START),
            iced::widget::operation::focus(editor_id()),
        ])
    }

    fn send(&mut self) {
        let Some(conversation) = self.open else { return };
        let body = self.draft.text().trim().to_owned();
        if let Some(message) = self.editing.take() {
            if !body.is_empty() {
                tell(Command::Edit { message, body });
            }
        } else {
            if body.is_empty() && self.files.is_empty() {
                return;
            }
            tell(Command::Send {
                conversation,
                body,
                quote: self.replying.take(),
                files: std::mem::take(&mut self.files),
            });
        }
        self.draft = text_editor::Content::new();
        let _ = store().set_draft(conversation, "");
    }

    fn on_picker(&mut self, msg: PickerMsg) -> Task<Msg> {
        let Some(active) = self.picker.as_mut() else { return Task::none() };
        let outcome = active.inner_mut().update(msg);
        let follow = active.inner_mut().scroll_task().map(Msg::Picker);
        let Some(outcome) = outcome else { return follow };
        let Some(active) = self.picker.take() else { return Task::none() };
        match (active, outcome) {
            (Picker::Attach(_), Outcome::Cancelled) => iced::widget::operation::focus(editor_id()),
            (Picker::Attach(_), Outcome::Picked(path)) => {
                if let Some(dir) = path.parent() {
                    self.last_dir = Some(dir.to_path_buf());
                }
                self.files.push(path);
                iced::widget::operation::focus(editor_id())
            }
            (Picker::Attach(_), Outcome::PickedMany(paths)) => {
                if let Some(dir) = paths.first().and_then(|path| path.parent()) {
                    self.last_dir = Some(dir.to_path_buf());
                }
                self.files.extend(paths);
                iced::widget::operation::focus(editor_id())
            }
            (Picker::Save { source, target, .. }, Outcome::Picked(dest)) => {
                if let Some(dir) = dest.parent() {
                    self.last_dir = Some(dir.to_path_buf());
                }
                match std::fs::copy(&source, &dest) {
                    Ok(_) => match target {
                        SaveTarget::Viewer => {
                            if let Some(viewer) = &mut self.viewer {
                                viewer.mark_saved();
                            }
                        }
                        SaveTarget::Audio => {
                            if let Some(audio) = &mut self.audio {
                                audio.saved = true;
                            }
                        }
                    },
                    Err(e) => tracing::warn!("saving media to {}: {e}", dest.display()),
                }
                Task::none()
            }
            (Picker::Save { .. }, _) => Task::none(),
        }
    }

    pub fn view(&self) -> Element<'_, Msg> {
        let content: Element<'_, Msg> = match &self.linked {
            Linked::No { code, failed } => self.view_link(code.as_ref(), failed.as_deref()),
            Linked::Yes => {
                let right: Element<'_, Msg> = match &self.compose {
                    Some(compose) => self.view_compose(compose),
                    None => self.view_thread(),
                };
                let mut right_pane = column![right].width(Length::Fill).height(Length::Fill);
                if let Some(bar) = self.view_audio_bar() {
                    right_pane = right_pane.push(bar);
                }
                row![self.view_list(), list::v_hairline(), right_pane].height(Length::Fill).into()
            }
        };
        let body: Element<'_, Msg> =
            container(content).width(Length::Fill).height(Length::Fill).style(style::canvas).into();
        let viewer_overlay: Option<Element<'_, Msg>> = self.viewer.as_ref().map(|viewer| match viewer {
            Viewer::Image(lightbox) => self.view_lightbox(lightbox),
            Viewer::Video(video) => self.view_video(video),
            Viewer::Pdf(pdf) => self.view_pdf(pdf),
        });
        // Keep the base pane inside an unconditional Stack so opening or closing
        // overlays and file pickers never resets the thread's Scrollable offset.
        let mut body_stack = Stack::new().push(body);
        if let Some(overlay) = viewer_overlay {
            body_stack = body_stack.push(overlay);
        }
        let body: Element<'_, Msg> = body_stack.into();
        let framed = sola_kit::window_frame(
            self.float.chrome_any(),
            self.frame_title(),
            Msg::TitleDrag,
            Msg::TitleClose,
            Msg::TitleResize,
            body,
        );
        let mut root_stack = Stack::new().push(framed);
        if let Some(picker) = &self.picker {
            root_stack = root_stack.push(picker.inner().overlay().map(Msg::Picker));
        }
        root_stack.into()
    }

    /// Not linked: the code for the phone to scan.
    fn view_link<'a>(&'a self, code: Option<&'a image::Handle>, failed: Option<&'a str>) -> Element<'a, Msg> {
        let mut card = column![kit_text::heading("Link Signal to your phone")]
            .spacing(SPACE_LG)
            .align_x(iced::Alignment::Center)
            .max_width(420);
        match (code, failed) {
            (_, Some(why)) => {
                card = card.push(kit_text::body(format!("Linking did not work: {why}")).style(kit_text::danger)).push(
                    sola_kit::components::button::labeled("Try Again", sola_kit::components::button::primary)
                        .on_press(Msg::Relink),
                );
            }
            (Some(code), None) => {
                card = card
                    .push(container(image(code.clone()).width(260).height(260)).padding(SPACE_MD).style(style::paper))
                    .push(
                        kit_text::body("On your phone, open Signal, go to Settings → Linked devices → Link a new device, and scan this code.")
                            .align_x(iced::Alignment::Center),
                    )
                    .push(
                        kit_text::caption(format!("This computer will appear there as “{DEVICE_NAME}”. Your phone stays the main device."))
                            .style(kit_text::muted)
                            .align_x(iced::Alignment::Center),
                    );
            }
            (None, None) => card = card.push(kit_text::body("Asking Signal for a code…").style(kit_text::muted)),
        }
        container(card)
            .width(Length::Fill)
            .height(Length::Fill)
            .center_x(Length::Fill)
            .center_y(Length::Fill)
            .padding(SPACE_LG)
            .into()
    }

    /// Why the thread may be behind, said in its bar: nothing when online.
    fn wire_note(&self) -> Option<Element<'_, Msg>> {
        let note = match &self.wire {
            Wire::Online => return None,
            Wire::Connecting => "Connecting…".to_owned(),
            Wire::Offline => "Offline. Trying again…".to_owned(),
        };
        Some(row![Space::new().width(SPACE_SM), kit_text::caption(note).style(kit_text::warning)].into())
    }
}

/// The address to link by, as a code a phone can scan.
fn code(url: &str) -> Option<image::Handle> {
    const QUIET: usize = 2;
    const SCALE: usize = 8;
    let code = qrcode::QrCode::new(url).ok()?;
    let modules = code.width();
    let colors = code.to_colors();
    let side = (modules + 2 * QUIET) * SCALE;
    let mut pixels = vec![255u8; side * side * 4];
    for (index, color) in colors.iter().enumerate() {
        if *color != qrcode::Color::Dark {
            continue;
        }
        let (x, y) = ((index % modules + QUIET) * SCALE, (index / modules + QUIET) * SCALE);
        for row in y..y + SCALE {
            for column in x..x + SCALE {
                let at = (row * side + column) * 4;
                pixels[at..at + 3].copy_from_slice(&[0, 0, 0]);
            }
        }
    }
    Some(image::Handle::from_rgba(side as u32, side as u32, pixels))
}

fn conversation_tag(conversation: Id) -> String {
    format!("conversation:{conversation}")
}

fn unread_total(chats: &[Chat]) -> u32 {
    chats.iter().filter(|chat| !chat.muted).map(|chat| chat.unread).sum()
}

/// What a refresh of the conversation list means for the desk: the new
/// total unread count across unmuted conversations, which conversation
/// notification tags to take back, and whether all Signal notifications
/// should clear (every notified chat or total unread just reached 0).
#[derive(Debug, PartialEq, Eq)]
struct UnreadDelta {
    total: u32,
    dismiss_tags: Vec<String>,
    dismiss_all: bool,
}

fn unread_delta(old: &[Chat], new: &[Chat], notified: &mut BTreeSet<Id>) -> UnreadDelta {
    let old_total = unread_total(old);
    let new_total = unread_total(new);
    let was_notified = !notified.is_empty();
    let mut dismiss_tags = Vec::new();
    for prev in old.iter().filter(|chat| !chat.muted && chat.unread > 0) {
        let still_unread = new
            .iter()
            .find(|chat| chat.id == prev.id)
            .is_some_and(|chat| !chat.muted && chat.unread > 0);
        if !still_unread {
            notified.remove(&prev.id);
            dismiss_tags.push(conversation_tag(prev.id));
        }
    }
    notified.retain(|&id| {
        let still_unread = new
            .iter()
            .find(|chat| chat.id == id)
            .is_some_and(|chat| !chat.muted && chat.unread > 0);
        if !still_unread {
            let tag = conversation_tag(id);
            if !dismiss_tags.contains(&tag) {
                dismiss_tags.push(tag);
            }
        }
        still_unread
    });
    let dismiss_all = (old_total > 0 && new_total == 0) || (was_notified && notified.is_empty());
    UnreadDelta { total: new_total, dismiss_tags, dismiss_all }
}

/// Tell the desk of a message; one card per conversation, the newest.
fn notify(conversation: Id, title: &str, text: &str) {
    let mut body: String = text.chars().take(240).collect();
    if body.len() < text.len() {
        body.push('…');
    }
    let note = AppNotification {
        id: String::new(),
        app_id: APP_ID.into(),
        source: "Signal".into(),
        title: title.to_owned(),
        body,
        tag: Some(conversation_tag(conversation)),
        tab_id: None,
        url: None,
    };
    if let Some(Ok(mut bus)) = sola_kit::app::try_bus().map(|b| b.lock()) {
        let _ = bus.emit(Topic::AppNotification(note));
    }
}

/// Ask the shell to take back Signal's live cards and menubar light.
fn dismiss_notification(tag: Option<String>) {
    if let Some(Ok(mut bus)) = sola_kit::app::try_bus().map(|b| b.lock()) {
        let _ = bus.emit(Topic::NotificationDismiss(NotificationDismiss { app_id: APP_ID.into(), tag }));
    }
}

/// Read the clipboard from the compositor's side: iced's own reads text
/// only, and a picture is what is often there.
fn paste() -> Task<Msg> {
    Task::perform(
        async { tokio::task::spawn_blocking(sola_kit::clipboard::read_offer).await.unwrap_or(Offer::Empty) },
        Msg::Pasted,
    )
}

/// Where pasted pictures wait to be sent; a sent one is copied beside the
/// store as any file is.
fn pasted_dir() -> PathBuf {
    crate::store::Store::files_dir().join("pasted")
}

/// A pasted picture as a file of its own, named as it will be sent.
fn keep_pasted(bytes: &[u8], filename: &str) -> std::io::Result<PathBuf> {
    let extension = std::path::Path::new(filename).extension().and_then(|e| e.to_str()).unwrap_or("png");
    let dir = pasted_dir().join(uuid::Uuid::new_v4().to_string());
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(format!("image.{extension}"));
    std::fs::write(&path, bytes)?;
    Ok(path)
}

/// Active typing indicators across conversations.
///
/// Signal clients send `STOPPED` after a brief pause (3 s on Android/iOS) even
/// while the sender is still composing, and only refresh `STARTED` every 10 s.
/// Ignoring `STOPPED` and holding the indicator until a message arrives or
/// `TYPING` elapses keeps it steady instead of blinking on and off mid-message.
#[derive(Default)]
struct TypingState {
    entries: Vec<(Id, Id, String, Instant)>,
}

impl TypingState {
    fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn clear(&mut self) {
        self.entries.clear();
    }

    fn on_typing(&mut self, conversation: Id, sender: Id, who: String, started: bool, now: Instant) {
        if !started {
            return;
        }
        if let Some(entry) = self.entries.iter_mut().find(|(c, s, ..)| *c == conversation && *s == sender) {
            entry.2 = who;
            entry.3 = now;
        } else {
            self.entries.push((conversation, sender, who, now));
        }
    }

    fn on_arrived(&mut self, conversation: Id, sender: Id) {
        self.entries.retain(|(c, s, ..)| !(*c == conversation && *s == sender));
    }

    fn expire(&mut self, now: Instant) {
        self.entries.retain(|(_, _, _, at)| now.saturating_duration_since(*at) < TYPING);
    }

    fn label(&self, conversation: Id) -> Option<String> {
        let names: Vec<&str> = self
            .entries
            .iter()
            .filter(|(c, ..)| *c == conversation)
            .map(|(_, _, name, _)| name.as_str())
            .collect();
        match names.as_slice() {
            [] => None,
            [one] => Some(format!("{one} is typing…")),
            [a, b] => Some(format!("{a} and {b} are typing…")),
            [a, b, rest @ ..] => {
                let more = rest.len();
                let noun = if more == 1 { "other" } else { "others" };
                Some(format!("{a}, {b}, and {more} {noun} are typing…"))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typing_stays_steady_through_pauses_and_clears_on_arrival_or_expiry() {
        let t0 = Instant::now();
        let mut typing = TypingState::default();

        typing.on_typing(1, 10, "Ada".into(), true, t0);
        assert_eq!(typing.label(1).as_deref(), Some("Ada is typing…"));
        assert_eq!(typing.label(2), None);

        // Signal sends STOPPED after a 3-second pause; keep showing it.
        typing.on_typing(1, 10, "Ada".into(), false, t0 + Duration::from_secs(3));
        assert_eq!(typing.label(1).as_deref(), Some("Ada is typing…"));

        // Still shown past the old 6 s timeout and across Signal's 10 s refresh.
        typing.expire(t0 + Duration::from_secs(9));
        assert_eq!(typing.label(1).as_deref(), Some("Ada is typing…"));
        typing.on_typing(1, 10, "Ada".into(), true, t0 + Duration::from_secs(10));
        typing.expire(t0 + Duration::from_secs(35));
        assert_eq!(typing.label(1).as_deref(), Some("Ada is typing…"));

        // A second person in a group joins; arriving message clears only the sender.
        typing.on_typing(1, 11, "Grace".into(), true, t0 + Duration::from_secs(12));
        assert_eq!(typing.label(1).as_deref(), Some("Ada and Grace are typing…"));
        typing.on_typing(1, 12, "Linus".into(), true, t0 + Duration::from_secs(13));
        assert_eq!(typing.label(1).as_deref(), Some("Ada, Grace, and 1 other are typing…"));

        typing.on_arrived(1, 10);
        assert_eq!(typing.label(1).as_deref(), Some("Grace and Linus are typing…"));

        // Quietly expires after TYPING without further STARTED signals.
        typing.expire(t0 + Duration::from_secs(43));
        assert!(typing.is_empty());
        assert_eq!(typing.label(1), None);
    }

    fn chat(id: Id, unread: u32, muted: bool) -> Chat {
        Chat {
            id,
            recipient: Some(id),
            group: false,
            title: format!("Chat {id}"),
            own_name: None,
            last_activity: 1,
            unread,
            muted,
            expire_timer: 0,
            draft: String::new(),
            preview: String::new(),
            preview_outgoing: false,
            member_count: 0,
            pending_count: 0,
        }
    }

    #[test]
    fn unread_delta_tracks_remote_reads_and_partial_clears() {
        let mut notified = BTreeSet::new();
        // Boot with 2 unread in chat 1 (plus muted chat 9, ignored).
        let boot = vec![chat(1, 2, false), chat(9, 5, true)];
        let d = unread_delta(&[], &boot, &mut notified);
        assert_eq!(d, UnreadDelta { total: 2, dismiss_tags: vec![], dismiss_all: false });

        // New message arrives in chat 2 while unfocused.
        notified.insert(2);
        let with_new = vec![chat(1, 2, false), chat(2, 1, false), chat(9, 5, true)];
        let d = unread_delta(&boot, &with_new, &mut notified);
        assert_eq!(d, UnreadDelta { total: 3, dismiss_tags: vec![], dismiss_all: false });

        // Another new message arrives in chat 3 while still unfocused.
        notified.insert(3);
        let with_two = vec![chat(1, 2, false), chat(2, 1, false), chat(3, 1, false)];
        let d = unread_delta(&with_new, &with_two, &mut notified);
        assert_eq!(d, UnreadDelta { total: 4, dismiss_tags: vec![], dismiss_all: false });

        // Chat 2 is read on another device: dismiss only chat 2 (chat 3 still notified).
        let read_two = vec![chat(1, 2, false), chat(2, 0, false), chat(3, 1, false)];
        let d = unread_delta(&with_two, &read_two, &mut notified);
        assert_eq!(
            d,
            UnreadDelta {
                total: 3,
                dismiss_tags: vec!["conversation:2".into()],
                dismiss_all: false,
            }
        );
        assert_eq!(notified, BTreeSet::from([3]));

        // Chat 3 is also read on another device: every notified chat is clear,
        // so dismiss_all clears the accent light while chat 1 keeps total = 2.
        let read_three = vec![chat(1, 2, false), chat(2, 0, false), chat(3, 0, false)];
        let d = unread_delta(&read_two, &read_three, &mut notified);
        assert_eq!(
            d,
            UnreadDelta {
                total: 2,
                dismiss_tags: vec!["conversation:3".into()],
                dismiss_all: true,
            }
        );
        assert!(notified.is_empty());

        // Reading chat 1 (or muting it) drops total to 0 and emits dismiss_all.
        let all_clear = vec![chat(1, 0, false), chat(2, 0, false), chat(3, 0, false)];
        let d = unread_delta(&read_three, &all_clear, &mut notified);
        assert_eq!(
            d,
            UnreadDelta {
                total: 0,
                dismiss_tags: vec!["conversation:1".into()],
                dismiss_all: true,
            }
        );
    }
}
