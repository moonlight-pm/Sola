//! sola-projects (Projects) — project / tab rail + agent-aware PTYs.
//!
//! Persist + spawn: catalog on disk, siblings under `.worktrees/`.
//! Grok + Codex hooks, OSC 9999, process-tree. Calls on sola-call owner `projects`.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use iced::widget::{canvas, column, container, mouse_area, stack};
use iced::{Element, Event, Length, Subscription, Task, Theme};
use iced::{event, keyboard, window};

use sola_bus::Message;
use sola_bus::topics::{
    AgentIslandAction, AppNotification, IslandAction, MenuActionPayload, Topic,
    TopicKind,
};
use sola_kit::app::{
    BusSetup, apply_theme_update, bus, bus_subscription, is_self_quit, startup,
};
use sola_core::window_label::{this_host, WindowLabel};
use sola_kit::fonts;
use sola_kit::scope;
use sola_kit::theme::{Atoms, atoms_from_bus_theme, default_theme};
use sola_terminal::emulator::{self, Emulator, Listener};
use sola_terminal::input::{self, Mods};
use sola_terminal::pty::PtyBackend;
use sola_terminal::state::{self as term_state, PaneRuntime};
use sola_terminal::term_view::{self, CellMetrics, Palette};
use sola_terminal::{desk, extkeys, links, remote as rtmux, tmux};

mod bar;
mod calls;
mod cards;
mod catalog;
mod cli;
mod dropdown;
mod gauges;
mod hooks;
mod instance;
mod islands;
mod link;
mod machine;
mod menu;
mod navigator;
mod paths;
mod presence;
mod records;
mod remote;
mod sessions;
mod spawn;
mod stats;
mod status;
mod windows;

use machine::Machine;

const APP_ID: &str = "sola-projects";
const WINDOW_TITLE: &str = "Projects";

fn now_millis() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

const TMUX_SOCKET: &str = sola_core::project_sessions::SOCKET;
const TMUX_UNIT: &str = "sola-ws-tmux.service";
const TMUX_PREFIX: &str = sola_core::project_sessions::PREFIX;
/// Started with no project open, Projects waits this long for one, then
/// quits.
const IDLE_QUIT_AFTER: Duration = Duration::from_secs(20);
/// A remote pane's ssh that ran less than this and ended with its session
/// alive is not reattached on its own (it would only end again).
const REMOTE_REATTACH_AFTER: Duration = Duration::from_secs(5);

/// At boot, how long `--restore` waits for the tmux server, and for the
/// desk's Wayland socket (it restores without one after that).
const RESTORE_SERVER_WAIT: Duration = Duration::from_secs(30);
const RESTORE_DESK_WAIT: Duration = Duration::from_secs(15);

