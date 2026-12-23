//! Shell — central state for the iced shell. Bus dispatch lives in
//! `bus.rs`; per-window handlers are filled in by tasks 5-10.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use sola_bus::topics::{
    AppMenuPayload, ApplicationsConfig, CompositionEntry, FocusTarget, FrameUpdate,
    MenuActionPayload, RegisteredChord, TabLayout, Topic, Window, Zone,
};
use sola_core::KeyChord;
use sola_kit::theme;

use crate::keys;
use crate::launcher::state::LauncherState;
use crate::menu::state::MenuCache;
use crate::menubar;
use crate::menubar::{FlashTarget, MenubarState};
use crate::selection::state::SelectionState;
use crate::shortcuts::state::ShortcutsState;
use crate::stacks::Stacks;
use crate::zoning::ZoningState;

pub mod adapt;
pub mod agents;
pub mod bus;
pub mod cycle;
pub mod desk;
pub mod dropdown;
pub mod projects;
pub mod kept;
pub mod vault;
pub mod web;
pub mod workspaces;
pub mod zones;

/// Set by flower **Exit Sola** so `main` can exit 0. Compositor death
/// leaves this false so the supervisor restarts us
/// (`restart=on-failure` on Oath; NixOS process manager always respawns).
static CLEAN_SHUTDOWN: AtomicBool = AtomicBool::new(false);

pub(crate) fn mark_clean_shutdown() {
    CLEAN_SHUTDOWN.store(true, Ordering::SeqCst);
}

pub(crate) fn clean_shutdown() -> bool {
    CLEAN_SHUTDOWN.load(Ordering::SeqCst)
}

/// Emit/retract on the kit bus if it is installed. No-op in unit tests.
fn with_bus(f: impl FnOnce(&mut sola_bus::BusClient)) {
    let Some(slot) = sola_kit::app::try_bus() else {
        return;
    };
    match slot.lock() {
        Ok(mut bus) => f(&mut bus),
        Err(poisoned) => f(&mut poisoned.into_inner()),
    }
}

/// Calendar's app id: the clock's panel opens its events there.
const CALENDAR_APP: &str = "sola-calendar";
pub(crate) const MAIL_APP: &str = "sola-mail";

/// Ask Calendar to show event `id` (as a reminder card's click does).
fn emit_calendar_event(id: String) {
    with_bus(|bus| {
        let _ = bus.emit(Topic::NotificationActivate(
            sola_bus::topics::NotificationActivate {
                id: format!("clock:{id}"),
                app_id: CALENDAR_APP.into(),
                tab_id: None,
                url: Some(id),
            },
        ));
    });
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowKind {
    Menubar,
    Menu,
    Launcher,
    Selection,
    Notify,
    Shortcuts,
    /// The tab bar (Next), docked left.
    TabBar,
}

/// Live-swapchain slots: menu, launcher, selection, notify, shortcuts.
const OVERLAY_LIVE_SLOTS: usize = 5;

#[derive(Clone, Debug)]
pub enum Msg {
    Bus(Arc<sola_bus::Message>),
    /// A key capture outlived its time (Settings went away mid-capture).
    KeyCaptureExpire(u64),
    /// The drop-down program of this start ended ([`dropdown`]).
    DropDownEnded(u64),
    /// Fired by `iced::window::open`'s Task when a window's OS handle is ready.
    WindowOpened(WindowKind, iced::window::Id),
    /// Overlay iced swapchain size (after Wayland configure). Used to delay
    /// Composition until the buffer is live, not the parked 2×2.
    OverlayIcedResized {
        id: iced::window::Id,
        size: iced::Size,
    },
    /// Next-tick hop after a live overlay resize so view/present run first.
    CommitOverlayShow,
    /// Open the menu at the given app-menu index (0 = app-name slot).
    /// `is_system` true means the system-menu button was pressed.
    OpenMenu {
        index: usize,
        is_system: bool,
    },
    /// Hover over a menu label — only re-opens if a different menu is already open.
    HoverMenu {
        index: usize,
        is_system: bool,
    },
    /// Close the currently open menu (backdrop click, focus change, Escape, etc.)
    CloseMenu,
    /// User selected a menu action: route to bus and close menu.
    MenuAction {
        app_id: String,
        action_id: String,
    },
    /// Clock subscription tick.
    ClockTick,
    /// New system-stats sample from the background sampler.
    StatsTick(std::sync::Arc<crate::stats::Snapshot>),
    /// Toggle the calendar dropdown (clicking the menubar clock).
    ToggleCalendar,
    /// Toggle a stat detail panel (clicking a menubar indicator).
    ToggleStatPanel(crate::stats::Metric),
    /// Step the calendar to the previous month.
    CalendarPrevMonth,
    /// Step the calendar to the next month.
    CalendarNextMonth,
    /// Reset the calendar to the current month.
    CalendarToday,
    /// An event in the clock's panel: show it in Calendar (an empty id
    /// just opens Calendar).
    CalendarOpenEvent(String),
    /// Expire the toast for `generation` if it matches the current generation.
    ToastExpire(u64),
    /// A launch's ghost row times out (its window never came).
    LaunchExpire(u64),
    /// End a menubar shortcut-flash for `generation` if it's still current.
    MenuFlashExpire(u64),
    // --- Launcher messages ---
    /// Open the launcher: snapshot focus, reset query, focus text input.
    OpenLauncher,
    /// Close the launcher and restore prior focus.
    CloseLauncher,
    /// Query text changed — re-filter application list.
    LauncherQuery(String),
    /// Arrow-key navigation within the filtered list.
    LauncherNav {
        up: bool,
    },
    /// Launch the selected application and close the launcher.
    Launch,
    /// Launch a specific app by id (row click — not the keyboard selection).
    LaunchApp(String),
    /// Escape in the launcher: a stage back (naming → projects → apps),
    /// else close.
    LauncherEscape,
    /// A row of the Browser field clicked.
    LauncherPick(usize),
    /// An app answered `window.navigate` (the launcher's Projects or
    /// Design row): its label, and how it went.
    NavigatorWindow(String, Result<(), String>),
    /// Super+K / flower menu: show the keyboard-shortcuts overlay.
    OpenShortcuts,
    /// Dismiss the shortcuts overlay and restore prior focus.
    CloseShortcuts,
    /// Filter text in the shortcuts overlay.
    ShortcutsQuery(String),
    /// Activate the selected shortcuts row (Enter).
    ShortcutsActivate,
    /// Activate a visible shortcuts row by filtered index (click).
    ShortcutsPick(usize),
    /// An icon in the top row's notifications island: its app's newest
    /// notification, as if its card were clicked, else the app raised.
    RaiseLit(String),
    /// The bar's Sleep button.
    SleepButton,
    /// A sleep, restart or shut down came back: from sleep, the machine is
    /// awake again.
    PowerDone(crate::power::Kind, Result<(), &'static str>),
    /// Expire a live notification banner (`NotifyState` generation).
    NotifyExpire(u64),
    /// Animation tick while a banner is entering or leaving.
    NotifyTick,
    /// Click a card: raise its app, the card goes.
    NotifyActivate(String),
    /// × without raising.
    NotifyDismiss(String),
    /// Your answer to an app asking to be a handler: `true` is Use.
    HandlerAnswer(bool),
    /// Open / close the volume popover.
    ToggleAudio,
    /// Snapshot from the PipeWire worker.
    Audio(crate::audio::Event),
    /// Volume / mute / default-device controls.
    AudioUi(crate::audio::UiMsg),
    /// Open / close the Bluetooth popover.
    ToggleBluetooth,
    /// Snapshot / agent events from the BlueZ worker.
    Bluetooth(crate::bluetooth::Event),
    /// Panel controls (power, add, pair, disconnect, agent reply).
    BluetoothUi(crate::bluetooth::UiMsg),
    /// Battery answer (or silence) from the Lamzu receiver.
    Mouse(crate::mouse::Event),
    /// Focus-follows-mouse delay fired: focus `window_id` (no raise) if
    /// `generation` still matches.
    FocusHoverFire {
        window_id: u32,
        generation: u64,
    },
    /// Show the focused app's next (or, `back`, previous) window on the
    /// workspace, in bar order (Super+` / Super+Shift+`).
    CycleApp { back: bool },
    /// Show the next (or previous) window whose place covers the pointer
    /// (Super+CapsLock / Super+Shift+CapsLock).
    CycleHere { back: bool },
    /// A tab bar row was clicked: show that window in its zone.
    ShowTab(u32),
    /// A tab bar row's stoplight: close that window, as its own close would.
    CloseWindow(u32),
    /// An agent island clicked: its session's window comes up.
    AgentIslandShow(String),
    /// An agent island's close: it goes, the session goes on.
    AgentIslandDismiss(String),
    /// The +N island: the agent islands that did not fit.
    AgentIslandList,
    /// The background picture was sampled for the adapted theme.
    AdaptSampled(
        sola_bus::topics::Background,
        Result<Vec<sola_core::theme::Scheme>, String>,
    ),
    /// Open (or close) the workspace menu (the tab bar's head) for the
    /// showing workspace.
    WorkspaceMenu(usize),
    /// A click on a workspace island: its place, and its left edge.
    WorkspaceIslandClick { index: usize, x: f32 },
    /// A dragged workspace island passed another.
    WorkspaceIslandMove { from: usize, to: usize },
    /// A workspace island's dot: Super+Tab stops there, or not.
    WorkspaceCycle(usize),
    /// The rename field changed.
    WorkspaceRenameInput(String),
    /// Return in the rename field.
    WorkspaceRenameCommit,
    /// Tab bar pointer / drag gesture.
    TabBar(sola_kit::components::SidebarMsg),
    /// A selection screenshot: freeze the output, then open the selection marquee.
    OpenSelection,
    /// RGBA freeze for a selection screenshot finished (call plane). Overlay opens
    /// only after this so menus/selections stay in the still.
    SelectionFreeze {
        generation: u64,
        result: Result<FreezeImage, String>,
    },
    /// Freeze texture is on the GPU; overlay may join composition.
    SelectionTextureReady,
    /// Escape / cancel selection without capturing.
    CloseSelection,
    /// Pointer down on the selection overlay (compositor-space coords).
    SelectionPress {
        x: f32,
        y: f32,
    },
    /// Pointer move while dragging a selection.
    SelectionMove {
        x: f32,
        y: f32,
    },
    /// Pointer up — finish region capture if large enough.
    SelectionRelease {
        x: f32,
        y: f32,
    },
    /// `compositor.screenshot` finished (call plane, not the bus).
    ScreenshotDone(Result<(), String>),
    /// The desk menu (`crate::desk_menu`).
    Desk(crate::desk_menu::DeskMsg),
    /// The flower menu's Lock Vault came back (`app::vault`).
    VaultLocked(Result<(), String>),
    /// Arrows or Return in a shell overlay: the desk menu's while it is
    /// open, else the launcher's and the shortcuts'.
    OverlayKey(crate::desk_menu::Key),
    Noop,
}

/// Frozen full-output RGBA for the selection overlay. Handle clone is cheap
/// (refcount); Debug omits the pixel buffer.
#[derive(Clone)]
pub struct FreezeImage {
    pub handle: iced::widget::image::Handle,
    pub width: u32,
    pub height: u32,
}

impl std::fmt::Debug for FreezeImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FreezeImage")
            .field("width", &self.width)
            .field("height", &self.height)
            .finish()
    }
}

/// Which non-menu panel the Menu window is hosting.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Panel {
    Calendar,
    Stat(crate::stats::Metric),
    Bluetooth,
    Audio,
    /// The workspace menu, under the tab bar's head.
    Workspace(usize),
    /// Renaming a workspace (`workspace.renaming`).
    RenameWorkspace,
    /// The agent islands that did not fit (the +N island).
    AgentIslands,
    /// The desk menu over an app's window (`Shell::desk`).
    DeskMenu,
}

/// In-flight launcher spawn waiting for a first matching window (or timeout).
///
/// Shows a menubar toast (`Opening {label}…`) so slow cold starts are not
/// silent. Cleared when a new window with a matching `app_id` appears, on
/// launch failure / early exit, or when the toast generation expires.
#[derive(Debug, Clone)]
pub struct PendingLaunch {
    /// Catalog `app_id` from the launcher entry.
    pub app_id: String,
    /// The app's name, for the tab bar's ghost row.
    pub label: String,
    /// Bumped per launch: a timeout clears only its own.
    pub generation: u64,
    /// Window ids already present for this app at launch time. A resolve
    /// requires a **new** window so re-launching an already-open app does not
    /// dismiss against the existing surface.
    pub existing_wids: HashSet<u32>,
}

/// How long the ghost row waits for the app's window before it goes.
const OPENING_SECS: u64 = 20;

pub struct Shell {
    pub theme: iced::Theme,
    /// Shell-specific chrome (shell-* tokens) — colors with alpha +
    /// launcher spacing. Refreshed alongside `theme` on every
    /// Topic::Theme delivery.
    pub style: theme::ShellStyle,

    // iced window ids — None until the daemon opens each window.
    pub menubar_window_id: Option<iced::window::Id>,
    pub menu_window_id: Option<iced::window::Id>,
    pub launcher_window_id: Option<iced::window::Id>,
    pub selection_window_id: Option<iced::window::Id>,
    pub notify_window_id: Option<iced::window::Id>,
    pub shortcuts_window_id: Option<iced::window::Id>,
    pub tabbar_window_id: Option<iced::window::Id>,

    /// The tab bar's model: zones, their tabs, what each shows.
    pub tabs: Stacks,
    /// Announced tabs (`Topic::Tab`) and the windows they are.
    pub pairing: crate::pairing::Pairing,
    /// What each tab is doing (`Topic::TabActivity`), by tab key: the
    /// mark on its bar row.
    pub tab_activity: HashMap<String, sola_bus::topics::Activity>,
    /// Each tab's own icon (a page's favicon), by tab key: its row shows it
    /// in place of the app's.
    pub tab_icons: HashMap<String, String>,
    /// New tabs waiting for their windows, by key: the tab each was opened
    /// from (`Topic::TabOpener`).
    pub tab_openers: HashMap<String, String>,
    /// The tab each window names (`WindowFacts.tab`), by window id: its
    /// tab's token, which pairing goes by first.
    pub window_tabs: HashMap<u32, String>,
    /// What sola-river last said of each window (`Topic::WindowFacts`), to
    /// tell which fact changed.
    window_facts: HashMap<u32, sola_bus::topics::WindowFacts>,
    /// The bus has replayed what it holds (`Topic::Replayed`): the zone
    /// grid and the bar's saved layout are in, so windows can be placed.
    pub replayed: bool,
    /// The window list that came before that, placed once it has.
    pub held_windows: Option<Vec<Window>>,
    /// Agent sessions' islands in the top row.
    pub agents: crate::agents::AgentIslands,
    /// The theme's colors following the background picture.
    pub adapt: crate::adapt::Adapt,
    /// The look each background picture keeps (`Appearance.pictures`).
    pub pictures: crate::pictures::Pictures,
    /// The idle fade is full (`IdleFade.out`): every window is out of
    /// sight, so no tab window counts as on screen.
    pub desk_out: bool,
    /// Lock when the idle fade is complete (`Appearance.lock_idle`).
    pub lock_idle: bool,
    /// Sleep when the idle is done (`Appearance.sleep_idle`).
    pub sleep_idle: bool,
    /// A sleep, restart or shut down is under way.
    pub power_busy: bool,
    /// A sleep waits for the screen to go black (`Topic::BlackedOut`).
    pub sleep_waiting: bool,
    /// The idle has run its course (`IdleFade.done`).
    pub idle_done: bool,
    /// The apps kept in the sidebar, and its Sleep button
    /// (`Topic::KeptApps`).
    pub kept: sola_bus::topics::KeptApps,
    pub tabbar: crate::tabbar::TabBarState,
    /// Each window's last published `Topic::WindowPlace`.
    pub places: crate::place::PlaceState,
    /// Workspace focus memory, what was published, a rename in progress.
    pub workspace: workspaces::WorkspaceState,
    /// The shell's own files (tab places, floats); `None` in
    /// tests, which save nothing.
    files: Option<crate::saved_state::ShellFiles>,
    /// Last `TabLayout` saved; skip identical saves.
    last_tab_layout: Option<TabLayout>,
    /// A parent (`WindowFacts.parent`) that came before its window's `Windows` entry.
    pending_parents: HashMap<u32, u32>,
    /// Windows that asked for fullscreen before their `Windows` entry: they
    /// are placed in Cinema.
    pending_fullscreen: HashSet<u32>,
    /// The first `Windows` list has been placed (windows in it were up
    /// before this shell started).
    windows_seen: bool,

    // Focus
    pub focused_app_id: Option<String>,
    pub focused_window_id: Option<u32>,
    /// Window currently under the pointer (`Topic::MouseEntered` /
    /// `MouseLeft`); the focus-follows-mouse dwell fires only if the
    /// pointer is still on its window.
    pub pointer_window_id: Option<u32>,
    /// Where the pointer was when the last chord fired (sola-river's
    /// `ChordEvent.pointer`): Super+CapsLock steps the windows under it.
    pub chord_pointer: Option<(i32, i32)>,
    /// Generation counter for the focus-follows-mouse dwell timer. Bumped on
    /// every enter/leave so a superseded `FocusHoverFire` is a no-op — gives
    /// a short grace period when mousing across apps toward the menubar.
    pub pending_focus_generation: u64,

    // MRU (most-recently-used)
    pub mru_apps: Vec<String>,
    /// Most-recently-focused window per app, for raising an app.
    pub mru_window_by_app: HashMap<String, u32>,

    // Window registry (from Topic::Windows — sola-river)
    pub known_windows: Vec<Window>,
    /// Maps (app_id, title) → window_id for fast lookup.
    pub window_id_by_key: HashMap<(String, String), u32>,
    /// Last composition stack (window_ids bottom→top) we emitted on the bus.
    /// Used to skip redundant `Topic::Composition` when only titles changed.
    pub last_composition: Vec<u32>,
    /// Last registered-chord set we emitted; skip identical re-emits that
    /// still force a River manage cycle (title-only Windows storms).
    pub last_registered_chords: Vec<RegisteredChord>,
    /// The system actions and their keys now (`crate::bindings`).
    pub keys: crate::bindings::Bindings,
    /// Counts key captures, so a stale timeout ends none.
    pub key_capture_gen: u64,
    /// The Cinema tab on screen: the only tab in the compositor's
    /// fullscreen.
    pub cinema_shown: Option<u32>,
    /// Drop-down terminals over an app in Cinema, and the one down.
    pub drop_down: dropdown::DropDowns,

    // Application catalog (built-ins + user entries from Topic::Application)
    pub applications: ApplicationsConfig,

    // Menu cache (built up from Topic::SetAppMenu replays)
    pub menus: MenuCache,

    // Output geometry (from Topic::OutputGeometry; i32 matches OutputGeometry fields)
    pub output_size: Option<(i32, i32)>,

    // Per-window / per-surface state
    pub menu_open: bool,
    pub menu_anchor_x: f32,
    /// Index of the currently open menu (menus[n] of the focused app).
    /// None when no menu is open.
    pub current_open_index: Option<usize>,
    /// True when the currently open menu is the system menu (shell's own menu),
    /// false when it's a focused-app menu.
    pub current_open_is_system: bool,
    /// Which panel (calendar or stat graph) the Menu window is hosting, when
    /// `menu_open` is true and no app/system menu dropdown is active.
    /// `None` means the window is showing a regular menu dropdown.
    pub open_panel: Option<Panel>,
    /// The month shown in the calendar — always the 1st of that month.
    pub calendar_month: chrono::NaiveDate,
    pub launcher: LauncherState,
    pub shortcuts: ShortcutsState,
    pub selection: SelectionState,
    pub notify: crate::notify::NotifyState,
    /// Menubar Bluetooth chip + popover (in-process BlueZ).
    pub bluetooth: crate::bluetooth::Ui,
    /// Menubar volume chip + popover (PipeWire / wpctl).
    pub audio: crate::audio::Ui,
    /// Menubar mouse battery chip (Lamzu receiver over hidraw).
    pub mouse: crate::mouse::Ui,
    /// Window that should keep keyboard after a shell-initiated capture
    /// finishes. Set when a screenshot capture starts.
    pub screenshot_return_focus: Option<u32>,
    /// When `Some(app_id)`, the next `on_windows` "new app mapped" focus
    /// steal for that app is skipped (screenshot cold-launch of preview
    /// must not yank the keyboard off the pre-capture app).
    pub suppress_map_focus_for: Option<String>,
    pub zoning: ZoningState,

    // Menubar state (clock, toast, label positions)
    pub menubar: MenubarState,

    /// Launcher spawn waiting for a matching window, if any.
    pub pending_launch: Option<PendingLaunch>,

    /// Latest system-stats sample for the menubar indicators + panels.
    pub stats: std::sync::Arc<crate::stats::Snapshot>,
    /// Per-metric history for the dropdown graphs (cpu, mem, net-down, net-up).
    pub cpu_hist: crate::stats::History,
    pub mem_hist: crate::stats::History,
    pub net_down_hist: crate::stats::History,
    pub net_up_hist: crate::stats::History,
    pub gpu_hist: crate::stats::History,
    pub vram_hist: crate::stats::History,
    /// Last unread count per app (`Topic::MailStatus`, `Topic::AppUnread`),
    /// keyed by lowercase `app_id`. A badge shows only while the app is mapped
    /// and its count is > 0.
    pub app_unread: BTreeMap<String, u32>,
    /// The vault is unlocked (`Topic::VaultState`): the flower menu has
    /// Lock Vault.
    pub vault_unlocked: bool,
    /// Calendar's coming days (`Topic::CalendarAgenda`): the clock's
    /// panel lists today's. `None` until Calendar has published.
    pub calendar_agenda: Option<sola_bus::topics::CalendarAgenda>,
    /// An event to show once Calendar's window appears (the clock's panel
    /// launched it to open one).
    pub calendar_event_pending: Option<String>,
    /// Iced-reported live swapchain for menu / launcher /
    /// selection / notify / shortcuts. Composition waits on this so River
    /// does not show a stretched 2×2.
    overlay_iced_live: [bool; OVERLAY_LIVE_SLOTS],
    /// The desk menu, while one is open (`Panel::DeskMenu`).
    pub desk: Option<crate::desk_menu::DeskMenu>,
    /// Counts desk menus, so a late vault answer finds only its own.
    desk_generation: u64,
    /// The desk menu's overlay rectangle last framed.
    desk_frame_sent: Option<crate::desk_menu::place::Rect>,
    /// The app window last clicked (`Topic::MouseClicked`): where a desk
    /// menu opens.
    pub last_clicked_window: Option<u32>,
}

impl Shell {
    /// Wayland app_id / bus app_id for the shell's own surfaces.
    pub const APP_ID: &'static str = "sola-shell";