/// Projects' tmux server is up (`-N`: asking never starts one).
fn tmux_server_up() -> bool {
    std::process::Command::new("tmux")
        .args(["-L", TMUX_SOCKET, "-N", "show-options", "-gv", "exit-empty"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// What the terminal sends for Ctrl+V.
const CTRL_V: u8 = 0x16;
const DEFAULT_COLS: u16 = 80;
/// A window's size before it reports one.
const DEFAULT_WINDOW: iced::Size = iced::Size::new(1100.0, 720.0);
const DEFAULT_ROWS: u16 = 24;

fn main() -> iced::Result {
    // At boot, with no desk: bring this computer's sessions back, then go
    // ([`records`]). Before `startup`, which waits for Wayland.
    if std::env::args().any(|a| a == "--restore") {
        sola_core::log::init(APP_ID);
        tmux::configure(TMUX_SOCKET, TMUX_UNIT, TMUX_PREFIX);
        // PID 1 starts the server (`svc:sola-tmux-ws`) as it starts this:
        // wait for it, and never start one of our own.
        let deadline = Instant::now() + RESTORE_SERVER_WAIT;
        while !tmux_server_up() {
            if Instant::now() > deadline {
                tracing::error!("no sola-ws tmux server after 30 s; nothing restored");
                std::process::exit(1);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let how = records::Restore {
            no_server: true,
            // The desk, if it is coming (the seat may be the console's).
            env: records::desk_env(RESTORE_DESK_WAIT),
        };
        let made = records::restore(&Machine::Local, &how);
        tracing::info!(count = made.len(), env = ?how.env, "restored sessions at boot");
        return Ok(());
    }
    startup(APP_ID);

    // One Projects: a second launch asks the running one to show its
    // project. Before tmux: the helpers below act on the running one's
    // server.
    if !instance::claim() {
        BusSetup::new(APP_ID).install();
        if let Ok(mut client) = bus().lock() {
            if let Err(e) = client.emit(Topic::MenuAction(MenuActionPayload {
                app_id: APP_ID.into(),
                action_id: instance::RAISE.into(),
            })) {
                tracing::warn!("asking the running Projects to show itself failed: {e:?}");
            }
        }
        return Ok(());
    }

    // Must precede any tmux helper — do not share sola-terminal's server.
    tmux::configure(TMUX_SOCKET, TMUX_UNIT, TMUX_PREFIX);
    tmux::cleanup_stale_socket();
    tmux::kill_orphaned_clients();
    tmux::ensure_server_running();
    tmux::reload_config();

    BusSetup::new(APP_ID)
        .subscribe(&[
            TopicKind::Theme,
            TopicKind::IdleFade,
            TopicKind::MenuAction,
            TopicKind::CloseApp,
            TopicKind::Windows,
            TopicKind::WindowPlace,
            TopicKind::CloseTab,
            TopicKind::NotificationActivate,
            TopicKind::AgentIslandAction,
        ])
        .calls(calls::OWNER, calls::methods())
        .install();

    // A window per project: each is a tab in the shell's tab bar.
    iced::daemon(App::boot, App::update, App::view)
        .title(App::title)
        .subscription(App::subscription)
        .theme(App::theme)
        .default_font(fonts::mono())
        // Its meshes are straight lines and rectangles; a 4× target the size
        // of the largest window it has had would be ~200 MiB of VRAM.
        .antialiasing(false)
        .run()
}

struct App {
    projects: Vec<catalog::Project>,
    tabs: Vec<catalog::Tab>,
    selected: String,
    focused: String,
    runtimes: HashMap<String, PaneRuntime>,
    /// Last applied grid per pane. Skip TIOCSWINSZ when a divider drag
    /// has not changed cols/rows (same as sola-terminal).
    pane_grids: HashMap<String, (u16, u16)>,
    theme: Theme,
    palette: Palette,
    metrics: CellMetrics,
    cursor_on: bool,
    keyboard_mods: keyboard::Modifiers,
    keys_held_mods: keyboard::Modifiers,
    float: sola_kit::FloatState,
    /// A window per session, each a tab in the shell's tab bar.
    windows: windows::SessionWindows,
    pane_status: HashMap<String, status::PaneStatus>,
    /// Previous pane id if we renamed a *path-matched* orphan onto `ws-main`.
    adopted_from: Option<String>,
    spawn: cards::SpawnDraft,
    /// Navigator windows' state ([`navigator`]).
    navigators: HashMap<window::Id, navigator::Navigator>,
    /// The navigator that asked for a project: closed once its session's
    /// window is up.
    nav_handoff: Option<window::Id>,
    end: cards::EndDraft,
    /// One of the app's windows has keyboard focus (desk cards wait).
    window_focused: bool,
    /// The desk is idle and fading (`Topic::IdleFade`): a focused tab is
    /// not being looked at, so its session's island shows.
    idle_fading: bool,
    pending_waits: Vec<PendingWait>,
    /// What each session needs from you: its island in the top row.
    islands: islands::Islands,
    /// Panes on another computer whose ssh ended with their session out
    /// of reach, and why. Their tab says so and offers to reconnect.
    remote_down: HashMap<String, String>,
    /// Each host's link ([`link`]).
    links: HashMap<String, link::Link>,
    /// The agent and agent session last written to each session's record
    /// ([`records`]): a hook that says otherwise rewrites it.
    recorded: HashMap<String, (Option<String>, Option<String>)>,
    /// Remote panes waiting for their link to attach.
    remote_pending: HashSet<String>,
    /// Hosts whose link is up and whose sessions are still coming back.
    remote_restoring: HashSet<String>,
    /// Hosts whose status tick is out, and when each last went out.
    remote_busy: HashSet<String>,
    remote_ticked: HashMap<String, Instant>,
    /// This computer's status tick is out.
    local_busy: bool,
    /// The desk menu open on a session's pane.
    desk: desk::PaneMenu,
    /// Sessions whose drop-down terminal shows ([`dropdown`]).
    drops: HashSet<String>,
    /// In-flight tmux history fetches per pane, holding any upward scroll
    /// lines that could not yet be applied while the local grid was empty.
    history_pending: HashMap<String, i32>,
}

struct PendingWait {
    pane: String,
    want: status::AgentStatus,
    fresh: bool,
    armed: bool,
    reply: sola_call::ReplyTx,
    deadline: Instant,
}

/// What a navigator window hears.
#[derive(Debug, Clone)]
enum NavMsg {
    Query(String),
    Pick(usize),
    /// A host's `~/Projects`, listed over ssh.
    Listed(String, Result<navigator::hosts::Listing, String>),
    /// A new folder made (its path, its host), or why not.
    Made(Result<(PathBuf, Option<String>), String>),
}

#[derive(Debug, Clone)]
enum Msg {
    Bus(Arc<Message>),
    PtyOutput(String),
    PtyExit(String),
    Title(String, String),
    Input(iced::Event),
    SelectionChanged,
    Scrolled(String),
    /// The wheel left the bottom of a session's pane: its scrollback comes
    /// again from tmux, which keeps it whole ([`sola_terminal::history`]).
    /// Carries upward scroll lines still unapplied when the local grid had
    /// too little history.
    History(String, i32),
    HistoryFetched(String, Result<Arc<sola_terminal::history::History>, String>),
    OpenUrl(String),
    WheelToPty(String, Vec<u8>),
    /// Left-button reports for the program in a pane.
    MouseToPty(String, Vec<u8>),
    Pasted(Option<String>),
    /// Whether the clipboard holds a picture, for this pane's agent.
    PasteImage(String, bool),
    /// A right-click on a pane (its id, the point in its window): the desk
    /// menu.
    DeskMenu(String, iced::Point),
    /// The desk menu's Paste: the clipboard's text for the pane.
    DeskPaste(String, Option<String>),
    /// A vault value redeemed for the pane: typed into its session.
    DeskInsert(
        String,
        Result<sola_kit::desk_menu::Secret, sola_kit::desk_menu::VaultError>,
    ),
    BlinkTick,
    Window(window::Id, window::Event),
    TitleDrag(window::Id),
    TitleResize(window::Id, window::Direction),
    TitleClose(window::Id),
    DismissDialog,
    SpawnName(String),
    Spawn,
    /// A navigator window's field, rows and answers ([`navigator`]).
    Nav(window::Id, NavMsg),
    /// The End Session card's End Session.
    EndConfirmed,
    /// `session.end`: end the session once the reply is out.
    EndSession(String),
    RestartShell(String),
    /// The bar's terminal button: show or hide the session's drop-down
    /// ([`dropdown`]).
    DropDown(String),
    PaneFocused(String),
    Ignore,
    Hook(hooks::Incoming),
    /// Another computer (or this one) looked at session `pane` (its id on
    /// `host`): its island goes here too.
    Seen {
        host: Option<String>,
        pane: String,
    },
    Osc(String, sola_terminal::osc9999::OscStatus),
    PresenceTick,
    Call(sola_call::Incoming),
    /// The start's wait for a project is over: quit if none opened.
    QuitIfIdle,
    /// A remote pane's ssh ended: is its session there (`Ok(true)`), gone
    /// (`Ok(false)`), or out of reach (`Err`)? `lived` is how long the
    /// ssh ran.
    RemoteExited {
        pane: String,
        state: Result<bool, String>,
        lived: Duration,
    },
    /// A host's link came up, failed, or ended ([`link`]).
    Link(link::LinkEvent),
    /// This computer's status tick: each pane as it was and is ([`remote`]).
    LocalTick(Vec<(String, status::PaneStatus, status::PaneStatus)>),
    /// A host's status tick: each pane as it was and is ([`remote`]).
    RemoteTick {
        host: String,
        panes: Vec<(String, status::PaneStatus, status::PaneStatus)>,
    },
    /// A host's sessions, listed for opening project `project` there.
    HostSessions {
        project: String,
        found: Result<Vec<sessions::HostSession>, String>,
        /// Open this session alone (its id there), not all of them.
        only: Option<String>,
    },
    /// A host's sessions a reboot took are back ([`records::restore_linked`]).
    HostRestored {
        host: String,
        made: Vec<String>,
    },
    /// A resumable remote pane's attach, planned off the UI thread.
    RemoteAttach {
        pane: String,
        exec: Vec<String>,
    },
    /// `session.exec` on a remote session: is it alive there?
    RemoteExec {
        tab: String,
        pane: String,
        agent: String,
        prompt: Option<String>,
        reply: sola_call::ReplyTx,
        alive: Result<bool, String>,
    },
    /// Whether a remote project's root is a git checkout.
    RemoteKind {
        tab: String,
        git: bool,
    },
}

/// PTY taken off the iced state so `tmux kill-session` / `git worktree remove`
/// can run off the UI thread. `close()` matches [`App::teardown_pane`].
struct DetachedPane {
    backend: Option<PtyBackend>,
    session: String,
    /// The computer its session is on, when it is not this one.
    host: Option<String>,
}

impl DetachedPane {
    /// Ended on purpose: its record goes too, so a reboot does not bring
    /// it back ([`records`]).
    fn forget_record(&self) {
        let id = self.session.strip_prefix(TMUX_PREFIX).unwrap_or(&self.session);
        records::remove(self.host.as_deref(), id);
    }

    /// [`Self::close`], waiting until a remote session is gone too (call it
    /// off the UI thread).
    fn close_blocking(self) {
        self.forget_record();
        match self.host.clone() {
            None => self.close(),
            Some(host) => {
                let session = self.session.clone();
                if let Some(backend) = self.backend {
                    backend.close();
                }
                rtmux::kill_session(&host, &session);
            }
        }
    }

    fn close(self) {
        if let Some(backend) = self.backend {
            backend.close();
            return;
        }
        match self.host {
            None => tmux::kill_session(&self.session),
            Some(host) => {
                let session = self.session;
                std::thread::spawn(move || rtmux::kill_session(&host, &session));
            }
        }
    }
}

/// End `panes`' sessions off the UI thread (`tmux kill-session` here, or
/// over ssh on its computer).
fn close_io_task(panes: Vec<DetachedPane>, tab_id: String) -> Task<Msg> {
    Task::perform(
        async move {
            if let Err(e) = tokio::task::spawn_blocking(move || {
                for pane in panes {
                    pane.close_blocking();
                }
            })
            .await
            {
                tracing::error!(%e, tab = %tab_id, "session teardown worker panicked");
            }
        },
        |()| Msg::Ignore,
    )
}

/// [`App::resume_argv`] for a pane's status on `m`: its Grok or Claude
/// session or its Antigravity conversation, if that is still on disk there.
fn resume_argv_on(m: &Machine, st: &status::PaneStatus) -> Option<Vec<String>> {
    let sid = st.resume_session_id()?;
    if st.is_grok() {
        if !status::grok_session_exists(m, sid) {
            tracing::warn!(session = %sid, "stored grok session not on disk; starting a shell");
            return None;
        }
        return Some(cli::grok_resume_argv(sid));
    }
    if st.is_claude() {
        if !status::claude_session_exists(m, sid) {
            tracing::warn!(session = %sid, "stored claude session not on disk; starting a shell");
            return None;
        }
        return Some(cli::claude_resume_argv(sid));
    }
    if st.is_agy() {
        if !status::agy_conversation_exists(m, sid) {
            tracing::warn!(conversation = %sid, "stored agy conversation not on disk; starting a shell");
            return None;
        }
        return Some(cli::agy_resume_argv(sid));
    }
    None
}

/// A session [`App::plan_tab`] checked, to be added.
#[derive(Debug, Clone)]
struct NewTab {
    tab: catalog::Tab,
    select: bool,
}

/// Ask `host` whether remote pane `pane`'s session lives, off the UI
/// thread (ssh may take its connect timeout).
fn remote_exit_task(pane: String, host: String, lived: Duration) -> Task<Msg> {
    let session = catalog::session_name(&pane);
    Task::perform(
        async move {
            tokio::task::spawn_blocking(move || rtmux::session_state(&host, &session))
                .await
                .unwrap_or_else(|e| Err(format!("session check panicked: {e}")))
        },
        move |state| Msg::RemoteExited {
            pane: pane.clone(),
            state,
            lived,
        },
    )
}

impl App {
    fn boot() -> (Self, Task<Msg>) {
        hooks::start();
        let _ = sola_terminal::osc9999::sender();
        let catalog = catalog::load();
        let selected = catalog
            .selected
            .clone()
            .filter(|id| catalog.tabs.iter().any(|w| w.id == *id))
            .or_else(|| catalog.tabs.first().map(|w| w.id.clone()))
            .unwrap_or_default();
        let adopted_from = catalog
            .tabs
            .iter()
            .find(|w| w.id == catalog::LIVE_ID)
            .and_then(|w| {
                let claimed: HashSet<String> =
                    catalog.tabs.iter().map(|x| x.id.clone()).collect();
                catalog::adopt_orphan_session(&w.path, &claimed)
            });
        let mut pane_status = HashMap::new();
        for ws in &catalog.tabs {
            // By its key alone: a bare id here is this computer's session
            // (`ws-main@novus` is not this computer's `ws-main`).
            if let Some(st) = status::hydrate(&ws.id) {
                pane_status.insert(ws.id.clone(), st);
            }
        }
        let focused = selected.clone();
        let mut app = Self {
            projects: catalog.projects,
            tabs: catalog.tabs,
            selected: selected.clone(),
            focused,
            runtimes: HashMap::new(),
            pane_grids: HashMap::new(),
            theme: default_theme(),
            palette: Palette::from_kit_theme(&Atoms::default()),
            metrics: CellMetrics::for_font(15.0, fonts::mono_metrics()),
            cursor_on: true,
            keyboard_mods: keyboard::Modifiers::empty(),
            keys_held_mods: keyboard::Modifiers::empty(),
            float: sola_kit::FloatState::new(APP_ID),
            windows: windows::SessionWindows::new(APP_ID),
            pane_status,
            adopted_from,
            spawn: cards::SpawnDraft::default(),
            navigators: HashMap::new(),
            nav_handoff: None,
            end: cards::EndDraft::default(),
            window_focused: true,
            idle_fading: false,
            pending_waits: Vec::new(),
            islands: islands::Islands::default(),
            remote_down: HashMap::new(),
            links: HashMap::new(),
            recorded: HashMap::new(),
            remote_pending: HashSet::new(),
            remote_restoring: HashSet::new(),
            remote_busy: HashSet::new(),
            remote_ticked: HashMap::new(),
            local_busy: false,
            desk: desk::PaneMenu::default(),
            drops: HashSet::new(),
            history_pending: HashMap::new(),
        };
        app.link_hosts();
        app.sync_all_rows();
        // This computer's sessions that a reboot took, back before the
        // windows attach (one may be another computer's, not open here).
        let how = records::Restore {
            no_server: false,
            env: records::desk_env(Duration::ZERO),
        };
        let made = records::restore(&Machine::Local, &how);
        if !made.is_empty() {
            tracing::info!(count = made.len(), "restored sessions");
        }
        let windows = app.open_all_windows();
        // Nothing open: stay a moment for the launcher's `project.open`
        // (it starts Projects, then asks), then quit.
        let idle = if app.windows.is_empty() {
            Task::perform(tokio::time::sleep(IDLE_QUIT_AFTER), |_| Msg::QuitIfIdle)
        } else {
            Task::none()
        };
        (app, Task::batch([windows, idle]))
    }

    /// A session window's label: its project's folder, the session when
    /// it is not the project's main one (its title, else its name), and
    /// the computer it runs on. The shell's bar draws the parts apart, and
    /// leaves this computer unnamed (Joshua, 2026-11-08: "lets not put the
    /// machine name if the session is the current machine").
    fn label(&self, window: window::Id) -> Option<WindowLabel> {
        let tab = self.tab_for_pane(self.windows.tab_of(window)?)?;
        let p = catalog::find_project(&self.projects, &tab.project_id)?;
        let session = (!catalog::is_main(tab))
            .then(|| tab.title.clone().unwrap_or_else(|| tab.name.clone()));
        Some(WindowLabel {
            project: catalog::island_name(p).to_string(),
            session,
            host: p.host.clone().unwrap_or_else(|| this_host().to_string()),
        })
    }

    /// A project window's title (its tab in the shell's bar): its
    /// [`Self::label`] as [`WindowLabel::title`] writes it.
    fn title(&self, window: window::Id) -> String {
        self.label(window)
            .map(|l| l.title())
            .unwrap_or_else(|| WINDOW_TITLE.into())
    }

    /// The name in a project window's own frame: the same parts as its tab.
    fn frame_title(&self, window: window::Id) -> String {
        self.label(window)
            .map(|l| l.shown())
            .unwrap_or_else(|| WINDOW_TITLE.into())
    }

    fn theme(&self, window: window::Id) -> Theme {
        sola_kit::theme_for(self.chrome(window), &self.theme)
    }

    /// How to frame `window`: tiled, floating, or bare in Cinema.
    fn chrome(&self, window: window::Id) -> sola_kit::Chrome {
        self.windows
            .river_id(window)
            .map_or(sola_kit::Chrome::Tiled, |id| self.float.chrome(id))
    }

    fn subscription(&self) -> Subscription<Msg> {
        Subscription::batch([
            bus_subscription().map(Msg::Bus),
            emulator::output_subscription().map(Msg::PtyOutput),
            emulator::exit_subscription().map(Msg::PtyExit),
            emulator::title_subscription().map(|(id, t)| Msg::Title(id, t)),
            hooks::subscription().map(|e| match e {
                hooks::Event::Hook(incoming) => Msg::Hook(incoming),
                hooks::Event::Seen { host, pane } => Msg::Seen { host, pane },
            }),
            link::subscription().map(Msg::Link),
            sola_kit::call_subscription().map(Msg::Call),
            sola_terminal::osc9999::subscription().map(|(id, payload)| Msg::Osc(id, payload)),
            iced::time::every(Duration::from_secs(1)).map(|_| Msg::PresenceTick),
            window::events().map(|(id, e)| Msg::Window(id, e)),
            event::listen_with(|ev, status, _| match &ev {
                Event::Keyboard(_) => Some(Msg::Input(ev.clone())),
                // Mouse is handled by TermView / sidebar / the split-drag
                // sub below. Mapping ignored motion to Input presented the
                // whole window on every pixel (`on_input` ignores mouse).
                Event::Mouse(_) => None,
                _ if matches!(status, iced::event::Status::Ignored) => Some(Msg::Input(ev.clone())),
                _ => None,
            }),
            iced::time::every(Duration::from_millis(530)).map(|_| Msg::BlinkTick),
        ])
    }

    fn update(&mut self, msg: Msg) -> Task<Msg> {
        self.touch_for(&msg);
        let task = self.update_msg(msg);
        self.windows.publish_activity(&self.tabs);
        self.sync_islands();
        task
    }

    /// The busy messages say which windows they change, so the others are
    /// not rebuilt and redrawn for them ([`scope`]). A message not named here
    /// changes every window; only what is sure of its reach belongs here.
    /// Keys say so in [`Self::on_input`], ticks in [`Self::apply_tick`].
    fn touch_for(&self, msg: &Msg) {
        match msg {
            Msg::PtyOutput(id)
            | Msg::Scrolled(id)
            | Msg::History(id, _)
            | Msg::HistoryFetched(id, _)
            | Msg::MouseToPty(id, _) => self.touch_pane(id),
            Msg::Osc(id, _) => self.touch_pane(&self.resolve_pane(id).unwrap_or_default()),
            Msg::Hook(incoming) => {
                self.touch_pane(&self.resolve_hook_pane(incoming).unwrap_or_default())
            }
            Msg::BlinkTick | Msg::SelectionChanged => self.touch_pane(&self.focused),
            Msg::SpawnName(_) => {
                if let Some(window) = self.windows.focused {
                    scope::touch(window);
                }
            }
            Msg::Nav(window, NavMsg::Query(_)) => scope::touch(*window),
            Msg::PresenceTick
            | Msg::LocalTick(_)
            | Msg::RemoteTick { .. }
            | Msg::Seen { .. }
            | Msg::Title(..)
            | Msg::PasteImage(..)
            | Msg::WheelToPty(..) => scope::touch_none(),
            _ => {}
        }
    }

    /// The message changes what session `pane`'s window shows, and no other.
    /// A hidden drop-down changes none.
    fn touch_pane(&self, pane: &str) {
        let tab = match dropdown::tab_of(pane) {
            Some(tab) if !self.drops.contains(tab) => return scope::touch_none(),
            Some(tab) => tab,
            None => pane,
        };
        match self.windows.window_of(tab) {
            Some(window) => scope::touch(window),
            None => scope::touch_none(),
        }
    }

    fn update_msg(&mut self, msg: Msg) -> Task<Msg> {
        match msg {
            Msg::Bus(m) => self.on_bus(&m),
            Msg::Window(id, event) => self.on_window(id, event),
            Msg::TitleDrag(id) => sola_kit::drag(Some(id)),
            Msg::TitleResize(id, dir) => sola_kit::drag_resize(Some(id), dir),
            Msg::TitleClose(id) => self.close_window(id),
            Msg::Ignore => Task::none(),
            Msg::Call(incoming) => self.on_call(incoming),
            Msg::Hook(incoming) => {
                let Some(id) = self.resolve_hook_pane(&incoming) else {
                    tracing::debug!(
                        pane = %incoming.pane_id,
                        cwd = ?incoming.cwd,
                        session = ?incoming.mapped.session_id,
                        "hook for unknown pane"
                    );
                    return Task::none();
                };
                // A status line's gauges: the bar's. Nothing else, but
                // that a tool waits on your confirmation (Antigravity's).
                if let Some(gauges) = incoming.gauges.clone() {
                    let st = self.pane_status.entry(id.clone()).or_default();
                    if st.gauges != gauges {
                        st.gauges = gauges;
                        self.sync_row(&id);
                    }
                    if incoming.mapped.status.is_none() {
                        return Task::none();
                    }
                }
                self.islands.note_hook(&id, incoming.ask.clone());
                let prev = self
                    .pane_status
                    .get(&id)
                    .map(|s| s.status)
                    .unwrap_or_default();
                let st = self.pane_status.entry(id.clone()).or_default();
                st.apply_hook(&incoming);
                let owner = (st.agent.clone(), st.owner_session.clone());
                let owner_changed =
                    owner.1.is_some() && self.recorded.get(&id) != Some(&owner);
                // The transcript's own count comes with the next tick: a
                // transcript can be tens of MB, too long to read here.
                if incoming.mapped.compacted && st.compaction_count == 0 {
                    st.compaction_count = 1;
                }
                let now = st.status;
                let unconfirmed = st.restored_unconfirmed;
                status::persist_all(&self.pane_status);
                // Its agent's session is what a reboot resumes.
                if owner_changed {
                    self.save_record(&id, true);
                    self.recorded.insert(id.clone(), owner);
                }
                self.sync_row(&id);
                self.maybe_toast_status(&id, prev, now, unconfirmed);
                self.flush_waits();
                Task::none()
            }
            Msg::Seen { host, pane } => {
                let key = catalog::key_for(&pane, host.as_deref());
                self.islands.let_go(&key);
                Task::none()
            }
            Msg::Osc(id, payload) => {
                if let Some(id) = self.resolve_pane(&id) {
                    let prev = self
                        .pane_status
                        .get(&id)
                        .map(|s| s.status)
                        .unwrap_or_default();
                    let st = self.pane_status.entry(id.clone()).or_default();
                    st.apply_osc(&payload);
                    let now = st.status;
                    let unconfirmed = st.restored_unconfirmed;
                    status::persist_all(&self.pane_status);
                    self.sync_row(&id);
                    self.maybe_toast_status(&id, prev, now, unconfirmed);
                    self.flush_waits();
                }
                Task::none()
            }
            Msg::PresenceTick => {
                // A wait's deadline does not depend on a tick coming back.
                self.flush_waits();
                let local = self.local_tick();
                Task::batch([local, self.remote_ticks()])
            }
            Msg::LocalTick(panes) => {
                self.on_local_tick(panes);
                Task::none()
            }
            Msg::PaneFocused(pane_id) => {
                // Hover focuses for typing. It must not spawn a shell —
                // only the Start new shell button attaches a missing PTY.
                // Only in the window keys go to: hovering a session in
                // another window must not take the keyboard.
                if self.windows.focused.is_some()
                    && self.windows.window_of(&pane_id) == self.windows.focused
                {
                    self.set_focus(&pane_id);
                }
                Task::none()
            }
            Msg::DismissDialog => {
                self.spawn = cards::SpawnDraft::default();
                self.end = cards::EndDraft::default();
                Task::none()
            }
            Msg::SpawnName(s) => {
                self.spawn.name = s;
                self.spawn.error = None;
                Task::none()
            }
            Msg::Spawn => self.spawn_sibling(),
            Msg::EndSession(id) => self.end_session(&id),
            Msg::EndConfirmed => match std::mem::take(&mut self.end).tab {
                Some(id) => self.end_session(&id),
                None => Task::none(),
            },
            Msg::Nav(window, m) => self.on_nav(window, m),
            Msg::RestartShell(id) => self.attach_pane(&id, &[]),
            Msg::DropDown(tab) => self.toggle_drop(&tab),
            Msg::PtyOutput(id) => {
                if let Some(rt) = self.runtimes.get(&id) {
                    rt.cache.clear();
                }
                Task::none()
            }
            Msg::PtyExit(id) if dropdown::tab_of(&id).is_some() => self.on_drop_exit(&id),
            Msg::PtyExit(id) => {
                tracing::info!(pane = %id, "pane PTY exited");
                // Drop the client without `close()` (plain Drop keeps tmux).
                let lived = self.runtimes.remove(&id).map(|rt| rt.backend.age());
                // Tab already dropped (CLI / hover / its project closed).
                // The session is being killed off-thread — do not
                // list-sessions or reattach.
                if self.tab_for_pane(&id).is_none() {
                    self.pane_status.remove(&id);
                    status::persist_all(&self.pane_status);
                    return Task::none();
                }
                if let Some(host) = self.tab_for_pane(&id).and_then(|w| w.host.clone()) {
                    return remote_exit_task(id, host, lived.unwrap_or_default());
                }
                let want = catalog::session_name(&id);
                let live = tmux::list_sessions().unwrap_or_default();
                if live.iter().any(|s| s == &want) {
                    tracing::info!(
                        pane = %id,
                        session = %want,
                        "tmux client exited; session lives, reattaching"
                    );
                    return self.attach_pane(&id, &[]);
                }
                if let Some(st) = self.pane_status.get_mut(&id) {
                    st.status = status::AgentStatus::Idle;
                    st.agent = None;
                    st.tool = None;
                    st.owner_session = None;
                }
                // Its shell ended here, its computer up: not coming back.
                records::remove(None, catalog::bare_id(&id));
                // Its window stays, offering Start new shell.
                self.pane_grids.remove(&id);
                self.sync_row(&id);
                status::persist_all(&self.pane_status);
                Task::none()
            }
            Msg::RemoteExited { pane, state, lived } => self.on_remote_exit(pane, state, lived),
            Msg::QuitIfIdle => {
                if self.windows.is_empty() {
                    tracing::info!("no project opened; quitting");
                    return iced::exit();
                }
                Task::none()
            }
            Msg::Link(ev) => self.on_link(ev),
            Msg::RemoteTick { host, panes } => self.on_remote_tick(host, panes),
            Msg::RemoteAttach { pane, exec } => self.attach_planned(&pane, exec),
            Msg::HostRestored { host, made } => self.on_host_restored(host, made),
            Msg::HostSessions { project, found, only } => self.on_host_sessions(&project, found, only),
            Msg::RemoteExec {
                tab,
                pane,
                agent,
                prompt,
                reply,
                alive,
            } => self.on_remote_exec(tab, pane, agent, prompt, reply, alive),
            Msg::RemoteKind { tab, git } => {
                if let Some(ws) = self.tabs.iter_mut().find(|w| w.id == tab) {
                    let kind = if git { catalog::Kind::Main } else { catalog::Kind::Folder };
                    if ws.kind != kind && ws.kind != catalog::Kind::Worktree {
                        ws.kind = kind;
                        self.persist_catalog();
                    }
                }
                Task::none()
            }
            Msg::Title(id, title) => {
                tracing::debug!(pane = %id, %title, "pane title");
                Task::none()
            }
            Msg::BlinkTick => {
                self.cursor_on = !self.cursor_on;
                Task::none()
            }
            Msg::Input(event) => self.on_input(event),
            Msg::SelectionChanged => {
                // In the session's pane or its drop-down.
                for pane in [self.focused.clone(), self.key_pane()] {
                    if let Some(rt) = self.runtimes.get(&pane) {
                        rt.cache.clear();
                    }
                }
                Task::none()
            }
            Msg::Scrolled(id) => {
                if let Some(rt) = self.runtimes.get(&id) {
                    if let Some(pending) = self.history_pending.get_mut(&id) {
                        if rt.emulator.term().lock().grid().display_offset() == 0 {
                            *pending = 0;
                        }
                    }
                    rt.cache.clear();
                }
                Task::none()
            }
            Msg::History(id, unapplied) => {
                let Some(rt) = self.runtimes.get(&id) else {
                    return Task::none();
                };
                rt.cache.clear();
                if let Some(pending) = self.history_pending.get_mut(&id) {
                    *pending = pending.saturating_add(unapplied);
                    return Task::none();
                }
                let cols = alacritty_terminal::grid::Dimensions::columns(rt.emulator.term().lock().grid());
                let tmux = match self.pane_tmux(&id) {
                    Ok(t) => t,
                    Err(e) => {
                        tracing::debug!(pane = %id, "no history from tmux: {e}");
                        return Task::none();
                    }
                };
                self.history_pending.insert(id.clone(), unapplied);
                Task::perform(
                    sola_terminal::history::fetch(cols, move || tmux.capture_history()),
                    move |got| Msg::HistoryFetched(id.clone(), got),
                )
            }
            Msg::HistoryFetched(id, got) => {
                let pending = self.history_pending.remove(&id).unwrap_or(0);
                match (got, self.runtimes.get(&id)) {
                    (Ok(history), Some(rt)) => {
                        let term = rt.emulator.term();
                        let mut guard = term.lock();
                        if history.replace(&mut guard) {
                            if pending > 0 {
                                guard.scroll_display(alacritty_terminal::grid::Scroll::Delta(pending));
                            }
                            rt.cache.clear();
                        }
                    }
                    (Err(e), _) => tracing::warn!(pane = %id, "history from tmux: {e}"),
                    (Ok(_), None) => {}
                }
                Task::none()
            }
            Msg::OpenUrl(uri) => {
                links::open_url(&uri);
                Task::none()
            }
            Msg::WheelToPty(id, bytes) => {
                if let Some(rt) = self.runtimes.get(&id) {
                    rt.backend.write(&bytes);
                }
                Task::none()
            }
            Msg::MouseToPty(id, bytes) => {
                if let Some(rt) = self.runtimes.get(&id) {
                    rt.backend.write(&bytes);
                    rt.cache.clear();
                }
                Task::none()
            }
            Msg::Pasted(text) => self.on_pasted(text),
            Msg::DeskMenu(pane, at) => {
                if let Some(rt) = self.runtimes.get(&pane) {
                    self.desk.open(&pane, at, &rt.emulator.term());
                }
                Task::none()
            }
            Msg::DeskPaste(pane, None) => self.paste_image(pane),
            Msg::DeskPaste(pane, Some(text)) => {
                if let Some(rt) = self.runtimes.get(&pane) {
                    let mode = { *rt.emulator.term().lock().mode() };
                    rt.backend.write(&input::paste(&text, mode));
                }
                Task::none()
            }
            Msg::PasteImage(pane, true) => {
                if let Some(rt) = self.runtimes.get(&pane) {
                    rt.backend.write(&[CTRL_V]);
                }
                Task::none()
            }
            Msg::PasteImage(_, false) => Task::none(),
            Msg::DeskInsert(pane, value) => {
                match (value, self.runtimes.get(&pane)) {
                    // As typed (a password prompt takes keys); lines as a paste.
                    (Ok(value), Some(rt)) => {
                        let mode = { *rt.emulator.term().lock().mode() };
                        rt.backend.write(&input::vault_value(value.as_str(), mode));
                    }
                    (Ok(_), None) => tracing::warn!(%pane, "desk menu: the pane went away"),
                    (Err(e), _) => {
                        tracing::warn!(%pane, code = ?e.code, "desk menu: the vault value did not come")
                    }
                }
                Task::none()
            }
        }
    }

    fn view(&self, window: window::Id) -> Element<'_, Msg> {
        if let Some(nav) = self.navigators.get(&window) {
            let body = container(navigator::view::view(nav, window, &self.open_here()))
                .width(Length::Fill)
                .height(Length::Fill)
                .style(|theme: &Theme| container::Style {
                    background: Some(theme.palette().background.into()),
                    ..container::Style::default()
                });
            return sola_kit::window_frame(
                self.chrome(window),
                self.frame_title(window),
                Msg::TitleDrag(window),
                Some(Msg::TitleClose(window)),
                move |dir| Msg::TitleResize(window, dir),
                body.into(),
            );
        }
        let session = self
            .windows
            .tab_of(window)
            .filter(|id| self.tabs.iter().any(|w| w.id == *id));
        let pane: Element<'_, Msg> = match session {
            Some(id) => self.render_leaf(id),
            None => cards::empty_pane(),
        };
        // Clipped: a terminal canvas paints outside its bounds (rows
        // above the top while a grid catches up with its size).
        let pane: Element<'_, Msg> = container(pane)
            .width(Length::Fill)
            .height(Length::Fill)
            .clip(true)
            .into();
        let bare = matches!(self.chrome(window), sola_kit::Chrome::Bare);
        let pane: Element<'_, Msg> = match session.and_then(|id| self.drop_view(id)) {
            Some(dropped) => stack![pane, dropped].into(),
            None => pane,
        };
        let body: Element<'_, Msg> = match session {
            Some(id) if !bare => {
                column![bar::view(self.pane_status.get(id), id, self.drops.contains(id)), pane]
                    .into()
            }
            _ => pane,
        };

        let body: Element<'_, Msg> = match (self.windows.focused == Some(window))
            .then(|| cards::overlay(&self.spawn, &self.end, &self.projects))
            .flatten()
        {
            Some(veil) => stack![body, veil].into(),
            None => body,
        };

        let bg = self.palette.bg;
        let framed = container(body)
            .width(Length::Fill)
            .height(Length::Fill)
            .style(move |_theme| container::Style {
                background: Some(bg.into()),
                ..container::Style::default()
            });

        sola_kit::window_frame(
            self.chrome(window),
            self.frame_title(window),
            Msg::TitleDrag(window),
            Some(Msg::TitleClose(window)),
            move |dir| Msg::TitleResize(window, dir),
            framed.into(),
        )
    }

    /// At start: a window for each session open here when Projects last
    /// ran (the selected one in front). One whose folder here is gone is
    /// forgotten; its session, if any, is left alone.
    fn open_all_windows(&mut self) -> Task<Msg> {
        let gone: Vec<String> = self
            .tabs
            .iter()
            .filter(|w| w.host.is_none() && !w.path.is_dir())
            .map(|w| w.id.clone())
            .collect();
        for id in &gone {
            tracing::info!(tab = %id, "its folder is gone; forgetting it");
            self.forget_tab(id);
        }
        let ids: Vec<String> = self.tabs.iter().map(|w| w.id.clone()).collect();
        let front = ids
            .iter()
            .find(|id| **id == self.selected)
            .or_else(|| ids.first())
            .cloned();
        let tasks: Vec<Task<Msg>> = ids
            .iter()
            .map(|id| self.open_window(id, front.as_deref() != Some(id.as_str())))
            .collect();
        Task::batch(tasks)
    }

    /// Open session `tab_id`'s window and attach it.
    fn open_window(&mut self, tab_id: &str, background: bool) -> Task<Msg> {
        if self.windows.has(tab_id) {
            return Task::none();
        }
        let open = self.windows.open(APP_ID, tab_id, None, background).map(|_| Msg::Ignore);
        let attach = self.attach_pane(tab_id, &[]);
        self.publish_menu();
        Task::batch([open, attach])
    }

    /// Close a session's window (its close dot, Close Window, the tab bar's
    /// stoplight, `project.close`): this computer stops watching it. The
    /// session keeps running where it is (Joshua, 2026-10-30: "We should
    /// have to deliberatly tell sessions to close") — End Session ends it.
    /// The last window closing quits.
    fn close_window(&mut self, window: window::Id) -> Task<Msg> {
        self.navigators.remove(&window);
        if self.nav_handoff == Some(window) {
            self.nav_handoff = None;
        }
        let tab = self.windows.forget(window);
        tracing::info!(tab = ?tab, "session window closed; the session stays");
        if let Some(id) = tab {
            self.forget_tab(&id);
        }
        self.publish_menu();
        if self.windows.is_empty() {
            return Task::batch([window::close(window), iced::exit()]);
        }
        Task::batch([window::close(window), Task::none()])
    }

    /// Stop watching session `id` here: its client let go (tmux keeps the
    /// session), its row, and its project when no other session of it is
    /// open here.
    fn forget_tab(&mut self, id: &str) {
        // Dropping the client only detaches it.
        self.runtimes.remove(id);
        self.forget_drop(id);
        self.pane_status.remove(id);
        self.pane_grids.remove(id);
        self.remote_pending.remove(id);
        self.remote_down.remove(id);
        let project = self.tabs.iter().find(|w| w.id == id).map(|w| w.project_id.clone());
        self.tabs.retain(|w| w.id != id);
        if let Some(project) = project {
            if self.tabs.iter().all(|w| w.project_id != project) {
                self.projects.retain(|p| p.id != project);
            }
        }
        if self.selected == id {
            self.selected = self.windows.focused_tab().unwrap_or_default().to_string();
            self.focused = self.selected.clone();
        }
        self.persist_catalog();
        status::persist_all(&self.pane_status);
        self.unlink_unused();
    }

    /// End session `id`: its tmux killed where it runs (off the UI
    /// thread), so every computer watching loses it; its window here
    /// closes. Its folder and any worktree stay.
    fn end_session(&mut self, id: &str) -> Task<Msg> {
        if self.tabs.iter().all(|w| w.id != id) {
            return Task::none();
        }
        tracing::info!(tab = %id, "ending session");
        let detached = self.detach_pane(id);
        let window = self.windows.window_of(id);
        if let Some(w) = window {
            self.windows.forget(w);
        }
        self.forget_tab(id);
        self.publish_menu();
        let close = window.map_or_else(Task::none, window::close);
        let quit = if self.windows.is_empty() { iced::exit() } else { Task::none() };
        Task::batch([close, close_io_task(vec![detached], id.to_string()).chain(quit)])
    }

    /// End Session from the menu: asked first while its agent is working
    /// or waiting on you.
    fn ask_end_session(&mut self, id: &str) -> Task<Msg> {
        let Some(tab) = self.tabs.iter().find(|w| w.id == id) else {
            return Task::none();
        };
        let busy = matches!(
            tab.status,
            status::AgentStatus::Working | status::AgentStatus::Waiting
        );
        if !busy {
            return self.end_session(id);
        }
        let label = self
            .windows
            .window_of(id)
            .and_then(|w| self.label(w))
            .map(|l| match l.session {
                Some(s) => format!("{} › {s}", l.project),
                None => l.project,
            })
            .unwrap_or_else(|| tab.name.clone());
        self.spawn = cards::SpawnDraft::default();
        self.end = cards::EndDraft {
            tab: Some(id.to_string()),
            label,
            host: tab.host.clone().unwrap_or_else(|| this_host().to_string()),
            waiting: tab.status == status::AgentStatus::Waiting,
        };
        Task::none()
    }

    /// `project.close`: close every window of the project's sessions here.
    /// The sessions keep running.
    fn close_project(&mut self, project_id: &str) -> Task<Msg> {
        let ids: Vec<String> = self
            .tabs
            .iter()
            .filter(|w| w.project_id == project_id)
            .map(|w| w.id.clone())
            .collect();
        let windows: Vec<window::Id> = ids.iter().filter_map(|id| self.windows.window_of(id)).collect();
        Task::batch(windows.into_iter().map(|w| self.close_window(w)))
    }

    /// Window lifecycle: sizes, focus, and the close button / request.
    fn on_window(&mut self, id: window::Id, event: window::Event) -> Task<Msg> {
        match event {
            window::Event::Opened { size, .. } | window::Event::Resized(size) => {
                self.windows.set_size(id, size);
                self.resize_all_panes();
                Task::none()
            }
            window::Event::Focused => {
                self.windows.focused = Some(id);
                self.window_focused = true;
                // Keys and menu actions go to this window's session now.
                if let Some(tab) = self.windows.tab_of(id).map(str::to_string) {
                    if tab != self.selected {
                        self.selected = tab.clone();
                        self.focused = tab;
                        self.persist_catalog();
                    }
                }
                Task::none()
            }
            window::Event::Unfocused => {
                self.window_focused = false;
                // Super release is often eaten by River while we are
                // unfocused (switcher, another window). Drop the latch so
                // the next focus does not treat every key as ⌘.
                self.keyboard_mods = keyboard::Modifiers::empty();
                self.keys_held_mods = keyboard::Modifiers::empty();
                Task::none()
            }
            window::Event::CloseRequested => self.close_window(id),
            window::Event::Closed => {
                // Closed under us (not through close_window).
                self.navigators.remove(&id);
                if let Some(tab) = self.windows.forget(id) {
                    self.forget_tab(&tab);
                    self.publish_menu();
                }
                if self.windows.is_empty() {
                    return iced::exit();
                }
                Task::none()
            }
            _ => Task::none(),
        }
    }

    /// The app menu, with Project → Open for each project without a window.
    /// The app menu; Project → Open lists the folders of `~/Projects` not
    /// open here.
    fn publish_menu(&self) {
        sola_kit::menu::publish(menu::app_menu());
    }

    fn on_bus(&mut self, m: &Message) -> Task<Msg> {
        let framed = self.float.update(m);
        self.windows.update(m);
        // Cinema drops the titlebar: the panes get its rows.
        if framed {
            self.resize_all_panes();
        }
        // The tab bar's stoplight: as the window's own close.
        if let Some(window) = self.windows.close_request(m) {
            return self.on_window(window, window::Event::CloseRequested);
        }
        if let Some(Topic::NotificationActivate(a)) = Topic::parse(m) {
            if a.app_id == APP_ID {
                if let Some(tab) = cli::notice_pane(&a.id)
                    .and_then(|pane| self.tab_for_pane(pane))
                    .map(|w| w.id.clone())
                {
                    return self.show_tab(&tab);
                }
            }
            return Task::none();
        }
        if let Some(Topic::AgentIslandAction(a)) = Topic::parse(m) {
            return self.on_island_action(a);
        }
        if let Some(Topic::IdleFade(f)) = Topic::parse(m) {
            // Retracted (sola-river gone): not fading.
            self.idle_fading = m.sticky && f.fading;
            return Task::none();
        }
        if apply_theme_update(m, &mut self.theme) {
            if let Some(Topic::Theme(bus)) = Topic::parse(m) {
                self.palette = Palette::from_kit_theme(&atoms_from_bus_theme(&bus));
                self.metrics = CellMetrics::for_font(self.metrics.font_size, fonts::mono_metrics());
                self.resize_all_panes();
                // The grids are cached in the old colors (a resize clears
                // only the panes whose size changed).
                for rt in self.runtimes.values() {
                    rt.cache.clear();
                }
            }
            return Task::none();
        }
        if is_self_quit(m, APP_ID) {
            return iced::exit();
        }
        // The desk menu's answer for a pane.
        if let Some((pane, pick)) = self.desk.answer(m) {
            return self.on_desk_pick(pane, pick);
        }
        if let Some(Topic::MenuAction(p)) = Topic::parse(m) {
            if p.app_id == APP_ID {
                return match p.action_id.as_str() {
                    "spawn-sibling" => match self.selected_project_id() {
                        Some(id) => self.open_spawn(&id),
                        None => self.open_navigator(false),
                    },
                    instance::RAISE => {
                        let tab = Some(self.selected.clone())
                            .filter(|t| !t.is_empty())
                            .or_else(|| self.tabs.first().map(|w| w.id.clone()));
                        match tab {
                            Some(id) => self.show_tab(&id),
                            None => Task::none(),
                        }
                    }
                    "open-project" => self.open_navigator(false),
                    "add-project" => self.open_navigator(true),
                    "close-window" => match self.windows.focused {
                        Some(window) => self.close_window(window),
                        None => Task::none(),
                    },
                    "end-session" => {
                        let id = self.selected.clone();
                        self.ask_end_session(&id)
                    }
                    "terminal" => match self.windows.focused.and_then(|w| self.windows.tab_of(w)) {
                        Some(tab) => self.toggle_drop(&tab.to_string()),
                        None => Task::none(),
                    },
                    "copy" => self.copy_selection(),
                    "paste" => self.paste_clipboard(),
                    _ => Task::none(),
                };
            }
        }
        Task::none()
    }

    /// Grid (cols, rows) a session should have in its window.
    fn pane_grid(&self, pane_id: &str) -> (u16, u16) {
        let Some(window) = self.windows.window_of(pane_id) else {
            return (DEFAULT_COLS, DEFAULT_ROWS);
        };
        let content = self.content_rect(window);
        let (c, r) = term_view::cols_rows_for(iced::Size::new(content.w, content.h), self.metrics);
        (c.max(2), r.max(1))
    }

    /// Pane `pane_id`'s grid: a session's, or its drop-down's.
    fn term_canvas<'a>(&'a self, pane_id: &str, rt: &'a PaneRuntime) -> Element<'a, Msg> {
        let view = term_view::TermView {
            term: rt.emulator.term(),
            cursor_snap: rt.emulator.cursor_snap(),
            selection_track: rt.emulator.selection_track(),
            cache: &rt.cache,
            palette: &self.palette,
            metrics: self.metrics,
            cursor_on: self.cursor_on,
            active: pane_id == self.key_pane(),
            on_select: Msg::SelectionChanged,
            on_scroll: Msg::Scrolled(pane_id.to_string()),
            // A drop-down's tmux is another session; it keeps our scrollback.
            on_history: dropdown::tab_of(pane_id).is_none().then(|| {
                let pid = pane_id.to_string();
                Box::new(move |unapplied| Msg::History(pid.clone(), unapplied))
                    as Box<dyn Fn(i32) -> Msg>
            }),
            on_open_url: Box::new(Msg::OpenUrl),
            on_wheel_pty: Box::new({
                let pid = pane_id.to_string();
                move |bytes| Msg::WheelToPty(pid.clone(), bytes)
            }),
            on_mouse_pty: Box::new({
                let pid = pane_id.to_string();
                move |bytes| Msg::MouseToPty(pid.clone(), bytes)
            }),
            on_desk_menu: Box::new({
                let pid = pane_id.to_string();
                move |at| Msg::DeskMenu(pid.clone(), at)
            }),
        };
        canvas(view).width(Length::Fill).height(Length::Fill).into()
    }

    fn render_leaf(&self, pane_id: &str) -> Element<'_, Msg> {
        let inner: Element<'_, Msg> = match self.runtimes.get(pane_id) {
            Some(rt) => self.term_canvas(pane_id, rt),
            None if self.remote_pending.contains(pane_id) => {
                let host = self
                    .tab_for_pane(pane_id)
                    .and_then(|w| w.host.as_deref())
                    .unwrap_or_default();
                cards::connecting_pane(host)
            }
            None if self.remote_down.contains_key(pane_id) => {
                let host = self
                    .tab_for_pane(pane_id)
                    .and_then(|w| w.host.as_deref())
                    .unwrap_or_default();
                cards::unreachable_pane(pane_id, host, &self.remote_down[pane_id])
            }
            None => cards::exited_pane(pane_id),
        };
        mouse_area(inner)
            .on_enter(Msg::PaneFocused(pane_id.to_string()))
            .into()
    }

    /// Record keyboard focus. Does not attach a PTY (hover must not spawn).
    fn set_focus(&mut self, tab_id: &str) {
        if self.tabs.iter().any(|w| w.id == tab_id) && self.selected != tab_id {
            self.selected = tab_id.to_string();
            self.focused = tab_id.to_string();
            self.persist_catalog();
        }
    }

    fn attach_pane(&mut self, id: &str, exec: &[&str]) -> Task<Msg> {
        if self.runtimes.contains_key(id) {
            self.resize_all_panes();
            return Task::none();
        }
        let Some(ws) = self.tabs.iter().find(|w| w.id == id) else {
            return Task::none();
        };
        let (cols, rows) = self.pane_grid(id);
        let cols = if cols == 0 { DEFAULT_COLS } else { cols };
        let rows = if rows == 0 { DEFAULT_ROWS } else { rows };
        if let Some(host) = ws.host.clone() {
            let cwd = ws.path.to_string_lossy().into_owned();
            return self.attach_remote_pane(id, &host, &cwd, cols, rows, exec);
        }
        let tmux_session = catalog::bind_session(id, &ws.path);
        if tmux_session.is_empty() {
            tracing::error!(pane = %id, "refusing attach; leftover tmux is another checkout");
            return Task::none();
        }
        let cwd = ws.path.to_string_lossy().into_owned();
        // New tmux (reboot / first attach): if this pane had Grok running,
        // `grok -r <session>` restores the conversation. `-A` reattach
        // ignores exec, so a live tmux is left as-is.
        let resume = if exec.is_empty() && !tmux::has_session(&tmux_session) {
            self.resume_argv(id)
        } else {
            None
        };
        if let Some(args) = resume.as_ref() {
            if let (Some(bin), Some(sid)) = (args.first(), args.last()) {
                tracing::info!(pane = %id, agent = %bin, session = %sid, "resuming agent session");
            }
        }
        let exec_refs: Vec<&str> = match resume.as_ref() {
            Some(args) => args.iter().map(String::as_str).collect(),
            None => exec.to_vec(),
        };

        let listener = Listener::new(
            id.to_string(),
            sola_terminal::pty::pty_write_sender(),
            emulator::notify_sender(),
            emulator::title_sender(),
        );
        let em = Emulator::new(cols, rows, listener);
        let term = em.term();
        let cursor = em.cursor_snap();

        let env = [("SOLA_PANE_ID", id), (catalog::SOLA_WS_PATH, cwd.as_str())];
        let new_session = !tmux::has_session(&tmux_session);
        let backend = match PtyBackend::spawn_or_attach_with_env(
            id,
            &tmux_session,
            cols,
            rows,
            Some(&cwd),
            term,
            cursor,
            emulator::notify_sender(),
            emulator::exit_sender(),
            &env,
            &exec_refs,
        ) {
            Ok(b) => b,
            Err(e) => {
                tracing::error!("spawn_or_attach failed: {e}");
                return Task::none();
            }
        };
        if new_session {
            sessions::stamp(&tmux_session, &self.session_options(id));
        }
        if let Some(rec) = self.record_of(id) {
            if let Err(e) = records::ensure(&Machine::Local, &rec) {
                tracing::warn!(pane = %id, "its record: {e}");
            }
        }
        // Another computer may watch it too: its size follows whoever
        // typed last, not this window alone.
        tmux::follow_latest(&tmux_session);
        backend.resize_client(cols, rows);
        backend.sigwinch();
        self.runtimes.insert(
            id.to_string(),
            PaneRuntime {
                emulator: em,
                backend,
                cache: canvas::Cache::default(),
            },
        );
        self.resize_all_panes();
        Task::none()
    }

    /// Session `id` renamed: what it says it is, there (its options and
    /// its record), for every computer that lists it.
    fn restamp(&self, id: &str) {
        let opts = self.session_options(id);
        match self.tab_for_pane(id).and_then(|w| w.host.clone()) {
            None => sessions::stamp(&catalog::session_name(id), &opts),
            Some(host) => {
                let target = format!("={}:", catalog::session_name(id));
                std::thread::spawn(move || {
                    let mut argv: Vec<String> = vec!["tmux".into(), "-L".into(), TMUX_SOCKET.into()];
                    for (i, (k, v)) in opts.into_iter().enumerate() {
                        if i > 0 {
                            argv.push(";".into());
                        }
                        argv.extend(["set-option".into(), "-t".into(), target.clone(), k, v]);
                    }
                    let refs: Vec<&str> = argv.iter().map(String::as_str).collect();
                    let script = sola_core::ssh::argv_script(None, &[], &refs);
                    if let Err(e) = sola_core::ssh::run(sola_core::ssh::batch(&host, &script), None) {
                        tracing::warn!(%host, "renaming the session there: {e}");
                    }
                });
            }
        }
        self.save_record(id, true);
    }

    /// Session `id`'s record ([`records`]) from its row and its status.
    fn record_of(&self, id: &str) -> Option<records::Record> {
        let tab = self.tab_for_pane(id)?;
        let root = catalog::find_project(&self.projects, &tab.project_id)
            .map_or_else(|| tab.path.clone(), |p| p.root.clone());
        Some(records::of(
            catalog::bare_id(id),
            &root,
            &tab.name,
            tab.title.as_deref(),
            cli::kind_str(tab.kind),
            &tab.path,
            self.pane_status.get(id),
        ))
    }

    /// Write session `id`'s record where it runs (off the UI thread for
    /// another computer): `overwrite` when its agent changed, else only
    /// when it has none.
    fn save_record(&self, id: &str, overwrite: bool) {
        let Some(rec) = self.record_of(id) else {
            return;
        };
        let host = self.tab_for_pane(id).and_then(|w| w.host.clone());
        let m = match self.machine_for(host.as_deref()) {
            Ok(m) => m,
            Err(_) => return,
        };
        let job = move || {
            let done = if overwrite { records::write(&m, &rec) } else { records::ensure(&m, &rec) };
            if let Err(e) = done {
                tracing::warn!(host = ?m.host(), session = %rec.id, "its record: {e}");
            }
        };
        if host.is_some() {
            std::thread::spawn(job);
        } else {
            job();
        }
    }

    /// What session `id` says it is, for any computer that lists it
    /// ([`sessions`]).
    fn session_options(&self, id: &str) -> Vec<(String, String)> {
        let Some(tab) = self.tab_for_pane(id) else {
            return Vec::new();
        };
        let root = catalog::find_project(&self.projects, &tab.project_id)
            .map_or_else(|| tab.path.clone(), |p| p.root.clone());
        sessions::options(&root, &tab.name, tab.title.as_deref(), cli::kind_str(tab.kind))
    }

    /// `grok -r` or `claude --resume` when last-status still names that
    /// agent and the session is on disk. A live tmux is left as-is.
    fn resume_argv(&self, pane_id: &str) -> Option<Vec<String>> {
        resume_argv_on(&Machine::Local, self.pane_status.get(pane_id)?)
    }

    fn resolve_hook_pane(&self, incoming: &hooks::Incoming) -> Option<String> {
        // A hook says its pane's id on its own computer.
        let header = self
            .resolve_pane(&catalog::key_for(&incoming.pane_id, incoming.host.as_deref()))
            .filter(|id| self.tab_for_pane(id).is_some_and(|w| w.host == incoming.host));
        let header_path = header
            .as_deref()
            .and_then(|id| self.tab_for_pane(id))
            .map(|ws| ws.path.clone());
        // A hook names a folder on the computer it came from: only that
        // computer's tabs can be its pane.
        let located: Vec<(String, std::path::PathBuf)> = self
            .tabs
            .iter()
            .filter(|ws| ws.host == incoming.host)
            .map(|ws| (ws.id.clone(), ws.path.clone()))
            .collect();
        let owned: Vec<(String, std::path::PathBuf, Option<String>, Option<String>)> = located
            .into_iter()
            .map(|(id, path)| {
                let st = self.pane_status.get(&id);
                (
                    id,
                    path,
                    st.and_then(|s| s.agent.clone()),
                    st.and_then(|s| s.owner_session.clone()),
                )
            })
            .collect();
        let leaves: Vec<hooks::event::HookLeaf<'_>> = owned
            .iter()
            .map(|(id, path, agent, session)| hooks::event::HookLeaf {
                id,
                path,
                agent: agent.as_deref(),
                session_id: session.as_deref(),
            })
            .collect();
        hooks::event::resolve_hook_target(
            header.as_deref(),
            header_path.as_deref(),
            incoming.cwd.as_deref().map(std::path::Path::new),
            incoming.mapped.session_id.as_deref(),
            &incoming.agent,
            &leaves,
        )
        .and_then(|id| self.resolve_pane(&id))
    }

    fn resolve_pane(&self, id: &str) -> Option<String> {
        if self.tabs.iter().any(|w| w.id == id) {
            return Some(id.to_string());
        }
        if self.adopted_from.as_deref() == Some(id)
            && self.tabs.iter().any(|w| w.id == catalog::LIVE_ID)
        {
            return Some(catalog::LIVE_ID.into());
        }
        None
    }

    fn tab_for_pane(&self, pane_id: &str) -> Option<&catalog::Tab> {
        self.tabs.iter().find(|w| w.id == pane_id)
    }

    /// Copy a session's status onto its row (its mark in the shell's bar).
    fn sync_row(&mut self, pane_id: &str) {
        let st = self.pane_status.get(pane_id);
        let rolled = status::rollup_tracked(st.into_iter());
        let agent = status::loudest_agent(st.into_iter());
        if let Some(ws) = catalog::find_tab_mut(&mut self.tabs, pane_id) {
            ws.status = rolled;
            ws.agent = agent;
        }
    }

    fn sync_all_rows(&mut self) {
        let ids: Vec<String> = self.tabs.iter().map(|w| w.id.clone()).collect();
        for id in ids {
            self.sync_row(&id);
        }
    }

    fn persist_catalog(&self) {
        let projects = self.projects.clone();
        catalog::save(&catalog::Catalog {
            version: 1,
            selected: if self.selected.is_empty() {
                None
            } else {
                Some(self.selected.clone())
            },
            projects,
            tabs: self.tabs.clone(),
        });
    }

    fn select_tab(&mut self, id: &str) -> Task<Msg> {
        if self.tabs.iter().all(|w| w.id != id) {
            return Task::none();
        }
        self.selected = id.to_string();
        self.focused = id.to_string();
        self.persist_catalog();
        self.attach_pane(id, &[])
    }

    /// Bring every session of project `project_id` open here up (each
    /// window opened if it has none), the first in front.
    fn show_project(&mut self, project_id: &str) -> Task<Msg> {
        let ids: Vec<String> = self
            .tabs
            .iter()
            .filter(|w| w.project_id == project_id)
            .map(|w| w.id.clone())
            .collect();
        let mut tasks = Vec::new();
        for (i, id) in ids.iter().enumerate() {
            if self.windows.has(id) {
                if i == 0 {
                    self.windows.show(id);
                }
            } else {
                tasks.push(self.open_window(id, i != 0));
            }
        }
        Task::batch(tasks)
    }

    /// Bring session `id`'s window up (opening it if it has none here):
    /// `session.select`, `--select`, a desk-card click.
    fn show_tab(&mut self, id: &str) -> Task<Msg> {
        if self.tabs.iter().all(|w| w.id != id) {
            return Task::none();
        }
        let select = self.select_tab(id);
        if self.windows.has(id) {
            self.windows.show(id);
            select
        } else {
            Task::batch([select, self.open_window(id, false)])
        }
    }

    /// The New Session card for project `project_id` (in the focused
    /// session's window).
    fn open_spawn(&mut self, project_id: &str) -> Task<Msg> {
        let Some(project) = self.projects.iter().find(|p| p.id == project_id) else {
            return Task::none();
        };
        self.end = cards::EndDraft::default();
        self.spawn = cards::SpawnDraft::open(project_id, project.host.clone());
        iced::widget::operation::focus::<Msg>(iced::widget::Id::new(cards::SPAWN_INPUT_ID))
    }

    fn selected_project_id(&self) -> Option<String> {
        self.tabs
            .iter()
            .find(|w| w.id == self.selected)
            .map(|w| w.project_id.clone())
            .or_else(|| self.projects.first().map(|p| p.id.clone()))
    }

    /// The card's Create: a new session in the project's folder, in a
    /// window of its own.
    fn spawn_sibling(&mut self) -> Task<Msg> {
        let Some(project_id) = self.spawn.project_id.clone() else {
            return Task::none();
        };
        let name = self.spawn.name.clone();
        match self.plan_tab(&project_id, &name, None, None, None, true) {
            Ok(new) => {
                self.spawn = cards::SpawnDraft::default();
                let id = self.add_planned_tab(new);
                self.open_window(&id, false)
            }
            Err(e) => {
                self.spawn.error = Some(e);
                Task::none()
            }
        }
    }

    /// A new session, checked: its id (unique among this computer's view
    /// of its host), its name and title; it starts in the project's folder.
    /// Nothing made yet: its tmux is made when it attaches. Projects makes
    /// no worktree; a session makes its own when its work needs one
    /// (Joshua, 2026-10-30: "I don't want any tie between a project window
    /// and a worktree").
    fn plan_tab(
        &self,
        project_q: &str,
        name: &str,
        parent: Option<String>,
        agent: Option<&str>,
        title: Option<&str>,
        select: bool,
    ) -> Result<NewTab, String> {
        let project = catalog::resolve_project(&self.projects, project_q)?.clone();
        let name = match name.trim() {
            "" => catalog::next_session_name(&self.tabs, &project.id),
            n => n.to_string(),
        };
        let slug = spawn::slug(&name);
        if slug.is_empty() {
            return Err("name needs a letter or number".into());
        }
        if catalog::session_name_taken(&self.tabs, &project.id, &name) {
            return Err(format!("a session '{name}' is already open in this project"));
        }
        let agent = cli::first_class_agent(agent)?;
        let host = project.host.as_deref();
        let mut taken: HashSet<String> = self
            .tabs
            .iter()
            .filter(|w| w.host.as_deref() == host)
            .map(|w| catalog::bare_id(&w.id).to_string())
            .collect();
        // Sessions here that another computer opened are this host's too.
        if host.is_none() {
            taken.extend(catalog::live_local_ids());
        }
        let id = catalog::key_for(&catalog::unique_id("ws", &slug, &taken), host);
        let parent = match parent {
            Some(p) => Some(catalog::resolve_tab(&self.tabs, &p)?.id.clone()),
            None => None,
        };
        let title = title
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let tab = catalog::Tab {
            id,
            project_id: project.id.clone(),
            name,
            title,
            path: project.root.clone(),
            host: project.host.clone(),
            kind: catalog::Kind::Root,
            parent,
            layout: None,
            active_pane: None,
            status: status::AgentStatus::Idle,
            agent: agent.map(str::to_string),
        };
        Ok(NewTab { tab, select })
    }

    /// Add a [`NewTab`]. Its id is made again if another session took it
    /// meanwhile.
    fn add_planned_tab(&mut self, new: NewTab) -> String {
        let mut ws = new.tab;
        if self.tabs.iter().any(|w| w.id == ws.id) {
            let host = ws.host.clone();
            let taken: HashSet<String> = self
                .tabs
                .iter()
                .filter(|w| w.host == host)
                .map(|w| catalog::bare_id(&w.id).to_string())
                .collect();
            let slug = spawn::slug(&ws.name);
            ws.id = catalog::key_for(&catalog::unique_id("ws", &slug, &taken), host.as_deref());
        }
        let id = ws.id.clone();
        self.tabs.push(ws);
        catalog::apply_spawn_focus(&mut self.selected, &mut self.focused, &id, new.select);
        self.persist_catalog();
        id
    }

    /// Follow every session's status into its island; send the islands.
    fn sync_islands(&mut self) {
        let now = now_millis() as u64;
        for (id, st) in &self.pane_status {
            // A status restored from before a restart says nothing yet.
            let status = (!st.restored_unconfirmed).then_some(st.status);
            self.islands.track(id, status, now);
        }
        let known: Vec<String> = self.pane_status.keys().cloned().collect();
        let live: HashSet<String> = known
            .iter()
            .filter(|p| self.tab_for_pane(p).is_some())
            .cloned()
            .collect();
        self.islands.retain(|p| live.contains(p));
        let mut looked = HashMap::new();
        let mut place = HashMap::new();
        for pane in self.islands.panes() {
            looked.insert(pane.clone(), self.looked_at(&pane));
            let (project, name) = self.island_place(&pane);
            place.insert(pane, (project.unwrap_or_default(), name));
        }
        for pane in self.islands.sync(&looked, &place, &known) {
            // Looked at here: every computer watching it lets it go.
            self.announce_seen(&pane);
        }
    }

    /// You are looking at session `pane`: its window has the keyboard and
    /// the desk is not idle-fading (then you are away, and its island
    /// shows).
    fn looked_at(&self, pane: &str) -> bool {
        if self.idle_fading {
            return false;
        }
        let window = self.windows.window_of(pane);
        self.window_focused && window.is_some() && self.windows.focused == window
    }

    /// The shell's island: clicked (its session's window comes up) or
    /// closed. Either way, every computer lets it go.
    fn on_island_action(&mut self, a: AgentIslandAction) -> Task<Msg> {
        let pane = a.key;
        self.announce_seen(&pane);
        self.islands.let_go(&pane);
        match a.action {
            IslandAction::Show => {
                let Some(tab) = self.tab_for_pane(&pane).map(|t| t.id.clone()) else {
                    return Task::none();
                };
                self.show_tab(&tab)
            }
            IslandAction::Dismiss => Task::none(),
        }
    }

    fn toast_place(&self, pane_id: &str) -> (Option<String>, String) {
        let Some(ws) = self.tab_for_pane(pane_id) else {
            return (None, pane_id.to_string());
        };
        let project =
            catalog::find_project(&self.projects, &ws.project_id).map(|p| p.name.clone());
        (project, cli::rail_label(ws))
    }

    /// As [`Self::toast_place`], with the project as its island names it
    /// ([`catalog::island_name`]).
    fn island_place(&self, pane_id: &str) -> (Option<String>, String) {
        let Some(ws) = self.tab_for_pane(pane_id) else {
            return (None, pane_id.to_string());
        };
        let project = catalog::find_project(&self.projects, &ws.project_id)
            .map(|p| catalog::island_name(p).to_string());
        (project, cli::rail_label(ws))
    }

    fn emit_notice(&self, title: String, body: String, tag: String) {
        if let Ok(mut client) = bus().lock() {
            let _ = client.emit(Topic::AppNotification(AppNotification {
                id: format!("ws-{tag}-{}", now_millis()),
                app_id: APP_ID.into(),
                source: "Projects".into(),
                title,
                body,
                tag: Some(tag),
                tab_id: None,
                url: None,
            }));
        }
    }

    fn maybe_toast_status(
        &self,
        id: &str,
        prev: status::AgentStatus,
        now: status::AgentStatus,
        unconfirmed: bool,
    ) {
        if now == prev {
            return;
        }
        if unconfirmed || self.window_focused {
            return;
        }
        let (project, tab) = self.toast_place(id);
        let agent = self
            .pane_status
            .get(id)
            .and_then(|s| s.agent.as_deref())
            .unwrap_or("agent");
        let Some(notice) = cli::status_notice(project.as_deref(), &tab, agent, now) else {
            return;
        };
        let kind = match now {
            status::AgentStatus::Done => "done",
            status::AgentStatus::Waiting => "waiting",
            _ => return,
        };
        self.emit_notice(notice.title, notice.body, format!("{kind}-{id}"));
    }

    fn on_call(&mut self, inc: sola_call::Incoming) -> Task<Msg> {
        if inc.method == "pane.wait" {
            return self.cli_wait(inc);
        }
        if let Some(task) = self.remote_call(&inc) {
            return task;
        }
        let (result, task) = self.dispatch_call(&inc.method, &inc.params);
        match result {
            Ok(data) => inc.reply.ok(data),
            Err(e) => inc.reply.err(e),
        }
        task
    }

    fn dispatch_call(
        &mut self,
        method: &str,
        params: &serde_json::Value,
    ) -> (Result<serde_json::Value, String>, Task<Msg>) {
        match method {
            "ps" => (Ok(self.ps_json()), Task::none()),
            "project.list" => {
                let projects: Vec<serde_json::Value> = self
                    .projects
                    .iter()
                    .map(|p| {
                        let mut json = cli::project_json(p);
                        let open = self
                            .tabs
                            .iter()
                            .any(|w| w.project_id == p.id && self.windows.has(&w.id));
                        json["open"] = serde_json::json!(open);
                        json
                    })
                    .collect();
                (
                    Ok(serde_json::json!({ "projects": projects })),
                    Task::none(),
                )
            }
            "project.close" => {
                let Some(q) = param_str(params, "project") else {
                    return (Err("missing project".into()), Task::none());
                };
                match catalog::resolve_project(&self.projects, &q).map(|p| p.id.clone()) {
                    Ok(id) => {
                        let task = self.close_project(&id);
                        (Ok(serde_json::json!({ "project": id, "closed": true })), task)
                    }
                    Err(e) => (Err(e), Task::none()),
                }
            }
            "window.navigate" => (
                Ok(serde_json::json!({ "window": "navigator" })),
                self.open_navigator(false),
            ),
            "project.open" => {
                let Some(path) = param_str(params, "path") else {
                    return (Err("missing path".into()), Task::none());
                };
                let host = param_str(params, "host").filter(|h| !h.trim().is_empty());
                let session = param_str(params, "session");
                match self.cli_open_project(&path, host.as_deref(), session) {
                    Ok((data, task)) => (Ok(data), task),
                    Err(e) => (Err(e), Task::none()),
                }
            }
            "session.list" => (
                self.cli_tab_list(param_str(params, "project").as_deref()),
                Task::none(),
            ),
            "session.new" => {
                let Some(project) = param_str(params, "project") else {
                    return (Err("missing project".into()), Task::none());
                };
                let name = param_str(params, "name").unwrap_or_default();
                match self.cli_spawn(
                    &project,
                    &name,
                    param_str(params, "agent").as_deref(),
                    param_str(params, "prompt").as_deref(),
                    param_str(params, "prompt-file").as_deref(),
                    param_str(params, "parent"),
                    param_str(params, "title").as_deref(),
                    params
                        .get("select")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false),
                ) {
                    Ok((data, task)) => (Ok(data), task),
                    Err(e) => (Err(e), Task::none()),
                }
            }
            "session.end" => {
                let Some(ws) = param_str(params, "session") else {
                    return (Err("missing session".into()), Task::none());
                };
                match catalog::resolve_tab(&self.tabs, &ws).map(|w| w.id.clone()) {
                    // Reply first; teardown on the next tick so solactl
                    // (maybe running in the session we are about to end)
                    // gets {ok:true} instead of a hang / timeout.
                    Ok(id) => (
                        Ok(serde_json::json!({ "ok": true })),
                        Task::done(Msg::EndSession(id)),
                    ),
                    Err(e) => (Err(e), Task::none()),
                }
            }
            "session.select" => {
                let Some(q) = param_str(params, "session") else {
                    return (Err("missing session".into()), Task::none());
                };
                match self.cli_select(&q) {
                    Ok((data, task)) => (Ok(data), task),
                    Err(e) => (Err(e), Task::none()),
                }
            }
            "session.set" => {
                let Some(q) = param_str(params, "session") else {
                    return (Err("missing session".into()), Task::none());
                };
                (
                    self.cli_set(
                        &q,
                        params.get("name").and_then(|v| v.as_str()),
                        params.get("title").and_then(|v| v.as_str()),
                    ),
                    Task::none(),
                )
            }
            "session.exec" => {
                let Some(q) = param_str(params, "session") else {
                    return (Err("missing session".into()), Task::none());
                };
                match self.cli_exec(
                    &q,
                    param_str(params, "agent").as_deref(),
                    param_str(params, "prompt").as_deref(),
                    param_str(params, "prompt-file").as_deref(),
                ) {
                    Ok((data, task)) => (Ok(data), task),
                    Err(e) => (Err(e), Task::none()),
                }
            }
            "pane.list" => (
                self.cli_pane_list(param_str(params, "session").as_deref()),
                Task::none(),
            ),
            "pane.send" => {
                let Some(text) = param_str(params, "text") else {
                    return (Err("missing text".into()), Task::none());
                };
                let enter = params
                    .get("enter")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                match self.cli_send(param_str(params, "pane").as_deref(), &text, enter) {
                    Ok(pane) => (
                        Ok(serde_json::json!({ "ok": true, "pane": pane })),
                        Task::none(),
                    ),
                    Err(e) => (Err(e), Task::none()),
                }
            }
            "pane.read" => {
                let lines = params
                    .get("lines")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as u32);
                match self.cli_read(param_str(params, "pane").as_deref(), lines) {
                    Ok((pane, text)) => (
                        Ok(serde_json::json!({ "text": text, "pane": pane })),
                        Task::none(),
                    ),
                    Err(e) => (Err(e), Task::none()),
                }
            }
            "whoami" => (
                self.cli_whoami(
                    param_str(params, "pane").as_deref(),
                    param_str(params, "path").as_deref(),
                ),
                Task::none(),
            ),
            other => (Err(format!("unknown method {other}")), Task::none()),
        }
    }

    fn ps_json(&self) -> serde_json::Value {
        let projects: Vec<serde_json::Value> = self
            .projects
            .iter()
            .map(|p| {
                let tabs: Vec<serde_json::Value> =
                    catalog::ordered_for_project(&p.id, &self.tabs)
                        .into_iter()
                        .map(|w| cli::tab_json(w, Some(&self.selected)))
                        .collect();
                let mut row = cli::project_json(p);
                row["sessions"] = serde_json::Value::Array(tabs);
                row
            })
            .collect();
        serde_json::json!({ "projects": projects, "selected": self.selected })
    }

    fn cli_tab_list(&self, project: Option<&str>) -> Result<serde_json::Value, String> {
        let filter = match project {
            Some(q) => Some(catalog::resolve_project(&self.projects, q)?.id.clone()),
            None => None,
        };
        let list: Vec<serde_json::Value> = self
            .tabs
            .iter()
            .filter(|w| filter.as_ref().is_none_or(|id| w.project_id == *id))
            .map(|w| cli::tab_json(w, None))
            .collect();
        Ok(serde_json::json!({ "sessions": list }))
    }

    fn cli_spawn(
        &mut self,
        project: &str,
        name: &str,
        agent: Option<&str>,
        prompt: Option<&str>,
        prompt_file: Option<&str>,
        parent: Option<String>,
        title: Option<&str>,
        select: bool,
    ) -> Result<(serde_json::Value, Task<Msg>), String> {
        let prompt = cli::read_prompt(prompt, prompt_file)?;
        let agent = match (cli::first_class_agent(agent)?, prompt.as_deref()) {
            (Some(a), _) => Some(a),
            (None, Some(_)) => Some("grok"),
            (None, None) => None,
        };
        let new = self.plan_tab(project, name, parent, agent, title, select)?;
        let opener = new.tab.parent.clone();
        let id = self.add_planned_tab(new);
        // Its own window, on its parent's workspace, behind unless `--select`.
        let open = self
            .windows
            .open(APP_ID, &id, opener.as_deref(), !select)
            .map(|_| Msg::Ignore);
        self.publish_menu();
        let attach = if let Some(a) = agent {
            let args = cli::agent_argv(a, prompt.as_deref());
            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
            self.attach_pane(&id, &refs)
        } else {
            self.attach_pane(&id, &[])
        };
        let data = self
            .tabs
            .iter()
            .find(|w| w.id == id)
            .map(|w| cli::spawn_json(w, select))
            .unwrap_or_else(|| serde_json::json!({ "id": id, "selected": select }));
        Ok((data, Task::batch([open, attach])))
    }

    fn cli_select(&mut self, q: &str) -> Result<(serde_json::Value, Task<Msg>), String> {
        let id = catalog::resolve_tab(&self.tabs, q)?
            .id
            .clone();
        let task = self.show_tab(&id);
        Ok((serde_json::json!({ "id": id, "selected": true }), task))
    }

    /// `session.set`: a session's name (unique in its project here) and
    /// title. Its id and its tmux stay.
    fn cli_set(
        &mut self,
        q: &str,
        name: Option<&str>,
        title: Option<&str>,
    ) -> Result<serde_json::Value, String> {
        let id = catalog::resolve_tab(&self.tabs, q)?.id.clone();
        if let Some(raw) = name {
            let raw = raw.trim();
            if spawn::slug(raw).is_empty() {
                return Err("name needs a letter or number".into());
            }
            let project = catalog::resolve_tab(&self.tabs, &id)?.project_id.clone();
            if self
                .tabs
                .iter()
                .any(|w| w.id != id && w.project_id == project && w.name == raw)
            {
                return Err(format!("a session '{raw}' is already open in this project"));
            }
            if let Some(ws) = self.tabs.iter_mut().find(|w| w.id == id) {
                ws.name = raw.to_string();
            }
        }
        if let Some(raw) = title {
            if let Some(ws) = self.tabs.iter_mut().find(|w| w.id == id) {
                cli::apply_rail_title(ws, raw);
            }
        }
        self.persist_catalog();
        self.restamp(&id);
        let ws = catalog::resolve_tab(&self.tabs, &id)?;
        Ok(cli::tab_json(ws, Some(&self.selected)))
    }

    fn cli_exec(
        &mut self,
        q: &str,
        agent: Option<&str>,
        prompt: Option<&str>,
        prompt_file: Option<&str>,
    ) -> Result<(serde_json::Value, Task<Msg>), String> {
        let asked = cli::first_class_agent(agent)?;
        let prompt = cli::read_prompt(prompt, prompt_file)?;
        let ws_id = catalog::resolve_tab(&self.tabs, q)?
            .id
            .clone();
        let pane = self.preferred_pane_for(Some(&ws_id), asked)?;
        self.local_pane(&pane)?;
        let running = self.pane_status.get(&pane).and_then(|s| s.agent.clone());
        let agent = cli::exec_agent(asked, running.as_deref())?;
        let is_same = running.is_some();
        if is_same {
            if let Some(text) = prompt.as_deref() {
                self.write_pane(&pane, text, true)?;
            }
            return Ok((
                serde_json::json!({
                    "session": ws_id,
                    "pane": pane,
                    "started": false,
                    "sent": prompt.is_some(),
                }),
                Task::none(),
            ));
        }
        let session = catalog::session_name(&pane);
        let new_session = !tmux::has_session(&session);
        let task = if new_session {
            let args = cli::agent_argv(agent, prompt.as_deref());
            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
            self.attach_pane(&pane, &refs)
        } else {
            let attach = self.attach_pane(&pane, &[]);
            let line = cli::agent_shell_line(agent, prompt.as_deref());
            self.write_pane(&pane, &line, true)?;
            attach
        };
        Ok((
            serde_json::json!({
                "session": ws_id,
                "pane": pane,
                "started": true,
                "sent": false,
            }),
            task,
        ))
    }


    /// `project.open` (the launcher's project chooser): the project at
    /// `path` in front. Its window shows if open (the shell brings up its
    /// workspace), else opens in front (it lands in the showing workspace);
    /// a folder that is not a project yet is added first, on its root tab.
    /// With `host`, `path` is an absolute folder on that computer.
    fn cli_open_project(
        &mut self,
        path: &str,
        host: Option<&str>,
        only: Option<String>,
    ) -> Result<(serde_json::Value, Task<Msg>), String> {
        let known = match host {
            Some(host) => {
                let host = sola_core::ssh::check_host(host)?;
                let root = catalog::remote_root(path)?;
                self.projects
                    .iter()
                    .find(|p| p.host.as_deref() == Some(host) && p.root == root)
                    .map(|p| p.id.clone())
            }
            None => {
                let root = catalog::expand_user_path(path.trim())
                    .canonicalize()
                    .map_err(|e| format!("path: {e}"))?;
                if !catalog::in_projects_dir(&root) {
                    return Err(format!("{} is not a folder of ~/Projects", root.display()));
                }
                self.projects
                    .iter()
                    .find(|p| p.host.is_none() && p.root == root)
                    .map(|p| p.id.clone())
            }
        };
        let project_id = match (known, host) {
            (Some(id), _) => id,
            (None, Some(host)) => self.register_remote_project(host, path)?,
            (None, None) => self.register_project(path)?,
        };
        let was_open = self
            .tabs
            .iter()
            .any(|w| w.project_id == project_id && self.windows.has(&w.id));
        // Its sessions on its computer, whichever computer opened them:
        // listed here at once, or over ssh off the UI thread.
        let task = match host {
            None => {
                let found = sessions::list_local();
                self.on_host_sessions(&project_id, found, only)
            }
            Some(host) => {
                let (host, project) = (host.to_string(), project_id.clone());
                Task::perform(
                    async move {
                        tokio::task::spawn_blocking(move || sessions::list_remote(&host))
                            .await
                            .unwrap_or_else(|e| Err(e.to_string()))
                    },
                    move |found| Msg::HostSessions {
                        project: project.clone(),
                        found,
                        only: only.clone(),
                    },
                )
            }
        };
        let project = self
            .projects
            .iter()
            .find(|p| p.id == project_id)
            .ok_or_else(|| "project vanished".to_string())?;
        let mut data = cli::project_json(project);
        data["opened"] = serde_json::json!(!was_open);
        Ok((data, task))
    }

    fn cli_pane_list(&self, tab: Option<&str>) -> Result<serde_json::Value, String> {
        let id = match tab {
            Some(q) => catalog::resolve_tab(&self.tabs, q)?
                .id
                .clone(),
            None => self.selected.clone(),
        };
        if id.is_empty() {
            return Err("no session selected".into());
        }
        let leaves = self
            .tabs
            .iter()
            .find(|w| w.id == id)
            .map(|w| w.layout().leaves())
            .unwrap_or_else(|| vec![id.clone()]);
        let panes: Vec<serde_json::Value> = leaves
            .into_iter()
            .map(|pid| {
                let st = self.pane_status.get(&pid);
                cli::pane_json(
                    &pid,
                    st.map(|s| s.status).unwrap_or_default(),
                    st.and_then(|s| s.agent.as_deref()),
                    st.and_then(|s| s.owner_session.as_deref()),
                )
            })
            .collect();
        Ok(serde_json::json!({ "panes": panes }))
    }

    fn pane_agents(&self, leaves: &[String]) -> Vec<(String, Option<String>)> {
        leaves
            .iter()
            .map(|id| {
                (
                    id.clone(),
                    self.pane_status.get(id).and_then(|s| s.agent.clone()),
                )
            })
            .collect()
    }

    fn preferred_pane(&self, hint: Option<&str>) -> Result<String, String> {
        self.preferred_pane_for(hint, Some("grok"))
    }

    fn preferred_pane_for(
        &self,
        hint: Option<&str>,
        prefer: Option<&str>,
    ) -> Result<String, String> {
        if let Some(q) = hint {
            if self.tabs.iter().any(|w| w.owns_pane(q) && w.id != q) {
                return Ok(q.to_string());
            }
            let ws = catalog::resolve_tab(&self.tabs, q)?;
            let leaves = ws.layout().leaves();
            let agents = self.pane_agents(&leaves);
            return Ok(cli::prefer_agent_pane(
                &leaves,
                &agents,
                &ws.active_pane_id(),
                None,
                prefer,
            ));
        }
        if !self.focused.is_empty() {
            return Ok(self.focused.clone());
        }
        if !self.selected.is_empty() {
            return self.preferred_pane_for(Some(&self.selected), prefer);
        }
        Err("no pane".into())
    }

    fn cli_pane_id(&self, pane: Option<&str>) -> Result<String, String> {
        self.preferred_pane(pane)
    }

    /// These sync paths reach this computer's tmux; a remote pane's calls
    /// go through [`App::remote_call`]. Never send to a remote pane's
    /// session name here.
    fn local_pane(&self, id: &str) -> Result<(), String> {
        match self.tab_for_pane(id).and_then(|w| w.host.as_deref()) {
            Some(host) => Err(self
                .machine_for(Some(host))
                .err()
                .unwrap_or_else(|| format!("pane '{id}' runs on {host}"))),
            None => Ok(()),
        }
    }

    fn write_pane(&self, id: &str, text: &str, enter: bool) -> Result<(), String> {
        self.local_pane(id)?;
        let session = catalog::session_name(id);
        tmux::send_prompt(&session, text, enter)
    }

    fn cli_send(&self, pane: Option<&str>, text: &str, enter: bool) -> Result<String, String> {
        let id = self.cli_pane_id(pane)?;
        self.write_pane(&id, text, enter)?;
        Ok(id)
    }

    fn cli_read(&self, pane: Option<&str>, lines: Option<u32>) -> Result<(String, String), String> {
        let id = self.cli_pane_id(pane)?;
        self.local_pane(&id)?;
        let session = catalog::session_name(&id);
        let text = tmux::capture_scrollback(&session)?;
        Ok((id, cli::last_lines(&text, lines)))
    }

    fn cli_whoami(
        &self,
        pane: Option<&str>,
        path: Option<&str>,
    ) -> Result<serde_json::Value, String> {
        let ws = if let Some(q) = pane {
            catalog::resolve_tab(&self.tabs, q)?
        } else if let Some(p) = path {
            catalog::resolve_tab(&self.tabs, p)?
        } else {
            return Err(
                "not in a Projects pane (pass --pane/--path or run from a Projects PTY)".into(),
            );
        };
        let pane_id = if let Some(q) = pane {
            if ws.owns_pane(q) {
                q.to_string()
            } else {
                self.preferred_pane(Some(&ws.id))?
            }
        } else {
            self.preferred_pane(Some(&ws.id))?
        };
        let st = self.pane_status.get(&pane_id);
        let project = catalog::resolve_project(&self.projects, &ws.project_id).ok();
        Ok(serde_json::json!({
            "pane": pane_id,
            "session": ws.id,
            "session_name": cli::display_name(ws),
            "project": ws.project_id,
            "project_name": project.map(|p| p.name.as_str()),
            "path": ws.path,
            "kind": cli::kind_str(ws.kind),
            "status": cli::status_str(st.map(|s| s.status).unwrap_or(ws.status)),
            "agent": st.and_then(|s| s.agent.clone()).or_else(|| ws.agent.clone()),
            "agent_session": st.and_then(|s| s.owner_session.clone()),
        }))
    }

    fn cli_wait(&mut self, inc: sola_call::Incoming) -> Task<Msg> {
        let want = match param_str(&inc.params, "status") {
            Some(s) => match cli::parse_status(&s) {
                Ok(st) => st,
                Err(e) => {
                    inc.reply.err(e);
                    return Task::none();
                }
            },
            None => status::AgentStatus::Done,
        };
        let pane = match self.cli_pane_id(param_str(&inc.params, "pane").as_deref()) {
            Ok(id) => id,
            Err(e) => {
                inc.reply.err(e);
                return Task::none();
            }
        };
        let secs = cli::wait_timeout_secs(inc.params.get("timeout").and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_i64().and_then(|n| u64::try_from(n).ok()))
        }));
        let fresh = inc
            .params
            .get("fresh")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let now = self
            .pane_status
            .get(&pane)
            .map(|s| s.status)
            .unwrap_or_default();
        if !fresh && now == want {
            inc.reply.ok(serde_json::json!({
                "pane": pane,
                "status": cli::status_str(want),
            }));
            return Task::none();
        }
        self.pending_waits.push(PendingWait {
            pane,
            want,
            fresh,
            armed: !fresh || now != want,
            reply: inc.reply,
            deadline: Instant::now() + Duration::from_secs(secs),
        });
        Task::none()
    }

    fn flush_waits(&mut self) {
        let now = Instant::now();
        let mut keep = Vec::new();
        for mut wait in self.pending_waits.drain(..) {
            if now >= wait.deadline {
                wait.reply.err(format!(
                    "timeout waiting for pane {} to be {}",
                    wait.pane,
                    cli::status_str(wait.want)
                ));
                continue;
            }
            let status = self
                .pane_status
                .get(&wait.pane)
                .map(|s| s.status)
                .unwrap_or_default();
            if wait.fresh && !wait.armed {
                if status != wait.want {
                    wait.armed = true;
                }
                keep.push(wait);
                continue;
            }
            if status == wait.want {
                wait.reply.ok(serde_json::json!({
                    "pane": wait.pane,
                    "status": cli::status_str(wait.want),
                }));
                continue;
            }
            keep.push(wait);
        }
        self.pending_waits = keep;
    }

    /// A folder of `~/Projects` here becomes a project in this catalog
    /// (no session yet: [`Self::on_host_sessions`] finds or makes them).
    fn register_project(&mut self, raw: &str) -> Result<String, String> {
        let raw = raw.trim();
        if raw.is_empty() {
            return Err("folder path required".into());
        }
        let root = match catalog::expand_user_path(raw).canonicalize() {
            Ok(p) if p.is_dir() => p,
            Ok(_) => return Err("not a folder".into()),
            Err(e) => return Err(format!("path: {e}")),
        };
        if self.projects.iter().any(|p| p.host.is_none() && p.root == root) {
            return Err("already a project".into());
        }
        let slug = spawn::slug(
            root.file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("project"),
        );
        let taken_p: HashSet<String> = self.projects.iter().map(|p| p.id.clone()).collect();
        let project_id = catalog::unique_id("proj", &slug, &taken_p);
        let (project, _) = catalog::project_from_root(&root, &project_id, "");
        self.projects.push(project);
        self.persist_catalog();
        Ok(project_id)
    }

    /// [`Self::register_project`] for folder `path` on `host` (checked by
    /// the caller's listing, not here: it is not on this computer).
    fn register_remote_project(&mut self, host: &str, path: &str) -> Result<String, String> {
        let host = sola_core::ssh::check_host(host)?;
        let root = catalog::remote_root(path)?;
        let folder = root.file_name().and_then(|s| s.to_str()).unwrap_or("project");
        let slug = spawn::slug(&format!("{host}-{folder}"));
        let taken_p: HashSet<String> = self.projects.iter().map(|p| p.id.clone()).collect();
        let project_id = catalog::unique_id("proj", &slug, &taken_p);
        let (project, _) = catalog::project_from_remote(host, &root, &project_id, "");
        tracing::info!(project = %project_id, %host, root = %root.display(), "remote project");
        self.projects.push(project);
        self.ensure_link(host);
        self.persist_catalog();
        Ok(project_id)
    }

    /// Project `project_id`'s computer listed its sessions: each one of
    /// this project not open here gets a window; with none anywhere, its
    /// main session starts (its id free on that computer). Then its
    /// windows come up, the first in front. With `only` (a session's id
    /// there, the chooser's pick), that session alone.
    fn on_host_sessions(
        &mut self,
        project_id: &str,
        found: Result<Vec<sessions::HostSession>, String>,
        only: Option<String>,
    ) -> Task<Msg> {
        let Some(project) = self.projects.iter().find(|p| p.id == project_id).cloned() else {
            return Task::none();
        };
        let found = found.unwrap_or_else(|e| {
            tracing::warn!(project = %project_id, "could not list its sessions: {e}");
            Vec::new()
        });
        let host = project.host.as_deref();
        let wanted = |s: &&sessions::HostSession| {
            s.project.as_deref() == Some(project.root.as_path())
                && only.as_deref().is_none_or(|id| s.id == id)
        };
        for s in found.iter().filter(wanted) {
            let key = catalog::key_for(&s.id, host);
            if self.tabs.iter().any(|w| w.id == key) {
                continue;
            }
            let mut name = s.name.clone().unwrap_or_else(|| catalog::name_from_id(&s.id));
            if catalog::session_name_taken(&self.tabs, project_id, &name) {
                name = format!("{name} ({})", s.id);
            }
            tracing::info!(project = %project_id, session = %key, "a session there; opening it here");
            self.tabs.push(catalog::Tab {
                id: key,
                project_id: project_id.to_string(),
                name,
                title: s.title.clone(),
                path: project.root.clone(),
                host: project.host.clone(),
                kind: catalog::kind_from(s.kind.as_deref(), &s.id),
                parent: None,
                layout: None,
                active_pane: None,
                status: status::AgentStatus::Idle,
                agent: None,
            });
        }
        let mut learn = Task::none();
        if self.tabs.iter().all(|w| w.project_id != project_id) {
            let live: HashSet<String> = found.iter().map(|s| s.id.clone()).collect();
            let key = self.add_main_tab(&project, &live);
            if host.is_some() {
                learn = self.learn_remote_root(&key);
            }
        }
        if self.selected.is_empty() {
            if let Some(first) = self.tabs.iter().find(|w| w.project_id == project_id) {
                self.selected = first.id.clone();
                self.focused = first.id.clone();
            }
        }
        self.persist_catalog();
        if let Some(key) = only.map(|id| catalog::key_for(&id, host)) {
            if self.tabs.iter().any(|w| w.id == key) {
                let show = self.show_tab(&key);
                return Task::batch([learn, show, self.nav_handed_off()]);
            }
            tracing::warn!(session = %key, "the chosen session is not there any more");
        }
        let show = self.show_project(project_id);
        Task::batch([learn, show, self.nav_handed_off()])
    }

    /// A new main session for `project`: `ws-main` here when that is free
    /// (as before), `ws-<folder>` on another computer; never an id `live`
    /// (that computer's sessions) or this catalog has there.
    fn add_main_tab(&mut self, project: &catalog::Project, live: &HashSet<String>) -> String {
        let host = project.host.as_deref();
        let mut taken: HashSet<String> = self
            .tabs
            .iter()
            .filter(|w| w.host.as_deref() == host)
            .map(|w| catalog::bare_id(&w.id).to_string())
            .collect();
        taken.extend(live.iter().cloned());
        let (_, mut tab) = match host {
            None => {
                let id = catalog::main_tab_id(&project.root, &taken);
                catalog::project_from_root(&project.root, &project.id, &id)
            }
            Some(h) => {
                let folder = project.root.file_name().and_then(|s| s.to_str()).unwrap_or("project");
                let id = catalog::unique_id("ws", &spawn::slug(folder), &taken);
                catalog::project_from_remote(h, &project.root, &project.id, &id)
            }
        };
        tab.id = catalog::key_for(catalog::bare_id(&tab.id), host);
        let key = tab.id.clone();
        self.tabs.push(tab);
        key
    }

    /// Stop drawing this pane. Caller must `close()` the result (on the
    /// iced thread only when the tmux session name may be reused next,
    /// e.g. last-leaf ⌘W).
    fn detach_pane(&mut self, id: &str) -> DetachedPane {
        let backend = self.runtimes.remove(id).map(|rt| rt.backend);
        self.pane_status.remove(id);
        self.pane_grids.remove(id);
        self.remote_down.remove(id);
        DetachedPane {
            backend,
            session: catalog::session_name(id),
            host: self.tab_for_pane(id).and_then(|w| w.host.clone()),
        }
    }

    /// Where a session window's pane sits, in window coordinates: under
    /// the kit frame's titlebar (none in Cinema). Without the titlebar the
    /// grid had two rows more than fit, the last ones below the window's
    /// edge.
    fn content_rect(&self, window: window::Id) -> term_state::Rect {
        let size = self.windows.size(window).unwrap_or(DEFAULT_WINDOW);
        // The titlebar, then the session's bar ([`bar`]); Cinema has neither.
        let top = match self.chrome(window) {
            sola_kit::Chrome::Bare => 0.0,
            _ => sola_kit::components::window_frame::HEIGHT + sola_kit::components::style::BAR_H,
        };
        term_state::Rect {
            x: 0.0,
            y: top,
            w: size.width,
            h: (size.height - top).max(0.0),
        }
    }

    /// Size each window's session, and its drop-down, to the window.
    fn resize_all_panes(&mut self) {
        let targets: Vec<(String, u16, u16)> = self
            .windows
            .iter()
            .flat_map(|(_, id)| {
                let (c, r) = self.pane_grid(id);
                let (dc, dr) = self.drop_grid(id);
                [(id.to_string(), c, r), (dropdown::pane_id(id), dc, dr)]
            })
            .collect();
        for (pane_id, cols, rows) in targets {
            if self.pane_grids.get(&pane_id) == Some(&(cols, rows)) {
                continue;
            }
            let Some(rt) = self.runtimes.get(&pane_id) else {
                continue;
            };
            rt.emulator.resize(cols, rows);
            rt.backend.resize_client(cols, rows);
            rt.backend.sigwinch();
            rt.cache.clear();
            self.pane_grids.insert(pane_id, (cols, rows));
        }
    }

    fn dialog_open(&self) -> bool {
        self.spawn.is_open() || self.end.is_open()
    }

    fn copy_selection(&self) -> Task<Msg> {
        if self.spawn.is_open() && !self.spawn.name.is_empty() {
            return iced::clipboard::write(self.spawn.name.clone());
        }
        if let Some(nav) = self.focused_navigator() {
            return match nav.query.is_empty() {
                true => Task::none(),
                false => iced::clipboard::write(nav.query.clone()),
            };
        }
        // The drop-down's selection, else the session's.
        let text = [self.key_pane(), self.focused.clone()]
            .iter()
            .filter_map(|pane| self.runtimes.get(pane))
            .filter_map(|rt| rt.emulator.term().lock().selection_to_string())
            .find(|s| !s.is_empty());
        match text {
            Some(s) => iced::clipboard::write(s),
            None => Task::none(),
        }
    }

    /// What was picked in a pane's desk menu.
    fn on_desk_pick(&mut self, pane: String, pick: sola_kit::desk_menu::DeskPick) -> Task<Msg> {
        use sola_kit::desk_menu::{self as desk_menu, DeskPick};
        match pick {
            DeskPick::Action(id) if id == desk::COPY => {
                let Some(rt) = self.runtimes.get(&pane) else {
                    return Task::none();
                };
                match rt.emulator.term().lock().selection_to_string() {
                    Some(s) if !s.is_empty() => desk_menu::copy(s),
                    _ => Task::none(),
                }
            }
            DeskPick::Action(id) if id == desk::PASTE => {
                desk_menu::paste_task().map(move |text| Msg::DeskPaste(pane.clone(), text))
            }
            DeskPick::VaultInsert { ticket } => desk_menu::redeem_task(ticket)
                .map(move |value| Msg::DeskInsert(pane.clone(), value)),
            _ => Task::none(),
        }
    }

    fn paste_clipboard(&self) -> Task<Msg> {
        iced::clipboard::read().map(Msg::Pasted)
    }

    /// The clipboard has no text to type. A picture goes to the pane's
    /// agent by the key it takes one with: it reads the clipboard itself
    /// (Joshua, 2026-11-08). Not to a shell, where that key quotes the next.
    fn paste_image(&self, pane: String) -> Task<Msg> {
        if !self.pane_status.get(&pane).is_some_and(|s| s.agent.is_some()) {
            return Task::none();
        }
        Task::perform(
            async {
                tokio::task::spawn_blocking(sola_kit::clipboard::has_image)
                    .await
                    .unwrap_or(false)
            },
            move |yes| Msg::PasteImage(pane, yes),
        )
    }

    fn on_pasted(&mut self, text: Option<String>) -> Task<Msg> {
        let Some(text) = text else {
            let in_field = self.spawn.is_open()
                || self.windows.focused.is_some_and(|w| self.navigators.contains_key(&w));
            return if in_field { Task::none() } else { self.paste_image(self.key_pane()) };
        };
        if self.spawn.is_open() {
            self.spawn.name.push_str(&text.replace('\n', ""));
            return Task::none();
        }
        if let Some(window) = self.windows.focused.filter(|w| self.navigators.contains_key(w)) {
            let query = match self.navigators.get(&window) {
                Some(nav) => format!("{}{}", nav.query, text.replace('\n', "")),
                None => return Task::none(),
            };
            return self.on_nav(window, NavMsg::Query(query));
        }
        let Some(rt) = self.runtimes.get(&self.key_pane()) else {
            return Task::none();
        };
        let mode = { *rt.emulator.term().lock().mode() };
        rt.backend.write(&input::paste(&text, mode));
        Task::none()
    }

    fn on_input(&mut self, event: iced::Event) -> Task<Msg> {
        // Modifier tracking must run even while a card is open. ⌘T and ⌘N open those dialogs; if Super-up is
        // dropped here, `keys_held_mods` / a latched snapshot keep LOGO
        // and every later key is swallowed until quit.
        if let iced::Event::Keyboard(keyboard::Event::ModifiersChanged(mods)) = event {
            self.keyboard_mods = mods;
            scope::touch_none();
            return Task::none();
        }
        if let iced::Event::Keyboard(keyboard::Event::KeyReleased {
            key, physical_key, ..
        }) = &event
        {
            self.apply_modifier_key(key, physical_key, false);
            scope::touch_none();
            return Task::none();
        }
        // A navigator's keys are its own: never a session's terminal.
        if let Some(window) = self.windows.focused.filter(|w| self.navigators.contains_key(w)) {
            return self.nav_key(window, &event);
        }

        if let iced::Event::Keyboard(keyboard::Event::KeyPressed {
            key: keyboard::Key::Named(keyboard::key::Named::Escape),
            ..
        }) = &event
        {
            if self.dialog_open() {
                self.spawn = cards::SpawnDraft::default();
                self.end = cards::EndDraft::default();
                return Task::none();
            }
        }
        if self.dialog_open() {
            // Its field has the key; that is its own message.
            scope::touch_none();
            return Task::none();
        }

        let iced::Event::Keyboard(keyboard::Event::KeyPressed {
            key,
            modified_key,
            physical_key,
            modifiers,
            location,
            text,
            repeat,
            ..
        }) = event
        else {
            return Task::none();
        };

        self.apply_modifier_key(&key, &physical_key, true);
        if modifier_key_bit(&key, &physical_key).is_some() {
            scope::touch_none();
            return Task::none();
        }

        let modifiers = input::merge_modifiers(modifiers, self.keyboard_mods, self.keys_held_mods);
        if modifiers.logo() {
            scope::touch_none();
            return Task::none();
        }

        let pane = self.key_pane();
        let Some(rt) = self.runtimes.get(&pane) else {
            return Task::none();
        };
        let mut mode = { *rt.emulator.term().lock().mode() };
        if extkeys::level(&pane) >= 1 {
            mode |= alacritty_terminal::term::TermMode::DISAMBIGUATE_ESC_CODES;
        }
        let mods = Mods::from(modifiers);
        let enter_key = match (&key, &modified_key) {
            (keyboard::Key::Named(keyboard::key::Named::Enter), _)
            | (_, keyboard::Key::Named(keyboard::key::Named::Enter)) => {
                keyboard::Key::Named(keyboard::key::Named::Enter)
            }
            _ => modified_key.clone(),
        };
        let Some(bytes) = input::resolve_bytes(&input::KeyInput {
            key: &key,
            modified_key: &enter_key,
            mods,
            mode,
            location,
            text: text.as_deref(),
            repeat,
            modify_other_keys: extkeys::level(&pane) >= 1,
        }) else {
            return Task::none();
        };
        if let Some(pending) = self.history_pending.get_mut(&pane) {
            *pending = 0;
        }
        {
            let term = rt.emulator.term();
            let mut guard = term.lock();
            if guard.grid().display_offset() != 0 {
                guard.scroll_display(alacritty_terminal::grid::Scroll::Bottom);
            }
        }
        rt.backend.write(&bytes);
        self.touch_pane(&pane);
        Task::none()
    }

    fn apply_modifier_key(
        &mut self,
        key: &keyboard::Key,
        physical: &keyboard::key::Physical,
        pressed: bool,
    ) {
        let Some(bit) = modifier_key_bit(key, physical) else {
            return;
        };
        if pressed {
            self.keys_held_mods = self.keys_held_mods | bit;
        } else {
            self.keys_held_mods = self.keys_held_mods & !bit;
        }
    }
}