    /// Boot the daemon: menubar first. Menu / launcher / selection
    /// park at 2×2 after the menubar maps so show is Frame + iced resize,
    /// not a new map — without keeping 5K swapchains while dismissed.
    pub fn boot() -> (Self, iced::Task<Msg>) {
        let theme = theme::default_theme();

        // Seed Topic::Theme only on a cold first boot (nothing persisted
        // yet), so other kit apps have a sticky value to replay against on
        // connect. On every later boot the bus has already restored the
        // user's selected theme from `theme/current.yaml` and replays it to
        // us — adopted via `on_theme`. Emitting our compile-time default here
        // unconditionally would clobber that selection: `Topic::Theme` is
        // persistent, so the emit overwrites the file, and the
        // most-recently-selected theme would be lost on startup. main()
        // installs BusSetup before iced starts, so the bus lock is safe here.
        let bus_theme = theme::to_bus_theme();
        let persisted = sola_bus::topics::Topic::Theme(bus_theme.clone()).path_for();
        if !persisted.exists() {
            if let Ok(mut bus) = sola_kit::app::bus().lock() {
                let _ = bus.emit(sola_bus::topics::Topic::Theme(bus_theme));
            }
        }

        let (menubar_id, menubar_task) = menubar::open_window();
        let task = menubar_task.map(|id| Msg::WindowOpened(WindowKind::Menubar, id));

        let mut state = Self {
            theme,
            style: theme::ShellStyle::default(),
            menubar_window_id: Some(menubar_id),
            menu_window_id: None,
            launcher_window_id: None,
            selection_window_id: None,
            notify_window_id: None,
            shortcuts_window_id: None,
            tabbar_window_id: None,
            tabs: Stacks::new(),
            pairing: crate::pairing::Pairing::default(),
            tab_activity: HashMap::new(),
            tab_icons: HashMap::new(),
            tab_openers: HashMap::new(),
            window_tabs: HashMap::new(),
            window_facts: HashMap::new(),
            replayed: false,
            held_windows: None,
            agents: Default::default(),
            adapt: Default::default(),
            pictures: Default::default(),
            desk_out: false,
            lock_idle: false,
            sleep_idle: false,
            power_busy: false,
            sleep_waiting: false,
            idle_done: false,
            kept: Default::default(),
            tabbar: crate::tabbar::TabBarState::default(),
            places: crate::place::PlaceState::default(),
            workspace: workspaces::WorkspaceState::default(),
            files: None,
            last_tab_layout: None,
            pending_parents: HashMap::new(),
            pending_fullscreen: HashSet::new(),
            windows_seen: false,
            focused_app_id: None,
            focused_window_id: None,
            pointer_window_id: None,
            chord_pointer: None,
            pending_focus_generation: 0,
            mru_apps: Vec::new(),
            mru_window_by_app: HashMap::new(),
            known_windows: Vec::new(),
            window_id_by_key: HashMap::new(),
            last_composition: Vec::new(),
            last_registered_chords: Vec::new(),
            keys: crate::bindings::Bindings::default(),
            key_capture_gen: 0,
            cinema_shown: None,
            drop_down: Default::default(),
            applications: ApplicationsConfig {
                apps: crate::builtins::builtin_apps(),
            },
            menus: MenuCache::new(),
            output_size: None,
            menu_open: false,
            menu_anchor_x: 0.0,
            current_open_index: None,
            current_open_is_system: false,
            open_panel: None,
            calendar_month: crate::calendar::first_of_month(chrono::Local::now().date_naive()),
            launcher: LauncherState::default(),
            shortcuts: ShortcutsState::default(),
            selection: SelectionState::default(),
            notify: crate::notify::NotifyState::default(),
            bluetooth: crate::bluetooth::Ui::default(),
            audio: crate::audio::Ui::default(),
            mouse: crate::mouse::Ui::default(),
            screenshot_return_focus: None,
            suppress_map_focus_for: None,
            zoning: ZoningState::new(),
            menubar: MenubarState::new(),
            pending_launch: None,
            stats: std::sync::Arc::new(crate::stats::Snapshot::default()),
            cpu_hist: crate::stats::History::new(60),
            mem_hist: crate::stats::History::new(60),
            net_down_hist: crate::stats::History::new(60),
            net_up_hist: crate::stats::History::new(60),
            gpu_hist: crate::stats::History::new(60),
            vram_hist: crate::stats::History::new(60),
            app_unread: BTreeMap::new(),
            vault_unlocked: false,
            calendar_agenda: None,
            calendar_event_pending: None,
            overlay_iced_live: [false; OVERLAY_LIVE_SLOTS],
            desk: None,
            desk_generation: 0,
            desk_frame_sent: None,
            last_clicked_window: None,
        };
        state.load_saved(crate::saved_state::ShellFiles::new());
        state.publish_key_actions();

        (state, task)
    }

    /// Tell Settings the system's actions (`Topic::KeyActions`).
    pub(crate) fn publish_key_actions(&self) {
        let decl = self.keys.declaration();
        with_bus(|bus| {
            let _ = bus.emit(Topic::KeyActions(decl));
        });
    }

    // -------------------------------------------------------------------------
    // Window lookup helpers
    // -------------------------------------------------------------------------

    /// Look up a window_id by (app_id, title). sola-river includes shell surfaces
    /// in Topic::Windows with the title set by the iced `title()` callback.
    pub fn lookup_window_id(&self, app_id: &str, title: &str) -> Option<u32> {
        if app_id == Self::APP_ID {
            let me = std::process::id();
            if let Some(w) = self
                .known_windows
                .iter()
                .find(|w| w.app_id == app_id && w.title == title && w.pid == Some(me))
            {
                return Some(w.window_id);
            }
        }
        self.window_id_by_key
            .get(&(app_id.to_string(), title.to_string()))
            .copied()
    }

    /// Focused app menus plus a Window menu if the app did not publish one.
    /// Its zone items are the layout's (the grid's zones after Float), each
    /// with its key now; Hide and Cycle show theirs (`crate::bindings`).
    pub fn effective_app_menu(&self, app_id: &str) -> AppMenuPayload {
        let label = self
            .applications
            .get_for_window(app_id)
            .map(|a| a.label.clone())
            .unwrap_or_else(|| app_id.to_string());
        let mut payload = crate::menu::state::effective_app_menu(&self.menus, app_id, &label);
        if let Some(menu) = payload
            .menus
            .iter_mut()
            .find(|m| m.label == sola_kit::menu::WINDOW_MENU_LABEL)
        {
            let pinned = self.focused_window_id.is_some_and(|w| self.tabs.is_pinned(w));
            let workspaces = sola_bus::topics::Workspaces {
                workspaces: self.tabs.workspaces(),
                showing: self.tabs.showing_id().to_string(),
            };
            crate::menu::state::fill_window_menu(
                menu,
                self.tabs.zone_layout(),
                &workspaces,
                pinned,
                &self.keys,
            );
            sola_kit::menu::check_pin(menu, pinned);
        }
        payload
    }

    /// The zone keys and the Window menu's zone items, for the focused tab:
    /// move it to that zone (Full, Cinema, a grid zone), or float it. No
    /// zone toggles; to change size, send it to another.
    pub fn snap_focused_zone(&mut self, zone: Zone) -> iced::Task<Msg> {
        let Some(wid) = self.focused_window_id else {
            return iced::Task::none();
        };
        let wid = self.tabs.tab_of(wid);
        self.move_tab(wid, zone);
        iced::Task::none()
    }

    /// Move a tab to `zone` (its row keeps its place in the bar), show it
    /// there and focus it. Floating it shrinks it in place from its tile.
    pub(crate) fn move_tab(&mut self, wid: u32, zone: Zone) {
        let Some(app_id) = self
            .known_windows
            .iter()
            .find(|w| w.window_id == wid)
            .map(|w| w.app_id.clone())
        else {
            return;
        };
        let from = self.tabs.zone_of(wid);
        let tile = match (from, self.zoning.output_size) {
            (Some(z), Some((w, h))) if z != Zone::Float => {
                let f = crate::zoning::tile_frame(wid, self.tabs.zone_layout(), z, w, h);
                Some((f.x, f.y, f.width, f.height))
            }
            _ => None,
        };
        if !self.tabs.move_to(wid, zone) {
            return;
        }
        tracing::info!(window_id = wid, %app_id, ?from, to = ?zone, "move tab");
        if zone == Zone::Float {
            if from != Some(Zone::Float) {
                if let Some(f) = self.zoning.float_in_place(&app_id, wid, tile) {
                    with_bus(|bus| {
                        let _ = bus.emit(Topic::Frame(f));
                    });
                    self.save_floats();
                }
            }
        } else {
            self.zoning.unfloat(wid);
            // Out of Floating: its app stops coming back as a float.
            if from == Some(Zone::Float) && self.zoning.forget_float(&app_id) {
                self.save_floats();
            }
        }
        self.sync_places();
        self.emit_all_frames();
        self.raise_window_from_click(wid);
    }

    /// Save the tab bar's layout when it changed — only once the saved one
    /// has been read, so a start before its replay cannot wipe it.
    pub(crate) fn persist_tabs(&mut self) {
        let Some(files) = &self.files else {
            return;
        };
        let layout = self.tabs.layout(std::time::Instant::now());
        if self.last_tab_layout.as_ref() == Some(&layout) {
            return;
        }
        files.save_tabs(&layout);
        self.last_tab_layout = Some(layout);
    }

    /// Take what the shell saved: its tab places and floats' rectangles.
    /// At boot, before any window, so each window takes its saved place as
    /// it comes.
    fn load_saved(&mut self, files: crate::saved_state::ShellFiles) {
        if let Some(layout) = files.tabs() {
            self.take_tab_layout(layout);
        }
        self.zoning.float_geometry = files.floats();
        self.files = Some(files);
    }

    /// The saved tab layout: the places windows take as they come.
    fn take_tab_layout(&mut self, layout: TabLayout) {
        tracing::info!(zones = layout.zones.len(), "tab layout loaded");
        self.tabs.load(&layout, std::time::Instant::now());
        self.last_tab_layout = Some(layout);
    }

    /// Save each floating app's rectangle.
    pub(crate) fn save_floats(&self) {
        if let Some(files) = &self.files {
            files.save_floats(&self.zoning.float_geometry);
        }
    }

    fn open_tabbar(&mut self) -> iced::Task<Msg> {
        if self.tabbar_window_id.is_some() {
            return iced::Task::none();
        }
        let (id, task) = crate::tabbar::open_window();
        self.tabbar_window_id = Some(id);
        task.map(|opened| Msg::WindowOpened(WindowKind::TabBar, opened))
    }

    /// A tab bar gesture finished: show a row, or move a dragged row in
    /// its group, or a group or loose row among the others (a window keeps
    /// its zone). A group header's click does nothing (groups do not fold).
    fn on_tabbar_event(&mut self, ev: sola_kit::components::SidebarEvent) -> iced::Task<Msg> {
        use crate::tabbar::{block_of_row, window_of_row};
        use sola_kit::components::{Dest, SidebarEvent};
        match ev {
            SidebarEvent::Activate { id } => {
                if let Some(wid) = window_of_row(&id) {
                    self.raise_window_from_click(wid);
                }
                if let Some(crate::stacks::BlockId::Kept(app)) = block_of_row(&id) {
                    return self.open_kept(&app);
                }
            }
            SidebarEvent::ToggleSection { id } => {
                if let Some(crate::stacks::BlockId::Group(app)) = block_of_row(&id) {
                    self.tabs.toggle_folded(&app);
                    tracing::info!(%app, folded = self.tabs.is_folded(&app), "fold a group");
                    self.persist_tabs();
                }
            }
            SidebarEvent::Drop(drop) => {
                let moved = match &drop.dest {
                    // A group's row, within its group.
                    Dest::Join { before, .. } => window_of_row(&drop.id).is_some_and(|wid| {
                        self.tabs.reorder(wid, before.as_deref().and_then(window_of_row))
                    }),
                    // A group by its header, or a loose row: among the blocks.
                    Dest::BlockBefore { before } => block_of_row(&drop.id).is_some_and(|id| {
                        let before = before.as_deref().and_then(block_of_row);
                        self.tabs.move_block(&id, before.as_ref())
                    }),
                    _ => false,
                };
                if moved {
                    tracing::info!(row = %drop.id, dest = ?drop.dest, "reorder the bar");
                    self.persist_tabs();
                }
            }
            _ => {}
        }
        iced::Task::none()
    }

    fn handle_window_action(&mut self, action: sola_kit::WindowAction) -> iced::Task<Msg> {
        match action {
            sola_kit::WindowAction::Hide => {
                self.hide_focused_window();
                iced::Task::none()
            }
            sola_kit::WindowAction::Cycle => iced::Task::done(Msg::CycleApp { back: false }),
            sola_kit::WindowAction::Pin => {
                self.toggle_pin_focused();
                iced::Task::none()
            }
            sola_kit::WindowAction::Zone(zone) => self.snap_focused_zone(zone),
            sola_kit::WindowAction::SendToWorkspace(index) => {
                self.send_focused_to_workspace(index);
                iced::Task::none()
            }
        }
    }

    fn activate_selected_shortcut(&mut self) -> iced::Task<Msg> {
        use crate::shortcuts::state::ShortcutAction;
        let Some(row) = self.shortcuts.selected_row().cloned() else {
            return iced::Task::none();
        };
        self.shortcuts.active = false;
        self.emit_composition();
        self.emit_registered_chords();
        match row.action {
            ShortcutAction::System(crate::bindings::Act::Shortcuts) => iced::Task::none(),
            ShortcutAction::System(act) => self.run_act(act),
            ShortcutAction::Menu { app_id, action_id } => {
                iced::Task::done(Msg::MenuAction { app_id, action_id })
            }
        }
    }

    /// Hide (Super+H, the titlebar's yellow light): take the focused window
    /// off screen. Its row stays in the bar, marked hidden, until it is
    /// shown again (its row, Super+\`, its app from the launcher). Its zone
    /// shows its next tab, or gives way; focus goes to what shows there.
    pub fn hide_focused_window(&mut self) {
        let Some(wid) = self.focused_window_id else {
            return;
        };
        let wid = self.tabs.tab_of(wid);
        let zone = self.tabs.zone_of(wid);
        if !self.tabs.hide(wid) {
            return;
        }
        tracing::info!(window_id = wid, app_id = ?self.focused_app_id, ?zone, "hide window");
        self.pending_focus_generation = self.pending_focus_generation.wrapping_add(1);
        if self
            .pointer_window_id
            .is_some_and(|p| self.tabs.tab_of(p) == wid)
        {
            self.pointer_window_id = None;
        }
        let next = self
            .next_focus(zone)
            .and_then(|w| Some((w, self.app_id_for_window(w)?)));
        match next {
            Some((next, app_id)) => self.focus_window(next, &app_id),
            None => {
                // Nothing left to focus: the keyboard must not stay in it.
                self.emit_focus(sola_bus::topics::FocusTarget::NO_WINDOW, Some(wid));
                self.focused_app_id = None;
                self.focused_window_id = None;
                self.emit_registered_chords();
            }
        }
        self.emit_composition();
    }

    pub fn app_is_mapped(&self, app_id: &str) -> bool {
        self.known_windows
            .iter()
            .any(|w| w.app_id.eq_ignore_ascii_case(app_id))
    }

    pub fn mail_is_mapped(&self) -> bool {
        self.app_is_mapped(MAIL_APP)
    }

    /// Unread count to show in the menubar for `app_id`, if any.
    pub fn app_unread_badge(&self, app_id: &str) -> Option<u32> {
        let n = self
            .app_unread
            .get(&app_id.to_ascii_lowercase())
            .copied()
            .filter(|n| *n > 0)?;
        self.app_is_mapped(app_id).then_some(n)
    }

    /// Unread to show in the menubar for Mail, if any.
    pub fn mail_unread_badge(&self) -> Option<u32> {
        self.app_unread_badge(MAIL_APP)
    }

    /// Mapped apps with a non-zero unread count, in stable order for the
    /// right side of the notifications island.
    pub fn unread_badges(&self) -> impl Iterator<Item = (&str, u32)> {
        self.app_unread
            .iter()
            .filter(|(app_id, count)| **count > 0 && self.app_is_mapped(app_id))
            .map(|(app_id, count)| (app_id.as_str(), *count))
    }

    /// An app's icon: its catalog entry's (a Sola app's glyph, a web app's
    /// favicon).
    pub fn app_icon(&self, app_id: &str) -> &str {
        self.applications
            .get_for_window(app_id)
            .map(|a| a.icon.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("lucide/box")
    }

    /// `app_id` notified: lit in the top row's notifications island,
    /// unless you are in it. Projects' sessions have islands of their own.
    fn light(&mut self, app_id: &str, newest: Option<sola_bus::topics::AppNotification>) {
        let here = self
            .focused_app_id
            .as_deref()
            .is_some_and(|f| f.eq_ignore_ascii_case(app_id));
        if here || app_id == crate::launcher::projects::APP_ID {
            return;
        }
        self.notify.light(app_id, newest);
    }

    /// The lit apps the island shows as bare icons, left to right: each one
    /// still with a window and without an unread badge of its own (those are
    /// drawn with their count at the right of the island).
    pub fn lit_apps(&self) -> impl Iterator<Item = &crate::notify::Lit> {
        self.notify.lit.iter().filter(|l| {
            self.app_unread_badge(&l.app_id).is_none() && self.app_is_mapped(&l.app_id)
        })
    }

    /// Today's events from Calendar's agenda, if it has published a span
    /// that covers today.
    pub fn today_events(&self, today: chrono::NaiveDate) -> Option<&[sola_bus::topics::AgendaEvent]> {
        let date = today.format("%Y-%m-%d").to_string();
        self.calendar_agenda
            .as_ref()?
            .days
            .iter()
            .find(|d| d.date == date)
            .map(|d| d.events.as_slice())
    }

    /// Show event `id` in Calendar: raise it and ask, or launch it and ask
    /// once its window appears ([`Self::flush_calendar_event`]). An empty
    /// id only brings Calendar forward.
    fn open_calendar_event(&mut self, id: String) -> iced::Task<Msg> {
        let _ = self.dismiss_open_menu();
        let mut opening = iced::Task::none();
        let wanted = (!id.is_empty()).then_some(id);
        if self.calendar_is_mapped() {
            self.raise_app(CALENDAR_APP);
            if let Some(id) = wanted {
                emit_calendar_event(id);
            }
        } else if let Some(app) = self.applications.get(CALENDAR_APP) {
            let (command, label) = (app.command.clone(), app.label.clone());
            self.calendar_event_pending = wanted;
            if let Ok(mut bus) = sola_kit::app::bus().lock() {
                let _ = bus.emit(Topic::LaunchApp(sola_bus::topics::LaunchAppPayload {
                    app_id: CALENDAR_APP.to_string(),
                    command,
                }));
            }
            opening = self.begin_opening(CALENDAR_APP, &label);
        }
        self.emit_overlay_frames();
        self.emit_composition();
        self.emit_registered_chords();
        opening
    }

    fn calendar_is_mapped(&self) -> bool {
        self.known_windows
            .iter()
            .any(|w| w.app_id.eq_ignore_ascii_case(CALENDAR_APP))
    }

    /// The event the clock's panel asked for, once Calendar's window is up
    /// (it subscribes before it maps, and holds the ask until its store
    /// loads).
    pub fn flush_calendar_event(&mut self) {
        if self.calendar_event_pending.is_some() && self.calendar_is_mapped() {
            if let Some(id) = self.calendar_event_pending.take() {
                emit_calendar_event(id);
            }
        }
    }

    fn activate_notification(&mut self, id: &str) -> iced::Task<Msg> {
        let Some(n) = self.notify.take(id) else {
            return iced::Task::none();
        };
        self.raise_app(&n.app_id);
        self.notify.put_out(&n.app_id);
        with_bus(|bus| {
            let _ = bus.emit(Topic::NotificationActivate(
                sola_bus::topics::NotificationActivate {
                    id: n.id.clone(),
                    app_id: n.app_id.clone(),
                    tab_id: n.tab_id,
                    url: n.url.clone(),
                },
            ));
        });
        self.emit_overlay_frames();
        self.emit_composition();
        iced::Task::none()
    }

    fn notify_followup(&mut self, now: std::time::Instant) -> iced::Task<Msg> {
        self.emit_overlay_frames();
        self.emit_composition();
        if self.notify.needs_tick(now) {
            iced::Task::perform(tokio::time::sleep(crate::notify::TICK), |_| Msg::NotifyTick)
        } else {
            iced::Task::none()
        }
    }

    /// An app asks to be the handler for a scheme or a type: ask you, above
    /// the desk cards (a newer request replaces one still waiting).
    pub(crate) fn on_handler_request(&mut self, req: sola_bus::topics::DefaultHandlerRequest) {
        let applications = &self.applications;
        let label = |id: &str| {
            applications
                .get_for_window(id)
                .map(|a| a.label.clone())
                .unwrap_or_else(|| id.to_string())
        };
        let sources = sola_kit::sola_open::resolve::Sources::live();
        let Some(prompt) = crate::handlers::prompt_for(&req, &sources, &label) else {
            return;
        };
        tracing::info!(app_id = %req.app_id, kind = %req.kind, "asking whether this app should be the handler");
        self.notify.prompt = Some(prompt);
        self.emit_overlay_frames();
        self.emit_composition();
    }

    fn push_notification(&mut self, n: sola_bus::topics::AppNotification) -> iced::Task<Msg> {
        let persist = n.persists();
        let now = std::time::Instant::now();
        let generation = self.notify.push(n, now);
        // The card as pushed (its id assigned) is what the icon opens.
        if let Some(b) = self.notify.live.iter().find(|b| b.generation == generation) {
            let (app_id, n) = (b.n.app_id.clone(), b.n.clone());
            self.light(&app_id, Some(n));
        }
        let expire = if persist {
            iced::Task::none()
        } else {
            iced::Task::perform(tokio::time::sleep(crate::notify::HOLD), move |_| {
                Msg::NotifyExpire(generation)
            })
        };
        iced::Task::batch([expire, self.notify_followup(now)])
    }

    /// Flower-menu Restart Computer / Shut Down. Dismisses the menu, then
    /// asks logind. Toast on failure; success means the machine is going
    /// down (systemd SIGTERM is the same graceful path as Exit Sola).
    /// Lock the screen (`sola-lock`); a toast says why not.
    pub(crate) fn lock_screen(&mut self, why: &'static str) -> iced::Task<Msg> {
        let _ = self.dismiss_open_menu();
        self.emit_overlay_frames();
        self.emit_composition();
        self.emit_registered_chords();
        if let Err(msg) = crate::lock::lock(why) {
            self.menubar.push_toast(msg);
            let toast_gen = self.menubar.toast_generation;
            return iced::Task::perform(tokio::time::sleep(Duration::from_secs(5)), move |_| {
                Msg::ToastExpire(toast_gen)
            });
        }
        iced::Task::none()
    }

    /// Sleep, restart or shut down, off the UI thread (on Oath a sleep
    /// returns when the machine wakes). A sleep waits for the screen to go
    /// black: sola-river says so (`Topic::BlackedOut`, [`Self::on_blacked_out`]).
    /// One at a time: a second click, or the idle's end, while one runs
    /// does nothing (a second Sleep asks for the black again).
    fn request_machine_power(&mut self, kind: crate::power::Kind) -> iced::Task<Msg> {
        let _ = self.dismiss_open_menu();
        self.emit_overlay_frames();
        self.emit_composition();
        self.emit_registered_chords();
        let sleep = kind == crate::power::Kind::Sleep;
        if self.power_busy && !(sleep && self.sleep_waiting) {
            tracing::info!(verb = kind.verb(), "machine power: one is under way");
            return iced::Task::none();
        }
        self.power_busy = true;
        if sleep {
            tracing::info!("sleep: the screen goes black first");
            self.sleep_waiting = true;
            emit_topic(Topic::Blackout(true));
            return iced::Task::none();
        }
        run_power(kind)
    }

    /// The screen is black (sola-river): the sleep it was waiting for.
    pub(crate) fn on_blacked_out(&mut self) -> iced::Task<Msg> {
        if !self.sleep_waiting {
            return iced::Task::none();
        }
        self.sleep_waiting = false;
        run_power(crate::power::Kind::Sleep)
    }

    /// A power request came back (from sleep: the machine is awake, and the
    /// screen comes back).
    fn power_done(
        &mut self,
        kind: crate::power::Kind,
        result: Result<(), &'static str>,
    ) -> iced::Task<Msg> {
        self.power_busy = false;
        if kind == crate::power::Kind::Sleep {
            emit_topic(Topic::Blackout(false));
        }
        let Err(msg) = result else {
            return iced::Task::none();
        };
        self.menubar.push_toast(msg);
        let toast_gen = self.menubar.toast_generation;
        iced::Task::perform(tokio::time::sleep(Duration::from_secs(5)), move |_| {
            Msg::ToastExpire(toast_gen)
        })
    }

    /// Close the menubar dropdown / chip panel. Chip highlight is
    /// `menu_open && open_panel`, so skipping `set_open_panel` leaves the
    /// volume (and other) chips filled after a chord or focus change.
    pub(crate) fn dismiss_open_menu(&mut self) -> bool {
        if !self.menu_open && self.open_panel.is_none() && self.current_open_index.is_none() {
            return false;
        }
        self.menu_open = false;
        self.current_open_index = None;
        self.current_open_is_system = false;
        if self.open_panel == Some(Panel::RenameWorkspace) {
            // The rename field had the keyboard: hand it back.
            self.workspace.renaming = None;
            if let Some(wid) = self.focused_window_id {
                self.emit_focus(wid, None);
            }
        }
        self.set_open_panel(None);
        true
    }

    /// Dismiss launcher / shortcuts / menubar panels.
    /// Does not touch the selection overlay (Super+Shift+4 freeze).
    pub(crate) fn dismiss_chrome_overlays(&mut self) -> bool {
        let mut changed = self.dismiss_open_menu();
        if self.launcher.active {
            self.launcher.active = false;
            changed = true;
        }
        if self.shortcuts.active {
            self.shortcuts.active = false;
            changed = true;
        }
        changed
    }

    /// Dismiss transient shell overlays so a capture doesn't leave the
    /// launcher/selection holding the scene (and keyboard routing).
    pub fn dismiss_transient_overlays(&mut self) {
        let mut changed = self.dismiss_chrome_overlays();
        if self.selection.active || self.selection.pending {
            let _ = self.selection.cancel();
            changed = true;
        }
        if changed {
            self.emit_overlay_frames();
            self.emit_composition();
            self.emit_registered_chords();
        }
    }

    /// Remember which app window should keep the keyboard after capture.
    /// Does **not** dismiss menus — the compositor copies the live scene,
    /// including an open notifications panel.
    pub fn arm_screenshot_handoff(&mut self) {
        // Prefer the app that currently has keyboard focus; never the shell.
        self.screenshot_return_focus = self.focused_window_id.filter(|wid| {
            self.known_windows
                .iter()
                .any(|w| w.window_id == *wid && w.app_id != Self::APP_ID)
        });
    }

    fn on_selection_freeze(
        &mut self,
        generation: u64,
        result: Result<FreezeImage, String>,
    ) -> iced::Task<Msg> {
        if generation != self.selection.freeze_generation || !self.selection.pending {
            return iced::Task::none();
        }
        match result {
            Err(e) => {
                let prior = self.selection.cancel();
                self.emit_registered_chords();
                let keep = prior.or(self.screenshot_return_focus.take());
                self.restore_app_focus(keep);
                tracing::warn!(%e, "selection freeze failed");
                self.menubar.push_toast(format!("Screenshot failed: {e}"));
                let toast_gen = self.menubar.toast_generation;
                iced::Task::perform(tokio::time::sleep(Duration::from_secs(5)), move |_| {
                    Msg::ToastExpire(toast_gen)
                })
            }
            Ok(img) => {
                // Keep live chrome composed until the freeze texture is on
                // the GPU (SelectionTextureReady). Dismissing here would
                // drop the notifications panel from the desk before the
                // still can replace it.
                if !self.selection.apply_freeze(generation, img.handle) {
                    return iced::Task::none();
                }
                tracing::info!(
                    width = img.width,
                    height = img.height,
                    "selection freeze ready"
                );
                // Frame the overlay to the output while still hidden. It
                // joins composition on SelectionTextureReady (after GPU
                // upload) so the first visible frame is the still.
                self.emit_registered_chords();
                iced::Task::none()
            }
        }
    }

    /// Put keyboard focus on `window_id` if it is still a live non-shell
    /// window. Used after selection ends and after preview handoff so we
    /// never leave focus on a hidden shell surface.
    pub fn restore_app_focus(&mut self, prior: Option<u32>) {
        let target = prior
            .filter(|wid| {
                self.known_windows
                    .iter()
                    .any(|w| w.window_id == *wid && w.app_id != Self::APP_ID)
            })
            .or_else(|| {
                self.focused_window_id.filter(|wid| {
                    self.known_windows
                        .iter()
                        .any(|w| w.window_id == *wid && w.app_id != Self::APP_ID)
                })
            });
        let Some(window_id) = target else {
            tracing::warn!("no app window available to restore keyboard focus");
            return;
        };
        if let Ok(mut bus) = sola_kit::app::bus().lock() {
            let _ = bus.emit(Topic::Focus(FocusTarget { window_id }));
        }
        if let Some(w) = self.known_windows.iter().find(|w| w.window_id == window_id) {
            let app_id = w.app_id.clone();
            self.focused_window_id = Some(window_id);
            self.focused_app_id = Some(app_id.clone());
            self.mru_window_by_app.insert(app_id, window_id);
        }
    }

    // -------------------------------------------------------------------------
    // Opening-app toast (launcher feedback)
    // -------------------------------------------------------------------------

    /// Whether a Wayland / catalog `window_app_id` belongs to `pending_app_id`.
    ///
    /// Exact match, ASCII case-insensitive match, or catalog
    /// [`ApplicationsConfig::get_for_window`] hit whose key equals the
    /// pending catalog id.
    pub fn window_matches_pending_app(window_app_id: &str, pending_app_id: &str) -> bool {
        window_app_id == pending_app_id || window_app_id.eq_ignore_ascii_case(pending_app_id)
    }

    /// Catalog-aware match: also accepts windows whose Wayland id resolves to
    /// the pending catalog entry via case-insensitive lookup.
    pub fn matches_pending_app(&self, window_app_id: &str, pending_app_id: &str) -> bool {
        if Self::window_matches_pending_app(window_app_id, pending_app_id) {
            return true;
        }
        self.applications
            .get_for_window(window_app_id)
            .is_some_and(|a| a.app_id == pending_app_id)
    }

    /// Apps whose launch is a new window (their ⌘N): the launcher starts
    /// them even while they have windows. Every other app that has one is
    /// brought forward instead (the Dock's way).
    const NEW_WINDOW_APPS: &'static [&'static str] = &["sola-browser", "sola-terminal", "sola-editor"];

    /// The window the launcher brings forward for `app_id` instead of
    /// starting it: none for an app whose launch is a new window.
    pub fn window_to_raise(&self, app_id: &str) -> Option<u32> {
        let new_window = Self::NEW_WINDOW_APPS.contains(&app_id)
            || self.applications.get(app_id).is_some_and(|a| a.is_web());
        if new_window { None } else { self.running_window_of(app_id) }
    }

    /// The window of `app_id` to bring forward: its last used, else its
    /// newest.
    pub fn running_window_of(&self, app_id: &str) -> Option<u32> {
        let windows: Vec<&Window> = self
            .known_windows
            .iter()
            .filter(|w| w.app_id != Self::APP_ID && self.matches_pending_app(&w.app_id, app_id))
            .collect();
        windows
            .iter()
            .find_map(|w| {
                self.mru_window_by_app
                    .get(&w.app_id)
                    .copied()
                    .filter(|m| windows.iter().any(|x| x.window_id == *m))
            })
            .or_else(|| windows.last().map(|w| w.window_id))
    }

    /// Emit LaunchApp for `app_id`, show the opening ghost, close launcher.
    /// A running app comes forward instead of starting again (Browser and
    /// Terminal open a new window), hidden or not.
    fn launch_from_launcher(&mut self, app_id: Option<&str>) -> iced::Task<Msg> {
        // Projects and Design open a window to pick a project in, not
        // another of themselves.
        if let Some(id) = app_id {
            if let Some(owner) = crate::launcher::projects::navigating(id) {
                return self.open_navigator_window(id, owner);
            }
        }
        // Browser asks where to, not for a blank page.
        if app_id == Some(crate::launcher::web::APP_ID) {
            return self.enter_web_chooser();
        }
        let mut opening = iced::Task::none();
        if let Some(id) = app_id {
            if let Some(wid) = self.window_to_raise(id) {
                self.launcher.active = false;
                self.emit_composition();
                self.emit_registered_chords();
                self.raise_window_from_click(wid);
                return iced::Task::none();
            }
            if let Some(app) = self.applications.get(id) {
                let command = app.command.clone();
                let label = app.label.clone();
                if let Ok(mut bus) = sola_kit::app::bus().lock() {
                    let _ = bus.emit(Topic::LaunchApp(sola_bus::topics::LaunchAppPayload {
                        app_id: id.to_string(),
                        command,
                    }));
                }
                opening = self.begin_opening(id, &label);
            }
        }
        self.launcher.active = false;
        self.emit_composition();
        self.emit_registered_chords();
        if let Some(wid) = self.launcher.prior_focus {
            if let Ok(mut bus) = sola_kit::app::bus().lock() {
                let _ = bus.emit(Topic::Focus(FocusTarget { window_id: wid }));
            }
        }
        opening
    }

    /// Record the pending launch: the tab bar shows a ghost row where the
    /// window will land until it maps, the launch fails, or [`OPENING_SECS`]
    /// pass.
    pub fn begin_opening(&mut self, app_id: &str, label: &str) -> iced::Task<Msg> {
        let existing_wids: HashSet<u32> = self
            .known_windows
            .iter()
            .filter(|w| self.matches_pending_app(&w.app_id, app_id))
            .map(|w| w.window_id)
            .collect();
        let generation = self
            .pending_launch
            .as_ref()
            .map_or(0, |p| p.generation)
            .wrapping_add(1);
        self.pending_launch = Some(PendingLaunch {
            app_id: app_id.to_string(),
            label: label.to_string(),
            generation,
            existing_wids,
        });
        iced::Task::perform(
            tokio::time::sleep(Duration::from_secs(OPENING_SECS)),
            move |_| Msg::LaunchExpire(generation),
        )
    }

    /// The ghost row for a launch in flight: its index in the bar, its
    /// name, and its app (its group, when it has one).
    pub fn launch_ghost(&self) -> Option<(usize, &str, &str)> {
        let p = self.pending_launch.as_ref()?;
        let floats =
            crate::zoning::floats_by_default(&p.app_id) || self.zoning.remembers(&p.app_id);
        let (_, at, _) = self.tabs.landing_slot(&p.app_id, floats);
        Some((at, p.label.as_str(), p.app_id.as_str()))
    }

    /// Drop pending launch (and its toast, if still current) when a matching
    /// **new** window appears in `known_windows`.
    pub fn resolve_pending_launch_if_window(&mut self) {
        let Some(pending) = self.pending_launch.as_ref() else {
            return;
        };
        let app_id = pending.app_id.clone();
        let existing = pending.existing_wids.clone();
        let appeared = self.known_windows.iter().any(|w| {
            !existing.contains(&w.window_id) && self.matches_pending_app(&w.app_id, &app_id)
        });
        if appeared {
            self.pending_launch = None;
        }
    }

    /// If there is a pending launch for `app_id` (case-insensitive), take it
    /// (its ghost row goes; the caller may toast a failure).
    pub fn take_pending_for_app(&mut self, app_id: &str) -> Option<PendingLaunch> {
        let matches = self
            .pending_launch
            .as_ref()
            .is_some_and(|p| Self::window_matches_pending_app(&p.app_id, app_id));
        if matches {
            self.pending_launch.take()
        } else {
            None
        }
    }

    // -------------------------------------------------------------------------
    // Emit helpers — compute and push bus topics from current state
    // -------------------------------------------------------------------------

    /// Build the composition list (bottom to top). See [`Self::emit_composition`].
    fn build_composition_entries(&self) -> Vec<CompositionEntry> {
        let mut order: Vec<u32> = Vec::new();
        let cinema = self.tabs.cinema_up();

        if let Some(wid) = cinema {
            // Cinema on screen: its tab (with its dialogs) is all that is
            // drawn — no top row, bar, other tiles or floats — so nothing
            // of the desk shows over or through it. A drop-down over it
            // goes after it: rivulet draws it over the fullscreen app.
            self.push_with_dialogs(&mut order, wid);
            if let Some(drop) = self.drop_down_window(wid) {
                order.push(drop);
            }
        } else {
            self.push_desk(&mut order);
        }

        let mut entries: Vec<CompositionEntry> = order
            .into_iter()
            .map(|window_id| CompositionEntry { window_id })
            .collect();

        // 4. Shell overlays on top when active *and* already live-sized.
        //    Framing to the output happens while still hidden; joining the
        //    stack at 2×2 is the first-show flash.
        //    Notify sits above apps but below menu/launcher/selection.
        if cinema.is_none() && self.overlay_should_compose("notify", self.notify.visible()) {
            if let Some(wid) = self.lookup_window_id(Self::APP_ID, "notify") {
                entries.push(CompositionEntry { window_id: wid });
            }
        }
        if self.overlay_should_compose("menu", self.menu_open) {
            if let Some(wid) = self.lookup_window_id(Self::APP_ID, "menu") {
                entries.push(CompositionEntry { window_id: wid });
            }
        }
        if self.overlay_should_compose("launcher", self.launcher.active) {
            if let Some(wid) = self.lookup_window_id(Self::APP_ID, "launcher") {
                entries.push(CompositionEntry { window_id: wid });
            }
        }
        if self.overlay_should_compose("shortcuts", self.shortcuts.active) {
            if let Some(wid) = self.lookup_window_id(Self::APP_ID, "shortcuts") {
                entries.push(CompositionEntry { window_id: wid });
            }
        }
        if self.overlay_should_compose(
            "selection",
            self.selection.active && self.selection.presentable,
        ) {
            if let Some(wid) = self.lookup_window_id(Self::APP_ID, "selection") {
                entries.push(CompositionEntry { window_id: wid });
            }
        }

        entries
    }

    /// The desk, bottom to top: the top row and the tab bar; the shown tab
    /// of each zone on screen (a Super+H'd app gives way to its zone's next
    /// tab; the other tabs stay out, so River hides them); the floats,
    /// least recently raised first; then anything the bar has not placed
    /// (a dialog whose parent is unknown), so nothing is lost.
    fn push_desk(&self, order: &mut Vec<u32>) {
        for title in ["menubar", "tabbar"] {
            if let Some(wid) = self.lookup_window_id(Self::APP_ID, title) {
                order.push(wid);
            }
        }
        for zone in self.tabs.on_screen() {
            if let Some(wid) = self.tabs.visible_shown(zone) {
                self.push_with_dialogs(order, wid);
            }
        }
        for &wid in self.tabs.float_order() {
            if !self.tabs.is_hidden(wid) {
                self.push_with_dialogs(order, wid);
            }
        }
        for w in &self.known_windows {
            if w.app_id == Self::APP_ID
                || Self::is_drop_down_app(&w.app_id)
                || order.contains(&w.window_id)
                || self.tabs.zone_of(w.window_id).is_some()
            {
                continue;
            }
            let parent_placed = self
                .tabs
                .parent_of(w.window_id)
                .is_some_and(|p| self.known_windows.iter().any(|k| k.window_id == p));
            if !parent_placed {
                order.push(w.window_id);
            }
        }
    }

    /// `wid`, then its dialogs, unless it is hidden.
    fn push_with_dialogs(&self, order: &mut Vec<u32>, wid: u32) {
        if self.tabs.is_hidden(wid) {
            return;
        }
        order.push(wid);
        self.push_dialogs(order, wid);
    }

    /// The dialogs of `wid`, each with the dialogs it opened above it.
    fn push_dialogs(&self, order: &mut Vec<u32>, wid: u32) {
        for child in self.tabs.children_of(wid) {
            if !order.contains(&child)
                && !self.tabs.is_hidden(child)
                && self.known_windows.iter().any(|w| w.window_id == child)
            {
                order.push(child);
                self.push_dialogs(order, child);
            }
        }
    }

    /// Build the composition list (bottom to top) and emit Topic::Composition.
    ///
    /// Stack order (bottom → top):
    ///   1. Shell menubar, then the tab bar.
    ///   2. The shown tab of each zone on screen, with its dialogs; every
    ///      other tab is left out, so River hides it.
    ///   3. Floats, least recently raised first.
    ///   4. Unplaced windows.
    ///   A Cinema tab on screen replaces 1–4: it is drawn alone.
    ///   5. Shell overlays when active (menu, launcher, selection —
    ///      selection on top while capturing).
    ///
    /// No-op when the stack order is identical to the last emit — title-only
    /// `Windows` storms used to re-`place_top` every surface every time.
    pub fn emit_composition(&mut self) {
        let entries = self.build_composition_entries();
        let order: Vec<u32> = entries.iter().map(|e| e.window_id).collect();
        self.sync_workspaces();
        // Frames first: the Cinema tab coming on screen enters fullscreen
        // with the composition that shows it.
        self.sync_cinema_shown();
        if order == self.last_composition {
            tracing::debug!(count = order.len(), "skip Composition (unchanged)");
            return;
        }
        self.last_composition = order;
        with_bus(|bus| {
            let _ = bus.emit(Topic::Composition(entries));
        });
        self.sync_places();
    }

    /// Briefly flash the flower when a shortcut runs one of the shell's own
    /// actions — the macOS "command went through the menu" feedback. App
    /// menus are in their windows' titlebars, so their shortcuts flash
    /// nothing here. Returns the timer task that ends the pulse.
    fn flash_menu_action(&mut self, app_id: &str, _action_id: &str) -> iced::Task<Msg> {
        if app_id != Self::APP_ID {
            return iced::Task::none();
        }
        let target = FlashTarget {
            is_system: true,
            index: 0,
        };
        let generation = self.menubar.begin_flash(target);
        iced::Task::perform(tokio::time::sleep(Duration::from_millis(150)), move |_| {
            Msg::MenuFlashExpire(generation)
        })
    }

    /// Build the RegisteredChords payload for the current overlay + focused app.
    fn build_registered_chords(&self) -> Vec<RegisteredChord> {
        // Settings is waiting for a key: grab nothing, so it gets it.
        if self.keys.capturing {
            return Vec::new();
        }
        let source = self.shell_key_chords();
        let mut chords: Vec<RegisteredChord> = Vec::with_capacity(source.len() * 2 + 2);
        for c in &source {
            chords.push(keys::to_registered(c));
            // Numpad keys have a different keysym when NumLock is off;
            // register both so zoning fires regardless of NumLock state.
            if let Some(alt) = keys::to_registered_alt(c) {
                chords.push(alt);
            }
        }
        // Global media keys (play/pause, mute, next/prev, volume). Bare
        // keysyms, registered unconditionally so they work regardless of
        // focus or overlay state; `on_chord` runs them via `solactl media`.
        for (keysym, _) in keys::MEDIA_KEYS {
            chords.push(RegisteredChord {
                keysym: *keysym,
                modifiers: 0,
            });
        }
        // While any overlay is active, grab Escape so the user can dismiss it
        // regardless of which surface owns input focus. Deregistered as soon as
        // the overlay closes so terminal apps keep their Escape.
        if self.launcher.active
            || self.shortcuts.active
            || self.menu_open
            || self.selection.active
            || self.selection.pending
        {
            chords.push(RegisteredChord {
                keysym: keys::KEYSYM_ESCAPE,
                modifiers: 0,
            });
        }
        chords.sort_by_key(|c| (c.modifiers, c.keysym));
        chords.dedup();
        chords
    }

    /// Emit Topic::RegisteredChords based on current overlay state and focused app.
    ///
    /// Base set: shell key chords (Meta+Space, Meta+Tab, Meta+Q, Meta+H, Meta+Grave,
    /// Meta+Numpad{…}), focused-app menu shortcuts (meta-bound only). Escape
    /// registered only while an overlay is active.
    ///
    /// No-op when the chord set is identical to the last emit — avoids a River
    /// manage cycle on every title-only `Windows` rebroadcast.
    pub fn emit_registered_chords(&mut self) {
        let chords = self.build_registered_chords();
        if chords == self.last_registered_chords {
            tracing::debug!(count = chords.len(), "skip RegisteredChords (unchanged)");
            return;
        }
        self.last_registered_chords = chords.clone();
        tracing::info!(
            count = chords.len(),
            launcher = self.launcher.active,
            "emitting RegisteredChords"
        );
        with_bus(|bus| {
            let _ = bus.emit(Topic::RegisteredChords(chords));
        });
    }

    /// An app that isn't Sola's (no menu of its own): the shell gives it a
    /// menu, and closes its windows on Super+W.
    pub fn has_synthesized_menu(&self, app_id: &str) -> bool {
        app_id != Self::APP_ID && self.menus.get_menu(app_id).is_none()
    }