fn modifier_key_bit(
    key: &keyboard::Key,
    physical: &keyboard::key::Physical,
) -> Option<keyboard::Modifiers> {
    use keyboard::key::{Code, Named, Physical};
    if let keyboard::Key::Named(n) = key {
        match n {
            Named::Shift => return Some(keyboard::Modifiers::SHIFT),
            Named::Control => return Some(keyboard::Modifiers::CTRL),
            Named::Alt => return Some(keyboard::Modifiers::ALT),
            Named::Super | Named::Meta => return Some(keyboard::Modifiers::LOGO),
            _ => {}
        }
    }
    match physical {
        Physical::Code(Code::ShiftLeft | Code::ShiftRight) => Some(keyboard::Modifiers::SHIFT),
        Physical::Code(Code::ControlLeft | Code::ControlRight) => Some(keyboard::Modifiers::CTRL),
        Physical::Code(Code::AltLeft | Code::AltRight) => Some(keyboard::Modifiers::ALT),
        Physical::Code(Code::SuperLeft | Code::SuperRight) => Some(keyboard::Modifiers::LOGO),
        _ => None,
    }
}

fn param_str(params: &serde_json::Value, key: &str) -> Option<String> {
    params
        .get(key)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn param_bool(params: &serde_json::Value, key: &str) -> bool {
    params.get(key).and_then(|v| v.as_bool()).unwrap_or(false)
}