    /// Build the list of chords the shell wants River to grab: every
    /// system key now (`crate::bindings`), and the focused app's Super
    /// menu keys.
    pub fn shell_key_chords(&self) -> Vec<KeyChord> {
        let mut bindings = self.keys.chords();

        // Focused app's menu shortcuts (meta-bound only, only while focused so
        // River doesn't grab them globally when other clients have focus).
        // Not while the launcher or the shortcuts overlay is up: their field
        // has the keyboard, and Super+V / C / X / A must reach it (the modal
        // eats a grabbed chord). Its Window menu items are system actions,
        // whose keys are already in.
        let modal = self.launcher.active || self.shortcuts.active;
        if let Some(focused) = self.focused_app_id.as_deref().filter(|_| !modal) {
            if focused != Self::APP_ID {
                bindings.extend(
                    self.menus
                        .app_key_bindings(focused)
                        .into_iter()
                        .filter(|b| b.meta),
                );
            }
            if self.has_synthesized_menu(focused) {
                bindings.push(crate::menu::state::SYNTHESIZED_CLOSE_WINDOW_KEY);
            }
        }

        // A drop-down's key, while its app is in Cinema.
        bindings.extend(self.drop_down_key());

        bindings.sort_by_key(|b| (b.keycode.raw(), b.meta, b.alt, b.ctrl, b.shift));
        bindings.dedup();
        bindings
    }

    /// Emit Topic::Frame for the menubar, the tab bar, the overlays, and
    /// every tiled tab.
    ///
    /// Overlays stay mapped: live size while visible, 2×2 while dismissed
    /// (menu/shortcuts/notify are card-sized; launcher/selection
    /// still use [`crate::zoning::overlay_frame`]). Lookup misses until
    /// River publishes the surface — a later `Windows` / `WindowOpened`
    /// fills in.
    pub fn emit_all_frames(&mut self) {
        let mut frames: Vec<FrameUpdate> = Vec::new();

        if let Some(wid) = self.lookup_window_id(Self::APP_ID, "menubar") {
            if let Some(f) = self.zoning.menubar_frame(wid) {
                frames.push(f);
            }
        }
        if let (Some(wid), Some((w, h))) = (
            self.lookup_window_id(Self::APP_ID, "tabbar"),
            self.zoning.output_size,
        ) {
            frames.push(crate::zoning::bar_frame(wid, w, h));
        }
        self.collect_overlay_frames(&mut frames);
        frames.extend(self.tab_frames());
        frames.extend(self.drop_down_frame());
        Self::emit_frames(frames);
        self.sync_places();
    }

    /// Every tiled tab's zone rectangle — tabs off screen too, so showing
    /// one needs no resize — Cinema's the whole output. Floats keep their
    /// own size.
    fn tab_frames(&self) -> Vec<FrameUpdate> {
        let Some((w, h)) = self.zoning.output_size else {
            return Vec::new();
        };
        let mut frames = Vec::new();
        let layout = self.tabs.zone_layout();
        let mut pinned_framed = std::collections::HashSet::new();
        // Every workspace, so showing one needs no resize either.
        for ws in 0..self.tabs.workspace_count() {
            for t in self.tabs.bar_on(ws) {
                // A pinned window's rows have one zone: one frame.
                if self.tabs.is_pinned(t.window_id) && !pinned_framed.insert(t.window_id) {
                    continue;
                }
                match t.zone {
                    Zone::Float => {}
                    Zone::Cinema => {
                        let mut f = crate::zoning::cinema_frame(t.window_id, w, h);
                        f.fullscreen = self.cinema_shown == Some(t.window_id);
                        frames.push(f);
                    }
                    zone => frames.push(crate::zoning::tile_frame(t.window_id, layout, zone, w, h)),
                }
            }
        }
        frames
    }

    fn collect_overlay_frames(&self, frames: &mut Vec<FrameUpdate>) {
        let output = self.zoning.output_size;
        if let Some(wid) = self.lookup_window_id(Self::APP_ID, "menu") {
            if let Some(f) = crate::zoning::menu_overlay_frame(
                wid,
                self.menu_open,
                output,
                self.menu_overlay_spec(),
            ) {
                frames.push(f);
            }
        }
        if let Some(wid) = self.lookup_window_id(Self::APP_ID, "shortcuts") {
            if let Some(f) = crate::zoning::card_overlay_frame(
                wid,
                self.shortcuts.active,
                output,
                self.shortcuts_overlay_spec(),
            ) {
                frames.push(f);
            }
        }
        for (title, visible, cover_menubar) in [
            ("launcher", self.launcher.active, false),
            ("selection", self.selection.active, true),
        ] {
            let Some(wid) = self.lookup_window_id(Self::APP_ID, title) else {
                continue;
            };
            if let Some(f) = crate::zoning::overlay_frame(wid, visible, output, cover_menubar) {
                frames.push(f);
            }
        }
        if let Some(wid) = self.lookup_window_id(Self::APP_ID, "notify") {
            let enter = self.notify.enter_t(std::time::Instant::now());
            if let Some(f) = crate::zoning::notify_overlay_frame(
                wid,
                self.notify.visible(),
                output,
                self.notify.stack_height(),
                enter,
            ) {
                frames.push(f);
            }
        }
    }

    /// Frame only overlays (park ↔ live). Do not re-Frame zoned apps — a
    /// launcher toggle must not re-propose gamescope / Electron sizes.
    fn emit_overlay_frames(&self) {
        let mut frames = Vec::new();
        self.collect_overlay_frames(&mut frames);
        Self::emit_frames(frames);
    }

    fn overlay_live_index(kind: WindowKind) -> Option<usize> {
        match kind {
            WindowKind::Menu => Some(0),
            WindowKind::Launcher => Some(1),
            WindowKind::Selection => Some(2),
            WindowKind::Notify => Some(3),
            WindowKind::Shortcuts => Some(4),
            WindowKind::Menubar | WindowKind::TabBar => None,
        }
    }

    fn overlay_kind_of_iced(&self, id: iced::window::Id) -> Option<WindowKind> {
        [
            WindowKind::Menu,
            WindowKind::Launcher,
            WindowKind::Selection,
            WindowKind::Notify,
            WindowKind::Shortcuts,
        ]
        .into_iter()
        .find(|&kind| self.overlay_id(kind) == Some(id))
    }

    fn overlay_iced_live_for_title(&self, title: &str) -> bool {
        let idx = match title {
            "menu" => 0,
            "launcher" => 1,
            "selection" => 2,
            "notify" => 3,
            "shortcuts" => 4,
            _ => return false,
        };
        self.overlay_iced_live[idx]
    }

    fn overlay_should_compose(&self, title: &str, active: bool) -> bool {
        active && self.overlay_iced_live_for_title(title)
    }

    fn note_overlay_iced_size(&mut self, kind: WindowKind, size: iced::Size) -> bool {
        let Some(idx) = Self::overlay_live_index(kind) else {
            return false;
        };
        let live = crate::zoning::overlay_geometry_is_live(size.width as i32, size.height as i32);
        self.overlay_iced_live[idx] = live;
        live
    }

    fn commit_overlay_show(&mut self) {
        // Super+Shift+4: drop live chrome in the same Composition as the
        // freeze overlay joining, so an open notifications panel is in the
        // still and never parks as a 2×2 flash on the desk.
        if self.selection.active && self.selection.presentable {
            let _ = self.dismiss_chrome_overlays();
        }
        self.emit_composition();
        for (title, want) in [
            ("launcher", self.launcher.active),
            (
                "selection",
                self.selection.active && self.selection.presentable,
            ),
            ("shortcuts", self.shortcuts.active),
            ("menu", self.desk.is_some()),
        ] {
            if !self.overlay_should_compose(title, want) {
                continue;
            }
            if let Some(wid) = self.lookup_window_id(Self::APP_ID, title) {
                if let Ok(mut bus) = sola_kit::app::bus().lock() {
                    let _ = bus.emit(Topic::Focus(FocusTarget { window_id: wid }));
                }
            }
        }
    }

    fn emit_frames(frames: Vec<FrameUpdate>) {
        if frames.is_empty() {
            return;
        }
        if let Ok(mut bus) = sola_kit::app::bus().lock() {
            for f in frames {
                let _ = bus.emit(Topic::Frame(f));
            }
        }
    }

    // -------------------------------------------------------------------------
    // iced Application interface
    // -------------------------------------------------------------------------

    pub fn title(&self, window: iced::window::Id) -> String {
        if Some(window) == self.menubar_window_id {
            return "menubar".to_string();
        }
        if Some(window) == self.menu_window_id {
            return "menu".to_string();
        }
        if Some(window) == self.launcher_window_id {
            return "launcher".to_string();
        }
        if Some(window) == self.selection_window_id {
            return "selection".to_string();
        }
        if Some(window) == self.notify_window_id {
            return "notify".to_string();
        }
        if Some(window) == self.shortcuts_window_id {
            return "shortcuts".to_string();
        }
        if Some(window) == self.tabbar_window_id {
            return "tabbar".to_string();
        }
        Self::APP_ID.to_string()
    }

    /// Per-window chrome theme.
    ///
    /// - Menubar: no fill — the top row's islands sit on the ground (Next
    ///   board 03); foreground text/icons follow the real palette.
    /// - Tab bar: no fill — the island paints its face and clears its
    ///   corners, so the ground shows there.
    /// - Overlays (menu, launcher): transparent window fill so the
    ///   OS background shows through, but all non-base palette tiers remain
    ///   opaque so kit components (card, popover, button) render correctly.
    pub fn theme(&self, window: iced::window::Id) -> iced::Theme {
        if Some(window) == self.menubar_window_id {
            return theme::menubar(&self.theme, iced::Color::TRANSPARENT);
        }
        theme::overlay(&self.theme)
    }

    /// Where the top row's right-hand items sit ([`crate::menubar::anchors`]).
    pub(crate) fn right_edges(&self) -> crate::menubar::anchors::Edges {
        let clock = crate::components::clock::format_clock(&self.menubar.clock_now);
        crate::menubar::anchors::edges(&crate::menubar::anchors::Right {
            output_w: self.output_size.map(|(w, _)| w as f32).unwrap_or(1920.0),
            clock: &clock,
            gpu: self.stats.gpu.is_some(),
            spectrum: crate::audio::bar_icon(&self.audio.snapshot).is_some(),
        })
    }

    /// Left edge of the stat item for `metric`, for hanging its panel.
    pub fn estimate_stat_x(&self, metric: crate::stats::Metric) -> f32 {
        use crate::stats::Metric;
        let e = self.right_edges();
        match metric {
            Metric::Cpu => e.cpu,
            Metric::Gpu => e.gpu,
            Metric::Vram => e.vram,
            Metric::Mem => e.mem,
            Metric::Rx => e.rx,
            Metric::Tx => e.tx,
        }
    }

    /// Left edge of the Bluetooth item (the devices island's last).
    pub fn estimate_bluetooth_x(&self) -> f32 {
        self.right_edges().bluetooth
    }

    /// Card-sized live frame for Super+K (not the full usable area).
    fn shortcuts_overlay_spec(&self) -> crate::zoning::CardOverlaySpec {
        let (ow, oh) = self.zoning.output_size.unwrap_or((0, 0));
        crate::zoning::centered_card_spec(
            ow,
            oh,
            crate::shortcuts::view::CARD_WIDTH.round() as i32,
            crate::shortcuts::view::CARD_HEIGHT.round() as i32,
        )
    }

    /// Card-sized live frame for the menu overlay (not the full output).
    fn menu_overlay_spec(&self) -> crate::zoning::MenuOverlaySpec {
        // A panel at the right edge lines up with the row's islands.
        const GUTTER: f32 = crate::zoning::GAP as f32;
        let ow = self.output_size.map(|(w, _)| w as f32).unwrap_or(1920.0);
        let clamp_x = |x: f32, w: f32| x.min((ow - w - GUTTER).max(0.0)).max(0.0);
        let (x, width, height) = match self.open_panel {
            Some(Panel::Calendar) => {
                let w = crate::calendar::CARD_WIDTH;
                let today = self.menubar.clock_now.date_naive();
                let h = crate::calendar::card_height(self.today_events(today).map(<[_]>::len));
                (clamp_x(ow - w - GUTTER, w), w, h)
            }
            Some(Panel::Stat(m)) => {
                let w = crate::stats::view::CARD_WIDTH;
                (
                    clamp_x(self.estimate_stat_x(m), w),
                    w,
                    crate::stats::view::CARD_HEIGHT,
                )
            }
            Some(Panel::Bluetooth) => {
                let w = crate::bluetooth::view::CARD_WIDTH;
                (
                    clamp_x(self.estimate_bluetooth_x(), w),
                    w,
                    crate::bluetooth::view::CARD_HEIGHT,
                )
            }
            Some(Panel::Audio) => {
                let w = crate::audio::view::CARD_WIDTH;
                (
                    clamp_x(self.estimate_audio_x(), w),
                    w,
                    crate::audio::view::CARD_HEIGHT,
                )
            }
            // Under its island.
            Some(Panel::Workspace(_)) if self.workspace_islands() => {
                let w = crate::menu::view::MENU_WIDTH;
                (
                    clamp_x(self.workspace.menu_x, w),
                    w,
                    crate::menu::workspace::menu_height(self),
                )
            }
            Some(Panel::RenameWorkspace) if self.workspace_islands() => {
                let w = crate::menu::view::MENU_WIDTH;
                (
                    clamp_x(self.workspace.menu_x, w),
                    w,
                    crate::menu::workspace::RENAME_HEIGHT,
                )
            }
            // Under the tab bar's head, not the menubar.
            Some(Panel::Workspace(_)) => {
                let (x, y) = crate::tabbar::head::menu_anchor();
                return crate::zoning::MenuOverlaySpec {
                    x: x.round() as i32,
                    y: y.round() as i32,
                    width: crate::tabbar::head::MENU_WIDTH.round() as i32,
                    height: crate::menu::workspace::menu_height(self).round() as i32,
                };
            }
            Some(Panel::AgentIslands) => {
                let w = crate::agents::view::LIST_WIDTH;
                let x = crate::agents::view::list_x(self);
                (clamp_x(x, w), w, crate::agents::view::list_height(self))
            }
            // Over the app's window, at the click.
            Some(Panel::DeskMenu) => {
                if let Some(p) = self.desk_placed() {
                    return crate::zoning::MenuOverlaySpec {
                        x: p.window.x as i32,
                        y: p.window.y as i32,
                        width: p.window.w as i32,
                        height: p.window.h as i32,
                    };
                }
                let w = crate::menu::view::MENU_WIDTH;
                (clamp_x(self.menu_anchor_x, w), w, crate::menu::view::MENU_HEIGHT)
            }
            Some(Panel::RenameWorkspace) => {
                let (x, y) = crate::tabbar::head::menu_anchor();
                return crate::zoning::MenuOverlaySpec {
                    x: x.round() as i32,
                    y: y.round() as i32,
                    width: crate::tabbar::head::MENU_WIDTH.round() as i32,
                    height: crate::menu::workspace::RENAME_HEIGHT.round() as i32,
                };
            }
            None => {
                let w = crate::menu::view::MENU_WIDTH;
                (
                    clamp_x(self.menu_anchor_x, w),
                    w,
                    crate::menu::view::MENU_HEIGHT,
                )
            }
        };
        crate::zoning::MenuOverlaySpec {
            x: x.round() as i32,
            y: crate::zoning::MENUBAR_HEIGHT,
            width: width.round() as i32,
            height: height.round() as i32,
        }
    }

    /// Left edge of the spectrum island.
    pub fn estimate_audio_x(&self) -> f32 {
        self.right_edges().spectrum
    }

    /// Change `open_panel`, stopping Bluetooth discovery and clearing the
    /// stats sampler when leaving those surfaces.
    pub(crate) fn set_open_panel(&mut self, panel: Option<Panel>) {
        // The desk menu giving way unpicked tells its app.
        if self.open_panel == Some(Panel::DeskMenu) && panel != Some(Panel::DeskMenu) {
            self.desk_dismissed();
        }
        let was_bt = self.open_panel == Some(Panel::Bluetooth);
        let now_bt = panel == Some(Panel::Bluetooth);
        let was_audio = self.open_panel == Some(Panel::Audio);
        let now_audio = panel == Some(Panel::Audio);
        if was_bt && !now_bt {
            self.bluetooth.on_close();
            crate::bluetooth::send(crate::bluetooth::Command::SetDiscovering(false));
        }
        match panel {
            Some(Panel::Stat(m)) => crate::stats::set_active_metric(Some(m)),
            _ => crate::stats::set_active_metric(None),
        }
        self.open_panel = panel;
        if now_bt && !was_bt {
            crate::bluetooth::send(crate::bluetooth::Command::Refresh);
        }
        if now_audio && !was_audio {
            crate::audio::send(crate::audio::Command::Refresh);
        }
    }

    pub fn subscription(&self) -> iced::Subscription<Msg> {
        use iced::time;

        // IMPORTANT: keep this recipe **stable**. Toggling optional
        // subscriptions (e.g. only listening to keyboard while the launcher
        // is open) rebuilds the whole batch and restarts `bus_subscription`.
        // A race in the bus poller handoff used to return an *empty* stream
        // forever after that — shell looked frozen (no FFM, no chords, stale
        // menubar). Always register the same set; gate behaviour in update.
        let kb = iced::keyboard::listen().map(|event| {
            use crate::desk_menu::Key as DeskKey;
            use iced::keyboard::key::Named;
            use iced::keyboard::{Event, Key};
            match event {
                Event::KeyPressed {
                    key: Key::Named(Named::ArrowUp),
                    ..
                } => Msg::OverlayKey(DeskKey::Up),
                Event::KeyPressed {
                    key: Key::Named(Named::ArrowDown),
                    ..
                } => Msg::OverlayKey(DeskKey::Down),
                Event::KeyPressed {
                    key: Key::Named(Named::ArrowLeft),
                    ..
                } => Msg::OverlayKey(DeskKey::Left),
                Event::KeyPressed {
                    key: Key::Named(Named::ArrowRight),
                    ..
                } => Msg::OverlayKey(DeskKey::Right),
                Event::KeyPressed {
                    key: Key::Named(Named::Enter),
                    ..
                } => Msg::OverlayKey(DeskKey::Enter),
                Event::KeyPressed {
                    key: Key::Named(Named::Escape),
                    ..
                } => Msg::LauncherEscape,
                _ => Msg::Noop,
            }
        });

        iced::Subscription::batch([
            sola_kit::app::bus_subscription().map(Msg::Bus),
            time::every(Duration::from_secs(10)).map(|_| Msg::ClockTick),
            crate::stats::subscription().map(Msg::StatsTick),
            crate::bluetooth::subscription().map(Msg::Bluetooth),
            crate::audio::subscription().map(Msg::Audio),
            crate::mouse::subscription().map(Msg::Mouse),
            iced::window::resize_events().map(|(id, size)| Msg::OverlayIcedResized { id, size }),
            kb,
        ])
    }

    /// Map parked overlay iced windows if they are missing. Called after
    /// the first Composition (menubar) so River hides them on first map.
    fn ensure_overlay_windows(&mut self) -> iced::Task<Msg> {
        iced::Task::batch([
            self.open_overlay(WindowKind::Menu),
            self.open_overlay(WindowKind::Launcher),
            self.open_overlay(WindowKind::Selection),
            self.open_overlay(WindowKind::Notify),
            self.open_overlay(WindowKind::Shortcuts),
        ])
    }

    fn overlay_id(&self, kind: WindowKind) -> Option<iced::window::Id> {
        match kind {
            WindowKind::Menubar => self.menubar_window_id,
            WindowKind::Menu => self.menu_window_id,
            WindowKind::Launcher => self.launcher_window_id,
            WindowKind::Selection => self.selection_window_id,
            WindowKind::Notify => self.notify_window_id,
            WindowKind::Shortcuts => self.shortcuts_window_id,
            WindowKind::TabBar => self.tabbar_window_id,
        }
    }

    fn overlay_id_mut(&mut self, kind: WindowKind) -> &mut Option<iced::window::Id> {
        match kind {
            WindowKind::Menubar => &mut self.menubar_window_id,
            WindowKind::Menu => &mut self.menu_window_id,
            WindowKind::Launcher => &mut self.launcher_window_id,
            WindowKind::Selection => &mut self.selection_window_id,
            WindowKind::Notify => &mut self.notify_window_id,
            WindowKind::Shortcuts => &mut self.shortcuts_window_id,
            WindowKind::TabBar => &mut self.tabbar_window_id,
        }
    }

    fn overlay_want(&self, kind: WindowKind) -> bool {
        match kind {
            WindowKind::Menubar | WindowKind::TabBar => true,
            WindowKind::Menu => self.menu_open,
            WindowKind::Launcher => self.launcher.active,
            WindowKind::Selection => self.selection.active,
            WindowKind::Notify => self.notify.visible(),
            WindowKind::Shortcuts => self.shortcuts.active,
        }
    }

    fn overlay_visibility(&self) -> [bool; OVERLAY_LIVE_SLOTS] {
        [
            self.menu_open,
            self.launcher.active,
            self.selection.active,
            self.notify.visible(),
            self.shortcuts.active,
        ]
    }

    fn open_overlay(&mut self, kind: WindowKind) -> iced::Task<Msg> {
        if matches!(kind, WindowKind::Menubar | WindowKind::TabBar)
            || self.overlay_id(kind).is_some()
        {
            return iced::Task::none();
        }
        let (id, task) = match kind {
            WindowKind::Menu => crate::menu::open_window(),
            WindowKind::Launcher => crate::launcher::open_window(),
            WindowKind::Selection => crate::selection::open_window(),
            WindowKind::Notify => crate::notify::open_window(),
            WindowKind::Shortcuts => crate::shortcuts::open_window(),
            WindowKind::Menubar | WindowKind::TabBar => return iced::Task::none(),
        };
        *self.overlay_id_mut(kind) = Some(id);
        task.map(move |opened| Msg::WindowOpened(kind, opened))
    }

    fn on_overlay_mapped(&mut self, kind: WindowKind) -> iced::Task<Msg> {
        self.emit_all_frames();
        self.emit_composition();
        if kind == WindowKind::Menubar {
            return iced::Task::batch([self.ensure_overlay_windows(), self.open_tabbar()]);
        }
        if kind == WindowKind::Launcher && self.launcher.active {
            return iced::widget::operation::focus::<Msg>(iced::widget::Id::new(
                crate::launcher::view::QUERY_INPUT_ID,
            ));
        }
        if kind == WindowKind::Shortcuts && self.shortcuts.active {
            return iced::widget::operation::focus::<Msg>(iced::widget::Id::new(
                crate::shortcuts::view::QUERY_INPUT_ID,
            ));
        }
        iced::Task::none()
    }

    pub fn update(&mut self, msg: Msg) -> iced::Task<Msg> {
        let before = self.overlay_visibility();
        let task = self.dispatch_msg(msg);
        let after = self.overlay_visibility();
        let mut tasks = vec![task];
        if !self.last_composition.is_empty()
            && (self.menu_window_id.is_none()
                || self.launcher_window_id.is_none()
                || self.selection_window_id.is_none()
                || self.notify_window_id.is_none()
                || self.shortcuts_window_id.is_none())
        {
            tasks.push(self.ensure_overlay_windows());
        }
        if before != after {
            for i in 0..OVERLAY_LIVE_SLOTS {
                if before[i] && !after[i] {
                    self.overlay_iced_live[i] = false;
                }
            }
            self.emit_overlay_frames();
        }
        iced::Task::batch(tasks)
    }

    fn dispatch_msg(&mut self, msg: Msg) -> iced::Task<Msg> {
        match msg {
            Msg::Bus(arc) => self.handle_bus(&arc),
            Msg::DropDownEnded(start) => {
                self.on_drop_down_ended(start);
                iced::Task::none()
            }
            Msg::KeyCaptureExpire(generation) => {
                if generation == self.key_capture_gen && self.keys.capturing {
                    tracing::warn!("key capture timed out; grabbing keys again");
                    self.keys.capturing = false;
                    self.emit_registered_chords();
                }
                iced::Task::none()
            }
            Msg::WindowOpened(kind, id) => {
                *self.overlay_id_mut(kind) = Some(id);
                self.on_overlay_mapped(kind)
            }
            Msg::OverlayIcedResized { id, size } => {
                let Some(kind) = self.overlay_kind_of_iced(id) else {
                    return iced::Task::none();
                };
                let live = self.note_overlay_iced_size(kind, size);
                if live && self.overlay_want(kind) {
                    if kind == WindowKind::Selection && !self.selection.presentable {
                        return iced::Task::none();
                    }
                    return iced::Task::done(Msg::CommitOverlayShow);
                }
                iced::Task::none()
            }
            Msg::SelectionTextureReady => {
                if !self.selection.active || self.selection.presentable {
                    return iced::Task::none();
                }
                self.selection.presentable = true;
                if self.overlay_iced_live_for_title("selection") {
                    return iced::Task::done(Msg::CommitOverlayShow);
                }
                iced::Task::none()
            }
            Msg::CommitOverlayShow => {
                self.commit_overlay_show();
                iced::Task::none()
            }
            Msg::ClockTick => {
                self.menubar.clock_now = chrono::Local::now();
                iced::Task::none()
            }
            Msg::StatsTick(snap) => {
                self.cpu_hist.push(snap.cpu_pct);
                self.mem_hist.push(snap.mem_pct);
                self.net_down_hist.push(snap.net_down);
                self.net_up_hist.push(snap.net_up);
                if let Some(g) = snap.gpu {
                    self.gpu_hist.push(g.util);
                    self.vram_hist.push(g.vram_pct);
                }
                self.stats = snap;
                iced::Task::none()
            }
            Msg::ToggleCalendar => {
                if self.menu_open && self.open_panel == Some(Panel::Calendar) {
                    // Already showing the calendar — dismiss it.
                    let _ = self.dismiss_open_menu();
                } else {
                    // Open (or switch an app menu over to) the calendar,
                    // always starting on the current month.
                    self.menu_open = true;
                    self.set_open_panel(Some(Panel::Calendar));
                    self.current_open_index = None;
                    self.current_open_is_system = false;
                    self.calendar_month =
                        crate::calendar::first_of_month(self.menubar.clock_now.date_naive());
                }
                self.emit_overlay_frames();
                self.emit_composition();
                self.emit_registered_chords();
                iced::Task::none()
            }
            Msg::ToggleStatPanel(m) => {
                if self.menu_open && self.open_panel == Some(crate::app::Panel::Stat(m)) {
                    let _ = self.dismiss_open_menu();
                } else {
                    self.menu_open = true;
                    self.set_open_panel(Some(crate::app::Panel::Stat(m)));
                    self.current_open_index = None;
                    self.current_open_is_system = false;
                }
                self.emit_overlay_frames();
                self.emit_composition();
                self.emit_registered_chords();
                iced::Task::none()
            }
            Msg::CalendarPrevMonth => {
                self.calendar_month = crate::calendar::prev_month(self.calendar_month);
                iced::Task::none()
            }
            Msg::CalendarNextMonth => {
                self.calendar_month = crate::calendar::next_month(self.calendar_month);
                iced::Task::none()
            }
            Msg::CalendarOpenEvent(id) => self.open_calendar_event(id),
            Msg::CalendarToday => {
                self.calendar_month =
                    crate::calendar::first_of_month(self.menubar.clock_now.date_naive());
                iced::Task::none()
            }
            Msg::ToastExpire(toast_gen) => {
                self.menubar.expire_toast(toast_gen);
                iced::Task::none()
            }
            Msg::LaunchExpire(generation) => {
                if self
                    .pending_launch
                    .as_ref()
                    .is_some_and(|p| p.generation == generation)
                {
                    self.pending_launch = None;
                }
                iced::Task::none()
            }
            Msg::MenuFlashExpire(flash_gen) => {
                self.menubar.expire_flash(flash_gen);
                iced::Task::none()
            }
            Msg::OpenMenu { index, is_system } => {
                // Toggle: clicking the same menubar element while its menu
                // is open dismisses it (macOS behaviour).
                let same_trigger = self.menu_open
                    && self.current_open_index == Some(index)
                    && self.current_open_is_system == is_system;
                if same_trigger {
                    let _ = self.dismiss_open_menu();
                    self.emit_overlay_frames();
                    self.emit_composition();
                    self.emit_registered_chords();
                    return iced::Task::none();
                }

                // Only the flower opens a menubar dropdown now (app menus are
                // in their windows' titlebars); its island starts a gap in.
                self.menu_anchor_x = crate::zoning::GAP as f32;
                self.menu_open = true;
                self.current_open_index = Some(index);
                self.current_open_is_system = is_system;
                self.set_open_panel(None);
                self.emit_overlay_frames();
                self.emit_composition();
                self.emit_registered_chords();
                iced::Task::none()
            }
            Msg::HoverMenu { index, is_system } => {
                // Only acts when a menu is already open — hover-switches the
                // active dropdown to whichever label the cursor entered.
                // Hovering the same label is a no-op.
                let same = self.current_open_index == Some(index)
                    && self.current_open_is_system == is_system;
                if self.menu_open && !same {
                    // Only the flower opens a menubar dropdown now (app menus are
                    // in their windows' titlebars); its island starts a gap in.
                    self.menu_anchor_x = crate::zoning::GAP as f32;
                    self.current_open_index = Some(index);
                    self.current_open_is_system = is_system;
                    self.set_open_panel(None);
                    self.emit_overlay_frames();
                }
                iced::Task::none()
            }
            Msg::CloseMenu => {
                let _ = self.dismiss_open_menu();
                self.emit_overlay_frames();
                self.emit_composition();
                self.emit_registered_chords();
                iced::Task::none()
            }
            Msg::MenuAction { app_id, action_id } => {
                if app_id == Self::APP_ID && action_id == crate::lock::ACTION_LOCK {
                    return self.lock_screen("key");
                }
                if app_id == Self::APP_ID && action_id == crate::menu::state::ACTION_LOCK_VAULT {
                    return self.lock_vault();
                }
                if app_id == Self::APP_ID && action_id == crate::power::ACTION_SLEEP {
                    return self.request_machine_power(crate::power::Kind::Sleep);
                }
                if app_id == Self::APP_ID && action_id == crate::power::ACTION_RESTART_COMPUTER {
                    return self.request_machine_power(crate::power::Kind::Reboot);
                }
                if app_id == Self::APP_ID && action_id == crate::power::ACTION_SHUT_DOWN {
                    return self.request_machine_power(crate::power::Kind::PowerOff);
                }
                // Flower menu: open the app launcher (close menu first).
                if app_id == Self::APP_ID && action_id == "launch" {
                    let _ = self.dismiss_open_menu();
                    self.emit_overlay_frames();
                    self.emit_composition();
                    self.emit_registered_chords();
                    return iced::Task::done(Msg::OpenLauncher);
                }
                // Flower menu: Settings comes forward, or starts.
                if app_id == Self::APP_ID && action_id == crate::menu::state::ACTION_SETTINGS {
                    let _ = self.dismiss_open_menu();
                    self.emit_overlay_frames();
                    self.launcher.prior_focus = self.focused_window_id;
                    return self.launch_from_launcher(Some(crate::builtins::SETTINGS));
                }
                if app_id == Self::APP_ID && action_id == "shortcuts" {
                    let _ = self.dismiss_open_menu();
                    self.emit_overlay_frames();
                    self.emit_composition();
                    self.emit_registered_chords();
                    return iced::Task::done(Msg::OpenShortcuts);
                }
                if app_id == Self::APP_ID {
                    if let Some(action) = crate::menu::workspace::parse(&action_id) {
                        return self.on_workspace_menu(action);
                    }
                }
                if let Some(action) = sola_kit::parse_window_action(&action_id) {
                    let _ = self.dismiss_open_menu();
                    self.emit_overlay_frames();
                    self.emit_composition();
                    self.emit_registered_chords();
                    return self.handle_window_action(action);
                }
                if action_id == crate::menu::state::SYNTHESIZED_CLOSE_WINDOW_ACTION {
                    let _ = self.dismiss_open_menu();
                    self.emit_overlay_frames();
                    self.emit_composition();
                    self.emit_registered_chords();
                    return match self.focused_window_id {
                        Some(wid) => iced::Task::done(Msg::CloseWindow(wid)),
                        None => iced::Task::none(),
                    };
                }
                if let Ok(mut bus) = sola_kit::app::bus().lock() {
                    if app_id == Self::APP_ID && (action_id == "exit" || action_id == "quit") {
                        // Broadcast so sola-river (and later session) exit,
                        // then exit 0 ourselves: under a supervisor that
                        // restarts on failure (Oath's PID 1) a clean quit
                        // stays down.
                        mark_clean_shutdown();
                        let _ = bus.emit(Topic::Shutdown);
                        return iced::exit();
                    } else if action_id == crate::menu::state::SYNTHESIZED_CLOSE_ACTION {
                        if let Some(ref focused) = self.focused_app_id.clone() {
                            let _ = bus.emit(Topic::CloseApp(focused.clone()));
                        }
                    } else {
                        let _ =
                            bus.emit(Topic::MenuAction(MenuActionPayload { app_id, action_id }));
                    }
                }
                let _ = self.dismiss_open_menu();
                self.emit_overlay_frames();
                self.emit_composition();
                self.emit_registered_chords();
                iced::Task::none()
            }
            // --- Launcher ---
            Msg::OpenShortcuts => {
                if self.launcher.active {
                    self.launcher.active = false;
                }
                let _ = self.dismiss_open_menu();
                self.shortcuts.prior_focus = self.focused_window_id;
                let menu = self
                    .focused_app_id
                    .as_deref()
                    .map(|id| self.effective_app_menu(id));
                self.shortcuts.rebuild(menu.as_ref(), &self.keys);
                self.shortcuts.active = true;
                self.emit_composition();
                self.emit_registered_chords();
                iced::widget::operation::focus::<Msg>(iced::widget::Id::new(
                    crate::shortcuts::view::QUERY_INPUT_ID,
                ))
            }
            Msg::CloseShortcuts => {
                if !self.shortcuts.active {
                    return iced::Task::none();
                }
                self.shortcuts.active = false;
                self.emit_composition();
                self.emit_registered_chords();
                if let Some(wid) = self.shortcuts.prior_focus {
                    if let Ok(mut bus) = sola_kit::app::bus().lock() {
                        let _ = bus.emit(Topic::Focus(FocusTarget { window_id: wid }));
                    }
                }
                iced::Task::none()
            }
            Msg::ShortcutsQuery(text) => {
                if !self.shortcuts.active {
                    return iced::Task::none();
                }
                self.shortcuts.apply_query(&text);
                iced::Task::none()
            }
            Msg::ShortcutsActivate => {
                if !self.shortcuts.active {
                    return iced::Task::none();
                }
                self.activate_selected_shortcut()
            }
            Msg::ShortcutsPick(index) => {
                if !self.shortcuts.active {
                    return iced::Task::none();
                }
                if index < self.shortcuts.filtered.len() {
                    self.shortcuts.selected = index;
                }
                self.activate_selected_shortcut()
            }
            Msg::OpenLauncher => {
                if self.shortcuts.active {
                    self.shortcuts.active = false;
                }
                self.launcher.prior_focus = self.focused_window_id;
                self.launcher.active = true;
                self.launcher.web = None;
                self.launcher.web_fallback = None;
                let apps = self.applications.clone();
                self.launcher.apply_query(&apps, "");
                self.emit_composition();
                self.emit_registered_chords();
                // Keyboard routes after iced reports a live swapchain
                // (`CommitOverlayShow`). Focusing the parked 2×2 can unhide it.
                // Also focus the query input inside iced.
                iced::widget::operation::focus::<Msg>(iced::widget::Id::new(
                    crate::launcher::view::QUERY_INPUT_ID,
                ))
            }
            Msg::CloseLauncher => {
                if self.shortcuts.active {
                    return iced::Task::done(Msg::CloseShortcuts);
                }
                if !self.launcher.active {
                    return iced::Task::none();
                }
                self.launcher.active = false;
                self.launcher.web = None;
                self.launcher.web_fallback = None;
                self.emit_composition();
                self.emit_registered_chords();
                // Restore focus to the previously focused app window.
                if let Some(wid) = self.launcher.prior_focus {
                    if let Ok(mut bus) = sola_kit::app::bus().lock() {
                        let _ = bus.emit(Topic::Focus(FocusTarget { window_id: wid }));
                    }
                }
                iced::Task::none()
            }
            Msg::LauncherQuery(text) => {
                if let Some(web) = self.launcher.web.as_mut() {
                    web.apply_query(&text);
                    self.launcher.query = text;
                    self.launcher.selected = 0;
                    return iced::Task::none();
                }
                self.launcher_filter(&text);
                iced::Task::none()
            }
            Msg::LauncherNav { up } => {
                // Keyboard sub is always live (stable subscription recipe);
                // ignore nav when neither overlay is up.
                if self.shortcuts.active {
                    self.shortcuts.nav(up);
                    return iced::Task::none();
                }
                if !self.launcher.active {
                    return iced::Task::none();
                }
                let len = match self.launcher.web_rows() {
                    Some(web) => web.rows().len(),
                    None => self.launcher.filtered_ids.len(),
                };
                if len == 0 {
                    return iced::Task::none();
                }
                if up {
                    self.launcher.selected = self.launcher.selected.saturating_sub(1);
                } else {
                    self.launcher.selected = (self.launcher.selected + 1).min(len - 1);
                }
                iced::Task::none()
            }
            Msg::Launch => {
                if self.shortcuts.active {
                    return self.activate_selected_shortcut();
                }
                if !self.launcher.active {
                    return iced::Task::none();
                }
                if self.launcher.web_rows().is_some() {
                    return self.web_pick(self.launcher.selected);
                }
                let app_id = self
                    .launcher
                    .filtered_ids
                    .get(self.launcher.selected)
                    .cloned();
                self.launch_from_launcher(app_id.as_deref())
            }
            Msg::LaunchApp(app_id) => {
                if !self.launcher.active {
                    return iced::Task::none();
                }
                // Sync keyboard selection to the clicked row for consistency.
                if let Some(i) = self
                    .launcher
                    .filtered_ids
                    .iter()
                    .position(|id| id == &app_id)
                {
                    self.launcher.selected = i;
                }
                self.launch_from_launcher(Some(&app_id))
            }
            Msg::LauncherEscape => {
                // Escape reached the menu as a key (before the grab).
                if self.desk.is_some() {
                    return iced::Task::done(Msg::CloseMenu);
                }
                if self.shortcuts.active {
                    return iced::Task::done(Msg::CloseShortcuts);
                }
                if !self.launcher.active {
                    return iced::Task::none();
                }
                self.launcher_back()
            }
            Msg::LauncherPick(i) => {
                if !self.launcher.active {
                    return iced::Task::none();
                }
                self.launcher.selected = i;
                match self.launcher.web_rows().is_some() {
                    true => self.web_pick(i),
                    false => iced::Task::none(),
                }
            }
            Msg::NavigatorWindow(_, Ok(())) => iced::Task::none(),
            Msg::NavigatorWindow(label, Err(e)) => {
                tracing::warn!(app = %label, error = %e, "launcher: window.navigate");
                self.projects_toast(format!("{label}: {e}"))
            }
            Msg::RaiseLit(app_id) => {
                match self.notify.lit(&app_id).and_then(|l| l.newest.as_ref()) {
                    Some(n) => {
                        let id = n.id.clone();
                        self.activate_notification(&id)
                    }
                    None => {
                        self.raise_app(&app_id);
                        iced::Task::none()
                    }
                }
            }
            Msg::SleepButton => self.request_machine_power(crate::power::Kind::Sleep),
            Msg::PowerDone(kind, result) => self.power_done(kind, result),
            Msg::NotifyExpire(generation) => {
                let now = std::time::Instant::now();
                if self.notify.begin_leave(generation, now) {
                    return self.notify_followup(now);
                }
                iced::Task::none()
            }
            Msg::NotifyTick => {
                let now = std::time::Instant::now();
                self.notify.finish_leave(now);
                self.emit_overlay_frames();
                self.emit_composition();
                self.notify_followup(now)
            }
            Msg::NotifyActivate(id) => self.activate_notification(&id),
            Msg::HandlerAnswer(use_it) => {
                if let Some(prompt) = self.notify.prompt.take() {
                    crate::handlers::answer(&prompt, use_it);
                }
                self.emit_overlay_frames();
                self.emit_composition();
                iced::Task::none()
            }
            Msg::NotifyDismiss(id) => {
                self.notify.dismiss(&id);
                self.emit_overlay_frames();
                self.emit_composition();
                iced::Task::none()
            }
            Msg::ToggleAudio => {
                if !self.audio.snapshot.available {
                    return iced::Task::none();
                }
                if self.menu_open && self.open_panel == Some(Panel::Audio) {
                    let _ = self.dismiss_open_menu();
                } else {
                    self.menu_open = true;
                    self.set_open_panel(Some(Panel::Audio));
                    self.current_open_index = None;
                    self.current_open_is_system = false;
                }
                self.emit_overlay_frames();
                self.emit_composition();
                self.emit_registered_chords();
                iced::Task::none()
            }
            Msg::Audio(ev) => {
                self.audio.on_event(ev);
                if !self.audio.snapshot.available && self.open_panel == Some(Panel::Audio) {
                    let _ = self.dismiss_open_menu();
                    self.emit_overlay_frames();
                    self.emit_composition();
                    self.emit_registered_chords();
                }
                iced::Task::none()
            }
            Msg::AudioUi(m) => {
                if let Some(cmd) = self.audio.update(m) {
                    crate::audio::send(cmd);
                }
                iced::Task::none()
            }
            Msg::ToggleBluetooth => {
                if self.bluetooth.snapshot.adapter.is_none() {
                    return iced::Task::none();
                }
                if self.menu_open && self.open_panel == Some(Panel::Bluetooth) {
                    let _ = self.dismiss_open_menu();
                } else {
                    self.menu_open = true;
                    self.set_open_panel(Some(Panel::Bluetooth));
                    self.current_open_index = None;
                    self.current_open_is_system = false;
                }
                self.emit_overlay_frames();
                self.emit_composition();
                self.emit_registered_chords();
                iced::Task::none()
            }
            Msg::Mouse(ev) => {
                self.mouse.on_event(ev, std::time::Instant::now());
                iced::Task::none()
            }
            Msg::Bluetooth(ev) => {
                self.bluetooth.on_event(ev);
                if self.bluetooth.snapshot.adapter.is_none()
                    && self.open_panel == Some(Panel::Bluetooth)
                {
                    let _ = self.dismiss_open_menu();
                    self.emit_overlay_frames();
                    self.emit_composition();
                    self.emit_registered_chords();
                }
                iced::Task::none()
            }
            Msg::BluetoothUi(m) => {
                if let Some(cmd) = self.bluetooth.update(m) {
                    crate::bluetooth::send(cmd);
                }
                iced::Task::none()
            }
            Msg::FocusHoverFire {
                window_id,
                generation,
            } => {
                // Superseded by a later enter/leave (e.g. crossed toward menubar).
                if generation != self.pending_focus_generation {
                    tracing::debug!(
                        window_id,
                        generation,
                        current = self.pending_focus_generation,
                        "FFM fire superseded"
                    );
                    return iced::Task::none();
                }
                // The desk menu keeps the keyboard until it closes.
                if self.desk.is_some() {
                    return iced::Task::none();
                }
                // Pointer may have moved on without a leave we care about.
                if self.pointer_window_id != Some(window_id) {
                    tracing::debug!(
                        window_id,
                        pointer = ?self.pointer_window_id,
                        "FFM fire pointer moved on"
                    );
                    return iced::Task::none();
                }
                tracing::debug!(window_id, generation, "FFM fire — applying pointer focus");
                self.focus_window_from_pointer(window_id);
                iced::Task::none()
            }
            Msg::OpenSelection => {
                if self.selection.active || self.selection.pending {
                    return iced::Task::none();
                }
                // Snapshot the live app under the keyboard *before* the
                // freeze capture. Do not dismiss overlays or steal focus
                // yet — that would drop menus/text selections from the still.
                let prior = self.focused_window_id.filter(|wid| {
                    self.known_windows
                        .iter()
                        .any(|w| w.window_id == *wid && w.app_id != Self::APP_ID)
                });
                let generation = self.selection.start_freeze(prior);
                self.screenshot_return_focus = prior;
                self.emit_registered_chords();
                crate::screenshot::freeze(generation)
            }
            Msg::SelectionFreeze { generation, result } => {
                self.on_selection_freeze(generation, result)
            }
            Msg::CloseSelection => {
                let prior = self.selection.cancel();
                self.emit_composition();
                self.emit_registered_chords();
                self.restore_app_focus(prior.or(self.screenshot_return_focus));
                self.screenshot_return_focus = None;
                iced::Task::none()
            }
            Msg::SelectionPress { x, y } => {
                self.selection.press(x, y);
                iced::Task::none()
            }
            Msg::SelectionMove { x, y } => {
                self.selection.move_to(x, y);
                iced::Task::none()
            }
            Msg::SelectionRelease { x, y } => {
                self.selection.move_to(x, y);
                let freeze = self.selection.freeze.clone();
                let (region, prior) = self.selection.finish_region();
                // Hide overlay; crop the freeze in-process (no second capture,
                // so the still keeps menus/selections the live screen lost).
                self.emit_composition();
                self.emit_registered_chords();
                // Always return keyboard to the pre-marquee window — even on
                // cancel / tiny drag — so focus isn't left on the hidden
                // selection surface. Preview handoff later must not steal it.
                let keep = prior.or(self.screenshot_return_focus);
                self.screenshot_return_focus = keep;
                self.restore_app_focus(keep);
                let Some((rx, ry, rw, rh)) = region else {
                    tracing::info!("selection cancelled (too small or empty)");
                    self.screenshot_return_focus = None;
                    return iced::Task::none();
                };
                let Some(handle) = freeze else {
                    tracing::warn!("selection capture missing freeze frame");
                    self.screenshot_return_focus = None;
                    self.menubar
                        .push_toast("Screenshot failed: no freeze frame");
                    let toast_gen = self.menubar.toast_generation;
                    return iced::Task::perform(
                        tokio::time::sleep(Duration::from_secs(5)),
                        move |_| Msg::ToastExpire(toast_gen),
                    );
                };
                tracing::info!(x = rx, y = ry, w = rw, h = rh, "selection crop from freeze");
                crate::screenshot::crop_freeze(handle, rx, ry, rw, rh)
            }
            Msg::ScreenshotDone(result) => self.on_screenshot_done(result),
            Msg::CycleApp { back } => {
                self.step_app(back);
                iced::Task::none()
            }
            Msg::CycleHere { back } => {
                self.step_here(back);
                iced::Task::none()
            }
            Msg::WorkspaceMenu(index) => {
                self.toggle_workspace_menu(index);
                iced::Task::none()
            }
            Msg::WorkspaceIslandClick { index, x } => self.on_workspace_island_click(index, x),
            Msg::WorkspaceIslandMove { from, to } => {
                self.on_workspace_island_move(from, to);
                iced::Task::none()
            }
            Msg::WorkspaceCycle(index) => {
                self.toggle_workspace_cycle(index);
                iced::Task::none()
            }
            Msg::WorkspaceRenameInput(name) => {
                if let Some((_, typed)) = self.workspace.renaming.as_mut() {
                    *typed = name;
                }
                iced::Task::none()
            }
            Msg::WorkspaceRenameCommit => {
                self.commit_workspace_rename();
                let _ = self.dismiss_open_menu();
                self.emit_overlay_frames();
                self.emit_composition();
                self.emit_registered_chords();
                iced::Task::none()
            }
            Msg::AgentIslandShow(key) => {
                self.agent_island_act(key, sola_bus::topics::IslandAction::Show)
            }
            Msg::AgentIslandDismiss(key) => {
                self.agent_island_act(key, sola_bus::topics::IslandAction::Dismiss)
            }
            Msg::AgentIslandList => {
                if self.menu_open && self.open_panel == Some(Panel::AgentIslands) {
                    let _ = self.dismiss_open_menu();
                } else {
                    let _ = self.dismiss_open_menu();
                    self.menu_open = true;
                    self.set_open_panel(Some(Panel::AgentIslands));
                }
                self.emit_overlay_frames();
                self.emit_composition();
                self.emit_registered_chords();
                iced::Task::none()
            }
            Msg::AdaptSampled(picture, scheme) => self.adapt_sampled(picture, scheme),
            Msg::CloseWindow(wid) => {
                // A tab's window: its app closes it (not through the
                // compositor, whose close requests also mean "quit").
                let close = match self.pairing.key_of(wid) {
                    Some(key) => Topic::CloseTab(key.to_string()),
                    None => Topic::CloseWindow(wid),
                };
                tracing::info!(window_id = wid, ?close, "close window from the tab bar");
                with_bus(|bus| {
                    let _ = bus.emit(close);
                });
                iced::Task::none()
            }
            Msg::ShowTab(wid) => {
                self.raise_window_from_click(wid);
                iced::Task::none()
            }
            Msg::TabBar(m) => match self.tabbar.gestures.update(m) {
                Some(ev) => self.on_tabbar_event(ev),
                None => iced::Task::none(),
            },
            Msg::Desk(msg) => self.on_desk(msg),
            Msg::VaultLocked(result) => self.on_vault_locked(result),
            Msg::OverlayKey(key) => {
                use crate::desk_menu::Key;
                if self.desk.is_some() {
                    return self.desk_key(key);
                }
                match key {
                    Key::Up => self.dispatch_msg(Msg::LauncherNav { up: true }),
                    Key::Down => self.dispatch_msg(Msg::LauncherNav { up: false }),
                    Key::Enter => self.dispatch_msg(Msg::Launch),
                    Key::Left | Key::Right => iced::Task::none(),
                }
            }
            Msg::Noop => iced::Task::none(),
        }
    }

    /// Per-window view dispatch — called by the daemon for each dirty window.
    pub fn view(&self, window: iced::window::Id) -> iced::Element<'_, Msg> {
        if Some(window) == self.menubar_window_id {
            return menubar::view::view(self);
        }
        if Some(window) == self.menu_window_id {
            return crate::menu::view::view(self);
        }
        if Some(window) == self.launcher_window_id {
            return crate::launcher::view::view(self);
        }
        if Some(window) == self.selection_window_id {
            return crate::selection::view::view(self);
        }
        if Some(window) == self.notify_window_id {
            return crate::notify::view::view(self);
        }
        if Some(window) == self.shortcuts_window_id {
            return crate::shortcuts::view::view(self);
        }
        if Some(window) == self.tabbar_window_id {
            return crate::tabbar::view::view(self);
        }
        // Fallback — shouldn't happen under normal operation.
        iced::widget::container(iced::widget::text(""))
            .width(iced::Length::Fill)
            .height(iced::Length::Fill)
            .into()
    }
}

/// Run a power request off the UI thread; its answer comes back as
/// `Msg::PowerDone`.
fn run_power(kind: crate::power::Kind) -> iced::Task<Msg> {
    iced::Task::perform(
        async move {
            tokio::task::spawn_blocking(move || crate::power::request(kind))
                .await
                .unwrap_or(Err(kind.fail_toast()))
        },
        move |result| Msg::PowerDone(kind, result),
    )
}

fn emit_topic(topic: Topic) {
    if let Some(Ok(mut bus)) = sola_kit::app::try_bus().map(|b| b.lock()) {
        if let Err(e) = bus.emit(topic) {
            tracing::warn!("emit failed: {e}");
        }
    }
}

#[cfg(test)]
mod pending_launch_tests {
    use super::*;

    #[test]
    fn window_matches_pending_app_exact_and_case_insensitive() {
        assert!(Shell::window_matches_pending_app(
            "sola-terminal",
            "sola-terminal"
        ));
        assert!(Shell::window_matches_pending_app("Orca", "orca"));
        assert!(Shell::window_matches_pending_app("orca", "Orca"));
        assert!(!Shell::window_matches_pending_app(
            "sola-browser",
            "sola-terminal"
        ));
    }

    #[test]
    fn resolve_requires_new_window_id() {
        let mut shell = Shell {
            theme: theme::default_theme(),
            style: theme::ShellStyle::default(),
            menubar_window_id: None,
            menu_window_id: None,
            launcher_window_id: None,
            selection_window_id: None,
            notify_window_id: None,
            shortcuts_window_id: None,
            tabbar_window_id: None,
            tabs: Stacks::new(),
            pairing: crate::pairing::Pairing::default(),
            tab_activity: HashMap::new(),
            tab_icons: HashMap::new(),
            tab_openers: HashMap::new(),
            window_tabs: HashMap::new(),
            window_facts: HashMap::new(),
            replayed: true,
            held_windows: None,
            agents: Default::default(),
            adapt: Default::default(),
            pictures: Default::default(),
            desk_out: false,
            lock_idle: false,
            sleep_idle: false,
            power_busy: false,
            sleep_waiting: false,
            idle_done: false,
            kept: Default::default(),
            tabbar: crate::tabbar::TabBarState::default(),
            places: crate::place::PlaceState::default(),
            workspace: workspaces::WorkspaceState::default(),
            files: None,
            last_tab_layout: None,
            pending_parents: HashMap::new(),
            pending_fullscreen: HashSet::new(),
            windows_seen: false,
            focused_app_id: None,
            focused_window_id: None,
            pointer_window_id: None,
            chord_pointer: None,
            pending_focus_generation: 0,
            mru_apps: Vec::new(),
            mru_window_by_app: HashMap::new(),
            known_windows: vec![Window {
                window_id: 1,
                app_id: "sola-terminal".into(),
                title: "Terminal".into(),
                pid: None,
            }],
            window_id_by_key: HashMap::new(),
            last_composition: Vec::new(),
            last_registered_chords: Vec::new(),
            keys: crate::bindings::Bindings::default(),
            key_capture_gen: 0,
            cinema_shown: None,
            drop_down: Default::default(),
            applications: ApplicationsConfig {
                apps: crate::builtins::builtin_apps(),
            },
            menus: MenuCache::new(),
            output_size: None,
            menu_open: false,
            menu_anchor_x: 0.0,
            current_open_index: None,
            current_open_is_system: false,
            open_panel: None,
            calendar_month: crate::calendar::first_of_month(chrono::Local::now().date_naive()),
            launcher: LauncherState::default(),
            shortcuts: ShortcutsState::default(),
            selection: SelectionState::default(),
            notify: crate::notify::NotifyState::default(),
            bluetooth: crate::bluetooth::Ui::default(),
            audio: crate::audio::Ui::default(),
            mouse: crate::mouse::Ui::default(),
            screenshot_return_focus: None,
            suppress_map_focus_for: None,
            zoning: ZoningState::new(),
            menubar: MenubarState::new(),
            pending_launch: Some(PendingLaunch {
                app_id: "sola-terminal".into(),
                label: "Terminal".into(),
                generation: 1,
                existing_wids: HashSet::from([1]),
            }),
            stats: std::sync::Arc::new(crate::stats::Snapshot::default()),
            cpu_hist: crate::stats::History::new(60),
            mem_hist: crate::stats::History::new(60),
            net_down_hist: crate::stats::History::new(60),
            net_up_hist: crate::stats::History::new(60),
            gpu_hist: crate::stats::History::new(60),
            vram_hist: crate::stats::History::new(60),
            app_unread: BTreeMap::new(),
            vault_unlocked: false,
            calendar_agenda: None,
            calendar_event_pending: None,
            overlay_iced_live: [false; OVERLAY_LIVE_SLOTS],
            desk: None,
            desk_generation: 0,
            desk_frame_sent: None,
            last_clicked_window: None,
        };
        // Existing window only — still pending, the ghost in the tab bar.
        shell.resolve_pending_launch_if_window();
        assert!(shell.pending_launch.is_some());
        assert_eq!(shell.launch_ghost().map(|(_, label, _)| label), Some("Terminal"));
        assert!(shell.menubar.toast.is_none());

        // New matching window resolves.
        shell.known_windows.push(Window {
            window_id: 2,
            app_id: "sola-terminal".into(),
            title: "Terminal".into(),
            pid: None,
        });
        shell.resolve_pending_launch_if_window();
        assert!(shell.pending_launch.is_none());
        assert!(shell.launch_ghost().is_none());
    }
}

#[cfg(test)]
mod hide_tests {
    use super::*;
    use sola_core::KeyCode;
    use sola_bus::topics::MenuItem;

    fn win(id: u32, app: &str, title: &str) -> Window {
        Window {
            window_id: id,
            app_id: app.into(),
            title: title.into(),
            pid: None,
        }
    }

    impl Shell {
        /// Whether the app's Window menu has its Pin item checked.
        fn effective_app_menu_pinned(&self, app_id: &str) -> bool {
            self.effective_app_menu(app_id)
                .menus
                .iter()
                .flat_map(|m| &m.items)
                .any(|i| matches!(
                    i,
                    sola_bus::topics::MenuItem::Action { id, checked: true, .. }
                        if id == sola_kit::menu::ACTION_PIN
                ))
        }
    }

    #[test]
    fn super_tab_passes_over_switched_off_workspaces_only_with_the_islands() {
        use sola_bus::topics::{Topic, WorkspacePrefs};
        const MAIN: usize = 0;
        let mut shell = test_shell(Vec::new(), None, &[]);
        shell.tabs.add_workspace("Two");
        shell.tabs.add_workspace("Three");
        shell.tabs.show_workspace(MAIN);
        let two = shell.tabs.workspaces()[MAIN + 1].id.clone();
        let prefs = |islands: bool, skipped: Vec<String>| {
            let prefs = WorkspacePrefs {
                islands,
                skipped,
                stops_at_common: false,
            };
            let mut m = Topic::WorkspacePrefs(prefs).to_message();
            m.sticky = true;
            m
        };

        // The switcher in the bar has no switches: every workspace counts.
        let _ = shell.handle_bus(&prefs(false, vec![two.clone()]));
        assert!(!shell.workspace_islands());
        shell.step_workspace(false);
        assert_eq!(shell.tabs.showing(), MAIN + 1);

        shell.tabs.show_workspace(MAIN);
        let _ = shell.handle_bus(&prefs(true, vec![two.clone()]));
        assert!(shell.workspace_islands());
        shell.step_workspace(false);
        assert_eq!(shell.tabs.showing(), MAIN + 2, "passes over Two");

        // Its switch puts it back.
        shell.toggle_workspace_cycle(MAIN + 1);
        assert!(!shell.workspace_skipped(&two));
        shell.tabs.show_workspace(MAIN);
        shell.step_workspace(false);
        assert_eq!(shell.tabs.showing(), MAIN + 1);

        // A workspace gone leaves nothing behind in the list.
        shell.toggle_workspace_cycle(MAIN + 1);
        assert!(shell.workspace_skipped(&two));
        shell.workspace_action(workspaces::WorkspaceAction::Delete(MAIN + 1));
        assert!(!shell.workspace_skipped(&two));
    }

    #[test]
    fn a_click_on_a_workspace_island_shows_it_and_the_showing_one_opens_its_menu() {
        const MAIN: usize = 0;
        let mut shell = test_shell(Vec::new(), None, &[]);
        shell.tabs.add_workspace("Two");
        shell.tabs.show_workspace(MAIN);
        let _ = shell.on_workspace_island_click(MAIN + 1, 90.0);
        assert_eq!(shell.tabs.showing(), MAIN + 1);
        assert!(!shell.workspace_menu_open());
        let _ = shell.on_workspace_island_click(MAIN + 1, 90.0);
        assert_eq!(shell.workspace.menu_x, 90.0);
        assert!(shell.workspace_menu_open());
        let _ = shell.on_workspace_island_click(MAIN + 1, 90.0);
        assert!(!shell.workspace_menu_open(), "again closes it");
    }

    #[test]
    fn a_query_no_app_matches_offers_the_browser_and_keeps_following_the_typing() {
        use crate::launcher::web::{Row, WebChooser};
        let mut shell = test_shell(Vec::new(), None, &[]);
        // No history file read: the rows' first use is already made.
        shell.launcher.web_fallback = Some(WebChooser::new(Vec::new()));
        let first = |shell: &Shell| shell.launcher.web_rows().map(|w| w.rows()[0].clone());

        shell.launcher_filter("example.com");
        assert_eq!(
            first(&shell),
            Some(Row::Go {
                url: "https://example.com".into(),
                address: true
            })
        );
        // The next key: a search now, and Return is still its first row.
        shell.launcher_filter("example.com is");
        assert!(matches!(first(&shell), Some(Row::Go { address: false, .. })));
        assert_eq!(shell.launcher.selected, 0);
    }

    #[test]
    fn the_launcher_opens_another_window_of_a_web_app_and_raises_any_other() {
        use sola_core::applications::{AppKind, Application};
        let app = |app_id: &str, kind| Application {
            app_id: app_id.into(),
            label: app_id.into(),
            command: "x".into(),
            kind,
            ..Default::default()
        };
        let mut shell = test_shell(
            vec![win(5, "web-1", "Shortcut"), win(6, "sola-mail", "Mail")],
            None,
            &[],
        );
        let _ = shell.applications.add(app("web-1", AppKind::Web));
        let _ = shell.applications.add(app("sola-mail", AppKind::Command));
        assert_eq!(shell.window_to_raise("web-1"), None);
        assert_eq!(shell.window_to_raise("sola-mail"), Some(6));
    }

    /// Today's failure: at a shell start with the apps kept, the window
    /// list came before the zone grid, and a window saved in a zone the
    /// default grid lacks went to Full. The list now waits for the bus to
    /// say it has replayed everything. (The saved places are the shell's
    /// own file, read at boot.)
    #[test]
    fn kept_windows_wait_for_the_replay_and_take_their_saved_zones() {
        use sola_bus::topics::{GridZone, TabLayout, TabLayoutZone, Topic, Workspace, ZoneLayout};
        let mut shell = test_shell(Vec::new(), None, &[]);
        shell.replayed = false;
        shell.take_tab_layout(TabLayout {
            zones: vec![TabLayoutZone {
                zone: Zone::Grid(3),
                apps: vec!["sola-mail".into()],
                shown: Some(0),
                workspace: "main".into(),
            }],
            workspaces: vec![Workspace { id: "main".into(), name: "Main".into() }],
            showing: "main".into(),
            ..TabLayout::default()
        });
        let mut mail = win(5, "sola-mail", "Mail");
        mail.pid = Some(std::process::id());
        // As the bus replays them: sticky.
        let send = |shell: &mut Shell, t: Topic| {
            let mut m = t.to_message();
            m.sticky = true;
            let _ = shell.handle_bus(&m);
        };
        send(&mut shell, Topic::Windows(vec![mail]));
        assert_eq!(shell.tabs.zone_of(5), None, "not placed before the replay");
        send(
            &mut shell,
            Topic::ZoneLayout(ZoneLayout {
                rows: 1,
                columns: 3,
                zones: (0..3)
                    .map(|c| GridZone { id: c as u32 + 1, row: 0, column: c, rows: 1, columns: 1 })
                    .collect(),
            }),
        );
        assert_eq!(shell.tabs.zone_layout().columns, 3, "the zone grid is in");
        send(&mut shell, Topic::Replayed);
        assert_eq!(shell.tabs.zone_of(5), Some(Zone::Grid(3)));
    }

    /// The bus restarted along with the shell, so a page window already up is
    /// placed before the Browser has announced its tabs again, and lands
    /// where you are for a moment. Told so, the Browser reopened the pages of
    /// your other workspaces under this one's profile, whose cookies are not
    /// theirs: the sites answered with their sign-in pages, and those were the
    /// addresses the pages went back with (Joshua, 2026-11-02: "why did i
    /// lose my logged in sessions in browser").
    #[test]
    fn a_kept_page_has_no_workspace_to_tell_until_its_tab_is_known() {
        use sola_bus::topics::{Tab, TabLayout, TabLayoutZone, Topic, Workspace, Zone};
        const BROWSER: &str = "sola-browser";
        let mut shell = test_shell(Vec::new(), None, &[]);
        let send = |shell: &mut Shell, t: Topic| {
            let mut m = t.to_message();
            m.sticky = true;
            let _ = shell.handle_bus(&m);
        };
        let pid = std::process::id();
        let mut page = win(5, BROWSER, "Sonarr");
        page.pid = Some(pid);
        shell.take_tab_layout(TabLayout {
            zones: vec![TabLayoutZone {
                zone: Zone::Grid(1),
                apps: vec![format!("{BROWSER}/sonarr")],
                shown: Some(0),
                workspace: "main".into(),
            }],
            workspaces: vec![
                Workspace { id: "main".into(), name: "Main".into() },
                Workspace { id: "illuno".into(), name: "Illuno".into() },
            ],
            showing: "illuno".into(),
            ..TabLayout::default()
        });

        send(&mut shell, Topic::Windows(vec![page]));
        shell.sync_workspaces();
        assert_eq!(shell.tabs.workspace_of(5), Some("illuno"), "where you are, for now");
        assert_eq!(shell.workspace.told(5), None, "and no app hears of it");

        send(
            &mut shell,
            Topic::Tab(Tab {
                key: format!("{BROWSER}/sonarr"),
                app_id: BROWSER.into(),
                pid,
                seq: 1,
                window_id: None,
                background: true,
                icon: None,
            }),
        );
        assert_eq!(shell.tabs.workspace_of(5), Some("main"), "its own place");
        assert_eq!(shell.workspace.told(5), Some("main"), "the first word is the true one");
    }

    /// One record per window says where the shell put it: its workspace
    /// once said, its tab once paired; it goes when the window does.
    #[test]
    fn a_window_s_place_carries_its_workspace_and_tab_and_goes_with_it() {
        use sola_bus::topics::{Tab, Topic};
        const BROWSER: &str = "sola-browser";
        let mut shell = test_shell(Vec::new(), None, &[]);
        let send = |shell: &mut Shell, t: Topic| {
            let mut m = t.to_message();
            m.sticky = true;
            let _ = shell.handle_bus(&m);
        };
        let pid = std::process::id();
        let mut page = win(5, BROWSER, "Page");
        page.pid = Some(pid);
        send(&mut shell, Topic::Windows(vec![page]));
        send(
            &mut shell,
            Topic::Tab(Tab {
                key: format!("{BROWSER}/page"),
                app_id: BROWSER.into(),
                pid,
                seq: 1,
                window_id: None,
                background: false,
                icon: None,
            }),
        );
        shell.sync_workspaces();
        let place = shell.places.sent(5).expect("a record for the window");
        assert_eq!(place.tab.as_deref(), Some("sola-browser/page"));
        assert_eq!(place.workspace.as_deref(), Some(shell.tabs.showing_id()));
        assert!(!place.floating && !place.cinema);

        send(&mut shell, Topic::Windows(Vec::new()));
        assert!(shell.places.sent(5).is_none(), "gone with its window");
    }

    #[test]
    fn icon_only_tab_updates_refresh_tab_icons_without_re_syncing_layout() {
        use sola_bus::topics::{Tab, Topic};
        const WEB_APP: &str = "web-b378e9b0-3a96-42f0-99a3-56be3cfff6fe";
        let mut shell = test_shell(Vec::new(), None, &[]);
        let send = |shell: &mut Shell, t: Topic| {
            let mut m = t.to_message();
            m.sticky = true;
            let _ = shell.handle_bus(&m);
        };
        let pid = std::process::id();
        let mut page = win(7, WEB_APP, "Dispatch");
        page.pid = Some(pid);
        send(&mut shell, Topic::Windows(vec![page]));
        let base_tab = Tab {
            key: format!("{WEB_APP}/dispatch-1"),
            app_id: WEB_APP.into(),
            pid,
            seq: 1,
            window_id: Some(7),
            background: false,
            icon: None,
        };
        send(&mut shell, Topic::Tab(base_tab.clone()));
        assert_eq!(shell.pairing.window_of(&base_tab.key), Some(7));

        // Clear workspace snapshot so we can detect if sync_workspaces ran.
        shell.workspace.sent = None;
        send(
            &mut shell,
            Topic::Tab(Tab {
                icon: Some("/tmp/dispatch-1-frame1.png".into()),
                ..base_tab.clone()
            }),
        );
        assert_eq!(
            shell.tab_icons.get(&base_tab.key).map(String::as_str),
            Some("/tmp/dispatch-1-frame1.png")
        );
        assert!(
            shell.workspace.sent.is_none(),
            "icon-only update on an already-paired tab must skip sync_workspaces"
        );

        send(
            &mut shell,
            Topic::Tab(Tab {
                icon: Some("/tmp/dispatch-1-frame2.png".into()),
                ..base_tab.clone()
            }),
        );
        assert_eq!(
            shell.tab_icons.get(&base_tab.key).map(String::as_str),
            Some("/tmp/dispatch-1-frame2.png")
        );

        send(&mut shell, Topic::Tab(Tab { icon: None, ..base_tab.clone() }));
        assert!(!shell.tab_icons.contains_key(&base_tab.key));
    }

    /// sola-river's facts of a window, each to its handler: its rectangle,
    /// the window it belongs to (a dialog), and all of it taken back when
    /// it closes.
    #[test]
    fn window_facts_go_to_their_handlers_and_their_retraction_clears_them() {
        use sola_bus::topics::{Topic, WindowFacts, WindowRect};
        let mut shell = test_shell(Vec::new(), None, &[]);
        let deliver = |shell: &mut Shell, t: Topic, sticky: bool| {
            let mut m = t.to_message();
            m.sticky = sticky;
            let _ = shell.handle_bus(&m);
        };
        deliver(
            &mut shell,
            Topic::Windows(vec![win(5, "sola-mail", "Mail"), win(6, "sola-mail", "Save")]),
            true,
        );
        let rect = WindowRect { x: 10, y: 20, width: 300, height: 200 };
        let dialog = WindowFacts {
            window_id: 6,
            rect: Some(rect),
            tab: None,
            parent: Some(5),
        };
        deliver(&mut shell, Topic::WindowFacts(dialog.clone()), true);
        assert_eq!(shell.zoning.live_geometry.get(&6), Some(&rect));
        assert_eq!(shell.tabs.parent_of(6), Some(5), "placed as a dialog");

        deliver(&mut shell, Topic::WindowFacts(dialog), false);
        assert_eq!(shell.tabs.parent_of(6), None, "its parent taken back with the rest");
    }

    /// A dialog a dialog opened (Prism's Settings → Manage Skins) is drawn
    /// above it, with their tab. Left out, it was hidden while it held the
    /// other two modal.
    #[test]
    fn a_dialog_of_a_dialog_is_composed_above_it() {
        use sola_bus::topics::{Topic, WindowFacts};
        const PRISM: &str = "org.prismlauncher.PrismLauncher";
        let mut shell = test_shell(Vec::new(), None, &[]);
        let deliver = |shell: &mut Shell, t: Topic| {
            let mut m = t.to_message();
            m.sticky = true;
            let _ = shell.handle_bus(&m);
        };
        deliver(
            &mut shell,
            Topic::Windows(vec![
                win(5, PRISM, "Prism Launcher"),
                win(6, PRISM, "Settings"),
                win(7, PRISM, "Skin Upload"),
            ]),
        );
        for (window_id, parent) in [(6, 5), (7, 6)] {
            let facts = WindowFacts {
                window_id,
                rect: None,
                tab: None,
                parent: Some(parent),
            };
            deliver(&mut shell, Topic::WindowFacts(facts));
        }
        let prism: Vec<u32> = composed_apps(&shell)
            .into_iter()
            .filter(|w| [5, 6, 7].contains(w))
            .collect();
        assert_eq!(prism, vec![5, 6, 7]);
        assert_eq!(shell.tabs.tab_of(7), 5);
    }

    /// An app's menu → Keep in Sidebar keeps the launcher's app, once;
    /// Remove from Sidebar lets it go; an app the launcher lacks is not
    /// kept. Settings' word replaces it; retracted, none is.
    #[test]
    fn an_apps_own_menu_keeps_it_in_the_sidebar_and_lets_it_go() {
        use sola_bus::topics::{KeptApps, MenuActionPayload, Topic};
        use sola_kit::menu::{ACTION_KEEP as KEEP, ACTION_UNKEEP as UNKEEP};
        let deliver = |shell: &mut Shell, t: Topic, sticky: bool| {
            let mut m = t.to_message();
            m.sticky = sticky;
            let _ = shell.handle_bus(&m);
        };
        let choose = |shell: &mut Shell, app_id: &str, action_id: &str| {
            let a = MenuActionPayload {
                app_id: app_id.into(),
                action_id: action_id.into(),
            };
            deliver(shell, Topic::MenuAction(a), false);
        };
        // The toast for an app the launcher lacks times itself out.
        let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        let _rt = rt.enter();
        let mut shell = test_shell(Vec::new(), None, &[]);
        choose(&mut shell, "sola-mail", KEEP);
        choose(&mut shell, "sola-terminal", KEEP);
        choose(&mut shell, "sola-mail", KEEP);
        assert_eq!(shell.kept.apps, ["sola-mail", "sola-terminal"]);
        assert!(shell.tabs.has_kept_row("sola-mail"), "no window: its row");
        choose(&mut shell, "sola-mail", UNKEEP);
        assert_eq!(shell.kept.apps, ["sola-terminal"]);
        assert!(!shell.tabs.has_kept_row("sola-mail"));
        choose(&mut shell, "not-an-app", KEEP);
        assert_eq!(shell.kept.apps, ["sola-terminal"]);
        assert_eq!(shell.menubar.toast.as_deref(), Some("not-an-app is not in the launcher"));
        let mine = KeptApps {
            apps: vec!["sola-browser".into()],
            sleep_button: true,
        };
        deliver(&mut shell, Topic::KeptApps(mine.clone()), true);
        assert_eq!(shell.kept, mine);
        assert!(shell.tabs.has_kept_row("sola-browser"));
        assert!(!shell.tabs.has_kept_row("sola-terminal"));
        deliver(&mut shell, Topic::KeptApps(mine), false);
        assert_eq!(shell.kept, KeptApps::default());
        assert!(!shell.tabs.has_kept_row("sola-browser"));
    }

    /// A sleep waits for the black: asked, it waits (sola-river answers
    /// `BlackedOut`); a `BlackedOut` nobody waits for does nothing. (The
    /// answer itself is not delivered here: it would ask the machine to
    /// sleep.)
    #[test]
    fn a_sleep_waits_for_the_screen_to_go_black() {
        use sola_bus::topics::Topic;
        let mut shell = test_shell(Vec::new(), None, &[]);
        let _ = shell.handle_bus(&Topic::BlackedOut.to_message());
        assert!(!shell.power_busy && !shell.sleep_waiting);
        let _ = shell.request_machine_power(crate::power::Kind::Sleep);
        assert!(shell.power_busy && shell.sleep_waiting);
        // Asked again while it waits: still waiting, nothing else.
        let _ = shell.request_machine_power(crate::power::Kind::Sleep);
        assert!(shell.sleep_waiting);
        let _ = shell.request_machine_power(crate::power::Kind::Reboot);
        assert!(shell.sleep_waiting, "a restart waits its turn");
    }

    /// Window → Pin to All Workspaces, and again. No app hears a pinned window
    /// is on a workspace, so a browser page keeps its profile and stays signed
    /// in; unpinned, it is on the one showing. The row's close stays, there
    /// being no other place to close it from now.
    #[test]
    fn the_menu_pins_the_focused_window_and_no_app_hears_of_a_workspace() {
        use sola_bus::topics::Topic;
        let mut shell = test_shell(Vec::new(), None, &[]);
        let mut m = Topic::Windows(vec![win(5, "sola-mail", "Mail")]).to_message();
        m.sticky = true;
        let _ = shell.handle_bus(&m);
        shell.focused_window_id = Some(5);
        shell.sync_workspaces();
        let main = shell.tabs.showing_id().to_string();
        assert_eq!(shell.workspace.told(5), Some(main.as_str()));
        shell.tabs.add_workspace("Two");
        let two = shell.tabs.showing_id().to_string();
        shell.tabs.show_workspace(0);
        assert!(!shell.effective_app_menu_pinned("sola-mail"));

        let _ = shell.handle_window_action(sola_kit::WindowAction::Pin);
        assert!(shell.tabs.is_pinned(5));
        assert_eq!(shell.workspace.told(5), None);
        assert!(shell.effective_app_menu_pinned("sola-mail"), "the item shows it");
        assert_eq!(shell.tabs.bar_on(1).len(), 1, "on the other workspace too");

        shell.tabs.show_workspace(1);
        let _ = shell.handle_window_action(sola_kit::WindowAction::Pin);
        assert!(!shell.tabs.is_pinned(5));
        assert_eq!(shell.workspace.told(5), Some(two.as_str()));
        assert_eq!(shell.tabs.bar_on(0).len(), 0, "gone from the other");
        assert!(!shell.effective_app_menu_pinned("sola-mail"));
    }

    /// A session asks for a session while you are on another workspace: its
    /// window lands beside the one that asked and leaves you where you are.
    /// Asked for in front, it takes you there.
    #[test]
    fn a_window_asking_for_fullscreen_as_it_maps_opens_in_cinema() {
        use sola_bus::topics::{FullscreenRequest, Topic, Zone};
        let mut shell = test_shell(Vec::new(), None, &[]);
        shell.windows_seen = true;
        let send = |shell: &mut Shell, t: Topic| {
            let mut m = t.to_message();
            m.sticky = true;
            let _ = shell.handle_bus(&m);
        };
        let fullscreen = |window_id, fullscreen| {
            Topic::FullscreenRequest(FullscreenRequest {
                window_id,
                fullscreen,
            })
        };
        let game = |id| Window {
            window_id: id,
            app_id: "steam_app_1".into(),
            title: "Game".into(),
            pid: None,
        };

        // The request comes first: River tells of the window afterwards.
        send(&mut shell, fullscreen(7, true));
        send(&mut shell, Topic::Windows(vec![game(7)]));
        assert_eq!(shell.tabs.zone_of(7), Some(Zone::Cinema));
        assert_eq!(shell.focused_window_id, Some(7));

        // Leaving fullscreen goes where it would have been placed.
        send(&mut shell, fullscreen(7, false));
        let placed = shell.tabs.zone_of(7);
        assert!(placed.is_some() && placed != Some(Zone::Cinema));

        // Asked and taken back before it mapped: placed as any window is.
        send(&mut shell, fullscreen(8, true));
        send(&mut shell, fullscreen(8, false));
        send(&mut shell, Topic::Windows(vec![game(7), game(8)]));
        assert_ne!(shell.tabs.zone_of(8), Some(Zone::Cinema));
    }

    /// A game in Cinema with a drop-down: its key is grabbed then; a press
    /// starts one, whose window maps over the game, out of the bar, with
    /// the keyboard; the key again sends it away and gives it back.
    #[test]
    fn a_drop_down_comes_down_over_a_game_in_cinema_and_goes_away() {
        use sola_bus::topics::{DropDown, FullscreenRequest, Topic};
        let mut shell = test_shell(Vec::new(), None, &[]);
        shell.windows_seen = true;
        let send = |shell: &mut Shell, t: Topic| {
            let mut m = t.to_message();
            m.sticky = true;
            let _ = shell.handle_bus(&m);
        };
        let window = |id, app_id: &str| Window {
            window_id: id,
            app_id: app_id.into(),
            title: "w".into(),
            pid: None,
        };
        let key = sola_core::KeyCode::J.meta();
        send(
            &mut shell,
            Topic::DropDown(DropDown {
                app_id: "steam_app_1".into(),
                command: "true".into(),
                height: 40,
                key,
            }),
        );
        send(&mut shell, Topic::Windows(vec![window(7, "steam_app_1")]));
        assert!(!shell.shell_key_chords().contains(&key), "not in Cinema yet");

        send(&mut shell, Topic::FullscreenRequest(FullscreenRequest { window_id: 7, fullscreen: true }));
        assert_eq!(shell.cinema_shown, Some(7));
        assert!(shell.shell_key_chords().contains(&key));

        assert!(shell.drop_down_chord(&key).is_some());
        let both = vec![window(7, "steam_app_1"), window(9, dropdown::APP_ID)];
        send(&mut shell, Topic::Windows(both));
        assert_eq!(shell.tabs.zone_of(9), None, "not in the bar");
        assert_eq!(composed_apps(&shell), vec![7, 9], "over the game");
        assert_eq!(shell.focused_window_id, Some(9));
        // Unset elsewhere: with an output, frames go to the bus.
        shell.zoning.output_size = Some((5120, 2160));
        let frame = shell.drop_down_frame().map(|f| (f.x, f.y, f.width, f.height));
        assert_eq!(frame, Some((0, 0, 5120, 864)));
        shell.zoning.output_size = None;

        assert!(shell.drop_down_chord(&key).is_some());
        assert_eq!(composed_apps(&shell), vec![7]);
        assert_eq!(shell.focused_window_id, Some(7));
        assert_eq!(shell.cinema_shown, Some(7), "the game stays in Cinema");
    }

    #[test]
    fn a_session_opens_on_the_workspace_of_the_session_that_started_it() {
        use sola_bus::topics::{Tab, TabOpener, Topic};
        const PROJECTS: &str = "sola-projects";
        let mut shell = test_shell(Vec::new(), None, &[]);
        shell.windows_seen = true;
        let send = |shell: &mut Shell, t: Topic| {
            let mut m = t.to_message();
            m.sticky = true;
            let _ = shell.handle_bus(&m);
        };
        let pid = std::process::id();
        let tab = |id: &str, seq, background| {
            Topic::Tab(Tab {
                key: format!("{PROJECTS}/{id}"),
                app_id: PROJECTS.into(),
                pid,
                seq,
                window_id: None,
                background,
                icon: None,
            })
        };
        let session = |wid: u32, title: &str| {
            let mut w = win(wid, PROJECTS, title);
            w.pid = Some(pid);
            w
        };
        let opened_by_a = |id: &str| {
            Topic::TabOpener(TabOpener {
                key: format!("{PROJECTS}/{id}"),
                opener: format!("{PROJECTS}/a"),
            })
        };
        let main = shell.tabs.showing();

        send(&mut shell, tab("a", 1, false));
        let mut windows = vec![session(5, "A | novus")];
        send(&mut shell, Topic::Windows(windows.clone()));
        assert_eq!(shell.tabs.desk_of(5), Some(main));

        let other = shell.tabs.add_workspace("Other");
        let mut mail = win(6, "sola-mail", "Mail");
        mail.pid = Some(pid);
        windows.push(mail);
        send(&mut shell, Topic::Windows(windows.clone()));
        assert_eq!(shell.tabs.desk_of(6), Some(other));
        assert_eq!(shell.focused_window_id, Some(6));

        send(&mut shell, opened_by_a("b"));
        send(&mut shell, tab("b", 2, true));
        windows.push(session(7, "B | novus"));
        send(&mut shell, Topic::Windows(windows.clone()));
        assert_eq!(shell.tabs.desk_of(7), Some(main));
        assert_eq!(shell.tabs.showing(), other);
        assert_eq!(shell.focused_window_id, Some(6));
        assert!(shell.tab_openers.is_empty());

        send(&mut shell, opened_by_a("c"));
        send(&mut shell, tab("c", 3, false));
        windows.push(session(8, "C | novus"));
        send(&mut shell, Topic::Windows(windows));
        assert_eq!(shell.tabs.desk_of(8), Some(main));
        assert_eq!(shell.tabs.showing(), main);
        assert_eq!(shell.focused_window_id, Some(8));
    }

    #[test]
    fn browser_window_opens_on_caller_workspace_or_explicit_workspace() {
        use sola_bus::topics::{Tab, TabOpener, Topic};
        const PROJECTS: &str = "sola-projects";
        const BROWSER: &str = "sola-browser";
        let mut shell = test_shell(Vec::new(), None, &[]);
        shell.windows_seen = true;
        let send = |shell: &mut Shell, t: Topic| {
            let mut m = t.to_message();
            m.sticky = true;
            let _ = shell.handle_bus(&m);
        };
        let pid = std::process::id();
        let tab = |app: &str, id: &str, seq, background| {
            Topic::Tab(Tab {
                key: format!("{app}/{id}"),
                app_id: app.into(),
                pid,
                seq,
                window_id: None,
                background,
                icon: None,
            })
        };
        let mkwin = |wid: u32, app: &str, title: &str| {
            let mut w = win(wid, app, title);
            w.pid = Some(pid);
            w
        };
        let main = shell.tabs.showing();
        let ws2 = shell.tabs.add_workspace("Work");
        let ws2_id = shell.tabs.workspaces()[ws2].id.clone();
        let ws3 = shell.tabs.add_workspace("Empty");
        let ws3_id = shell.tabs.workspaces()[ws3].id.clone();

        // Put a Projects session on ws2, then switch back to main.
        shell.tabs.show_workspace(ws2);
        send(&mut shell, tab(PROJECTS, "ws-agent", 1, false));
        let mut windows = vec![mkwin(10, PROJECTS, "Agent | novus")];
        send(&mut shell, Topic::Windows(windows.clone()));
        assert_eq!(shell.tabs.desk_of(10), Some(ws2));

        shell.tabs.show_workspace(main);
        let mut mail = mkwin(11, "sola-mail", "Mail");
        mail.pid = Some(pid);
        windows.push(mail);
        send(&mut shell, Topic::Windows(windows.clone()));
        assert_eq!(shell.tabs.showing(), main);
        assert_eq!(shell.focused_window_id, Some(11));

        // Agent on ws2 opens a browser window behind: lands on ws2 without leaving main.
        send(
            &mut shell,
            Topic::TabOpener(TabOpener {
                key: format!("{BROWSER}/p1"),
                opener: format!("{PROJECTS}/ws-agent"),
            }),
        );
        send(&mut shell, tab(BROWSER, "p1", 1, true));
        windows.push(mkwin(12, BROWSER, "Example"));
        send(&mut shell, Topic::Windows(windows.clone()));
        assert_eq!(shell.tabs.desk_of(12), Some(ws2));
        assert_eq!(shell.tabs.showing(), main);
        assert_eq!(shell.focused_window_id, Some(11));

        // Explicit empty workspace target (`workspace:<id>`): lands on ws3 behind.
        send(
            &mut shell,
            Topic::TabOpener(TabOpener {
                key: format!("{BROWSER}/p2"),
                opener: format!("workspace:{ws3_id}"),
            }),
        );
        send(&mut shell, tab(BROWSER, "p2", 2, true));
        windows.push(mkwin(13, BROWSER, "Docs"));
        send(&mut shell, Topic::Windows(windows));
        assert_eq!(shell.tabs.desk_of(13), Some(ws3));
        assert_eq!(shell.tabs.showing(), main);
        assert_eq!(shell.focused_window_id, Some(11));
        assert_eq!(shell.tabs.workspace_of(12), Some(ws2_id.as_str()));
        assert_eq!(shell.tabs.workspace_of(13), Some(ws3_id.as_str()));
    }

    fn test_shell(windows: Vec<Window>, focused: Option<&str>, mru: &[&str]) -> Shell {
        let mut window_id_by_key = HashMap::new();
        let mut mru_window_by_app = HashMap::new();
        for w in &windows {
            window_id_by_key.insert((w.app_id.clone(), w.title.clone()), w.window_id);
            if w.app_id != Shell::APP_ID {
                mru_window_by_app
                    .entry(w.app_id.clone())
                    .or_insert(w.window_id);
            }
        }
        let focused_window_id = focused.and_then(|app| {
            windows
                .iter()
                .find(|w| w.app_id == app)
                .map(|w| w.window_id)
        });
        let mut shell = Shell {
            theme: theme::default_theme(),
            style: theme::ShellStyle::default(),
            menubar_window_id: None,
            menu_window_id: None,
            launcher_window_id: None,
            selection_window_id: None,
            notify_window_id: None,
            shortcuts_window_id: None,
            tabbar_window_id: None,
            tabs: Stacks::new(),
            pairing: crate::pairing::Pairing::default(),
            tab_activity: HashMap::new(),
            tab_icons: HashMap::new(),
            tab_openers: HashMap::new(),
            window_tabs: HashMap::new(),
            window_facts: HashMap::new(),
            replayed: true,
            held_windows: None,
            agents: Default::default(),
            adapt: Default::default(),
            pictures: Default::default(),
            desk_out: false,
            lock_idle: false,
            sleep_idle: false,
            power_busy: false,
            sleep_waiting: false,
            idle_done: false,
            kept: Default::default(),
            tabbar: crate::tabbar::TabBarState::default(),
            places: crate::place::PlaceState::default(),
            workspace: workspaces::WorkspaceState::default(),
            files: None,
            last_tab_layout: None,
            pending_parents: HashMap::new(),
            pending_fullscreen: HashSet::new(),
            windows_seen: false,
            focused_app_id: focused.map(str::to_string),
            focused_window_id,
            pointer_window_id: focused_window_id,
            chord_pointer: None,
            pending_focus_generation: 0,
            mru_apps: mru.iter().map(|s| s.to_string()).collect(),
            mru_window_by_app,
            known_windows: windows,
            window_id_by_key,
            last_composition: Vec::new(),
            last_registered_chords: Vec::new(),
            keys: crate::bindings::Bindings::default(),
            key_capture_gen: 0,
            cinema_shown: None,
            drop_down: Default::default(),
            applications: ApplicationsConfig {
                apps: crate::builtins::builtin_apps(),
            },
            menus: MenuCache::new(),
            output_size: None,
            menu_open: false,
            menu_anchor_x: 0.0,
            current_open_index: None,
            current_open_is_system: false,
            open_panel: None,
            calendar_month: crate::calendar::first_of_month(chrono::Local::now().date_naive()),
            launcher: LauncherState::default(),
            shortcuts: ShortcutsState::default(),
            selection: SelectionState::default(),
            notify: crate::notify::NotifyState::default(),
            bluetooth: crate::bluetooth::Ui::default(),
            audio: crate::audio::Ui::default(),
            mouse: crate::mouse::Ui::default(),
            screenshot_return_focus: None,
            suppress_map_focus_for: None,
            zoning: ZoningState::new(),
            menubar: MenubarState::new(),
            pending_launch: None,
            stats: std::sync::Arc::new(crate::stats::Snapshot::default()),
            cpu_hist: crate::stats::History::new(60),
            mem_hist: crate::stats::History::new(60),
            net_down_hist: crate::stats::History::new(60),
            net_up_hist: crate::stats::History::new(60),
            gpu_hist: crate::stats::History::new(60),
            vram_hist: crate::stats::History::new(60),
            app_unread: BTreeMap::new(),
            vault_unlocked: false,
            calendar_agenda: None,
            calendar_event_pending: None,
            overlay_iced_live: [false; OVERLAY_LIVE_SLOTS],
            desk: None,
            desk_generation: 0,
            desk_frame_sent: None,
            last_clicked_window: None,
        };
        // Tabs: the first app on the Left, the second on the Right, the
        // rest Left; the focused window shows.
        let now = std::time::Instant::now();
        let apps: Vec<&Window> = shell
            .known_windows
            .iter()
            .filter(|w| w.app_id != Shell::APP_ID)
            .collect();
        let placed: Vec<(u32, String)> = apps
            .iter()
            .map(|w| (w.window_id, w.app_id.clone()))
            .collect();
        for (i, (wid, app)) in placed.iter().enumerate() {
            shell.tabs.place(*wid, app, app, false, false, now);
            let zone = if i == 1 { Zone::Grid(2) } else { Zone::Grid(1) };
            shell.tabs.move_to(*wid, zone);
        }
        if let Some(wid) = shell.focused_window_id {
            shell.tabs.show(wid);
        }
        shell
    }
    fn desktop() -> Shell {
        test_shell(
            vec![
                win(1, Shell::APP_ID, "menubar"),
                win(2, "sola-terminal", "Terminal"),
                win(3, "sola-browser", "Browser"),
            ],
            Some("sola-terminal"),
            &["sola-terminal", "sola-browser"],
        )
    }

    fn composed_apps(shell: &Shell) -> Vec<u32> {
        shell
            .build_composition_entries()
            .into_iter()
            .map(|e| e.window_id)
            .collect()
    }

    #[test]
    fn shell_key_chords_include_super_h() {
        let shell = desktop();
        assert!(
            shell
                .shell_key_chords()
                .iter()
                .any(|c| c.keycode == KeyCode::H && c.meta && !c.shift && !c.ctrl && !c.alt),
            "Super+H must be a registered shell chord"
        );
    }

    #[test]
    fn shell_key_chords_include_super_l_to_lock() {
        let mut shell = desktop();
        // The shell's own menu comes back to it over the bus at start.
        shell.menus.set_menu(sola_bus::topics::AppMenuPayload {
            app_id: Shell::APP_ID.into(),
            menus: vec![crate::menu::state::system_menu()],
        });
        assert!(
            shell
                .shell_key_chords()
                .iter()
                .any(|c| c.keycode == KeyCode::L && c.meta && !c.shift && !c.ctrl && !c.alt),
            "Super+L (the flower menu's Lock Screen) must be a registered shell chord"
        );
        assert_eq!(
            shell.keys.act_for(&KeyCode::L.meta()),
            Some(crate::bindings::Act::Lock)
        );
    }

    #[test]
    fn shell_key_chords_include_super_k() {
        let shell = desktop();
        assert!(
            shell
                .shell_key_chords()
                .iter()
                .any(|c| c.keycode == KeyCode::K && c.meta && !c.shift && !c.ctrl && !c.alt),
            "Super+K must be a registered shell chord (Omarchy cheatsheet)"
        );
    }

    #[test]
    fn super_w_closes_an_app_without_a_menu_of_its_own() {
        let mut shell = test_shell(
            vec![win(1, "sola-terminal", "Terminal"), win(2, "steam", "Steam")],
            Some("steam"),
            &["steam"],
        );
        shell.menus.set_menu(sola_bus::topics::AppMenuPayload {
            app_id: "sola-terminal".into(),
            menus: vec![],
        });
        let close = |s: &Shell| s.shell_key_chords().contains(&KeyCode::W.meta());
        assert!(close(&shell), "Steam's Super+W is the shell's Close Window");
        shell.focused_app_id = Some("sola-terminal".into());
        assert!(!close(&shell), "an app with a menu declares its own Super+W");
    }

    /// Super is Meta in the editor, and only there (`sola-editor`'s `keymap`):
    /// Super+W copies there and Super+F moves a word, so while it has focus the
    /// system must grab none of them.
    #[test]
    fn the_system_grabs_none_of_the_editors_meta_keys() {
        let mut shell = desktop();
        shell.menus.set_menu(sola_bus::topics::AppMenuPayload {
            app_id: "sola-editor".into(),
            menus: vec![],
        });
        shell.focused_app_id = Some("sola-editor".into());
        let grabbed = shell.shell_key_chords();
        for key in [
            KeyCode::W,
            KeyCode::V,
            KeyCode::F,
            KeyCode::B,
            KeyCode::D,
            KeyCode::M,
            KeyCode::G,
            KeyCode::X,
            KeyCode::A,
            KeyCode::SEMICOLON,
            KeyCode::SLASH,
            KeyCode::BACKSPACE,
            KeyCode::DELETE,
            KeyCode::LEFT,
            KeyCode::RIGHT,
        ] {
            assert!(!grabbed.contains(&key.meta()), "Super+{key:?}");
        }
        for key in [
            KeyCode::COMMA,
            KeyCode::PERIOD,
            KeyCode::BRACKET_LEFT,
            KeyCode::BRACKET_RIGHT,
            KeyCode::P,
        ] {
            assert!(!grabbed.contains(&key.meta_shift()), "Super+Shift+{key:?}");
        }
    }

    #[test]
    fn the_launcher_leaves_the_focused_apps_paste_to_its_field() {
        let mut shell = desktop();
        shell.menus.set_menu(sola_bus::topics::AppMenuPayload {
            app_id: "sola-terminal".into(),
            menus: vec![sola_bus::topics::MenuDefinition {
                label: "Edit".into(),
                items: vec![MenuItem::Action {
                    id: "edit-paste".into(),
                    label: "Paste".into(),
                    shortcut: Some(KeyCode::V.meta()),
                    disabled: false,
                    checked: false,
                }],
            }],
        });
        let paste = |s: &Shell| s.shell_key_chords().contains(&KeyCode::V.meta());
        assert!(paste(&shell), "the focused app's Super+V is grabbed");
        shell.launcher.active = true;
        assert!(!paste(&shell), "the launcher's field takes Super+V");
        shell.launcher.active = false;
        shell.shortcuts.active = true;
        assert!(!paste(&shell), "the shortcuts filter takes Super+V");
    }

    #[test]
    fn effective_app_menu_injects_window_when_missing() {
        let shell = desktop();
        let payload = shell.effective_app_menu("sola-terminal");
        assert!(
            payload
                .menus
                .iter()
                .any(|m| m.label == sola_kit::WINDOW_MENU_LABEL),
            "Window menu is injected for apps that did not publish one"
        );
        assert!(payload.menus.iter().any(|m| m.items.iter().any(|item| {
            matches!(item, MenuItem::Action { id, .. } if id == sola_kit::menu::ACTION_FLOAT)
        })));
    }

    #[test]
    fn effective_app_menu_keeps_published_window_menu() {
        let mut shell = desktop();
        shell.menus.set_menu(sola_bus::topics::AppMenuPayload {
            app_id: "sola-terminal".into(),
            menus: vec![
                sola_bus::topics::MenuDefinition {
                    label: "Terminal".into(),
                    items: vec![],
                },
                sola_bus::topics::MenuDefinition {
                    label: sola_kit::WINDOW_MENU_LABEL.into(),
                    items: vec![MenuItem::Action {
                        id: "window.new".into(),
                        label: "New Window".into(),
                        shortcut: None,
                        disabled: false,
                        checked: false,
                    }],
                },
            ],
        });
        let payload = shell.effective_app_menu("sola-terminal");
        let window = payload
            .menus
            .iter()
            .find(|m| m.label == sola_kit::WINDOW_MENU_LABEL)
            .expect("Window menu");
        match &window.items[0] {
            MenuItem::Action { id, .. } => assert_eq!(id, "window.new"),
            other => panic!("expected Action, got {other:?}"),
        }
    }

    #[test]
    fn hide_takes_the_focused_window_alone() {
        let mut shell = test_shell(
            vec![
                win(1, Shell::APP_ID, "menubar"),
                win(2, "sola-terminal", "Terminal"),
                win(3, "sola-browser", "Browser"),
                win(4, "sola-terminal", "Terminal 2"),
            ],
            Some("sola-terminal"),
            &["sola-terminal", "sola-browser"],
        );
        assert_eq!(composed_apps(&shell), vec![1, 2, 3]);

        shell.hide_focused_window();

        assert!(shell.tabs.is_hidden(2));
        assert!(!shell.tabs.is_hidden(4), "its app's other window stays");
        assert_eq!(shell.focused_window_id, Some(4), "its zone's other tab");
        assert_eq!(composed_apps(&shell), vec![1, 4, 3]);

        // The press that hid it, come in after, leaves it hidden.
        shell.on_mouse_clicked(sola_bus::topics::MouseClickedPayload { window_id: 2 });
        assert!(shell.tabs.is_hidden(2));

        // Its row brings it back.
        shell.raise_window_from_click(2);
        assert!(!shell.tabs.is_hidden(2));
        assert_eq!(shell.focused_window_id, Some(2));
        assert_eq!(composed_apps(&shell), vec![1, 2, 3]);
    }

    #[test]
    fn hide_a_zones_last_window_focuses_what_shows() {
        let mut shell = desktop();
        shell.hide_focused_window();
        assert!(shell.tabs.is_hidden(2));
        assert_eq!(shell.focused_window_id, Some(3));
        assert_eq!(composed_apps(&shell), vec![1, 3]);
    }

    #[test]
    fn hide_does_not_hide_shell() {
        let mut shell = test_shell(
            vec![win(1, Shell::APP_ID, "menubar")],
            Some(Shell::APP_ID),
            &[],
        );
        shell.hide_focused_window();
        assert_eq!(shell.focused_app_id.as_deref(), Some(Shell::APP_ID));
        assert_eq!(composed_apps(&shell), vec![1]);
    }

    #[test]
    fn hide_the_last_window_clears_focus() {
        let mut shell = test_shell(
            vec![
                win(1, Shell::APP_ID, "menubar"),
                win(2, "sola-terminal", "Terminal"),
            ],
            Some("sola-terminal"),
            &["sola-terminal"],
        );
        shell.hide_focused_window();
        assert!(shell.tabs.is_hidden(2));
        assert!(shell.focused_app_id.is_none());
        assert!(shell.focused_window_id.is_none());
        assert_eq!(composed_apps(&shell), vec![1]);
    }

    #[test]
    fn raise_app_shows_its_hidden_window() {
        let mut shell = desktop();
        shell.hide_focused_window();
        assert!(shell.tabs.is_hidden(2));

        shell.raise_app("sola-terminal");

        assert!(!shell.tabs.is_hidden(2));
        assert_eq!(shell.focused_app_id.as_deref(), Some("sola-terminal"));
        assert_eq!(composed_apps(&shell), vec![1, 2, 3], "terminal is back in its zone");
    }

    #[test]
    fn a_running_app_is_brought_forward_not_started_again() {
        let mut shell = test_shell(
            vec![
                win(1, Shell::APP_ID, "menubar"),
                win(2, "sola-calendar", "Calendar"),
                win(3, "sola-paint", "a.png"),
                win(4, "sola-paint", "b.png"),
                win(5, "sola-editor", "notes.md"),
            ],
            Some("sola-calendar"),
            &["sola-calendar", "sola-paint", "sola-editor"],
        );
        assert_eq!(shell.running_window_of("sola-calendar"), Some(2));
        assert_eq!(shell.window_to_raise("sola-calendar"), Some(2));
        // The last used of several.
        shell.mru_window_by_app.insert("sola-paint".into(), 4);
        assert_eq!(shell.running_window_of("sola-paint"), Some(4));
        assert_eq!(shell.running_window_of("sola-mail"), None);
        assert!(Shell::NEW_WINDOW_APPS.contains(&"sola-browser"));
        // Editor's launch is New File, as Terminal's is a tab.
        assert_eq!(shell.running_window_of("sola-editor"), Some(5));
        assert_eq!(shell.window_to_raise("sola-editor"), None);
    }

    #[test]
    fn dismiss_open_menu_clears_audio_panel() {
        let mut shell = desktop();
        shell.menu_open = true;
        shell.open_panel = Some(Panel::Audio);
        assert!(shell.dismiss_open_menu());
        assert!(!shell.menu_open);
        assert_eq!(shell.open_panel, None);
    }

    fn deliver(shell: &mut Shell, t: sola_bus::topics::Topic, sticky: bool) {
        let mut m = t.to_message();
        m.sticky = sticky;
        let _ = shell.handle_bus(&m);
    }

    fn note(id: &str, app_id: &str) -> sola_bus::topics::AppNotification {
        sola_bus::topics::AppNotification {
            id: id.into(),
            app_id: app_id.into(),
            source: app_id.into(),
            title: "news".into(),
            body: String::new(),
            tag: None,
            tab_id: None,
            url: None,
        }
    }

    fn lit(shell: &Shell) -> Vec<&str> {
        shell.lit_apps().map(|l| l.app_id.as_str()).collect()
    }

    /// The bell's replacement: an app that notifies while you are
    /// elsewhere is lit in the top row until you are in it.
    #[test]
    fn an_app_that_notifies_while_you_are_elsewhere_is_lit_until_you_are_in_it() {
        use sola_bus::topics::Topic;
        let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        let _rt = rt.enter();
        let mut shell = desktop();
        deliver(&mut shell, Topic::AppNotification(note("a", "sola-browser")), false);
        // The app you are in, and Projects (its sessions have islands).
        deliver(&mut shell, Topic::AppNotification(note("b", "sola-terminal")), false);
        deliver(&mut shell, Topic::AppNotification(note("c", "sola-projects")), false);
        assert_eq!(lit(&shell), ["sola-browser"]);
        // Its card clicked: the app comes up and the light goes.
        let _ = shell.update(Msg::NotifyActivate("a".into()));
        assert_eq!(shell.focused_app_id.as_deref(), Some("sola-browser"));
        assert!(lit(&shell).is_empty());
        // Lit again while elsewhere, then in it by the pointer alone.
        shell.bus_set_focus("sola-terminal");
        deliver(&mut shell, Topic::AppNotification(note("d", "sola-browser")), false);
        assert_eq!(lit(&shell), ["sola-browser"]);
        shell.set_pointer_focus("sola-browser");
        assert!(lit(&shell).is_empty());
    }

    #[test]
    fn mail_is_lit_when_its_count_goes_up_not_when_first_heard() {
        use sola_bus::topics::{MailStatus, Topic};
        let mut shell = test_shell(
            vec![win(2, "sola-terminal", "Terminal"), win(6, "sola-mail", "Mail")],
            Some("sola-terminal"),
            &["sola-terminal", "sola-mail"],
        );
        let status = |n| Topic::MailStatus(MailStatus { inbox_unread: n });
        deliver(&mut shell, status(3), true);
        assert_eq!(shell.mail_unread_badge(), Some(3));
        assert!(shell.notify.lit(MAIL_APP).is_none());
        deliver(&mut shell, status(2), true);
        assert!(shell.notify.lit(MAIL_APP).is_none());
        deliver(&mut shell, status(4), true);
        assert!(shell.notify.lit(MAIL_APP).is_some());
        // Mail is drawn with its count, not among the other lit apps.
        assert!(lit(&shell).is_empty());
        shell.bus_set_focus("sola-mail");
        assert!(shell.notify.lit(MAIL_APP).is_none());
        assert_eq!(shell.mail_unread_badge(), Some(4));
        // Reading all mail elsewhere clears the badge and any light.
        shell.bus_set_focus("sola-terminal");
        deliver(&mut shell, status(5), true);
        assert!(shell.notify.lit(MAIL_APP).is_some());
        deliver(&mut shell, status(0), true);
        assert!(shell.notify.lit(MAIL_APP).is_none());
        assert_eq!(shell.mail_unread_badge(), None);
    }

    #[test]
    fn signal_unread_badge_shows_count_and_clears_on_remote_read() {
        use sola_bus::topics::{AppNotification, AppUnread, NotificationDismiss, Topic};
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let _rt = rt.enter();
        let mut shell = test_shell(
            vec![
                win(2, "sola-terminal", "Terminal"),
                win(6, "sola-signal", "Signal"),
            ],
            Some("sola-terminal"),
            &["sola-terminal", "sola-signal"],
        );
        let unread = |n| {
            Topic::AppUnread(AppUnread {
                app_id: "sola-signal".into(),
                unread: n,
            })
        };
        // First heard with 2 unread: badge shows count, not lit in accent.
        deliver(&mut shell, unread(2), true);
        assert_eq!(shell.app_unread_badge("sola-signal"), Some(2));
        assert!(shell.notify.lit("sola-signal").is_none());

        // New message arrives: count goes up, notification card pops, icon is lit
        // with its count (not duplicated as a bare icon).
        deliver(&mut shell, unread(3), true);
        deliver(
            &mut shell,
            Topic::AppNotification(AppNotification {
                tag: Some("conversation:5".into()),
                ..note("m1", "sola-signal")
            }),
            false,
        );
        assert_eq!(shell.app_unread_badge("sola-signal"), Some(3));
        assert!(shell.notify.lit("sola-signal").is_some());
        assert!(lit(&shell).is_empty());
        assert_eq!(shell.notify.live.len(), 1);

        // Read conversation 5 on another device: its card and accent light clear,
        // remaining 2 unread messages stay in the count badge.
        deliver(
            &mut shell,
            Topic::NotificationDismiss(NotificationDismiss {
                app_id: "sola-signal".into(),
                tag: Some("conversation:5".into()),
            }),
            false,
        );
        deliver(&mut shell, unread(2), true);
        assert!(shell.notify.live.is_empty());
        assert!(shell.notify.lit("sola-signal").is_none());
        assert_eq!(shell.app_unread_badge("sola-signal"), Some(2));

        // Read everything else on another device: count drops to 0 and badge hides.
        deliver(&mut shell, unread(0), true);
        assert_eq!(shell.app_unread_badge("sola-signal"), None);
        assert!(shell.notify.lit("sola-signal").is_none());
    }

    #[test]
    fn arm_screenshot_keeps_an_open_panel() {
        let mut shell = desktop();
        shell.menu_open = true;
        shell.open_panel = Some(Panel::Bluetooth);
        shell.focused_window_id = Some(2);
        shell.arm_screenshot_handoff();
        assert!(shell.menu_open);
        assert_eq!(shell.open_panel, Some(Panel::Bluetooth));
        assert_eq!(shell.screenshot_return_focus, Some(2));
    }

    #[test]
    fn dismiss_chrome_leaves_selection_armed() {
        let mut shell = desktop();
        shell.menu_open = true;
        shell.open_panel = Some(Panel::Bluetooth);
        let _ = shell.selection.start_freeze(Some(2));
        assert!(shell.selection.pending);
        assert!(shell.dismiss_chrome_overlays());
        assert!(!shell.menu_open);
        assert_eq!(shell.open_panel, None);
        assert!(shell.selection.pending);
        assert_eq!(shell.selection.prior_focus, Some(2));
    }

    fn desk_open(pid: u32, editable: bool) -> sola_bus::topics::DeskMenuOpen {
        sola_bus::topics::DeskMenuOpen {
            app_id: "sola-terminal".into(),
            pid,
            token: 9,
            x: 100,
            y: 50,
            context: sola_bus::topics::DeskMenuContext {
                editable,
                ..Default::default()
            },
            items: vec![sola_bus::topics::DeskMenuItem::Action {
                id: "copy".into(),
                label: "Copy".into(),
                shortcut: None,
                enabled: true,
            }],
            edit: Vec::new(),
        }
    }

    /// The terminal (window 2, pid 42) placed at (260, 48) on a 1080p output.
    fn desk_desktop() -> Shell {
        let mut shell = desktop();
        shell.zoning.output_size = Some((1920, 1080));
        shell.known_windows[1].pid = Some(42);
        shell.zoning.live_geometry.insert(
            2,
            sola_bus::topics::WindowRect {
                x: 260,
                y: 48,
                width: 800,
                height: 600,
            },
        );
        shell
    }

    #[test]
    fn a_desk_menu_hangs_at_the_click_in_its_apps_window() {
        let mut shell = desk_desktop();
        // The browser was clicked last; the menu is the terminal's.
        shell.last_clicked_window = Some(3);
        let _ = shell.on_desk_menu_open(desk_open(42, false));
        assert!(shell.menu_open);
        assert_eq!(shell.open_panel, Some(Panel::DeskMenu));
        let desk = shell.desk.as_ref().expect("open");
        assert_eq!(desk.window, Some(2));
        assert_eq!(desk.anchor, (360.0, 98.0));
        let placed = shell.desk_placed().expect("placed");
        let spec = shell.menu_overlay_spec();
        assert_eq!((spec.x, spec.y), (placed.window.x as i32, placed.window.y as i32));
        let sheet = placed.sheets[0];
        assert_eq!((placed.window.x + sheet.x, placed.window.y + sheet.y), (360.0, 98.0));
    }

    #[test]
    fn the_opening_click_keeps_the_menu_and_another_click_ends_it() {
        let mut shell = desk_desktop();
        let _ = shell.on_desk_menu_open(desk_open(42, false));
        let click = |wid| {
            Topic::MouseClicked(sola_bus::topics::MouseClickedPayload { window_id: wid })
                .to_message()
        };
        let _ = shell.handle_bus(&click(2));
        assert!(shell.desk.is_some(), "the right press that opened it");
        let _ = shell.handle_bus(&click(3));
        assert!(shell.desk.is_none());
        assert!(!shell.menu_open);
        assert_eq!(shell.open_panel, None);
    }

    #[test]
    fn another_panel_ends_the_desk_menu() {
        let mut shell = desk_desktop();
        let _ = shell.on_desk_menu_open(desk_open(42, false));
        let _ = shell.update(Msg::ToggleCalendar);
        assert!(shell.desk.is_none());
        assert_eq!(shell.open_panel, Some(Panel::Calendar));
    }

    #[test]
    fn a_pick_closes_the_desk_menu() {
        let mut shell = desk_desktop();
        let _ = shell.on_desk_menu_open(desk_open(42, false));
        let _ = shell.update(Msg::Desk(crate::desk_menu::DeskMsg::Hover { level: 0, row: 0 }));
        let _ = shell.update(Msg::OverlayKey(crate::desk_menu::Key::Enter));
        assert!(shell.desk.is_none());
        assert!(!shell.menu_open);
    }

    #[test]
    fn the_desk_menu_holds_off_focus_follows_mouse() {
        let mut shell = desk_desktop();
        let _ = shell.on_desk_menu_open(desk_open(42, false));
        shell.pointer_window_id = Some(3);
        let generation = shell.pending_focus_generation;
        let _ = shell.update(Msg::FocusHoverFire {
            window_id: 3,
            generation,
        });
        assert_eq!(shell.focused_window_id, Some(2));
        assert!(shell.desk.is_some());
    }

    #[test]
    fn edit_rows_show_the_shared_keys() {
        let shell = desktop();
        assert_eq!(shell.keys.common_key("paste"), Some(KeyCode::V.meta()));
        assert_eq!(shell.keys.common_key("nope"), None);
    }
}
