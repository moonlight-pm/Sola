//! CEF engine — implements `crate::engine::Engine` for the CEF backend.

#![allow(non_upper_case_globals, non_camel_case_types, non_snake_case)]
#![allow(unsafe_op_in_unsafe_fn)]

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::process::ExitCode;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::thread::JoinHandle;

use crate::cef::paint::{self, DirtyRect, PixelRing};

use crate::cef::board::BoardView;
use crate::engine::{
    AbsorbDamage, ActiveHandle, ClipboardHandle, Cmd, CursorHandle, DownloadsHandle, Engine,
    FrameReceiver, FrameSlot, HistoryEntry, NavCmd, NotificationsHandle, PageContext,
    PageMenusHandle, PasskeysHandle, TabId, TabInfo, TabsHandle, TaggedFrame,
};

// `wrap_app!`, `wrap_render_handler!`, `wrap_client!`, `wrap_task!`
// expand to code referencing bare names from `cef::*` (App, Client,
// RenderHandler, Task, ImplApp, RcImpl, …). Wildcard import as the
// macro docs recommend.
#[allow(unused_imports)]
use cef::{rc::*, *};

/// One frame as it crosses thread boundaries. CPU OSR path: we
/// own a copy of CEF's pixel buffer, life-cycle independent of
/// CEF's frame recycle. BGRA bytes, sRGB-encoded, `width * height * 4`
/// long. `Arc` so the shader Pipeline can hold a reference across
/// the queue.write_texture and the WGPU command submission without
/// extra copies. Cheap to clone (shared pixels) for tab-switch park.
#[derive(Clone)]
pub struct CefFrame {
    pub pixels: Arc<Vec<u8>>,
    pub width: u32,
    pub height: u32,
    /// Empty = full buffer is new. Otherwise chrome may upload only these.
    pub dirty: Vec<crate::cef::paint::DirtyRect>,
    /// Host-composited HTML5 drag overlay. Shader pumps while this is set;
    /// chrome must not park it as the tab's last clean frame.
    pub drag: bool,
    /// sola-design board view `seq` this frame shows (`Cmd::BoardDetail`);
    /// 0 for every other tab and before a board's first request.
    pub view: u32,
    /// A sola-design board's frame: the helper may send only its damage
    /// across the frame socket (see [`CefFrame::patch`]).
    pub board: bool,
    /// `pixels` holds only the `dirty` rects, in order, each packed row by
    /// row (`w × 4` bytes a row) — a patch over the board's previous frame.
    /// Only board frames are sent this way, and only after a whole frame of
    /// the same size and view.
    pub patch: bool,
}

impl AbsorbDamage for CefFrame {
    fn absorb_damage(&mut self, dropped: Self) {
        let same = self.width == dropped.width && self.height == dropped.height && self.view == dropped.view;
        if self.patch {
            if !same {
                // The writer sends a whole frame first after a size or view
                // change, so this cannot follow; keep the newer picture.
                tracing::warn!(w = self.width, h = self.height, view = self.view, "board patch after another picture");
                return;
            }
            let w = self.width;
            if dropped.patch {
                // Both are patches: apply the older first.
                let mut pixels = Arc::try_unwrap(dropped.pixels).unwrap_or_else(|a| a.to_vec());
                pixels.extend_from_slice(&self.pixels);
                let mut dirty = dropped.dirty;
                dirty.extend_from_slice(&self.dirty);
                self.pixels = Arc::new(pixels);
                self.dirty = dirty;
            } else {
                // A whole frame under a patch: the patch is written into
                // it (in place — the mailbox owns it alone).
                let mut base = dropped.pixels;
                let buf: &mut Vec<u8> = Arc::make_mut(&mut base);
                paint::apply_patch(buf, w, &self.dirty, &self.pixels);
                let mut dirty = dropped.dirty;
                paint::merge_wire_damage(&mut dirty, &self.dirty, w, self.height);
                self.pixels = base;
                self.dirty = dirty;
                self.patch = false;
            }
            return;
        }
        // Another view's frame is a different picture: all of this one is new.
        if !same {
            self.dirty.clear();
            return;
        }
        paint::merge_wire_damage(&mut self.dirty, &dropped.dirty, self.width, self.height);
    }
}

/// CEF-specific input event. Uses CEF's integer-pixel coordinates and
/// Windows virtual-key codes — distinct from core's WPE-shaped `InputEvent`.
/// Lives here (engine-specific) rather than in core.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub enum InputEvent {
    PointerMove {
        x: i32,
        y: i32,
        modifiers: u32,
    },
    PointerButton {
        down: bool,
        x: i32,
        y: i32,
        button: u32, /* 1=L, 2=M, 3=R — see input::button_to_modifier */
        modifiers: u32,
        /// 1 = single, 2 = double, 3 = triple. OSR does not infer this.
        #[serde(default = "default_click_count")]
        click_count: u32,
    },
    Scroll {
        x: i32,
        y: i32,
        delta_x: i32,
        delta_y: i32,
        precise: bool,
        modifiers: u32,
    },
    /// Keyboard event. `vk` is the Windows-style virtual-key code
    /// (per Chromium `keyboard_codes.h`), `character` is the
    /// post-shift Unicode codepoint to send as a CHAR event for
    /// printable input (None for non-printable keys like arrows
    /// or function keys).
    Key {
        down: bool,
        vk: u32,
        character: Option<u16>,
        modifiers: u32,
    },
    /// Begin or update an IME composition (OSR `ImeSetComposition`).
    ImeSetComposition {
        text: String,
        /// UTF-16 selection start inside `text`.
        selection_from: u32,
        /// UTF-16 selection end inside `text`.
        selection_to: u32,
    },
    /// Commit composed text (OSR `ImeCommitText`).
    ImeCommit {
        text: String,
    },
    /// Cancel the current composition (`ImeCancelComposition`).
    ImeCancel,
    /// Pointer left the OSR view (`send_mouse_move_event` with mouse_leave).
    PointerLeave {
        x: i32,
        y: i32,
        modifiers: u32,
    },
    /// Cancel an in-page HTML5 drag (Escape, pointer-up outside the page,
    /// or the window lost the pointer).
    DragCancel {
        x: i32,
        y: i32,
    },
}

fn default_click_count() -> u32 {
    1
}

/// Engine handle held by the main thread. Owns the worker thread
/// that runs CEF's message loop, the command channel into that
/// thread, and the receive end of the frame channel.
pub struct CefEngine {
    worker: Option<JoinHandle<()>>,
    cmd_tx: Sender<Cmd<CefEngine>>,
    /// Latest-wins frame mailbox. iced filters by paint tab before importing.
    frames: FrameReceiver<CefFrame>,
    /// Latest CSS cursor pushed by CEF's `OnCursorChange`. Encoded
    /// as a `CursorKind` discriminant; shader's `mouse_interaction`
    /// reads this every render.
    cursor: Arc<std::sync::atomic::AtomicU32>,
    /// Snapshot of all open tabs (id/url/title). Worker rebuilds
    /// this whenever tabs are opened/closed or URL/title changes.
    tabs: Arc<Mutex<Vec<TabInfo>>>,
    /// Currently active tab id. Atomic so the iced subscription
    /// can filter frames without acquiring a mutex per frame.
    active_tab: Arc<std::sync::atomic::AtomicU64>,
    /// Monotonic counter for assigning tab ids — chrome-side, so
    /// it can mint ids before sending `Cmd::OpenTab`.
    next_id: Arc<std::sync::atomic::AtomicU64>,
    /// Page-copy handoff (see [`ClipboardHandle`]). Unused for now — CEF
    /// page copy still goes through Chromium's own clipboard via
    /// `frame.copy()`; kept so the chrome's drain-on-Tick is engine-agnostic
    /// and a future selection bridge can fill it.
    clipboard_out: ClipboardHandle,
    ime: crate::engine::ImeHandle,
    downloads: DownloadsHandle,
    passkeys: PasskeysHandle,
    page_menus: PageMenusHandle,
    background_tabs: crate::engine::BackgroundTabsHandle,
    notifications: NotificationsHandle,
    js_dialogs: crate::engine::JsDialogsHandle,
    file_dialogs: crate::engine::FileDialogsHandle,
    http_auth: crate::engine::HttpAuthHandle,
    favicons: crate::engine::FaviconsHandle,
    find_results: crate::engine::FindResultsHandle,
    devtools: crate::engine::DevToolsHandle,
    videos: crate::engine::VideosHandle,
    agent: crate::agent::AgentHandle,
    front_profile: crate::engine::FrontProfileHandle,
}

impl Engine for CefEngine {
    type Frame = CefFrame;
    type Token = ();
    type Input = InputEvent;
    type Program = crate::cef::frame::CefProgram;

    fn frame_size(frame: &Self::Frame) -> (u32, u32) {
        (frame.width, frame.height)
    }

    fn frame_is_page_drag(frame: &Self::Frame) -> bool {
        frame.drag
    }

    /// CEF subprocess gate. Must run first in `main`, before logging
    /// or Wayland init. If re-exec'd by CEF as a renderer / GPU /
    /// utility / zygote worker, `cef::execute_process` handles the
    /// worker loop and returns its exit code; we propagate it. The
    /// browser process gets `None` and continues normally.
    ///
    /// The API version is the bindings' newest versioned one, as
    /// cef-rs's own init asks for, not `CEF_API_VERSION` (999999, the
    /// experimental API, which CEF's headers call "not back/forward
    /// compatible with different CEF versions").
    fn dispatch_subprocess(app_id: &'static str) -> Option<ExitCode> {
        unsafe {
            cef::sys::cef_api_hash(cef::sys::CEF_API_VERSION_LAST, 0);
        }
        let args = cef::args::Args::new();
        let main_args = args.as_main_args();
        let mut app = BrowserCefApp::new(app_id, BrowserRenderProcessHandler::new(), 0);
        let result = cef::execute_process(Some(main_args), Some(&mut app), std::ptr::null_mut());
        if result >= 0 {
            Some(ExitCode::from(result.clamp(0, 255) as u8))
        } else {
            None
        }
    }

    /// Spawn the chrome-side router. CEF itself runs in per-profile
    /// helper processes (`--engine`) so this iced process maps one window.
    fn spawn(app_id: &'static str, url: &str, width: u32, height: u32) -> Self {
        let handles = super::router::spawn_router(app_id, width, height);
        let cmd_tx = handles.cmd_tx.clone();
        if !url.is_empty() {
            let initial_id = TabId(
                handles
                    .next_id
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            );
            handles
                .active
                .store(initial_id.0, std::sync::atomic::Ordering::Relaxed);
            let _ = cmd_tx.send(Cmd::OpenTab {
                id: initial_id,
                url: url.to_string(),
                title: String::new(),
            });
            let _ = cmd_tx.send(Cmd::SetActiveTab(initial_id));
        }

        Self {
            worker: Some(handles.worker),
            cmd_tx,
            frames: handles.frames,
            cursor: handles.cursor,
            tabs: handles.tabs,
            active_tab: handles.active,
            next_id: handles.next_id,
            clipboard_out: handles.clipboard,
            ime: handles.ime,
            downloads: handles.downloads,
            passkeys: handles.passkeys,
            page_menus: handles.page_menus,
            background_tabs: handles.background_tabs,
            notifications: handles.notifications,
            js_dialogs: handles.js_dialogs,
            file_dialogs: handles.file_dialogs,
            http_auth: handles.http_auth,
            favicons: handles.favicons,
            find_results: handles.find_results,
            devtools: handles.devtools,
            videos: handles.videos,
            agent: handles.agent,
            front_profile: handles.front_profile,
        }
    }

    fn alloc_tab_id(&self) -> TabId {
        TabId(
            self.next_id
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        )
    }

    fn cmd_sender(&self) -> Sender<Cmd<CefEngine>> {
        self.cmd_tx.clone()
    }

    fn tabs_handle(&self) -> TabsHandle {
        self.tabs.clone()
    }

    fn front_profile_handle(&self) -> crate::engine::FrontProfileHandle {
        self.front_profile.clone()
    }

    fn active_tab_handle(&self) -> ActiveHandle {
        self.active_tab.clone()
    }

    fn cursor_handle(&self) -> CursorHandle {
        self.cursor.clone()
    }

    fn clipboard_handle(&self) -> ClipboardHandle {
        self.clipboard_out.clone()
    }

    fn ime_handle(&self) -> crate::engine::ImeHandle {
        self.ime.clone()
    }

    fn downloads_handle(&self) -> DownloadsHandle {
        self.downloads.clone()
    }

    fn passkeys_handle(&self) -> PasskeysHandle {
        self.passkeys.clone()
    }

    fn page_menus_handle(&self) -> PageMenusHandle {
        self.page_menus.clone()
    }

    fn background_tabs_handle(&self) -> crate::engine::BackgroundTabsHandle {
        self.background_tabs.clone()
    }

    fn notifications_handle(&self) -> NotificationsHandle {
        self.notifications.clone()
    }

    fn js_dialogs_handle(&self) -> crate::engine::JsDialogsHandle {
        self.js_dialogs.clone()
    }

    fn file_dialogs_handle(&self) -> crate::engine::FileDialogsHandle {
        self.file_dialogs.clone()
    }

    fn http_auth_handle(&self) -> crate::engine::HttpAuthHandle {
        self.http_auth.clone()
    }

    fn favicons_handle(&self) -> crate::engine::FaviconsHandle {
        self.favicons.clone()
    }

    fn find_results_handle(&self) -> crate::engine::FindResultsHandle {
        self.find_results.clone()
    }

    fn devtools_handle(&self) -> crate::engine::DevToolsHandle {
        self.devtools.clone()
    }

    fn videos_handle(&self) -> crate::engine::VideosHandle {
        self.videos.clone()
    }

    fn agent_handle(&self) -> crate::agent::AgentHandle {
        self.agent.clone()
    }

    fn frames(&self) -> FrameReceiver<CefFrame> {
        self.frames.clone()
    }

    fn make_program(slot: std::sync::Arc<FrameSlot<Self>>) -> Self::Program {
        crate::cef::frame::CefProgram {
            slot,
            surface: crate::engine::PaintSurface::Page,
        }
    }

    fn make_devtools_program(slot: std::sync::Arc<FrameSlot<Self>>) -> Self::Program {
        crate::cef::frame::CefProgram {
            slot,
            surface: crate::engine::PaintSurface::DevTools,
        }
    }

    fn shutdown(&mut self) {
        let _ = self.cmd_tx.send(Cmd::Quit);
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

// ──────────────────────────────────────────────────────────────────
// Worker-thread side. Everything below runs on the CEF UI thread
// (= our worker thread). The thread-local CEF_STATE makes the
// view-rect, frame-tx, and the live `cef::Browser` reachable from
// the wrapped handler / task callbacks without threading state
// through their generated structs.
// ──────────────────────────────────────────────────────────────────

struct CefThreadState {
    /// Most recent viewport size requested by iced. Reported back
    /// from `RenderHandler::view_rect` for page browsers (all
    /// tabs share the iced page widget's bounds). Updated by
    /// `Cmd::Resize` and consulted on tab switch.
    size: Mutex<(u32, u32)>,
    /// Docked inspector widget size (physical px).
    devtools_size: Mutex<(u32, u32)>,
    /// Live inspector (not a chrome tab).
    devtools: RefCell<Option<DevToolsSession>>,
    /// Next `on_after_created` is the inspector for this page tab.
    pending_devtools_for: Cell<Option<TabId>>,
    /// Inspector iced widget has keyboard focus.
    devtools_focused: Cell<bool>,
    /// Off-thread `/json/list` results waiting to become an OSR inspector.
    devtools_jobs: Arc<Mutex<Vec<DevToolsOpenJob>>>,
    frames: FrameReceiver<CefFrame>,
    cmd_rx: RefCell<Option<Receiver<Cmd<CefEngine>>>>,
    /// Live tabs, in the chrome's page order (it controls insert/remove
    /// positions).
    tabs: RefCell<Vec<CefTabState>>,
    /// Active tab id, also mirrored in `active_atomic` for the
    /// iced subscription's frame filter.
    active: std::cell::Cell<TabId>,
    /// While a [`Cmd::Target`] runs: the tab it acts on instead of the
    /// active one (a window per page addresses each page's commands).
    target: Cell<Option<TabId>>,
    cursor: Arc<std::sync::atomic::AtomicU32>,
    /// Snapshot of `tabs` (id/url/title) — shared with iced for the
    /// window titles and URL bar.
    tabs_snapshot: Arc<Mutex<Vec<TabInfo>>>,
    /// Shared mirror of `active` for the iced side.
    active_atomic: Arc<std::sync::atomic::AtomicU64>,
    /// Shared monotonic tab-id counter (also held chrome-side). `on_before_popup`
    /// mints a background-tab id from this on the CEF UI thread.
    next_id: Arc<std::sync::atomic::AtomicU64>,
    /// Set by on_address_change / on_title_change; checked at
    /// the next cmd-pump tick to rebuild the shared snapshot.
    snapshot_dirty: std::cell::Cell<bool>,
    /// Live profile request context (cookies/storage). Unused when CEF
    /// root_cache_path is the active profile (global context).
    request_context: RefCell<Option<cef::RequestContext>>,
    /// Light or dark for pages (`Cmd::ColorScheme`): each page is told as
    /// it is made. `None` until chrome says (Design never does).
    light: Cell<Option<bool>>,
    /// Live profile id (for parking under the right key).
    live_profile_id: RefCell<String>,
    /// Parked profile workspaces — CEF browsers kept alive so switching
    /// back does not reload pages.
    /// Cleared on CEF recycle (profile-as-root cannot keep two user-data dirs).
    parked: RefCell<std::collections::HashMap<String, ParkedWorkspace>>,
    /// Leftover from a failed in-process CEF recycle (cannot re-init).
    #[allow(dead_code)]
    recycle: std::cell::Cell<bool>,
    #[allow(dead_code)]
    pending_recycle: RefCell<Option<PendingRecycle>>,
    /// Optional chrome IPC (headless helper). Ready + tab snapshots.
    ipc_events: Option<std::sync::mpsc::Sender<crate::cef::ipc::FromEngine>>,
    /// This helper is the painted profile. Parked helpers stay `false` so
    /// CEF stops compositing them.
    is_front: Cell<bool>,
    /// Cmds posted from the waiter thread; drained on the CEF UI thread.
    pending_cmds: Arc<Mutex<Vec<Cmd<CefEngine>>>>,
    drain_posted: Arc<AtomicBool>,
    shutting_down: Cell<bool>,
    /// Live CEF download cancel callbacks, keyed by download id.
    download_cbs: RefCell<std::collections::HashMap<u32, cef::DownloadItemCallback>>,
    /// In-flight `OnShowPermissionPrompt` callbacks, keyed by prompt id.
    pending_permission: RefCell<std::collections::HashMap<u64, cef::PermissionPromptCallback>>,
    /// In-flight `OnRequestMediaAccessPermission` callbacks (getUserMedia).
    pending_media: RefCell<std::collections::HashMap<u64, (cef::MediaAccessCallback, u32)>>,
    next_media_id: Cell<u64>,
    /// In-flight `OnJSDialog` / `OnBeforeUnloadDialog` callbacks.
    pending_js_dialog: RefCell<std::collections::HashMap<u64, (cef::JsdialogCallback, i32)>>,
    next_js_dialog_id: Cell<u64>,
    /// In-flight `OnFileDialog` callbacks (a page's file chooser).
    pending_file_dialog: RefCell<std::collections::HashMap<u64, cef::FileDialogCallback>>,
    next_file_dialog_id: Cell<u64>,
    /// In-flight HTTP auth callbacks (IO thread posts to UI).
    pending_http_auth:
        RefCell<std::collections::HashMap<u64, (cef::AuthCallback, crate::http_auth::Key)>>,
    next_http_auth_id: Cell<u64>,
    /// Keys we just continued with stored creds — a second call is a reject.
    http_auth_offered: RefCell<std::collections::HashSet<crate::http_auth::Key>>,
    /// `open_tab` sets this so `on_after_created` can adopt the browser
    /// with the chrome-chosen id. `None` means a `window.open` popup.
    pending_created_id: Cell<Option<TabId>>,
    /// Board view of the browser `OpenBoard` is creating: its view rect and
    /// screen info are asked for before the tab is in `tabs`.
    pending_board: Cell<Option<BoardView>>,
    pending_created_url: RefCell<String>,
    pending_created_title: RefCell<String>,
    /// Last emitted (monotonic_ms, percent) per download — throttle Progress.
    download_last: RefCell<std::collections::HashMap<u32, (u64, i32)>>,
    /// Path / name / truncated URL captured once. Progress ticks must not
    /// re-copy a multi-megabyte `data:` URL onto the UI thread.
    download_meta: RefCell<std::collections::HashMap<u32, DownloadMeta>>,
    /// Download ids intercepted into the in-browser MP3 player (canceled silently).
    intercepted_downloads: RefCell<std::collections::HashSet<u32>>,
    /// ⌘/Ctrl+left-press: JS href fallback. If Chromium already opened a
    /// tab via `on_before_popup`, this is ignored so we do not double-open.
    pending_new_tab_click: Cell<Option<(i32, i32, u32, u32)>>,
    /// Matching button-up still needs to be sent (we no longer swallow).
    new_tab_click_armed: Cell<bool>,
    /// True once this click opened a background tab (popup or JS).
    cmd_click_opened: Cell<bool>,
    /// In-page HTML5 drag (OSR `start_dragging`).
    osr_drag: RefCell<Option<OsrDrag>>,
    osr: crate::cef::osr_telem::HelperTelem,
    /// Remote-debugging port for DevTools-as-a-tab.
    debug_port: Cell<u16>,
    /// Inspect-element coords to run once the inspector frontend has loaded.
    pending_inspect: Cell<Option<(i32, i32, TabId)>>,
    /// In-flight `download_image` callbacks, keyed by `(tab_id, seq)`.
    pending_favicon: RefCell<std::collections::HashMap<(u64, u64), cef::DownloadImageCallback>>,
    /// Per-tab favicon URL selection, coalescing, fallback guard, and dedup.
    favicon_tracker: RefCell<crate::favicon::FaviconTracker>,
    /// Favicon URLs that arrived before `on_after_created` pushed the tab.
    pending_favicon_urls: RefCell<std::collections::HashMap<i32, Vec<String>>>,
    /// Set by `BrowserKeyboardHandler::on_pre_key_event` when an editable-field
    /// Emacs chord (`Ctrl+A/E/F/B/N/P/K`) was re-dispatched via CDP, so
    /// `dispatch_input` skips the follow-up `CHAR` event and pairs `KEYUP`.
    emacs_intercepted: Cell<Option<(i32, u32)>>,
    /// `(browser_id, vk)` keys whose `RAWKEYDOWN` was re-dispatched via CDP and
    /// still await a matching `KEYUP`.
    emacs_active_keys: RefCell<std::collections::HashSet<(i32, u32)>>,
}

/// OSR drag session: CEF gave us `DragData`; we must echo target events.
struct OsrDrag {
    data: cef::DragData,
    allowed: cef::DragOperationsMask,
    entered: bool,
    x: i32,
    y: i32,
    ghost: Option<DragGhost>,
    last_ghost_rect: Option<DirtyRect>,
    /// Triple-buffer for the host ghost composite. Must not also keep the
    /// published `Arc` on the session — that pinned the latest buffer at
    /// 3 refs and forced a 19 MiB alloc on every pointer move.
    overlay_ring: PixelRing,
    /// Ghost / view dirty skipped while the helper mailbox still held a
    /// frame. Merged into the next published overlay so GPU damage is
    /// continuous since the last upload.
    pending_dirty: Option<Vec<DirtyRect>>,
}

/// Bitmap we composite onto the page while an HTML5 drag is live.
/// Chromium expects the host to draw this; OSR has no OS ghost.
#[derive(Clone)]
struct DragGhost {
    pixels: Vec<u8>,
    w: u32,
    h: u32,
    hot_x: i32,
    hot_y: i32,
}

/// Tabs to recreate after CEF recycle (new profile as root_cache_path).
#[allow(dead_code)]
struct PendingRecycle {
    profile_id: String,
    tabs: Vec<(TabId, String, String)>,
    active: TabId,
}

/// One profile's parked CEF state (hidden browsers + context).
struct ParkedWorkspace {
    tabs: Vec<CefTabState>,
    request_context: Option<cef::RequestContext>,
    #[allow(dead_code)]
    last_used: std::time::Instant,
    tab_count: usize,
}

/// Per-tab state. The Browser handle outlives until close;
/// `browser_id` is `browser.identifier()` cached for fast lookup
/// on every paint / address-change callback.
struct CefTabState {
    id: TabId,
    browser_id: i32,
    browser: cef::Browser,
    url: Arc<Mutex<String>>,
    title: Arc<Mutex<String>>,
    is_loading: Cell<bool>,
    can_go_back: Cell<bool>,
    can_go_forward: Cell<bool>,
    load_progress: Cell<f32>,
    /// Last CPU OSR frame for this tab. Replayed on `SetActiveTab` so
    /// chrome can paint immediately while CEF invalidates for a fresh
    /// frame (static pages often never re-`on_paint` without that).
    last_frame: RefCell<Option<CefFrame>>,
    /// Recycled pixel buffers so `on_paint` does not allocate 8 MiB/frame.
    paint_bufs: RefCell<PixelRing>,
    /// `<select>` / date-picker OSR popup (PET_POPUP). Blitted onto VIEW.
    popup: RefCell<OsrPopup>,
    /// Keeps the DevTools-protocol observer alive for agent snapshot/act.
    #[allow(dead_code)]
    agent_obs: RefCell<Option<cef::Registration>>,
    /// sola-design artboard view. `None` for every browser / wrapper tab.
    board: Cell<Option<BoardView>>,
    /// A window per page (Next): this page's own view size, from a
    /// [`Cmd::Target`] `Resize`. `None` shares [`CefThreadState::size`].
    own_size: Cell<Option<(u32, u32)>>,
    /// A window per page: the page's window is on screen, so it paints
    /// whether or not it is the active tab ([`Cmd::ShowPage`]).
    shown: Cell<bool>,
    /// A web app's page: the app's start URL ([`Cmd::AppSite`]).
    app_site: RefCell<Option<String>>,
    /// Bumped by each resize or show of the page's window: a pending
    /// [`check_page_size`] for an older one stands down.
    size_seq: Cell<u64>,
}

/// Every page but a board at 100%: zoom is per host in Chromium and kept
/// in the profile, so one wheel-zoomed page zoomed its site everywhere and
/// for good (Joshua, 2026-11-06: "force normal zoom level").
fn apply_normal_zoom(host: &cef::BrowserHost) {
    if host.zoom_level().abs() > 1e-6 {
        host.set_zoom_level(0.0);
    }
}

/// Keep a board page zoomed to its raster scale (zoom is per host in
/// Chromium; served boards each have their own host).
fn apply_board_zoom(host: &cef::BrowserHost, board: &BoardView) {
    let level = board.zoom_level();
    if (host.zoom_level() - level).abs() > 1e-6 {
        host.set_zoom_level(level);
    }
}

/// Board-local CSS px → that board's view px.
fn board_input(ev: InputEvent, b: BoardView) -> InputEvent {
    match ev {
        InputEvent::PointerMove { x, y, modifiers } => InputEvent::PointerMove {
            x: b.to_view(x),
            y: b.to_view(y),
            modifiers,
        },
        InputEvent::PointerButton {
            down,
            x,
            y,
            button,
            modifiers,
            click_count,
        } => InputEvent::PointerButton {
            down,
            x: b.to_view(x),
            y: b.to_view(y),
            button,
            modifiers,
            click_count,
        },
        InputEvent::Scroll {
            x,
            y,
            delta_x,
            delta_y,
            precise,
            modifiers,
        } => InputEvent::Scroll {
            x: b.to_view(x),
            y: b.to_view(y),
            delta_x,
            delta_y,
            precise,
            modifiers,
        },
        InputEvent::PointerLeave { x, y, modifiers } => InputEvent::PointerLeave {
            x: b.to_view(x),
            y: b.to_view(y),
            modifiers,
        },
        InputEvent::DragCancel { x, y } => InputEvent::DragCancel {
            x: b.to_view(x),
            y: b.to_view(y),
        },
        other => other,
    }
}

/// Windowless DevTools browser, attached to one page tab.
struct DevToolsSession {
    inspected: TabId,
    tab: CefTabState,
}

struct DevToolsOpenJob {
    tab_id: TabId,
    frontend: String,
    inspect_x: Option<i32>,
    inspect_y: Option<i32>,
}

#[derive(Default)]
struct OsrPopup {
    visible: bool,
    x: i32,
    y: i32,
    w: u32,
    h: u32,
    pixels: Vec<u8>,
}

thread_local! {
    static CEF_STATE: OnceLock<Rc<CefThreadState>> = const { OnceLock::new() };
}

fn cef_state() -> Rc<CefThreadState> {
    CEF_STATE
        .with(|s| s.get().cloned())
        .expect("CEF_STATE not initialised on this thread")
}

pub(super) fn run_worker(
    app_id: &'static str,
    width: u32,
    height: u32,
    frames: FrameReceiver<CefFrame>,
    cmd_rx: Receiver<Cmd<CefEngine>>,
    cursor: Arc<std::sync::atomic::AtomicU32>,
    tabs_snapshot: Arc<Mutex<Vec<TabInfo>>>,
    active_atomic: Arc<std::sync::atomic::AtomicU64>,
    next_id: Arc<std::sync::atomic::AtomicU64>,
    ipc_events: Option<std::sync::mpsc::Sender<crate::cef::ipc::FromEngine>>,
) {
    let state = Rc::new(CefThreadState {
        size: Mutex::new((width, height)),
        devtools_size: Mutex::new((width, height.max(3) / 3)),
        devtools: RefCell::new(None),
        pending_devtools_for: Cell::new(None),
        devtools_focused: Cell::new(false),
        devtools_jobs: Arc::new(Mutex::new(Vec::new())),
        frames,
        cmd_rx: RefCell::new(Some(cmd_rx)),
        tabs: RefCell::new(Vec::new()),
        active: std::cell::Cell::new(TabId(u64::MAX)),
        target: Cell::new(None),
        cursor,
        tabs_snapshot,
        active_atomic,
        next_id,
        snapshot_dirty: std::cell::Cell::new(false),
        light: Cell::new(None),
        request_context: RefCell::new(None),
        live_profile_id: RefCell::new(String::new()),
        parked: RefCell::new(std::collections::HashMap::new()),
        recycle: std::cell::Cell::new(false),
        pending_recycle: RefCell::new(None),
        ipc_events,
        is_front: Cell::new(false),
        pending_cmds: Arc::new(Mutex::new(Vec::new())),
        drain_posted: Arc::new(AtomicBool::new(false)),
        shutting_down: Cell::new(false),
        download_cbs: RefCell::new(std::collections::HashMap::new()),
        pending_permission: RefCell::new(std::collections::HashMap::new()),
        pending_media: RefCell::new(std::collections::HashMap::new()),
        next_media_id: Cell::new(1),
        pending_js_dialog: RefCell::new(std::collections::HashMap::new()),
        next_js_dialog_id: Cell::new(1),
        pending_file_dialog: RefCell::new(std::collections::HashMap::new()),
        next_file_dialog_id: Cell::new(1),
        pending_http_auth: RefCell::new(std::collections::HashMap::new()),
        next_http_auth_id: Cell::new(1),
        http_auth_offered: RefCell::new(std::collections::HashSet::new()),
        pending_created_id: Cell::new(None),
        pending_board: Cell::new(None),
        pending_created_url: RefCell::new(String::new()),
        pending_created_title: RefCell::new(String::new()),
        download_last: RefCell::new(std::collections::HashMap::new()),
        download_meta: RefCell::new(std::collections::HashMap::new()),
        intercepted_downloads: RefCell::new(std::collections::HashSet::new()),
        pending_new_tab_click: Cell::new(None),
        new_tab_click_armed: Cell::new(false),
        cmd_click_opened: Cell::new(false),
        osr_drag: RefCell::new(None),
        osr: crate::cef::osr_telem::HelperTelem::default(),
        debug_port: Cell::new(0),
        pending_inspect: Cell::new(None),
        pending_favicon: RefCell::new(std::collections::HashMap::new()),
        favicon_tracker: RefCell::new(crate::favicon::FaviconTracker::default()),
        pending_favicon_urls: RefCell::new(std::collections::HashMap::new()),
        emacs_intercepted: Cell::new(None),
        emacs_active_keys: RefCell::new(std::collections::HashSet::new()),
    });
    CEF_STATE.with(|s| {
        s.set(state.clone())
            .map_err(|_| ())
            .expect("CEF_STATE set twice");
    });
    if let Some(tx) = &state.ipc_events {
        crate::cef::agent::init(tx.clone());
    }

    initialize_cef(app_id);
    *state.request_context.borrow_mut() = None;
    *state.live_profile_id.borrow_mut() = crate::profiles::active().id;
    apply_stored_media_content_settings();
    if let Some(tx) = &state.ipc_events {
        let _ = tx.send(crate::cef::ipc::FromEngine::Ready {
            tabs: Vec::new(),
            active: 0,
        });
    }

    let cmd_rx = state
        .cmd_rx
        .borrow_mut()
        .take()
        .expect("cmd_rx already taken");
    let pending = state.pending_cmds.clone();
    let drain_posted = state.drain_posted.clone();
    std::thread::Builder::new()
        .name("cef-cmd-wait".into())
        .spawn(move || cmd_waiter(cmd_rx, pending, drain_posted))
        .expect("spawn cef-cmd-wait");

    let mut flush = CookieFlushTask::new();
    cef::post_delayed_task(
        cef::ThreadId::from(cef::sys::cef_thread_id_t::TID_UI),
        Some(&mut flush),
        10_000,
    );

    tracing::info!("CEF engine entering run_message_loop");
    cef::run_message_loop();
    tracing::info!("CEF engine run_message_loop returned");

    teardown_all_browsers(&state);
    flush_all_cookie_stores(&state);
    cef::shutdown();
}

fn teardown_all_browsers(state: &CefThreadState) {
    hide_all_tabs(state);
    close_devtools_session(state);
    let live = std::mem::take(&mut *state.tabs.borrow_mut());
    for t in live {
        if let Some(host) = t.browser.host() {
            host.close_browser(1);
        }
    }
    let parked = std::mem::take(&mut *state.parked.borrow_mut());
    for (_id, park) in parked {
        destroy_parked(park);
    }
    *state.request_context.borrow_mut() = None;
}

// ── CEF App ───────────────────────────────────────────────────────

cef::wrap_render_process_handler! {
    pub struct BrowserRenderProcessHandler {}

    impl RenderProcessHandler {
        fn on_context_created(
            &self,
            _browser: Option<&mut cef::Browser>,
            frame: Option<&mut cef::Frame>,
            context: Option<&mut cef::V8Context>,
        ) {
            // `Frame::execute_java_script` is browser-process only. Eval
            // here so Google cannot snapshot native credentials.get
            // before on_load_start's posted script arrives. OSR has no
            // Chromium passkey sheet — miss this race and the page hangs
            // on "Verifying it's you".
            let Some(ctx) = context else { return };
            eval_v8_context(ctx, &crate::paste_js::clipboard_bridge_script());
            if frame.is_some_and(|f| f.is_main() != 0) {
                install_videos(ctx);
            }
            #[cfg(feature = "vault")]
            {
                install_vault_post(ctx);
                eval_v8_context(ctx, crate::vault::inject_webauthn_intercept_script());
            }
        }
    }
}

cef::wrap_app! {
    pub struct BrowserCefApp {
        app_id: &'static str,
        render_process_handler: cef::RenderProcessHandler,
        debug_port: u16,
    }

    impl App {
        fn render_process_handler(&self) -> Option<cef::RenderProcessHandler> {
            Some(self.render_process_handler.clone())
        }

        fn on_before_command_line_processing(
            &self,
            _process_type: Option<&CefString>,
            command_line: Option<&mut CommandLine>,
        ) {
            // Force Ozone-Wayland backend on Chromium subprocesses.
            // Without this Chromium defaults to X11 ozone and panics
            // in `aura::Env::Initialize` on a Wayland-only TTY.
            if let Some(cmd) = command_line {
                let k = CefString::from("ozone-platform");
                let v = CefString::from("wayland");
                cmd.append_switch_with_value(Some(&k), Some(&v));

                // Group CEF's secondary windows (DevTools etc.)
                // under our app_id for sola-shell's switcher.
                let class_key = CefString::from("class");
                let id_value = CefString::from(self.app_id);
                cmd.append_switch_with_value(Some(&class_key), Some(&id_value));

                // Durable cookie encryption without a desktop keyring.
                // Sola runs from a bare TTY — libsecret/kwallet/portal are
                // unavailable, so Chromium's default OSCrypt leaves no
                // reusable key in Local State. Cookies still write to disk
                // (v10 encrypted) but cannot be decrypted after restart →
                // YouTube/Google look signed-out every launch. `basic` uses
                // Chromium's fixed obfuscation backend so auth cookies
                // round-trip. (Not a secret-store substitute; profile dir
                // permissions are the boundary.)
                let pw_key = CefString::from("password-store");
                let pw_val = CefString::from("basic");
                cmd.append_switch_with_value(Some(&pw_key), Some(&pw_val));

                // DevTools frontend tab talks to this helper over
                // websocket; Chromium 111+ blocks other origins unless
                // we allow it.
                let origin_key = CefString::from("remote-allow-origins");
                let origin_val = CefString::from("*");
                cmd.append_switch_with_value(Some(&origin_key), Some(&origin_val));

                // Chromium's own autoplay policy: sound waits for the page's
                // first click; muted videos play only while in view. With
                // no-user-gesture-required, muted loops (Steam's description
                // animations) all play at once, in view or not.

                // Sliced/parallel downloads fail or stall on large files
                // when the server mishandles range requests (FILE_TOO_SHORT
                // / hash mismatch / restart from zero). One stream is slower
                // and finishes.
                //
                // FedCM (sign-in through the browser's own account chooser,
                // which Google's sign-in uses): on CEF 158 the chooser looks
                // up the tab's browser window, a windowless browser has none,
                // and the engine dies on a null pointer
                // (IdentityDialogController::TrySetAccountView). A Figma page
                // signed in with Google killed its profile's engine every
                // ~12 s (2026-12-16). Without FedCM, sites fall back to their
                // own sign-in pop-ups.
                let no_parallel = CefString::from("disable-features");
                let no_parallel_val = CefString::from("ParallelDownloading,FedCm");
                cmd.append_switch_with_value(Some(&no_parallel), Some(&no_parallel_val));

                // A renderer copies each decoded video frame into a GPU
                // buffer it maps itself: a dma-buf, which on NVIDIA is
                // mapped through BAR1 (256 MiB on novus's 3090 Ti). On a
                // page of autoplaying videos nvidia-drm 595.104.02 mapped
                // one past the end of BAR1, the frame's pixels were written
                // over the GPU's own memory, and the whole desk froze until
                // a reboot (2026-12-07, twice). With this switch a frame
                // goes to the GPU process as shared memory and is uploaded
                // there, so no renderer maps a GPU buffer.
                let k = CefString::from("disable-gpu-memory-buffer-video-frames");
                cmd.append_switch(Some(&k));

                // sola-design artboards never scroll by pointer, and a
                // scrollbar steals layout width: a tall page laid out at
                // its first 900 px viewport wrapped narrower and measured
                // 20 px taller than at its own height.
                if self.app_id == "sola-design" {
                    let k = CefString::from("hide-scrollbars");
                    cmd.append_switch(Some(&k));
                    // Boards are CPU frames (no shared textures). With GPU
                    // compositing Chromium reads every frame back whole from
                    // the GPU — a 10 px spinner on a zoomed board cost ~40%
                    // of the GPU. Software compositing redraws the damage
                    // straight into the paint buffer.
                    let k = CefString::from("disable-gpu-compositing");
                    cmd.append_switch(Some(&k));
                }

                // Chrome-runtime CEF 147 often ignores Settings.remote_debugging_port
                // unless the switch is also on the command line. Subprocesses get 0.
                if self.debug_port != 0 {
                    let port_key = CefString::from("remote-debugging-port");
                    let port_val = CefString::from(self.debug_port.to_string().as_str());
                    cmd.append_switch_with_value(Some(&port_key), Some(&port_val));
                }
            }
        }
    }
}

// ── RenderHandler (OSR callbacks) ─────────────────────────────────

cef::wrap_render_handler! {
    pub struct BrowserRenderHandler {}

    impl RenderHandler {
        fn view_rect(
            &self,
            browser: Option<&mut cef::Browser>,
            rect: Option<&mut cef::Rect>,
        ) {
            let state = cef_state();
            let (w, h) = osr_view_size(&state, browser.as_deref());
            if let Some(r) = rect {
                r.x = 0;
                r.y = 0;
                r.width = w as i32;
                r.height = h as i32;
            }
        }

        // Pin scale + rect to our view so Chromium doesn't auto-scale
        // OSR rasterisation against the compositor's preferred
        // fractional scale (sola-kit hit this; see its handlers.rs
        // comment for context).
        fn root_screen_rect(
            &self,
            browser: Option<&mut cef::Browser>,
            rect: Option<&mut cef::Rect>,
        ) -> ::std::os::raw::c_int {
            let state = cef_state();
            let (w, h) = osr_view_size(&state, browser.as_deref());
            if let Some(r) = rect {
                r.x = 0;
                r.y = 0;
                r.width = w as i32;
                r.height = h as i32;
            }
            1
        }

        fn screen_point(
            &self,
            _browser: Option<&mut cef::Browser>,
            view_x: ::std::os::raw::c_int,
            view_y: ::std::os::raw::c_int,
            screen_x: Option<&mut ::std::os::raw::c_int>,
            screen_y: Option<&mut ::std::os::raw::c_int>,
        ) -> ::std::os::raw::c_int {
            if let Some(sx) = screen_x { *sx = view_x; }
            if let Some(sy) = screen_y { *sy = view_y; }
            1
        }

        fn screen_info(
            &self,
            browser: Option<&mut cef::Browser>,
            screen_info: Option<&mut cef::ScreenInfo>,
        ) -> ::std::os::raw::c_int {
            let state = cef_state();
            let (w, h) = osr_view_size(&state, browser.as_deref());
            if let Some(si) = screen_info {
                // OSR here paints at 1× whatever the device scale says (even
                // `--force-device-scale-factor`); boards raster via page zoom.
                si.device_scale_factor = 1.0;
                si.depth = 24;
                si.depth_per_component = 8;
                si.is_monochrome = 0;
                si.rect = cef::Rect { x: 0, y: 0, width: w as i32, height: h as i32 };
                si.available_rect = cef::Rect { x: 0, y: 0, width: w as i32, height: h as i32 };
            }
            1
        }

        fn on_popup_show(
            &self,
            browser: Option<&mut cef::Browser>,
            show: ::std::os::raw::c_int,
        ) {
            let state = cef_state();
            let Some(browser) = browser else { return };
            let bid = browser.identifier();
            let _ = with_paint_tab(&state, bid, |tab| {
                let mut popup = tab.popup.borrow_mut();
                if show == 0 {
                    popup.visible = false;
                    popup.pixels.clear();
                    popup.w = 0;
                    popup.h = 0;
                } else {
                    popup.visible = true;
                }
            });
            if show == 0 {
                if let Some(host) = browser.host() {
                    host.invalidate(cef::PaintElementType::VIEW);
                }
            }
        }

        fn on_popup_size(
            &self,
            browser: Option<&mut cef::Browser>,
            rect: Option<&cef::Rect>,
        ) {
            let Some(rect) = rect else { return };
            let state = cef_state();
            let Some(browser) = browser else { return };
            let _ = with_paint_tab(&state, browser.identifier(), |tab| {
                let mut popup = tab.popup.borrow_mut();
                popup.x = rect.x;
                popup.y = rect.y;
                popup.w = rect.width.max(0) as u32;
                popup.h = rect.height.max(0) as u32;
            });
        }

        // CPU OSR. Fires when the browser was created with
        // `shared_texture_enabled = 0`. `buffer` is valid only for
        // the duration of this call — we memcpy out.
        fn on_paint(
            &self,
            browser: Option<&mut cef::Browser>,
            type_: cef::PaintElementType,
            dirty_rects: Option<&[cef::Rect]>,
            buffer: *const u8,
            width: ::std::os::raw::c_int,
            height: ::std::os::raw::c_int,
        ) {
            if width <= 0 || height <= 0 || buffer.is_null() {
                return;
            }
            let is_popup = type_.get_raw() == cef::PaintElementType::POPUP.get_raw();
            let is_view = type_.get_raw() == cef::PaintElementType::VIEW.get_raw();
            if !is_view && !is_popup {
                return;
            }
            let state = cef_state();
            // Parked profile, or a background tab CEF still composited:
            // do not memcpy 8 MiB on the CEF UI thread (that stalls input).
            if !state.is_front.get() {
                return;
            }
            let Some(browser) = browser else { return };
            let bid = browser.identifier();
            let w = width as u32;
            let h = height as u32;
            let len = (w as usize) * (h as usize) * 4;
            let src = unsafe { std::slice::from_raw_parts(buffer, len) };
            let dirty = dirty_from_cef(dirty_rects, w, h);
            if let Some(dt) = state.devtools.borrow().as_ref() {
                if dt.tab.browser_id == bid {
                    if state.active.get() != dt.inspected {
                        return;
                    }
                    if dt.tab.last_frame.borrow().is_none() {
                        tracing::info!(
                            w,
                            h,
                            paint_id = ?dt.tab.id,
                            "DevTools first on_paint"
                        );
                    }
                    if is_popup {
                        publish_popup_paint(&state, &dt.tab, src, w, h, dirty);
                    } else {
                        publish_view_paint(&state, &dt.tab, src, w, h, dirty);
                    }
                    return;
                }
            }
            let Some(tab_id) = tab_by_browser_id(&state, bid) else {
                return;
            };
            let Some(tab) = tab_state_by_id(&state, tab_id) else {
                return;
            };
            // sola-design artboards and shown page windows paint side by
            // side; everything else paints only while it is the active tab.
            if !paints(&state, &tab) {
                return;
            }
            if is_popup {
                publish_popup_paint(&state, &tab, src, w, h, dirty);
            } else {
                publish_view_paint(&state, &tab, src, w, h, dirty);
            }
        }

        // Block dma-buf path. We picked the CPU path deliberately
        // (NVIDIA can't do CEF's accelerated transport). If CEF
        // ever produces an accelerated frame from this config it's
        // a bug — log loudly and ignore.
        fn on_accelerated_paint(
            &self,
            _browser: Option<&mut cef::Browser>,
            _type_: cef::PaintElementType,
            _dirty_rects: Option<&[cef::Rect]>,
            _info: Option<&cef::AcceleratedPaintInfo>,
        ) {
            tracing::error!(
                "on_accelerated_paint fired with shared_texture_enabled=0 — \
                 this should not happen, ignoring frame"
            );
        }

        fn start_dragging(
            &self,
            browser: Option<&mut cef::Browser>,
            drag_data: Option<&mut cef::DragData>,
            allowed_ops: cef::DragOperationsMask,
            x: ::std::os::raw::c_int,
            y: ::std::os::raw::c_int,
        ) -> ::std::os::raw::c_int {
            let Some(data) = drag_data else {
                return 0;
            };
            let Some(owned) = ImplDragData::clone(data) else {
                return 0;
            };
            let state = cef_state();
            let ghost = drag_ghost_from_data(&owned);
            let from_cef_image = ghost.is_some();
            let ghost = ghost.or_else(|| drag_ghost_from_last_frame(&state, x, y));
            let ghost_sz = ghost.as_ref().map(|g| (g.w, g.h));
            let mut session = OsrDrag {
                data: owned,
                allowed: allowed_ops,
                entered: false,
                x,
                y,
                ghost,
                last_ghost_rect: None,
                overlay_ring: PixelRing::default(),
                pending_dirty: None,
            };
            if let Some(host) = browser.and_then(|b| b.host()) {
                osr_drag_enter(&host, &mut session, x, y);
            }
            *state.osr_drag.borrow_mut() = Some(session);
            state.osr.note_start_dragging(x, y, ghost_sz, from_cef_image);
            publish_drag_overlay(&state, OverlayDamage::GhostOnly);
            1
        }

        fn on_ime_composition_range_changed(
            &self,
            browser: Option<&mut cef::Browser>,
            _selected_range: Option<&cef::Range>,
            character_bounds: Option<&[cef::Rect]>,
        ) {
            // First glyph box is the caret / candidate-window anchor.
            let Some(bounds) = character_bounds.and_then(|b| b.first().cloned()) else {
                return;
            };
            let state = cef_state();
            let tab_id = browser
                .and_then(|b| tab_id_by_browser_id(&state, b.identifier()))
                .map_or(0, |t| t.0);
            if let Some(tx) = &state.ipc_events {
                let _ = tx.send(crate::cef::ipc::FromEngine::ImeCaret {
                    x: bounds.x,
                    y: bounds.y,
                    w: bounds.width.max(1),
                    h: bounds.height.max(1),
                    tab_id,
                });
            }
        }

        fn on_virtual_keyboard_requested(
            &self,
            browser: Option<&mut cef::Browser>,
            input_mode: cef::TextInputMode,
        ) {
            // Desktop IME is enabled whenever the page owns keys (chrome
            // side). This callback is only used to drop a stale caret when
            // Chromium says there is no text field.
            if *input_mode.as_ref() == cef::sys::cef_text_input_mode_t::CEF_TEXT_INPUT_MODE_NONE {
                let state = cef_state();
                let tab_id = browser
                    .and_then(|b| tab_id_by_browser_id(&state, b.identifier()))
                    .map_or(0, |t| t.0);
                if let Some(tx) = &state.ipc_events {
                    let _ = tx.send(crate::cef::ipc::FromEngine::ImeCaret {
                        x: 0,
                        y: 0,
                        w: 0,
                        h: 0,
                        tab_id,
                    });
                }
            }
        }
    }
}

// ── LifeSpanHandler ───────────────────────────────────────────────

cef::wrap_life_span_handler! {
    pub struct BrowserLifeSpanHandler {}

    impl LifeSpanHandler {
        fn on_after_created(&self, browser: Option<&mut cef::Browser>) {
            let Some(browser) = browser else { return };
            adopt_created_browser(browser);
        }

        fn on_before_dev_tools_popup(
            &self,
            browser: Option<&mut cef::Browser>,
            window_info: Option<&mut cef::WindowInfo>,
            client: Option<&mut Option<cef::Client>>,
            settings: Option<&mut cef::BrowserSettings>,
            _extra_info: Option<&mut Option<cef::DictionaryValue>>,
            use_default_window: Option<&mut ::std::os::raw::c_int>,
        ) {
            // Chrome runtime ignores ShowDevTools WindowInfo unless we
            // claim the popup here. Default window is a tab-target
            // frontend (appspot remoteBase) that paints blank in OSR.
            let state = cef_state();
            if let Some(b) = browser {
                if let Some(id) = tab_by_browser_id(&state, b.identifier()) {
                    state.pending_devtools_for.set(Some(id));
                }
            }
            configure_osr_devtools(window_info, client, settings);
            if let Some(flag) = use_default_window {
                *flag = 0;
            }
            tracing::info!("OnBeforeDevToolsPopup: alloy windowless OSR, no default window");
        }

        fn on_before_close(&self, browser: Option<&mut cef::Browser>) {
            // CEF tells us this browser is going away. Drop it
            // from our tab list (idempotent — the cmd-side
            // `close_tab` may have already removed it; this fires
            // even on the last close cmd). If this was the very
            // last tab, quit the message loop so the engine
            // worker exits cleanly.
            let state = cef_state();
            if let Some(b) = browser {
                let bid = b.identifier();
                state.emacs_active_keys.borrow_mut().retain(|(id, _)| *id != bid);
                if close_devtools_browser(&state, bid) {
                    return;
                }
                crate::cef::agent::forget_browser(bid);
                crate::cef::mp3::forget_browser(bid);
                state.pending_favicon_urls.borrow_mut().remove(&bid);
                let removed = {
                    let mut tabs = state.tabs.borrow_mut();
                    if let Some(pos) = tabs.iter().position(|t| t.browser_id == bid) {
                        Some(tabs.remove(pos))
                    } else {
                        None
                    }
                };
                if let Some(ref tab) = removed {
                    forget_tab_favicon(&state, tab.id);
                }
                let was_active = removed.as_ref().is_some_and(|t| t.id == state.active.get());
                if was_active {
                    let next = state.tabs.borrow().last().map(|t| t.id);
                    if let Some(id) = next {
                        activate_tab(&state, id);
                    }
                }
                if removed.is_some() {
                    rebuild_snapshot(&state);
                }
            }
            // Do NOT quit the message loop when the tab list empties —
            // chrome enforces ≥1 tab and may open a blank replacement.
            // Only Cmd::Quit / channel disconnect should stop the loop.
            if state.tabs.borrow().is_empty() {
                tracing::debug!("cef tab list empty (waiting for chrome to open a tab)");
            }
        }

        #[allow(clippy::too_many_arguments)]
        fn on_before_popup(
            &self,
            browser: Option<&mut cef::Browser>,
            _frame: Option<&mut cef::Frame>,
            _popup_id: ::std::os::raw::c_int,
            target_url: Option<&cef::CefString>,
            _target_frame_name: Option<&cef::CefString>,
            target_disposition: cef::WindowOpenDisposition,
            _user_gesture: ::std::os::raw::c_int,
            _popup_features: Option<&cef::PopupFeatures>,
            window_info: Option<&mut cef::WindowInfo>,
            client: Option<&mut Option<cef::Client>>,
            settings: Option<&mut cef::BrowserSettings>,
            _extra_info: Option<&mut Option<cef::DictionaryValue>>,
            _no_javascript_access: Option<&mut ::std::os::raw::c_int>,
        ) -> ::std::os::raw::c_int {
            // Never create a native OS window. `window.open` with features
            // (`NEW_POPUP`) and `about:blank` stay windowless CEF so the
            // site still gets a Window (huddle / Cloudways consoles).
            // Chrome adopts that engine tab. `target=_blank` / ⌘-click
            // cancel the native popup and ask chrome to open a tab.
            let url = target_url.map(|u| u.to_string()).unwrap_or_default();
            tracing::info!(
                url = %url,
                disposition = ?target_disposition,
                user_gesture = _user_gesture,
                "on_before_popup fired"
            );
            let opener = browser
                .as_ref()
                .and_then(|b| b.main_frame())
                .map(|f| cef_string_userfree_display(&f.url()))
                .unwrap_or_default();
            let action = crate::popup::classify_popup(
                &opener,
                &url,
                popup_disposition(target_disposition),
                crate::profiles::is_external(),
            );
            tracing::info!(url = %url, ?action, "on_before_popup action");
            match action {
                crate::popup::PopupAction::Osr => {
                    let state = cef_state();
                    if crate::popup::is_devtools_url(&url) {
                        if let Some(b) = browser.as_ref() {
                            if let Some(id) = tab_by_browser_id(&state, b.identifier()) {
                                state.pending_devtools_for.set(Some(id));
                            }
                        }
                        tracing::info!(url = %url, "allowing OSR DevTools popup");
                        configure_osr_devtools(window_info, client, settings);
                        return 0;
                    }
                    tracing::info!(url = %url, "allowing OSR popup (window.open / huddle)");
                    state.cmd_click_opened.set(true);
                    state.pending_new_tab_click.take();
                    configure_osr_popup(window_info, client, settings);
                    0
                }
                crate::popup::PopupAction::ChromeTab { activate } => {
                    let state = cef_state();
                    state.cmd_click_opened.set(true);
                    state.pending_new_tab_click.take();
                    request_chrome_tab(&state, url, activate);
                    1
                }
                crate::popup::PopupAction::Cancel => 1,
            }
        }
    }
}

fn popup_disposition(d: cef::WindowOpenDisposition) -> crate::popup::PopupDisposition {
    use crate::popup::PopupDisposition;
    if d == cef::WindowOpenDisposition::NEW_BACKGROUND_TAB {
        PopupDisposition::BackgroundTab
    } else if d == cef::WindowOpenDisposition::NEW_FOREGROUND_TAB {
        PopupDisposition::ForegroundTab
    } else if d == cef::WindowOpenDisposition::NEW_POPUP {
        PopupDisposition::Popup
    } else if d == cef::WindowOpenDisposition::NEW_WINDOW {
        PopupDisposition::Window
    } else if d == cef::WindowOpenDisposition::SAVE_TO_DISK
        || d == cef::WindowOpenDisposition::IGNORE_ACTION
    {
        PopupDisposition::Ignore
    } else {
        PopupDisposition::Other
    }
}

fn configure_osr_popup(
    window_info: Option<&mut cef::WindowInfo>,
    client: Option<&mut Option<cef::Client>>,
    settings: Option<&mut cef::BrowserSettings>,
) {
    let state = cef_state();
    let (w, h) = *state.size.lock().unwrap();
    configure_osr_window(window_info, client, settings, w, h);
}

fn configure_osr_devtools(
    window_info: Option<&mut cef::WindowInfo>,
    client: Option<&mut Option<cef::Client>>,
    settings: Option<&mut cef::BrowserSettings>,
) {
    let state = cef_state();
    let (w, h) = *state.devtools_size.lock().unwrap();
    configure_osr_window(window_info, client, settings, w, h);
}

fn apply_osr_window_info(wi: &mut cef::WindowInfo, w: u32, h: u32) {
    // Chrome-runtime DevTools defaults to Chrome style and creates a
    // native Ozone window (blank duplicate `sola-browser` toplevel).
    // Alloy + windowless is the OSR path; `SetAsWindowless` does this.
    wi.windowless_rendering_enabled = 1;
    wi.shared_texture_enabled = 0;
    wi.external_begin_frame_enabled = 0;
    wi.runtime_style = cef::RuntimeStyle::ALLOY;
    wi.bounds = cef::Rect {
        x: 0,
        y: 0,
        width: w.max(1) as i32,
        height: h.max(1) as i32,
    };
    tracing::debug!(
        style = ?wi.runtime_style,
        windowless = wi.windowless_rendering_enabled,
        w,
        h,
        "OSR WindowInfo alloy"
    );
}

fn configure_osr_window(
    window_info: Option<&mut cef::WindowInfo>,
    client: Option<&mut Option<cef::Client>>,
    settings: Option<&mut cef::BrowserSettings>,
    w: u32,
    h: u32,
) {
    if let Some(wi) = window_info {
        apply_osr_window_info(wi, w, h);
    }
    if let Some(slot) = client {
        *slot = Some(make_osr_client());
    }
    if let Some(s) = settings {
        s.background_color = 0xFF1E_1E1E;
        s.windowless_frame_rate = 60;
    }
}

fn make_osr_client() -> cef::Client {
    let render_handler = BrowserRenderHandler::new();
    let life_span_handler = BrowserLifeSpanHandler::new();
    let display_handler = BrowserDisplayHandler::new();
    let load_handler = BrowserLoadHandler::new();
    let download_handler = BrowserDownloadHandler::new();
    let request_handler = BrowserRequestHandler::new();
    let context_menu_handler = BrowserContextMenuHandler::new();
    let permission_handler = BrowserPermissionHandler::new();
    let jsdialog_handler = BrowserJsdialogHandler::new();
    let dialog_handler = BrowserDialogHandler::new();
    let find_handler = BrowserFindHandler::new();
    let keyboard_handler = BrowserKeyboardHandler::new();
    BrowserClient::new(
        render_handler,
        life_span_handler,
        display_handler,
        load_handler,
        download_handler,
        request_handler,
        context_menu_handler,
        permission_handler,
        jsdialog_handler,
        dialog_handler,
        find_handler,
        keyboard_handler,
    )
}

fn adopt_created_browser(browser: &cef::Browser) {
    let state = cef_state();
    let bid = browser.identifier();
    if state.tabs.borrow().iter().any(|t| t.browser_id == bid) {
        return;
    }
    if state
        .devtools
        .borrow()
        .as_ref()
        .is_some_and(|d| d.tab.browser_id == bid)
    {
        return;
    }
    let url = browser
        .main_frame()
        .map(|f| cef_string_userfree_display(&f.url()))
        .unwrap_or_default();
    if state.pending_devtools_for.get().is_some() || crate::popup::is_devtools_url(&url) {
        attach_devtools(&state, browser);
        return;
    }
    let (id, url, title, activate) = if let Some(id) = state.pending_created_id.get() {
        state.pending_created_id.set(None);
        let url = std::mem::take(&mut *state.pending_created_url.borrow_mut());
        let title = std::mem::take(&mut *state.pending_created_title.borrow_mut());
        (id, url, title, false)
    } else {
        let id = mint_engine_tab_id(&state);
        let url = browser
            .main_frame()
            .map(|f| cef_string_userfree_display(&f.url()))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "about:blank".into());
        (id, url, String::new(), true)
    };
    tracing::info!(?id, browser_id = bid, %url, activate, "CEF browser created");
    push_tab(&state, id, bid, browser.clone(), url, title);
    if activate {
        activate_tab(&state, id);
    }
    if !crate::profiles::is_external() {
        if let Some(urls) = state.pending_favicon_urls.borrow_mut().remove(&bid) {
            start_favicon_download(&state, browser, id, &urls);
        }
    }
}

// ── DisplayHandler (cursor + console / status) ────────────────────

cef::wrap_display_handler! {
    pub struct BrowserDisplayHandler {}

    impl DisplayHandler {
        fn on_cursor_change(
            &self,
            _browser: Option<&mut cef::Browser>,
            _cursor: cef::sys::cef_cursor_handle_t,
            type_: cef::CursorType,
            _custom_cursor_info: Option<&cef::CursorInfo>,
        ) -> ::std::os::raw::c_int {
            let kind = crate::cef::input::cef_cursor_to_kind(type_);
            cef_state().cursor.store(
                kind as u32,
                std::sync::atomic::Ordering::Relaxed,
            );
            // 1 = we handled it. CEF won't try to set a native-window
            // cursor (there's none in OSR anyway).
            1
        }

        fn on_address_change(
            &self,
            browser: Option<&mut cef::Browser>,
            frame: Option<&mut cef::Frame>,
            url: Option<&cef::CefString>,
        ) {
            // Only main-frame navigations update the address bar.
            // Sub-frames (iframes) fire this too but their URL
            // shouldn't drive the chrome.
            let is_main = frame
                .as_ref()
                .map(|f| f.is_main() != 0)
                .unwrap_or(false);
            if !is_main {
                return;
            }
            let s = url.map(|u| u.to_string()).unwrap_or_default();
            let state = cef_state();
            let Some(browser) = browser else { return };
            let bid = browser.identifier();
            crate::cef::mp3::on_main_frame_navigate(bid, &s);
            if !crate::profiles::is_external() {
                if let Some(tab_id) = tab_id_by_browser_id(&state, bid) {
                    state
                        .favicon_tracker
                        .borrow_mut()
                        .on_navigation(tab_id.0, &s, false);
                }
            }
            if set_tab_url_title_by_browser_id(&state, bid, Some(s), None) {
                mark_snapshot_dirty(&state);
            }
        }

        fn on_loading_progress_change(
            &self,
            browser: Option<&mut cef::Browser>,
            progress: f64,
        ) {
            let state = cef_state();
            let Some(browser) = browser else { return };
            let bid = browser.identifier();
            if set_tab_load_progress_by_browser_id(&state, bid, progress as f32) {
                mark_snapshot_dirty(&state);
            }
        }

        fn on_favicon_urlchange(
            &self,
            browser: Option<&mut cef::Browser>,
            icon_urls: Option<&mut cef::CefStringList>,
        ) {
            if crate::profiles::is_external() {
                return;
            }
            let Some(browser) = browser else { return };
            let bid = browser.identifier();
            let state = cef_state();
            let urls: Vec<String> = icon_urls.map(cef_list_strings).unwrap_or_default();
            tracing::debug!(browser_id = bid, n = urls.len(), ?urls, "favicon urls");
            let Some(tab_id) = tab_id_by_browser_id(&state, bid) else {
                state.pending_favicon_urls.borrow_mut().insert(bid, urls);
                return;
            };
            start_favicon_download(&state, browser, tab_id, &urls);
        }

        fn on_title_change(
            &self,
            browser: Option<&mut cef::Browser>,
            title: Option<&cef::CefString>,
        ) {
            let s = title.map(|t| t.to_string()).unwrap_or_default();
            let state = cef_state();
            let Some(browser) = browser else { return };
            let bid = browser.identifier();
            if set_tab_url_title_by_browser_id(&state, bid, None, Some(s)) {
                mark_snapshot_dirty(&state);
            }
        }

        fn on_console_message(
            &self,
            browser: Option<&mut cef::Browser>,
            _level: cef::LogSeverity,
            message: Option<&cef::CefString>,
            _source: Option<&cef::CefString>,
            _line: ::std::os::raw::c_int,
        ) -> ::std::os::raw::c_int {
            let msg = message.map(|m| m.to_string()).unwrap_or_default();
            if let Some(rest) = msg.strip_prefix(crate::notify::SHOW_PREFIX) {
                handle_notify_show(browser.as_deref(), rest);
                return 1;
            }
            if let Some(rest) = msg.strip_prefix(crate::notify::PERM_PREFIX) {
                handle_notify_perm(browser.as_deref(), rest);
                return 1;
            }
            if let Some(rest) = msg.strip_prefix(crate::paste_js::COPY_PREFIX) {
                let text = crate::paste_js::parse_js_json_string(rest);
                tracing::info!(len = text.len(), "page copy selection extracted");
                if let Some(tx) = &cef_state().ipc_events {
                    let _ = tx.send(crate::cef::ipc::FromEngine::Clipboard(text));
                }
                return 1;
            }
            if let Some(rest) = msg.strip_prefix(crate::paste_js::LINK_HIT_PREFIX) {
                handle_link_hit(&cef_state(), crate::paste_js::parse_js_json_string(rest));
                return 1;
            }
            if let Some(token) = msg.strip_prefix(crate::mp3_player::DOWNLOAD_CONSOLE_PREFIX) {
                crate::cef::mp3::handle_download_request(browser.as_deref(), token.trim());
                return 1;
            }
            if let Some(rest) = msg.strip_prefix(crate::mp3_player::POSITION_CONSOLE_PREFIX) {
                crate::cef::mp3::handle_position_update(browser.as_deref(), rest);
                return 1;
            }

            #[cfg(feature = "vault")]
            {
                if let Some(detail) = msg.strip_prefix("__sola_webauthn_resolve_err__") {
                    tracing::warn!(detail = %detail.trim(), "webauthn page resolve failed");
                    return 1;
                }
                if let Some(rest) = msg.strip_prefix("__sola_vault_code__:") {
                    // For the log only: what a page claims here changes nothing.
                    let said: String = rest.chars().filter(|c| !c.is_control()).take(400).collect();
                    tracing::info!(report = %said, "vault: code fill");
                    return 1;
                }
                if let Some(rest) = msg.strip_prefix("__sola_vault_fill__:") {
                    // Only decides chrome's "saved, no fields" note; a page
                    // faking it changes nothing else.
                    let state = cef_state();
                    let tab = browser
                        .as_deref()
                        .and_then(|b| tab_id_by_browser_id(&state, b.identifier()));
                    if let (Some(tab), Some(tx)) = (tab, &state.ipc_events) {
                        let found = rest.trim().starts_with('1');
                        let _ = tx.send(crate::cef::ipc::FromEngine::VaultFilled { tab: tab.0, found });
                    }
                    return 1;
                }
            }
            0
        }
    }
}

// ── LoadHandler (inject the WebAuthn intercept with the vault) ─

cef::wrap_load_handler! {
    pub struct BrowserLoadHandler {}

    impl LoadHandler {
        fn on_loading_state_change(
            &self,
            browser: Option<&mut cef::Browser>,
            is_loading: ::std::os::raw::c_int,
            can_go_back: ::std::os::raw::c_int,
            can_go_forward: ::std::os::raw::c_int,
        ) {
            let state = cef_state();
            let Some(browser) = browser else { return };
            let bid = browser.identifier();
            if set_tab_nav_state_by_browser_id(
                &state,
                bid,
                is_loading != 0,
                can_go_back != 0,
                can_go_forward != 0,
            ) {
                mark_snapshot_dirty(&state);
            }
            // A navigation can land on another host's zoom: keep the
            // board's, and every other page's at 100%.
            if let Some(host) = browser.host() {
                match board_view(&state, Some(browser)) {
                    Some(board) => apply_board_zoom(&host, &board),
                    None => apply_normal_zoom(&host),
                }
            }
        }

        fn on_load_start(
            &self,
            browser: Option<&mut cef::Browser>,
            frame: Option<&mut cef::Frame>,
            _transition_type: cef::TransitionType,
        ) {
            if let (Some(browser), Some(f)) = (browser.as_ref(), frame.as_ref()) {
                if f.is_main() != 0 && !crate::profiles::is_external() {
                    let state = cef_state();
                    if let Some(tab_id) = tab_id_by_browser_id(&state, browser.identifier()) {
                        let url = cef_string_userfree_display(&f.url());
                        state
                            .favicon_tracker
                            .borrow_mut()
                            .on_navigation(tab_id.0, &url, true);
                    }
                }
            }
            inject_page_scripts(frame);
        }

        fn on_load_end(
            &self,
            _browser: Option<&mut cef::Browser>,
            frame: Option<&mut cef::Frame>,
            _http_status_code: ::std::os::raw::c_int,
        ) {
            let inspector = frame.as_ref().is_some_and(|f| {
                crate::popup::is_devtools_url(&cef_string_userfree_display(&f.url()))
            });
            inject_page_scripts(frame);
            if !inspector {
                return;
            }
            let state = cef_state();
            let Some((x, y, page_id)) = state.pending_inspect.take() else {
                return;
            };
            if let Some(tab) = tab_state_by_id(&state, page_id) {
                if let Some(host) = tab.browser.host() {
                    inspect_element_via_cdp(&host, x, y);
                }
            }
        }
    }
}

fn eval_v8_context(ctx: &mut cef::V8Context, code: &str) {
    if ctx.is_valid() == 0 {
        return;
    }
    let code: cef::CefString = code.into();
    let entered = ctx.enter() != 0;
    let mut retval: Option<cef::V8Value> = None;
    let mut exception: Option<cef::V8Exception> = None;
    let ok = ctx.eval(
        Some(&code),
        None,
        1,
        Some(&mut retval),
        Some(&mut exception),
    );
    if entered {
        ctx.exit();
    }
    if ok == 0 {
        tracing::debug!("v8 document-start eval failed");
    }
}

fn inject_page_scripts(frame: Option<&mut cef::Frame>) {
    let Some(frame) = frame else { return };
    let clip_src = crate::paste_js::clipboard_bridge_script();
    let clip: cef::CefString = clip_src.as_str().into();
    frame.execute_java_script(Some(&clip), None, 0);
    // Renderer subprocesses never bind a profile — `active()` panics there
    // and kills every document (blank pages). Empty map is fine at
    // document-start; the helper's on_load_end refreshes the real grants.
    let json = crate::profiles::active_if_bound()
        .map(|p| crate::notify::load_map(&p.id))
        .map(|m| serde_json::to_string(&m).unwrap_or_else(|_| "{}".into()))
        .unwrap_or_else(|| "{}".into());
    let notify_src = crate::notify::inject_script(&json);
    let notify: cef::CefString = notify_src.as_str().into();
    frame.execute_java_script(Some(&notify), None, 0);
    #[cfg(feature = "vault")]
    {
        // Every frame — Google sign-in (accounts.google.com iframe) and
        // Gemini Exchange 2FA both call WebAuthn off the top-level page.
        let host = crate::vault::log_host(&cef_string_userfree_display(&frame.url()));
        tracing::debug!(%host, main = frame.is_main() != 0, "webauthn: inject frame");
        let code: cef::CefString = crate::vault::inject_webauthn_intercept_script().into();
        frame.execute_java_script(Some(&code), None, 0);
    }
}

fn notify_tab_id(browser: Option<&cef::Browser>) -> u64 {
    let Some(browser) = browser else {
        return 0;
    };
    tab_by_browser_id(&cef_state(), browser.identifier())
        .map(|t| t.0)
        .unwrap_or(0)
}

fn handle_notify_show(browser: Option<&cef::Browser>, raw: &str) {
    let Some(p) = crate::notify::parse_show(raw) else {
        tracing::warn!(payload = %raw, "notify: show payload not json");
        return;
    };
    tracing::info!(
        title = %p.title,
        origin = %p.origin,
        "notify: page show → desk card"
    );
    let ev = crate::notify::Ipc::Show(crate::notify::IpcShow {
        tab_id: notify_tab_id(browser),
        origin: p.origin,
        title: p.title,
        body: p.body,
        tag: p.tag,
    });
    if let Some(tx) = &cef_state().ipc_events {
        let _ = tx.send(crate::cef::ipc::FromEngine::Notify(ev));
    }
}

fn handle_notify_perm(browser: Option<&cef::Browser>, raw: &str) {
    let Some(p) = crate::notify::parse_perm(raw) else {
        tracing::warn!(payload = %raw, "notify: perm payload not json");
        return;
    };
    let ev = crate::notify::Ipc::Perm(crate::notify::IpcPerm {
        req_id: p.id,
        origin: p.origin,
        tab_id: notify_tab_id(browser),
    });
    if let Some(tx) = &cef_state().ipc_events {
        let _ = tx.send(crate::cef::ipc::FromEngine::Notify(ev));
    }
}

/// The process message the video watcher's reports become.
const VIDEOS_POST: &str = "__solaVideos";

/// Start the video watcher (`crate::videos`) in a top frame: evaluate it
/// and hand it the native function that sends its reports to the browser
/// process. The page never sees the function.
fn install_videos(ctx: &mut cef::V8Context) {
    if ctx.is_valid() == 0 || ctx.enter() == 0 {
        return;
    }
    let code = cef::CefString::from(crate::videos::script().as_str());
    let mut watcher: Option<cef::V8Value> = None;
    let mut exception: Option<cef::V8Exception> = None;
    let ok = ctx.eval(Some(&code), None, 1, Some(&mut watcher), Some(&mut exception));
    let name = cef::CefString::from(VIDEOS_POST);
    let mut handler = VideosPostHandler::new();
    let post = cef::v8_value_create_function(Some(&name), Some(&mut handler));
    match (ok != 0, watcher, post) {
        (true, Some(watcher), Some(post)) if watcher.is_function() != 0 => {
            watcher.execute_function(None, Some(&[Some(post)]));
        }
        _ => tracing::debug!("videos: the watcher did not start"),
    }
    ctx.exit();
}

cef::wrap_v8_handler! {
    struct VideosPostHandler {}

    impl V8Handler {
        fn execute(
            &self,
            _name: Option<&cef::CefString>,
            _object: Option<&mut cef::V8Value>,
            arguments: Option<&[Option<cef::V8Value>]>,
            _retval: Option<&mut Option<cef::V8Value>>,
            _exception: Option<&mut cef::CefString>,
        ) -> ::std::os::raw::c_int {
            let Some(arg) = arguments.and_then(|a| a.first()).and_then(|a| a.as_ref()) else {
                return 1;
            };
            if arg.is_string() == 0 {
                return 1;
            }
            let json = cef::CefString::from(&arg.string_value());
            let Some(frame) = cef::v8_context_get_current_context().and_then(|c| c.frame()) else {
                return 1;
            };
            let name = cef::CefString::from(VIDEOS_POST);
            let Some(mut msg) = cef::process_message_create(Some(&name)) else {
                return 1;
            };
            if let Some(args) = msg.argument_list() {
                args.set_string(0, Some(&json));
            }
            frame.send_process_message(cef::ProcessId::BROWSER, Some(&mut msg));
            1
        }
    }
}

/// The watcher's report (browser process): the videos in view in a page's
/// top frame, for the chrome.
fn handle_videos_post(browser: &cef::Browser, frame: &cef::Frame, raw: &str) {
    use cef::ImplFrame;
    if frame.is_main() == 0 {
        return;
    }
    let state = cef_state();
    let Some(tab) = tab_by_browser_id(&state, browser.identifier()) else {
        return;
    };
    let Some(videos) = crate::videos::parse(raw) else {
        tracing::debug!(tab = tab.0, "videos: a report that does not read");
        return;
    };
    if let Some(tx) = &state.ipc_events {
        let _ = tx.send(crate::cef::ipc::FromEngine::Videos { tab_id: tab.0, videos });
    }
}

/// Name of the window function the WebAuthn hook calls, and of the
/// process message it becomes.
#[cfg(feature = "vault")]
const VAULT_POST: &str = "__solaVaultPost";

/// Give a new frame `window.__solaVaultPost(json)`: a native function that
/// sends `json` to the browser process as a message *from this frame*, so
/// the helper learns the frame (and its real origin) from CEF, not from
/// the page's words.
#[cfg(feature = "vault")]
fn install_vault_post(ctx: &mut cef::V8Context) {
    use cef::sys::cef_v8_propertyattribute_t as Attr;
    if ctx.is_valid() == 0 || ctx.enter() == 0 {
        return;
    }
    let name = cef::CefString::from(VAULT_POST);
    let mut handler = VaultPostHandler::new();
    if let (Some(global), Some(mut post)) = (
        ctx.global(),
        cef::v8_value_create_function(Some(&name), Some(&mut handler)),
    ) {
        let attrs = Attr::V8_PROPERTY_ATTRIBUTE_READONLY
            | Attr::V8_PROPERTY_ATTRIBUTE_DONTENUM
            | Attr::V8_PROPERTY_ATTRIBUTE_DONTDELETE;
        global.set_value_bykey(Some(&name), Some(&mut post), attrs.into());
    }
    ctx.exit();
}

#[cfg(feature = "vault")]
cef::wrap_v8_handler! {
    struct VaultPostHandler {}

    impl V8Handler {
        fn execute(
            &self,
            _name: Option<&cef::CefString>,
            _object: Option<&mut cef::V8Value>,
            arguments: Option<&[Option<cef::V8Value>]>,
            _retval: Option<&mut Option<cef::V8Value>>,
            _exception: Option<&mut cef::CefString>,
        ) -> ::std::os::raw::c_int {
            let Some(arg) = arguments.and_then(|a| a.first()).and_then(|a| a.as_ref()) else {
                return 1;
            };
            if arg.is_string() == 0 {
                return 1;
            }
            let json = cef::CefString::from(&arg.string_value());
            let Some(frame) = cef::v8_context_get_current_context().and_then(|c| c.frame()) else {
                return 1;
            };
            let name = cef::CefString::from(VAULT_POST);
            let Some(mut msg) = cef::process_message_create(Some(&name)) else {
                return 1;
            };
            if let Some(args) = msg.argument_list() {
                args.set_string(0, Some(&json));
            }
            frame.send_process_message(cef::ProcessId::BROWSER, Some(&mut msg));
            1
        }
    }
}

/// A frame's `__solaVaultPost` message (browser process). The origin is
/// the sending frame's; an rpId it may not use is refused on the spot.
#[cfg(feature = "vault")]
fn handle_vault_post(browser: &cef::Browser, frame: &cef::Frame, raw: &str) {
    use cef::ImplFrame;
    let state = cef_state();
    let Some(tab) = tab_id_by_browser_id(&state, browser.identifier()) else {
        return;
    };
    let frame_id = cef_string_userfree_display(&frame.identifier());
    let url = cef_string_userfree_display(&frame.url());
    let Some(origin) = crate::vault::origin_of(&url) else {
        tracing::warn!("webauthn: request from a frame with no origin");
        return;
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(raw) else {
        tracing::warn!(len = raw.len(), "webauthn: request not json");
        return;
    };
    let field = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
    let nonce = field("nonce");
    if nonce.is_empty() || nonce.len() > 64 {
        return;
    }
    let action = field("action");
    if !matches!(action.as_str(), "get" | "create" | "cancel") {
        return;
    }
    let mut rp_id = field("rpId");
    if rp_id.is_empty() {
        rp_id = url::Url::parse(&origin)
            .ok()
            .and_then(|u| u.host_str().map(str::to_string))
            .unwrap_or_default();
    }
    if action != "cancel" && !crate::vault::rp_id_allowed(&origin, &rp_id) {
        tracing::warn!(%origin, %rp_id, "webauthn: rpId not allowed for this frame — refused");
        let script = crate::vault::resolve_webauthn_script(&nonce, false, "SecurityError");
        frame.execute_java_script(Some(&script.as_str().into()), None, 0);
        return;
    }
    let public_key_json = v
        .get("publicKey")
        .map(|pk| pk.to_string())
        .unwrap_or_else(|| "{}".into());
    tracing::info!(tab = tab.0, %origin, %rp_id, %action, "webauthn request from page");
    let ev = crate::cef::ipc::WebAuthnEvent {
        tab: tab.0,
        frame: frame_id,
        nonce,
        action,
        origin,
        rp_id,
        public_key_json,
    };
    if let Some(tx) = &state.ipc_events {
        let _ = tx.send(crate::cef::ipc::FromEngine::WebAuthn(ev));
    }
}

/// Once in each frame (the identifier list includes the main frame).
fn eval_js_all_frames(browser: &cef::Browser, script: &str) {
    use cef::ImplBrowser;
    let code: cef::CefString = script.into();
    let mut ids = cef::CefStringList::new();
    browser.frame_identifiers(Some(&mut ids));
    let mut ran = false;
    for id in ids {
        let ident = cef::CefString::from(id.as_str());
        if let Some(frame) = browser.frame_by_identifier(Some(&ident)) {
            frame.execute_java_script(Some(&code), None, 0);
            ran = true;
        }
    }
    if !ran {
        if let Some(frame) = browser.main_frame() {
            frame.execute_java_script(Some(&code), None, 0);
        }
    }
}

/// Run `script` only in the frames `scope` allows (see [`FrameScope`]).
fn eval_js_scoped(browser: &cef::Browser, scope: &crate::engine::FrameScope, script: &str) {
    use crate::engine::FrameScope;
    let code: cef::CefString = script.into();
    match scope {
        FrameScope::Frame(id) => {
            let ident = cef::CefString::from(id.as_str());
            match browser.frame_by_identifier(Some(&ident)) {
                Some(frame) => frame.execute_java_script(Some(&code), None, 0),
                None => tracing::debug!(%id, "scoped eval: frame gone"),
            }
        }
        #[cfg(feature = "vault")]
        FrameScope::Site { .. } | FrameScope::Page { .. } => {
            let (origin, uris, any_frame) = match scope {
                FrameScope::Site { origin, uris } => (origin, uris.as_slice(), false),
                FrameScope::Page { origin } => (origin, &[][..], true),
                FrameScope::Frame(_) => unreachable!(),
            };
            let main_url = browser
                .main_frame()
                .map(|f| cef_string_userfree_display(&f.url()))
                .unwrap_or_default();
            if crate::vault::origin_of(&main_url).as_deref() != Some(origin.as_str()) {
                tracing::warn!(%origin, "vault fill dropped: the page left the site");
                return;
            }
            let mut ids = cef::CefStringList::new();
            browser.frame_identifiers(Some(&mut ids));
            let mut n = 0;
            for id in ids {
                let ident = cef::CefString::from(id.as_str());
                let Some(frame) = browser.frame_by_identifier(Some(&ident)) else {
                    continue;
                };
                let url = cef_string_userfree_display(&frame.url());
                if any_frame || crate::vault::frame_in_site(origin, uris, &url) {
                    frame.execute_java_script(Some(&code), None, 0);
                    n += 1;
                }
            }
            tracing::debug!(frames = n, "vault fill evaluated");
        }
        #[cfg(not(feature = "vault"))]
        FrameScope::Site { .. } | FrameScope::Page { .. } => {}
    }
}

/// Paste / single-target scripts: once, in the focused frame (main fallback).
fn eval_js_focused(browser: &cef::Browser, script: &str) {
    let code: cef::CefString = script.into();
    let frame = browser.focused_frame().or_else(|| browser.main_frame());
    if let Some(frame) = frame {
        frame.execute_java_script(Some(&code), None, 0);
    }
}

fn eval_js_main(browser: &cef::Browser, script: &str) {
    let code: cef::CefString = script.into();
    if let Some(frame) = browser.main_frame() {
        frame.execute_java_script(Some(&code), None, 0);
    }
}

// ── DownloadHandler ───────────────────────────────────────────────

cef::wrap_download_handler! {
    pub struct BrowserDownloadHandler {}

    impl DownloadHandler {
        fn can_download(
            &self,
            browser: Option<&mut cef::Browser>,
            url: Option<&cef::CefString>,
            request_method: Option<&cef::CefString>,
        ) -> ::std::os::raw::c_int {
            if !crate::profiles::is_external() {
                if let (Some(b), Some(u), Some(m)) = (browser, url, request_method) {
                    crate::cef::mp3::note_download_method(
                        b.identifier(),
                        &u.to_string(),
                        &m.to_string(),
                    );
                }
            }
            1
        }

        fn on_before_download(
            &self,
            browser: Option<&mut cef::Browser>,
            download_item: Option<&mut cef::DownloadItem>,
            suggested_name: Option<&cef::CefString>,
            callback: Option<&mut cef::BeforeDownloadCallback>,
        ) -> ::std::os::raw::c_int {
            use cef::{ImplBeforeDownloadCallback, ImplDownloadItem};
            let Some(item) = download_item else { return 1 };
            if item.is_valid() == 0 {
                return 1;
            }
            let suggested = suggested_name
                .map(|s| s.to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| cef_string_userfree_display(&item.suggested_file_name()));
            if !crate::profiles::is_external()
                && try_intercept_mp3_download(browser.as_deref(), item, &suggested)
            {
                let id = item.id();
                let state = cef_state();
                state.intercepted_downloads.borrow_mut().insert(id);
                let had_live = state.download_meta.borrow_mut().remove(&id).is_some();
                state.download_last.borrow_mut().remove(&id);
                if let Some(cb) = state.download_cbs.borrow_mut().remove(&id) {
                    use cef::ImplDownloadItemCallback;
                    cb.cancel();
                }
                if had_live {
                    emit_download(download_event_from_item(
                        item,
                        crate::cef::ipc::DownloadPhase::Canceled,
                        None,
                    ));
                }
                // Returning 1 without calling `callback.cont` cancels the download in CEF.
                return 1;
            }
            let dest = crate::downloads::unique_dest(&suggested);
            let dest_s = dest.to_string_lossy().into_owned();
            if let Some(cb) = callback {
                let path = cef::CefString::from(dest_s.as_str());
                cb.cont(Some(&path), 0);
            }
            let url = download_url(item);
            let filename = dest
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(&suggested)
                .to_string();
            remember_download(item.id(), &dest_s, &filename, &url);
            emit_download(download_event_from_item(
                item,
                crate::cef::ipc::DownloadPhase::Progress,
                Some(&dest_s),
            ));
            tracing::info!(id = item.id(), path = %dest_s, "download started");
            1
        }

        fn on_download_updated(
            &self,
            _browser: Option<&mut cef::Browser>,
            download_item: Option<&mut cef::DownloadItem>,
            callback: Option<&mut cef::DownloadItemCallback>,
        ) {
            use crate::cef::ipc::DownloadPhase;
            use cef::ImplDownloadItem;
            let Some(item) = download_item else { return };
            if item.is_valid() == 0 {
                return;
            }
            let id = item.id();
            let state = cef_state();
            if state.intercepted_downloads.borrow().contains(&id) {
                if item.is_in_progress() != 0 {
                    if let Some(cb) = callback {
                        use cef::ImplDownloadItemCallback;
                        cb.cancel();
                    }
                }
                if item.is_canceled() != 0
                    || item.is_complete() != 0
                    || item.is_interrupted() != 0
                {
                    state.intercepted_downloads.borrow_mut().remove(&id);
                }
                return;
            }
            // Called on every received chunk. Cloning the callback each
            // time stalls the UI thread for a large file and slows the
            // download that is pumped on that same loop.
            if let Some(cb) = callback {
                let mut cbs = state.download_cbs.borrow_mut();
                if !cbs.contains_key(&id) {
                    cbs.insert(id, cb.clone());
                }
            }
            let phase = if item.is_complete() != 0 {
                DownloadPhase::Complete
            } else if item.is_canceled() != 0 {
                DownloadPhase::Canceled
            } else if item.is_interrupted() != 0 {
                DownloadPhase::Failed
            } else {
                DownloadPhase::Progress
            };
            // `on_download_updated` can fire before `on_before_download` has
            // accepted and named the download (or intercepted an MP3). Wait
            // until `on_before_download` records it in `download_meta`.
            if !state.download_meta.borrow().contains_key(&id) {
                if phase != DownloadPhase::Progress {
                    state.download_cbs.borrow_mut().remove(&id);
                    state.download_last.borrow_mut().remove(&id);
                }
                return;
            }
            if phase == DownloadPhase::Progress
                && !should_emit_progress(&state, id, item.percent_complete())
            {
                return;
            }
            if phase == DownloadPhase::Failed {
                let reason = item.interrupt_reason();
                tracing::warn!(
                    id,
                    reason = ?reason,
                    received = item.received_bytes(),
                    total = item.total_bytes(),
                    "download interrupted"
                );
            }
            if phase != DownloadPhase::Progress {
                state.download_cbs.borrow_mut().remove(&id);
                state.download_last.borrow_mut().remove(&id);
            }
            emit_download(download_event_from_item(item, phase, None));
            if phase != DownloadPhase::Progress {
                state.download_meta.borrow_mut().remove(&id);
            }
        }
    }
}

use crate::cef::ipc::{DownloadEvent, DownloadPhase};

#[derive(Clone)]
struct DownloadMeta {
    filename: String,
    path: String,
    url: String,
}

fn remember_download(id: u32, path: &str, filename: &str, url: &str) {
    cef_state().download_meta.borrow_mut().insert(
        id,
        DownloadMeta {
            filename: filename.to_string(),
            path: path.to_string(),
            url: url.to_string(),
        },
    );
}

/// CEF `url()` on a `data:` download is the file. Never copy that on the
/// progress path or onto the control socket.
fn download_url(item: &mut cef::DownloadItem) -> String {
    use cef::ImplDownloadItem;
    let raw = cef_string_userfree_display(&item.url());
    const MAX: usize = 512;
    if raw.len() <= MAX {
        raw
    } else {
        let mut s = raw.chars().take(MAX).collect::<String>();
        s.push('…');
        s
    }
}

fn download_event_from_item(
    item: &mut cef::DownloadItem,
    state: DownloadPhase,
    path_override: Option<&str>,
) -> DownloadEvent {
    use cef::ImplDownloadItem;
    let id = item.id();
    let cached = cef_state().download_meta.borrow().get(&id).cloned();
    // CEF's in-progress path is `file.crdownload`. The name we continue()d
    // with is the finished file. Prefer a non-empty live path, then cache.
    let live = path_override
        .map(str::to_string)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| cef_string_userfree_display(&item.full_path()));
    let path = strip_crdownload(&if live.is_empty() {
        cached.as_ref().map(|m| m.path.clone()).unwrap_or_default()
    } else {
        live
    });
    let filename = std::path::Path::new(&path)
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| cached.as_ref().map(|m| m.filename.clone()))
        .unwrap_or_else(|| crate::downloads::sanitize_filename("download"));
    let url = cached.map(|m| m.url).unwrap_or_else(|| download_url(item));
    let error = if state == DownloadPhase::Failed {
        interrupt_label(item.interrupt_reason())
    } else {
        String::new()
    };
    DownloadEvent {
        id,
        filename,
        path,
        url,
        received: item.received_bytes(),
        total: item.total_bytes(),
        percent: item.percent_complete(),
        state,
        error,
    }
}

fn strip_crdownload(path: &str) -> String {
    path.strip_suffix(".crdownload").unwrap_or(path).to_string()
}

fn interrupt_label(reason: cef::DownloadInterruptReason) -> String {
    use cef::DownloadInterruptReason as R;
    if reason == R::NONE {
        return String::new();
    }
    let label = if reason == R::FILE_NO_SPACE {
        "no space"
    } else if reason == R::FILE_ACCESS_DENIED {
        "access denied"
    } else if reason == R::FILE_TOO_LARGE {
        "file too large"
    } else if reason == R::FILE_NAME_TOO_LONG {
        "name too long"
    } else if reason == R::FILE_FAILED || reason == R::FILE_TRANSIENT_ERROR {
        "could not write file"
    } else if reason == R::FILE_TOO_SHORT || reason == R::FILE_HASH_MISMATCH {
        "incomplete"
    } else if reason == R::FILE_BLOCKED || reason == R::FILE_VIRUS_INFECTED {
        "blocked"
    } else if reason == R::NETWORK_TIMEOUT {
        "timed out"
    } else if reason == R::NETWORK_DISCONNECTED {
        "disconnected"
    } else if reason == R::NETWORK_FAILED || reason == R::NETWORK_SERVER_DOWN {
        "network error"
    } else {
        return format!("interrupted ({reason:?})");
    };
    label.to_string()
}

fn should_emit_progress(state: &CefThreadState, id: u32, percent: i32) -> bool {
    let now = crate::engine::monotonic_ms();
    let mut last = state.download_last.borrow_mut();
    match last.get(&id).copied() {
        Some((t, p)) if now.saturating_sub(t) < 150 && (percent < 0 || (percent - p).abs() < 2) => {
            false
        }
        _ => {
            last.insert(id, (now, percent));
            true
        }
    }
}

fn emit_download(ev: DownloadEvent) {
    let state = cef_state();
    if let Some(tx) = &state.ipc_events {
        let _ = tx.send(crate::cef::ipc::FromEngine::Download(ev));
    }
}

// ── Client ────────────────────────────────────────────────────────

cef::wrap_request_handler! {
    pub struct BrowserRequestHandler {}

    impl RequestHandler {
        fn on_before_browse(
            &self,
            browser: Option<&mut cef::Browser>,
            frame: Option<&mut cef::Frame>,
            request: Option<&mut cef::Request>,
            user_gesture: ::std::os::raw::c_int,
            is_redirect: ::std::os::raw::c_int,
        ) -> ::std::os::raw::c_int {
            let Some(req) = request else { return 0 };
            use cef::ImplRequest;
            let url = cef_string_userfree_display(&req.url());
            // A link the browser does not load (`mailto:`, `claude-cli:`)
            // goes to the app Sola keeps for it — on a click only: a page
            // must not start apps by itself.
            if let Some(scheme) = crate::util::outside_scheme(&url) {
                if user_gesture != 0 {
                    tracing::info!(%url, %scheme, "a link the browser does not load: to Sola's opener");
                    sola_kit::open(&url);
                } else {
                    tracing::warn!(%url, %scheme, "a link the browser does not load, without a click: not opened");
                }
                return 1;
            }
            // A web app's window: a link the user follows to another site
            // opens as a browser page. Redirects stay in the window.
            let main = frame.is_some_and(|f| f.is_main() != 0);
            if main {
                if let Some(b) = browser.as_deref() {
                    crate::cef::mp3::on_main_frame_navigate(b.identifier(), &url);
                }
            }
            if main && user_gesture != 0 && is_redirect == 0 {
                if let Some(b) = browser {
                    if leaves_app_site(b.identifier(), &url) {
                        tracing::info!(%url, "web app link opens as a browser page");
                        request_chrome_tab(&cef_state(), url, true);
                        return 1;
                    }
                }
            }
            0
        }

        fn resource_request_handler(
            &self,
            browser: Option<&mut cef::Browser>,
            frame: Option<&mut cef::Frame>,
            request: Option<&mut cef::Request>,
            is_navigation: ::std::os::raw::c_int,
            is_download: ::std::os::raw::c_int,
            _request_initiator: Option<&cef::CefString>,
            _disable_default_handling: Option<&mut ::std::os::raw::c_int>,
        ) -> Option<cef::ResourceRequestHandler> {
            crate::cef::mp3::resource_request_handler(
                browser,
                frame,
                request,
                is_navigation,
                is_download,
            )
        }

        fn auth_credentials(
            &self,
            browser: Option<&mut cef::Browser>,
            origin_url: Option<&cef::CefString>,
            is_proxy: ::std::os::raw::c_int,
            host: Option<&cef::CefString>,
            port: ::std::os::raw::c_int,
            realm: Option<&cef::CefString>,
            scheme: Option<&cef::CefString>,
            callback: Option<&mut cef::AuthCallback>,
        ) -> ::std::os::raw::c_int {
            let Some(cb) = callback else {
                return 0;
            };
            let origin = origin_url.map(|s| s.to_string()).unwrap_or_default();
            let host = host.map(|s| s.to_string()).unwrap_or_default();
            let realm = realm.map(|s| s.to_string()).unwrap_or_default();
            let scheme = scheme.map(|s| s.to_string()).unwrap_or_default();
            let tab_id = notify_tab_id(browser.as_ref().map(|b| &**b));
            tracing::info!(
                %host,
                port,
                %realm,
                %scheme,
                is_proxy = is_proxy != 0,
                "http-auth challenge"
            );
            let mut task = HttpAuthTask::new(
                cb.clone(),
                origin,
                host,
                port,
                realm,
                scheme,
                is_proxy != 0,
                tab_id,
            );
            cef::post_task(
                cef::ThreadId::from(cef::sys::cef_thread_id_t::TID_UI),
                Some(&mut task),
            );
            1
        }
    }
}

// ── ContextMenuHandler (cancel native OSR menu; chrome draws it) ──

cef::wrap_context_menu_handler! {
    pub struct BrowserContextMenuHandler {}

    impl ContextMenuHandler {
        fn on_before_context_menu(
            &self,
            _browser: Option<&mut cef::Browser>,
            _frame: Option<&mut cef::Frame>,
            _params: Option<&mut cef::ContextMenuParams>,
            _model: Option<&mut cef::MenuModel>,
        ) {
            // Leave CEF's model alone: an empty one means no menu at all,
            // and `run_context_menu` never comes (the page menu never
            // showed). That returns 1 and cancels, so CEF draws nothing of
            // its own; the chrome draws the menu.
            tracing::debug!("page context menu: before");
        }

        fn run_context_menu(
            &self,
            browser: Option<&mut cef::Browser>,
            _frame: Option<&mut cef::Frame>,
            params: Option<&mut cef::ContextMenuParams>,
            _model: Option<&mut cef::MenuModel>,
            callback: Option<&mut cef::RunContextMenuCallback>,
        ) -> ::std::os::raw::c_int {
            if let Some(b) = browser.as_ref() {
                let state = cef_state();
                if is_devtools_browser(&state, b.identifier()) {
                    if let Some(cb) = callback {
                        cb.cancel();
                    }
                    return 1;
                }
            }
            if let Some(cb) = callback {
                cb.cancel();
            }
            let Some(params) = params else {
                return 1;
            };
            tracing::debug!("page context menu: run");
            let nonempty = |s: cef::CefStringUserfree| {
                let t = cef_string_userfree_display(&s);
                if t.is_empty() { None } else { Some(t) }
            };
            let selection = nonempty(params.selection_text());
            let editable = params.is_editable() != 0;
            let flags: cef::sys::cef_context_menu_edit_state_flags_t =
                params.edit_state_flags().into();
            let can_copy = flags.0
                & cef::sys::cef_context_menu_edit_state_flags_t::CM_EDITFLAG_CAN_COPY.0
                != 0;
            let mut ctx = PageContext {
                link_url: nonempty(params.link_url()),
                src_url: nonempty(params.source_url()),
                selection,
                editable,
                can_go_back: false,
                can_go_forward: false,
                x: params.xcoord(),
                y: params.ycoord(),
                tab_id: 0,
                image: params.media_type() == cef::ContextMenuMediaType::IMAGE,
                can_copy,
            };
            if let Some(b) = browser {
                ctx.can_go_back = b.can_go_back() != 0;
                ctx.can_go_forward = b.can_go_forward() != 0;
                ctx.tab_id = tab_id_by_browser_id(&cef_state(), b.identifier()).map_or(0, |t| t.0);
            }
            if let Some(tx) = &cef_state().ipc_events {
                let _ = tx.send(crate::cef::ipc::FromEngine::PageContext(ctx));
            }
            1
        }
    }
}

cef::wrap_navigation_entry_visitor! {
    pub struct HistoryCollector {
        entries: Rc<RefCell<Vec<HistoryEntry>>>,
        current: Rc<Cell<i32>>,
    }

    impl NavigationEntryVisitor {
        fn visit(
            &self,
            entry: Option<&mut cef::NavigationEntry>,
            current: ::std::os::raw::c_int,
            index: ::std::os::raw::c_int,
            _total: ::std::os::raw::c_int,
        ) -> ::std::os::raw::c_int {
            let Some(entry) = entry else {
                return 1;
            };
            if entry.is_valid() == 0 {
                return 1;
            }
            self.entries.borrow_mut().push(HistoryEntry {
                index,
                url: cef_string_userfree_display(&entry.url()),
                title: crate::util::wayland_title_text(&cef_string_userfree_display(
                    &entry.title(),
                )),
            });
            if current != 0 {
                self.current.set(index);
            }
            1
        }
    }
}

fn collect_history(browser: &cef::Browser) -> (Vec<HistoryEntry>, i32) {
    let Some(host) = browser.host() else {
        return (Vec::new(), 0);
    };
    let entries = Rc::new(RefCell::new(Vec::new()));
    let current = Rc::new(Cell::new(0i32));
    let mut visitor = HistoryCollector::new(entries.clone(), current.clone());
    host.navigation_entries(Some(&mut visitor), 0);
    (entries.replace(Vec::new()), current.get())
}

cef::wrap_permission_handler! {
    pub struct BrowserPermissionHandler {}

    impl PermissionHandler {
        fn on_show_permission_prompt(
            &self,
            browser: Option<&mut cef::Browser>,
            prompt_id: u64,
            requesting_origin: Option<&cef::CefString>,
            requested_permissions: u32,
            callback: Option<&mut cef::PermissionPromptCallback>,
        ) -> ::std::os::raw::c_int {
            let notif = cef::PermissionRequestTypes::NOTIFICATIONS.get_raw();
            if requested_permissions & notif != 0 {
                return handle_notify_prompt(
                    browser,
                    prompt_id,
                    requesting_origin,
                    requested_permissions,
                    callback,
                );
            }
            if crate::media::is_media_prompt(requested_permissions) {
                return handle_media_prompt(
                    browser,
                    prompt_id,
                    requesting_origin,
                    requested_permissions,
                    callback,
                );
            }
            0
        }

        fn on_request_media_access_permission(
            &self,
            browser: Option<&mut cef::Browser>,
            _frame: Option<&mut cef::Frame>,
            requesting_origin: Option<&cef::CefString>,
            requested_permissions: u32,
            callback: Option<&mut cef::MediaAccessCallback>,
        ) -> ::std::os::raw::c_int {
            handle_media_access(
                browser,
                requesting_origin,
                requested_permissions,
                callback,
            )
        }
    }
}

fn handle_notify_prompt(
    browser: Option<&mut cef::Browser>,
    prompt_id: u64,
    requesting_origin: Option<&cef::CefString>,
    requested_permissions: u32,
    callback: Option<&mut cef::PermissionPromptCallback>,
) -> ::std::os::raw::c_int {
    let origin = requesting_origin.map(|s| s.to_string()).unwrap_or_default();
    tracing::info!(%origin, prompt_id, perms = requested_permissions, "permission prompt (notifications)");
    let known = crate::profiles::active_if_bound()
        .map(|p| crate::notify::permission_for(&p.id, &origin))
        .unwrap_or_else(|| "default".into());
    if known == "granted" {
        if let Some(cb) = callback {
            cb.cont(cef::PermissionRequestResult::ACCEPT);
        }
        return 1;
    }
    if known == "denied" {
        if let Some(cb) = callback {
            cb.cont(cef::PermissionRequestResult::DENY);
        }
        return 1;
    }
    if let Some(cb) = callback {
        cef_state()
            .pending_permission
            .borrow_mut()
            .insert(prompt_id, cb.clone());
    }
    let tab_id = notify_tab_id(browser.as_deref());
    if let Some(tx) = &cef_state().ipc_events {
        let _ = tx.send(crate::cef::ipc::FromEngine::Notify(
            crate::notify::Ipc::Perm(crate::notify::IpcPerm {
                req_id: prompt_id,
                origin,
                tab_id,
            }),
        ));
    }
    1
}

fn finish_media_prompt(cb: Option<&mut cef::PermissionPromptCallback>, granted: bool) {
    if let Some(cb) = cb {
        cb.cont(if granted {
            cef::PermissionRequestResult::ACCEPT
        } else {
            cef::PermissionRequestResult::DENY
        });
    }
}

/// Push our persisted `media.json` Allow / Block into Chromium content
/// settings (`MEDIASTREAM_CAMERA` / `MEDIASTREAM_MIC`). Alloy's
/// `OnRequestMediaAccessPermission` grant does not update the Permission
/// API on its own — Slack (and others) query `camera` / `microphone` and
/// treat `prompt` as “not allowed.”
fn apply_media_content_settings(origin: &str, granted: bool) {
    use cef::ImplRequestContext;
    let Some(url) = crate::media::content_setting_origin(origin) else {
        return;
    };
    let Some(ctx) = cef::request_context_get_global_context() else {
        return;
    };
    let url_c = cef::CefString::from(url.as_str());
    let value = if granted {
        cef::ContentSettingValues::ALLOW
    } else {
        cef::ContentSettingValues::BLOCK
    };
    for ty in [
        cef::ContentSettingTypes::MEDIASTREAM_CAMERA,
        cef::ContentSettingTypes::MEDIASTREAM_MIC,
    ] {
        ctx.set_content_setting(Some(&url_c), Some(&url_c), ty, value);
    }
}

/// Light or dark for a page's `prefers-color-scheme`. CEF's own
/// `set_chrome_color_scheme` does not reach windowless pages, so the page's
/// DevTools session emulates the media feature; it holds across navigations.
fn emulate_color_scheme(host: &cef::BrowserHost, light: bool) {
    let (Some(mut params), Some(mut features), Some(mut feature)) = (
        cef::dictionary_value_create(),
        cef::list_value_create(),
        cef::dictionary_value_create(),
    ) else {
        return;
    };
    let s = cef::CefString::from;
    let value = if light { "light" } else { "dark" };
    feature.set_string(Some(&s("name")), Some(&s("prefers-color-scheme")));
    feature.set_string(Some(&s("value")), Some(&s(value)));
    features.set_dictionary(0, Some(&mut feature));
    params.set_list(Some(&s("features")), Some(&mut features));
    crate::cef::agent::cdp(host, "Emulation.setEmulatedMedia", Some(&mut params));
}

fn apply_stored_media_content_settings() {
    let Some(profile) = crate::profiles::active_if_bound() else {
        return;
    };
    for (origin, value) in crate::media::load_map(&profile.id) {
        match value.as_str() {
            "granted" => apply_media_content_settings(&origin, true),
            "denied" => apply_media_content_settings(&origin, false),
            _ => {}
        }
    }
}

fn finish_media_access(cb: Option<&mut cef::MediaAccessCallback>, bits: u32, granted: bool) {
    if let Some(cb) = cb {
        if granted {
            cb.cont(bits);
        } else {
            cb.cancel();
        }
    }
}

fn handle_media_prompt(
    browser: Option<&mut cef::Browser>,
    prompt_id: u64,
    requesting_origin: Option<&cef::CefString>,
    requested_permissions: u32,
    callback: Option<&mut cef::PermissionPromptCallback>,
) -> ::std::os::raw::c_int {
    let origin = requesting_origin.map(|s| s.to_string()).unwrap_or_default();
    tracing::info!(%origin, prompt_id, perms = requested_permissions, "permission prompt (media)");
    let known = crate::profiles::active_if_bound()
        .map(|p| crate::media::permission_for(&p.id, &origin))
        .unwrap_or_else(|| "default".into());
    if known == "granted" {
        apply_media_content_settings(&origin, true);
        finish_media_prompt(callback, true);
        return 1;
    }
    if known == "denied" {
        apply_media_content_settings(&origin, false);
        finish_media_prompt(callback, false);
        return 1;
    }
    if let Some(cb) = callback {
        cef_state()
            .pending_permission
            .borrow_mut()
            .insert(prompt_id, cb.clone());
    }
    let tab_id = notify_tab_id(browser.as_deref());
    let ev = crate::media::from_prompt_bits(origin, tab_id, requested_permissions, prompt_id);
    if let Some(tx) = &cef_state().ipc_events {
        let _ = tx.send(crate::cef::ipc::FromEngine::Notify(
            crate::notify::Ipc::Media(ev),
        ));
    }
    1
}

fn handle_media_access(
    browser: Option<&mut cef::Browser>,
    requesting_origin: Option<&cef::CefString>,
    requested_permissions: u32,
    callback: Option<&mut cef::MediaAccessCallback>,
) -> ::std::os::raw::c_int {
    let origin = requesting_origin.map(|s| s.to_string()).unwrap_or_default();
    tracing::info!(%origin, bits = requested_permissions, "media access (getUserMedia)");
    let known = crate::profiles::active_if_bound()
        .map(|p| crate::media::permission_for(&p.id, &origin))
        .unwrap_or_else(|| "default".into());
    if known == "granted" {
        apply_media_content_settings(&origin, true);
        finish_media_access(callback, requested_permissions, true);
        return 1;
    }
    if known == "denied" {
        apply_media_content_settings(&origin, false);
        finish_media_access(callback, requested_permissions, false);
        return 1;
    }
    let state = cef_state();
    let access_id = state.next_media_id.get();
    state.next_media_id.set(access_id.saturating_add(1));
    if let Some(cb) = callback {
        state
            .pending_media
            .borrow_mut()
            .insert(access_id, (cb.clone(), requested_permissions));
    }
    let tab_id = notify_tab_id(browser.as_deref());
    let ev = crate::media::from_access_bits(origin, tab_id, requested_permissions, access_id);
    if let Some(tx) = &state.ipc_events {
        let _ = tx.send(crate::cef::ipc::FromEngine::Notify(
            crate::notify::Ipc::Media(ev),
        ));
    }
    1
}

cef::wrap_jsdialog_handler! {
    pub struct BrowserJsdialogHandler {}

    impl JsdialogHandler {
        fn on_jsdialog(
            &self,
            browser: Option<&mut cef::Browser>,
            origin_url: Option<&cef::CefString>,
            dialog_type: cef::JsdialogType,
            message_text: Option<&cef::CefString>,
            default_prompt_text: Option<&cef::CefString>,
            callback: Option<&mut cef::JsdialogCallback>,
            suppress_message: Option<&mut ::std::os::raw::c_int>,
        ) -> ::std::os::raw::c_int {
            if let Some(flag) = suppress_message {
                *flag = 0;
            }
            let kind = js_dialog_kind(dialog_type);
            handle_js_dialog(
                browser,
                origin_url,
                kind,
                message_text,
                default_prompt_text,
                callback,
            )
        }

        fn on_before_unload_dialog(
            &self,
            browser: Option<&mut cef::Browser>,
            message_text: Option<&cef::CefString>,
            _is_reload: ::std::os::raw::c_int,
            callback: Option<&mut cef::JsdialogCallback>,
        ) -> ::std::os::raw::c_int {
            handle_js_dialog(
                browser,
                None,
                crate::js_dialog::Kind::BeforeUnload,
                message_text,
                None,
                callback,
            )
        }

        fn on_reset_dialog_state(&self, browser: Option<&mut cef::Browser>) {
            let bid = browser.map(|b| b.identifier());
            cancel_js_dialogs(bid);
        }
    }
}

cef::wrap_dialog_handler! {
    pub struct BrowserDialogHandler {}

    impl DialogHandler {
        /// A page's file chooser: the chrome shows the kit's panel and
        /// answers (`Cmd::FileDialog`). Handled (1) so CEF opens nothing.
        fn on_file_dialog(
            &self,
            browser: Option<&mut cef::Browser>,
            mode: cef::FileDialogMode,
            title: Option<&cef::CefString>,
            default_file_path: Option<&cef::CefString>,
            accept_filters: Option<&mut cef::CefStringList>,
            accept_extensions: Option<&mut cef::CefStringList>,
            _accept_descriptions: Option<&mut cef::CefStringList>,
            callback: Option<&mut cef::FileDialogCallback>,
        ) -> ::std::os::raw::c_int {
            let Some(callback) = callback else {
                return 0;
            };
            let state = cef_state();
            if !state.is_front.get() {
                callback.cancel();
                return 1;
            }
            let raw = *mode.as_ref();
            let mode = if raw == cef::sys::cef_file_dialog_mode_t::FILE_DIALOG_OPEN_MULTIPLE {
                crate::file_dialog::Mode::OpenMultiple
            } else if raw == cef::sys::cef_file_dialog_mode_t::FILE_DIALOG_OPEN_FOLDER {
                crate::file_dialog::Mode::OpenFolder
            } else if raw == cef::sys::cef_file_dialog_mode_t::FILE_DIALOG_SAVE {
                crate::file_dialog::Mode::Save
            } else {
                crate::file_dialog::Mode::Open
            };
            // `accept`: the page's filters, and any extensions CEF resolved
            // for its MIME types.
            let mut accept: Vec<String> = Vec::new();
            for list in [accept_filters, accept_extensions].into_iter().flatten() {
                let items: Vec<String> = list.clone().into_iter().collect();
                for item in items {
                    if !accept.contains(&item) {
                        accept.push(item);
                    }
                }
            }
            let id = state.next_file_dialog_id.get();
            state.next_file_dialog_id.set(id.saturating_add(1));
            state
                .pending_file_dialog
                .borrow_mut()
                .insert(id, callback.clone());
            let ipc = crate::file_dialog::Ipc {
                id,
                tab_id: notify_tab_id(browser.as_ref().map(|b| &**b)),
                mode,
                title: title.map(|s| s.to_string()).unwrap_or_default(),
                default_path: default_file_path.map(|s| s.to_string()).unwrap_or_default(),
                accept,
            };
            tracing::info!(id, ?ipc.mode, accept = ?ipc.accept, "file dialog");
            if let Some(tx) = &state.ipc_events {
                let _ = tx.send(crate::cef::ipc::FromEngine::FileDialog(ipc));
            }
            1
        }
    }
}

fn js_dialog_kind(dialog_type: cef::JsdialogType) -> crate::js_dialog::Kind {
    let raw = *dialog_type.as_ref();
    if raw == cef::sys::cef_jsdialog_type_t::JSDIALOGTYPE_PROMPT {
        crate::js_dialog::Kind::Prompt
    } else if raw == cef::sys::cef_jsdialog_type_t::JSDIALOGTYPE_CONFIRM {
        crate::js_dialog::Kind::Confirm
    } else {
        crate::js_dialog::Kind::Alert
    }
}

fn continue_js_dialog(cb: &cef::JsdialogCallback, success: bool, input: &str) {
    let text: cef::CefString = input.into();
    cb.cont(i32::from(success), Some(&text));
}

fn emit_js_dialog(ev: crate::js_dialog::Event) {
    if let Some(tx) = &cef_state().ipc_events {
        let _ = tx.send(crate::cef::ipc::FromEngine::JsDialog(ev));
    }
}

fn handle_js_dialog(
    browser: Option<&mut cef::Browser>,
    origin_url: Option<&cef::CefString>,
    kind: crate::js_dialog::Kind,
    message_text: Option<&cef::CefString>,
    default_prompt_text: Option<&cef::CefString>,
    callback: Option<&mut cef::JsdialogCallback>,
) -> ::std::os::raw::c_int {
    let state = cef_state();
    if !state.is_front.get() {
        if let Some(cb) = callback {
            continue_js_dialog(cb, false, "");
        }
        return 1;
    }
    let origin = origin_url
        .map(|s| s.to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            browser.as_ref().and_then(|b| {
                b.main_frame()
                    .map(|f| cef_string_userfree_display(&f.url()))
            })
        })
        .unwrap_or_default();
    let message = message_text.map(|s| s.to_string()).unwrap_or_default();
    let default_prompt = default_prompt_text
        .map(|s| s.to_string())
        .unwrap_or_default();
    let bid = browser.as_ref().map(|b| b.identifier()).unwrap_or(0);
    let tab_id = notify_tab_id(browser.as_ref().map(|b| &**b));
    let id = state.next_js_dialog_id.get();
    state.next_js_dialog_id.set(id.saturating_add(1));
    if let Some(cb) = callback {
        state
            .pending_js_dialog
            .borrow_mut()
            .insert(id, (cb.clone(), bid));
    }
    tracing::info!(id, %origin, ?kind, "js dialog");
    emit_js_dialog(crate::js_dialog::Event::Open(crate::js_dialog::Ipc {
        id,
        tab_id,
        origin,
        kind,
        message,
        default_prompt,
    }));
    1
}

cef::wrap_find_handler! {
    pub struct BrowserFindHandler {}

    impl FindHandler {
        fn on_find_result(
            &self,
            browser: Option<&mut cef::Browser>,
            _identifier: ::std::os::raw::c_int,
            count: ::std::os::raw::c_int,
            _selection_rect: Option<&cef::Rect>,
            active_match_ordinal: ::std::os::raw::c_int,
            final_update: ::std::os::raw::c_int,
        ) {
            if final_update == 0 {
                return;
            }
            if let Some(tx) = &cef_state().ipc_events {
                let _ = tx.send(crate::cef::ipc::FromEngine::FindResult(
                    crate::engine::FindResult {
                        count,
                        ordinal: active_match_ordinal,
                        tab_id: browser
                            .and_then(|b| tab_id_by_browser_id(&cef_state(), b.identifier()))
                            .map_or(0, |t| t.0),
                    },
                ));
            }
        }
    }
}

fn cancel_js_dialogs(browser_id: Option<i32>) {
    let state = cef_state();
    let mut ids = Vec::new();
    let mut cbs = Vec::new();
    state
        .pending_js_dialog
        .borrow_mut()
        .retain(|id, (cb, bid)| {
            if browser_id.is_none_or(|want| *bid == want) {
                ids.push(*id);
                cbs.push(cb.clone());
                false
            } else {
                true
            }
        });
    for cb in cbs {
        continue_js_dialog(&cb, false, "");
    }
    if !ids.is_empty() {
        emit_js_dialog(crate::js_dialog::Event::Reset { ids });
    }
}

fn continue_http_auth(cb: &cef::AuthCallback, username: &str, password: &str) {
    let user: cef::CefString = username.into();
    let pass: cef::CefString = password.into();
    cb.cont(Some(&user), Some(&pass));
}

fn emit_http_auth(ev: crate::http_auth::Event) {
    if let Some(tx) = &cef_state().ipc_events {
        let _ = tx.send(crate::cef::ipc::FromEngine::HttpAuth(ev));
    }
}

fn handle_http_auth_on_ui(
    callback: cef::AuthCallback,
    origin: String,
    host: String,
    port: i32,
    realm: String,
    scheme: String,
    is_proxy: bool,
    tab_id: u64,
) {
    let state = cef_state();
    let key = crate::http_auth::Key::from_parts(&host, port, &realm, &scheme, is_proxy);
    let profile = state.live_profile_id.borrow().clone();
    let mut offered = state.http_auth_offered.borrow_mut();
    if offered.contains(&key) {
        offered.remove(&key);
        drop(offered);
        let username = if profile.is_empty() {
            String::new()
        } else {
            crate::http_auth::lookup(&profile, &key)
                .map(|(u, _)| u)
                .unwrap_or_default()
        };
        if !profile.is_empty() {
            crate::http_auth::forget(&profile, &key);
        }
        prompt_http_auth(
            &state, callback, origin, host, realm, scheme, tab_id, key, username,
        );
        return;
    }
    if !profile.is_empty() {
        if let Some((user, pass)) = crate::http_auth::lookup(&profile, &key) {
            offered.insert(key);
            drop(offered);
            tracing::info!(%host, port, "http-auth: using saved credentials");
            continue_http_auth(&callback, &user, &pass);
            return;
        }
    }
    drop(offered);
    prompt_http_auth(
        &state,
        callback,
        origin,
        host,
        realm,
        scheme,
        tab_id,
        key,
        String::new(),
    );
}

fn prompt_http_auth(
    state: &CefThreadState,
    callback: cef::AuthCallback,
    origin: String,
    host: String,
    realm: String,
    scheme: String,
    tab_id: u64,
    key: crate::http_auth::Key,
    username: String,
) {
    let id = state.next_http_auth_id.get();
    state.next_http_auth_id.set(id.saturating_add(1));
    state
        .pending_http_auth
        .borrow_mut()
        .insert(id, (callback, key));
    tracing::info!(id, %host, "http-auth prompt");
    emit_http_auth(crate::http_auth::Event::Open(crate::http_auth::Ipc {
        id,
        tab_id,
        origin,
        host,
        realm,
        scheme,
        username,
    }));
}

cef::wrap_task! {
    pub struct HttpAuthTask {
        callback: cef::AuthCallback,
        origin: String,
        host: String,
        port: i32,
        realm: String,
        scheme: String,
        is_proxy: bool,
        tab_id: u64,
    }

    impl Task {
        fn execute(&self) {
            handle_http_auth_on_ui(
                self.callback.clone(),
                self.origin.clone(),
                self.host.clone(),
                self.port,
                self.realm.clone(),
                self.scheme.clone(),
                self.is_proxy,
                self.tab_id,
            );
        }
    }
}

// ── KeyboardHandler ───────────────────────────────────────────────

cef::wrap_keyboard_handler! {
    pub struct BrowserKeyboardHandler {}

    impl KeyboardHandler {
        fn on_pre_key_event(
            &self,
            browser: Option<&mut cef::Browser>,
            event: Option<&cef::KeyEvent>,
            _os_event: Option<&mut cef::sys::XEvent>,
            _is_keyboard_shortcut: Option<&mut ::std::os::raw::c_int>,
        ) -> ::std::os::raw::c_int {
            let (Some(browser), Some(event)) = (browser, event) else {
                return 0;
            };
            if event.focus_on_editable_field == 0 || event.type_ != KeyEventType::RAWKEYDOWN {
                return 0;
            }
            let vk = event.windows_key_code.max(0) as u32;
            let Some(binding) = crate::cef::emacs_keys::lookup(vk, event.modifiers) else {
                return 0;
            };
            let Some(host) = browser.host() else {
                return 0;
            };
            if !crate::cef::emacs_keys::dispatch_keydown(&host, binding, event.modifiers) {
                return 0;
            }
            let state = cef_state();
            state.emacs_intercepted.set(Some((browser.identifier(), vk)));
            1
        }
    }
}

cef::wrap_client! {
    pub struct BrowserClient {
        pub render_handler: cef::RenderHandler,
        pub life_span_handler: cef::LifeSpanHandler,
        pub display_handler: cef::DisplayHandler,
        pub load_handler: cef::LoadHandler,
        pub download_handler: cef::DownloadHandler,
        pub request_handler: cef::RequestHandler,
        pub context_menu_handler: cef::ContextMenuHandler,
        pub permission_handler: cef::PermissionHandler,
        pub jsdialog_handler: cef::JsdialogHandler,
        pub dialog_handler: cef::DialogHandler,
        pub find_handler: cef::FindHandler,
        pub keyboard_handler: cef::KeyboardHandler,
    }

    impl Client {
        fn render_handler(&self) -> Option<cef::RenderHandler> {
            Some(self.render_handler.clone())
        }

        fn on_process_message_received(
            &self,
            browser: Option<&mut cef::Browser>,
            frame: Option<&mut cef::Frame>,
            _source_process: cef::ProcessId,
            message: Option<&mut cef::ProcessMessage>,
        ) -> ::std::os::raw::c_int {
            let (Some(browser), Some(frame), Some(message)) = (browser, frame, message) else {
                return 0;
            };
            use cef::{ImplListValue, ImplProcessMessage};
            let name = cef::CefString::from(&message.name()).to_string();
            let raw = || {
                message
                    .argument_list()
                    .map(|a| cef_string_userfree_display(&a.string(0)))
                    .unwrap_or_default()
            };
            if name == VIDEOS_POST {
                handle_videos_post(browser, frame, &raw());
                return 1;
            }
            #[cfg(feature = "vault")]
            if name == VAULT_POST {
                handle_vault_post(browser, frame, &raw());
                return 1;
            }
            0
        }

        fn life_span_handler(&self) -> Option<cef::LifeSpanHandler> {
            Some(self.life_span_handler.clone())
        }

        fn display_handler(&self) -> Option<cef::DisplayHandler> {
            Some(self.display_handler.clone())
        }

        fn load_handler(&self) -> Option<cef::LoadHandler> {
            Some(self.load_handler.clone())
        }

        fn download_handler(&self) -> Option<cef::DownloadHandler> {
            Some(self.download_handler.clone())
        }

        fn request_handler(&self) -> Option<cef::RequestHandler> {
            Some(self.request_handler.clone())
        }

        fn context_menu_handler(&self) -> Option<cef::ContextMenuHandler> {
            Some(self.context_menu_handler.clone())
        }

        fn permission_handler(&self) -> Option<cef::PermissionHandler> {
            Some(self.permission_handler.clone())
        }

        fn jsdialog_handler(&self) -> Option<cef::JsdialogHandler> {
            Some(self.jsdialog_handler.clone())
        }

        fn dialog_handler(&self) -> Option<cef::DialogHandler> {
            Some(self.dialog_handler.clone())
        }

        fn find_handler(&self) -> Option<cef::FindHandler> {
            Some(self.find_handler.clone())
        }

        fn keyboard_handler(&self) -> Option<cef::KeyboardHandler> {
            Some(self.keyboard_handler.clone())
        }
    }
}

// ── Cmd drain (posted immediately from the waiter thread) ─────────

fn cmd_waiter(
    rx: Receiver<Cmd<CefEngine>>,
    pending: Arc<Mutex<Vec<Cmd<CefEngine>>>>,
    drain_posted: Arc<AtomicBool>,
) {
    loop {
        let first = match rx.recv() {
            Ok(c) => c,
            Err(_) => {
                pending.lock().unwrap().push(Cmd::Quit);
                post_drain(&drain_posted);
                break;
            }
        };
        {
            let mut g = pending.lock().unwrap();
            g.push(first);
            while let Ok(c) = rx.try_recv() {
                g.push(c);
            }
        }
        post_drain(&drain_posted);
    }
}

/// A CEF callback changed tab url / title / loading. Flush the snapshot on
/// the next drain, and post one: an idle chrome (sola-design after a reload)
/// sends no commands, and the snapshot only rebuilds after a drain.
fn mark_snapshot_dirty(state: &CefThreadState) {
    state.snapshot_dirty.set(true);
    post_drain(&state.drain_posted);
}

fn post_drain(drain_posted: &AtomicBool) {
    if drain_posted
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
        .is_ok()
    {
        let mut task = CmdDrainTask::new();
        let _ = cef::post_task(
            cef::ThreadId::from(cef::sys::cef_thread_id_t::TID_UI),
            Some(&mut task),
        );
    }
}

fn publish_view_paint(
    state: &CefThreadState,
    tab: &CefTabState,
    src: &[u8],
    w: u32,
    h: u32,
    dirty: Vec<DirtyRect>,
) {
    let (mut bytes, complete) = take_view_dst(tab, w, h);
    let full = paint::is_full_damage(&dirty, w, h);
    // A board's damage, cut down to the tiles that changed: CEF reports
    // the bounds of all of it (two spinners → most of the page), and a
    // board's damage crosses the frame socket as a patch.
    let board = tab.board.get().is_some();
    let mut unchanged = false;
    let dirty = if board && complete && !full {
        let tiles = paint::changed_tiles(&bytes, src, w, h, &dirty);
        unchanged = tiles.is_empty();
        if unchanged { dirty } else { tiles }
    } else {
        dirty
    };
    paint::apply_paint(&mut bytes, src, w, h, &dirty, complete);
    // Incomplete dest is a full blit of CEF's buffer — swizzle the whole
    // region, not just `dirty` (ARGB holes otherwise).
    let swizzle: &[DirtyRect] = if complete { &dirty } else { &[] };
    paint::ensure_bgra_dirty(&mut bytes, w, h, swizzle);
    let dirty = composite_popup(tab, &mut bytes, w, h, dirty);
    let pixels = Arc::new(bytes);
    state.osr.note_paint(
        full,
        !complete,
        crate::cef::osr_telem::dirty_px(&dirty, w, h),
    );
    tracing::trace!(w, h, dirty = dirty.len(), ?tab.id, "CEF on_paint VIEW");
    let frame = CefFrame {
        pixels,
        width: w,
        height: h,
        dirty,
        drag: false,
        view: board_tag(tab),
        board: tab.board.get().is_some(),
        patch: false,
    };
    *tab.last_frame.borrow_mut() = Some(frame.clone());
    if unchanged {
        // CEF repainted the same pixels: nothing to send.
        return;
    }
    if drag_has_ghost(state) {
        publish_drag_overlay_on(state, tab, OverlayDamage::View(&frame.dirty));
        return;
    }
    if state.frames.push(TaggedFrame {
        tab_id: tab.id,
        frame,
    }) {
        state.osr.note_mailbox_drop();
    }
}

/// Prefer uniquely unwrapping the previous complete last_frame so partial
/// dirty copies are valid. Shared last_frame (mailbox still holds it) is
/// stashed for later recycle — never published as the ring's latest, or
/// `try_unwrap` fails every paint. Any other dest is incomplete.
fn take_view_dst(tab: &CefTabState, w: u32, h: u32) -> (Vec<u8>, bool) {
    let need = (w as usize).saturating_mul(h as usize).saturating_mul(4);
    let prev = tab.last_frame.borrow_mut().take();
    if let Some(frame) = prev {
        match Arc::try_unwrap(frame.pixels) {
            Ok(mut v) => {
                if v.len() == need {
                    return (v, true);
                }
                v.resize(need, 0);
                return (v, false);
            }
            Err(arc) => tab.paint_bufs.borrow_mut().stash(arc),
        }
    }
    let (v, _) = tab.paint_bufs.borrow_mut().take_recycled(need);
    (v, false)
}

fn drag_has_ghost(state: &CefThreadState) -> bool {
    state
        .osr_drag
        .borrow()
        .as_ref()
        .is_some_and(|d| d.ghost.is_some())
}

fn publish_popup_paint(
    state: &CefThreadState,
    tab: &CefTabState,
    src: &[u8],
    w: u32,
    h: u32,
    dirty: Vec<DirtyRect>,
) {
    {
        let mut popup = tab.popup.borrow_mut();
        popup.visible = true;
        if popup.w == 0 {
            popup.w = w;
        }
        if popup.h == 0 {
            popup.h = h;
        }
        let complete =
            popup.pixels.len() == (w as usize) * (h as usize) * 4 && popup.w == w && popup.h == h;
        paint::apply_paint(&mut popup.pixels, src, w, h, &dirty, complete);
        let swizzle: &[DirtyRect] = if complete { &dirty } else { &[] };
        paint::ensure_bgra_dirty(&mut popup.pixels, w, h, swizzle);
        popup.w = w;
        popup.h = h;
    }
    let Some(view) = tab.last_frame.borrow().clone() else {
        tracing::debug!(?tab.id, w, h, "PET_POPUP before first VIEW — waiting");
        return;
    };
    let need = (view.width as usize) * (view.height as usize) * 4;
    let mut bytes = tab.paint_bufs.borrow_mut().take(need);
    if view.pixels.len() == need {
        bytes.copy_from_slice(&view.pixels);
    } else {
        bytes.clear();
        bytes.resize(need, 0);
        let n = view.pixels.len().min(need);
        bytes[..n].copy_from_slice(&view.pixels[..n]);
    }
    let dirty = composite_popup(tab, &mut bytes, view.width, view.height, Vec::new());
    let pixels = Arc::new(bytes);
    tracing::debug!(
        view_w = view.width,
        view_h = view.height,
        popup_w = w,
        popup_h = h,
        ?tab.id,
        "CEF on_paint POPUP"
    );
    let frame = CefFrame {
        pixels,
        width: view.width,
        height: view.height,
        dirty,
        drag: false,
        view: board_tag(tab),
        board: tab.board.get().is_some(),
        patch: false,
    };
    *tab.last_frame.borrow_mut() = Some(frame.clone());
    state.frames.push(TaggedFrame {
        tab_id: tab.id,
        frame,
    });
}

fn composite_popup(
    tab: &CefTabState,
    bytes: &mut [u8],
    view_w: u32,
    view_h: u32,
    mut dirty: Vec<DirtyRect>,
) -> Vec<DirtyRect> {
    let popup = tab.popup.borrow();
    if !popup.visible || popup.pixels.is_empty() || popup.w == 0 || popup.h == 0 {
        return dirty;
    }
    paint::blit_overlay(
        bytes,
        view_w,
        view_h,
        &popup.pixels,
        popup.w,
        popup.h,
        popup.x,
        popup.y,
    );
    if let Some(r) = paint::overlay_dirty(popup.x, popup.y, popup.w, popup.h, view_w, view_h) {
        dirty.push(r);
    }
    dirty
}

fn dirty_from_cef(rects: Option<&[cef::Rect]>, width: u32, height: u32) -> Vec<DirtyRect> {
    let Some(rects) = rects else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(rects.len());
    for r in rects {
        if r.width <= 0 || r.height <= 0 {
            continue;
        }
        let x = r.x.max(0) as u32;
        let y = r.y.max(0) as u32;
        let w = r.width as u32;
        let h = r.height as u32;
        if x == 0 && y == 0 && w >= width && h >= height {
            return Vec::new();
        }
        out.push(DirtyRect { x, y, w, h });
    }
    out
}

fn set_host_hidden(host: &cef::BrowserHost, hidden: bool) {
    host.set_focus(if hidden { 0 } else { 1 });
    host.was_hidden(if hidden { 1 } else { 0 });
    host.set_windowless_frame_rate(if hidden { 1 } else { 60 });
}

thread_local! {
    static AGENT_REVEALED: std::cell::Cell<i32> = const { std::cell::Cell::new(0) };
}

/// Show a background tab for CDP mouse/keyboard without switching chrome's
/// seat. `on_paint` still drops non-active frames, so the user does not see it.
pub(super) fn reveal_agent_tab(browser_id: i32) {
    let state = cef_state();
    let Some(tab_id) = tab_id_by_browser_id(&state, browser_id) else {
        return;
    };
    let on_screen = tab_state_by_id(&state, tab_id).is_some_and(|t| t.shown.get());
    if on_screen && state.is_front.get() {
        return;
    }
    if let Some(host) = host_for_browser_id(browser_id) {
        host.was_hidden(0);
        host.set_focus(1);
        host.was_resized();
    }
    AGENT_REVEALED.with(|c| c.set(browser_id));
}

pub(super) fn conceal_agent_tab() {
    let bid = AGENT_REVEALED.with(|c| c.replace(0));
    if bid == 0 {
        return;
    }
    let state = cef_state();
    let shown_page = tab_id_by_browser_id(&state, bid)
        .and_then(|id| tab_state_by_id(&state, id).map(|t| t.shown.get()))
        .unwrap_or(false);
    if (shown_page && state.is_front.get()) || is_board_browser(&state, bid) {
        return;
    }
    if let Some(host) = host_for_browser_id(bid) {
        set_host_hidden(&host, true);
    }
    // The reveal took focus: give it back to the active tab, if on screen.
    if state.is_front.get() {
        if let Some(tab) = active_tab(&state).filter(|t| t.shown.get()) {
            if let Some(host) = tab.browser.host() {
                set_host_hidden(&host, false);
            }
        }
    }
}

pub(super) fn agent_load_url(browser_id: i32, url: &str) {
    let state = cef_state();
    for_tab_by_browser_id(&state, browser_id, |tab| {
        dispatch_nav(&tab.browser, NavCmd::LoadUrl(url.to_string()));
    });
}

cef::wrap_task! {
    pub struct CmdDrainTask {}

    impl Task {
        fn execute(&self) {
            let state = cef_state();
            state.drain_posted.store(false, Ordering::Release);
            let cmds = std::mem::take(&mut *state.pending_cmds.lock().unwrap());
            let mut keep_running = true;
            for cmd in cmds {
                if !process_cmd(&state, cmd) {
                    keep_running = false;
                    break;
                }
            }
            if state.snapshot_dirty.replace(false) {
                rebuild_snapshot(&state);
            }
            if !keep_running {
                return;
            }
            // Cmds that landed while we ran: one more drain.
            if !state.pending_cmds.lock().unwrap().is_empty() {
                post_drain(&state.drain_posted);
            }
        }
    }
}

cef::wrap_task! {
    pub struct DevToolsOpenTask {}

    impl Task {
        fn execute(&self) {
            let state = cef_state();
            let jobs = std::mem::take(&mut *state.devtools_jobs.lock().unwrap());
            for job in jobs {
                create_devtools_browser(&state, job);
            }
        }
    }
}

cef::wrap_task! {
    pub struct CookieFlushTask {}

    impl Task {
        fn execute(&self) {
            let state = cef_state();
            if state.shutting_down.get() {
                return;
            }
            flush_all_cookie_stores(&state);
            let mut next = CookieFlushTask::new();
            cef::post_delayed_task(
                cef::ThreadId::from(cef::sys::cef_thread_id_t::TID_UI),
                Some(&mut next),
                10_000,
            );
        }
    }
}

/// Process one Cmd from the main channel. Returns `false` for Quit
/// (caller stops the pump); `true` otherwise. `Cmd::Input` carries
/// CEF-native input (`engine::InputEvent`) and is dispatched to the
/// active tab here — no side-channel.
fn process_cmd(state: &CefThreadState, cmd: Cmd<CefEngine>) -> bool {
    match cmd {
        Cmd::Target { tab, cmd } => {
            let outer = state.target.replace(Some(tab));
            let keep = process_cmd(state, *cmd);
            state.target.set(outer);
            return keep;
        }
        Cmd::ShowPage { id, shown } => show_page(state, id, shown),
        Cmd::AppSite { id, start } => {
            if let Some(tab) = tab_state_by_id(state, id) {
                tab.app_site.replace(Some(start));
            }
        }
        Cmd::ColorScheme { light } => {
            state.light.set(Some(light));
            for tab in state.tabs.borrow().iter() {
                if let Some(host) = tab.browser.host() {
                    emulate_color_scheme(&host, light);
                }
            }
            tracing::info!(light, "color scheme");
        }
        Cmd::Resize { width, height, .. } if state.target.get().is_some() => {
            if let Some(id) = state.target.get() {
                resize_page(state, id, width, height);
            }
        }
        Cmd::Resize {
            width,
            height,
            scale: _,
        } => {
            let prev = *state.size.lock().unwrap();
            if prev == (width, height) {
                // Same widget size — do not was_resized/invalidate. A
                // no-op resize after profile switch was discarding the
                // parked compositor so tabs looked like they reloaded.
            } else {
                *state.size.lock().unwrap() = (width, height);
                // Keep last_frames (even if stale size). Chrome will not
                // display a mismatch; wiping here is what made every
                // tab switch wait on a fresh CEF paint.
                // Parked helpers only store the size — was_resized would
                // wake a hidden compositor for a profile we are not showing.
                if state.is_front.get() {
                    if let Some(tab) = active_tab(state) {
                        if let Some(host) = tab.browser.host() {
                            host.was_resized();
                        }
                    }
                }
            }
        }
        Cmd::SetFront(front) => {
            set_front(state, front);
        }
        Cmd::Input(ev) => {
            // CEF-native input (engine::InputEvent: integer pixels,
            // Windows VK codes), delivered on the normal Cmd channel and
            // dispatched to the active tab's browser host.
            if let Some(tab) = active_tab(state) {
                if let Some(host) = tab.browser.host() {
                    dispatch_input(state, tab.browser_id, &host, ev);
                }
            }
        }
        Cmd::Focus(focused) => {
            if focused {
                state.devtools_focused.set(false);
                if let Some(dt) = state.devtools.borrow().as_ref() {
                    if let Some(host) = dt.tab.browser.host() {
                        host.set_focus(0);
                    }
                }
            }
            if let Some(tab) = active_tab(state) {
                if let Some(host) = tab.browser.host() {
                    host.set_focus(if focused { 1 } else { 0 });
                    // Caret / placeholder animation only dirty-rects after
                    // Chromium notices focus. Force a VIEW paint so the
                    // first blink is not stuck off until the next page
                    // change.
                    if focused {
                        host.invalidate(cef::PaintElementType::VIEW);
                    }
                }
            }
        }
        Cmd::Nav(nav) => {
            if let Some(tab) = active_tab(state) {
                dispatch_nav(&tab.browser, nav);
            }
        }
        Cmd::Edit(edit) => {
            let browser = if state.devtools_focused.get() {
                state
                    .devtools
                    .borrow()
                    .as_ref()
                    .map(|d| d.tab.browser.clone())
            } else {
                active_tab(state).map(|t| t.browser.clone())
            };
            if let Some(browser) = browser {
                // The frame with the keys, as Chromium's own shortcuts: a
                // terminal or editor in an iframe (CloudShell) is not main.
                if let Some(frame) = browser.focused_frame().or_else(|| browser.main_frame()) {
                    use crate::engine::EditCmd;
                    match edit {
                        EditCmd::Copy => frame.copy(),
                        EditCmd::Cut => frame.cut(),
                        EditCmd::Paste => frame.paste(),
                        EditCmd::SelectAll => frame.select_all(),
                        EditCmd::Undo => frame.undo(),
                        EditCmd::Redo => frame.redo(),
                    }
                }
            }
        }
        Cmd::PasteText(text) => {
            // Chrome already read the Wayland clipboard. Insert once in the
            // focused field — `eval_js_all_frames` would triple-paste when
            // main == focused == identifier list.
            let browser = if state.devtools_focused.get() {
                state
                    .devtools
                    .borrow()
                    .as_ref()
                    .map(|d| d.tab.browser.clone())
            } else {
                active_tab(state).map(|t| t.browser.clone())
            };
            if let Some(browser) = browser {
                let script = crate::paste_js::paste_into_focused_script(&text);
                eval_js_focused(&browser, &script);
            }
        }
        Cmd::PasteImage {
            mime,
            filename,
            bytes,
        } => {
            if let Some(tab) = active_tab(state) {
                let script = crate::paste_js::paste_image_script(&mime, &filename, &bytes);
                eval_js_focused(&tab.browser, &script);
            }
        }
        Cmd::NotifyPermission { prompt_id, granted } => {
            // Overlay persist lands in media.json before this cmd; keep
            // Chromium MEDIASTREAM_* in lockstep so permissions.query
            // matches our Allow / Block.
            apply_stored_media_content_settings();
            let cb = state.pending_permission.borrow_mut().remove(&prompt_id);
            if let Some(cb) = cb {
                cb.cont(if granted {
                    cef::PermissionRequestResult::ACCEPT
                } else {
                    cef::PermissionRequestResult::DENY
                });
            }
        }
        Cmd::MediaPermission { req_id, granted } => {
            apply_stored_media_content_settings();
            let pending = state.pending_media.borrow_mut().remove(&req_id);
            if let Some((cb, bits)) = pending {
                if granted {
                    cb.cont(bits);
                } else {
                    cb.cancel();
                }
            }
        }
        Cmd::JsDialog { id, success, input } => {
            // Drop the RefCell borrow before Continue — CEF re-enters
            // OnResetDialogState, which also mutates this map.
            let cb = state.pending_js_dialog.borrow_mut().remove(&id);
            if let Some((cb, _)) = cb {
                tracing::info!(id, success, "js dialog continue");
                continue_js_dialog(&cb, success, &input);
            } else {
                tracing::warn!(id, success, "js dialog continue: no pending callback");
            }
        }
        Cmd::FileDialog { id, paths } => {
            let cb = state.pending_file_dialog.borrow_mut().remove(&id);
            match (cb, paths) {
                (Some(cb), Some(paths)) => {
                    tracing::info!(id, files = paths.len(), "file dialog chosen");
                    let mut list = cef::CefStringList::new();
                    for p in &paths {
                        list.append(p);
                    }
                    cb.cont(Some(&mut list));
                }
                (Some(cb), None) => {
                    tracing::info!(id, "file dialog cancelled");
                    cb.cancel();
                }
                (None, _) => tracing::warn!(id, "file dialog answer: no pending callback"),
            }
        }
        Cmd::HttpAuth {
            id,
            success,
            username,
            password,
        } => {
            let pending = state.pending_http_auth.borrow_mut().remove(&id);
            if let Some((cb, key)) = pending {
                if success {
                    let profile = state.live_profile_id.borrow().clone();
                    if !profile.is_empty() {
                        crate::http_auth::save(&profile, &key, &username, &password);
                    }
                    state.http_auth_offered.borrow_mut().insert(key);
                    continue_http_auth(&cb, &username, &password);
                } else {
                    cb.cancel();
                }
            } else {
                tracing::warn!(id, success, "http-auth continue: no pending callback");
            }
        }
        Cmd::Find {
            text,
            forward,
            next,
        } => {
            if let Some(tab) = active_tab(state) {
                if let Some(host) = tab.browser.host() {
                    let needle: cef::CefString = text.as_str().into();
                    host.find(Some(&needle), forward as _, 0, next as _);
                }
            }
        }
        Cmd::StopFind { clear } => {
            if let Some(tab) = active_tab(state) {
                if let Some(host) = tab.browser.host() {
                    host.stop_finding(clear as _);
                }
            }
        }
        Cmd::EvaluateJsIn { scope, script } => {
            if let Some(tab) = active_tab(state) {
                eval_js_scoped(&tab.browser, &scope, &script);
            }
        }
        Cmd::EvaluateJs(script) => {
            if let Some(tab) = active_tab(state) {
                // ⌘-click hit-test walks iframes itself — run once in main.
                // Vault / WebAuthn still need every frame (Google iframe).
                if script.contains(crate::paste_js::LINK_HIT_PREFIX) {
                    eval_js_main(&tab.browser, &script);
                } else {
                    eval_js_all_frames(&tab.browser, &script);
                }
            }
        }
        Cmd::OpenTab { id, url, title } => {
            let next = id.0.saturating_add(1);
            if next > state.next_id.load(std::sync::atomic::Ordering::Relaxed) {
                state
                    .next_id
                    .store(next, std::sync::atomic::Ordering::Relaxed);
            }
            open_tab(state, id, url, title);
        }
        Cmd::CloseTab(id) => {
            close_tab(state, id);
        }
        Cmd::SetActiveTab(id) => {
            activate_tab(state, id);
        }
        Cmd::OpenBoard {
            id,
            url,
            title,
            size,
        } => {
            let next = id.0.saturating_add(1);
            if next > state.next_id.load(std::sync::atomic::Ordering::Relaxed) {
                state
                    .next_id
                    .store(next, std::sync::atomic::Ordering::Relaxed);
            }
            state.pending_board.set(Some(BoardView::new(size)));
            open_tab(state, id, url, title);
            state.pending_board.set(None);
        }
        Cmd::SetBoard { id, size } => {
            set_board(state, id, size);
        }
        Cmd::BoardDetail { id, seq, detail } => {
            set_board_detail(state, id, seq, detail);
        }
        Cmd::BoardInput { id, input } => {
            let target = tab_state_by_id(state, id)
                .and_then(|t| Some((t.browser_id, t.browser.host()?, t.board.get()?)));
            if let Some((bid, host, board)) = target {
                dispatch_input(state, bid, &host, board_input(input, board));
            }
        }
        Cmd::BoardFocus { id, focused } => {
            let host = tab_state_by_id(state, id).and_then(|t| t.browser.host());
            if let Some(host) = host {
                host.set_focus(if focused { 1 } else { 0 });
                if focused {
                    host.invalidate(cef::PaintElementType::VIEW);
                }
            }
        }
        Cmd::BoardRepaint { id } => {
            // A whole repaint: the frame socket sends it whole, not a patch.
            if let Some(host) = tab_state_by_id(state, id).and_then(|t| t.browser.host()) {
                host.invalidate(cef::PaintElementType::VIEW);
            }
        }
        Cmd::BoardPace { id, pace } => {
            set_board_pace(state, id, pace);
        }
        Cmd::ShowDevTools {
            panel,
            inspect_x,
            inspect_y,
        } => {
            open_dev_tools(state, &panel, inspect_x, inspect_y);
        }
        Cmd::ResizeDevTools {
            width,
            height,
            scale: _,
        } => {
            let prev = *state.devtools_size.lock().unwrap();
            if prev != (width, height) {
                *state.devtools_size.lock().unwrap() = (width.max(1), height.max(1));
                if state.is_front.get() {
                    if let Some(dt) = state.devtools.borrow().as_ref() {
                        if let Some(host) = dt.tab.browser.host() {
                            host.was_resized();
                            host.invalidate(cef::PaintElementType::VIEW);
                        }
                    }
                }
            }
        }
        Cmd::DevToolsInput(ev) => {
            if let Some(dt) = state.devtools.borrow().as_ref() {
                if let Some(host) = dt.tab.browser.host() {
                    dispatch_input(state, dt.tab.browser_id, &host, ev);
                }
            }
        }
        Cmd::DevToolsFocus(focused) => {
            state.devtools_focused.set(focused);
            if let Some(dt) = state.devtools.borrow().as_ref() {
                if let Some(host) = dt.tab.browser.host() {
                    host.set_focus(if focused { 1 } else { 0 });
                    if focused {
                        host.invalidate(cef::PaintElementType::VIEW);
                    }
                }
            }
            if focused {
                if let Some(tab) = active_tab(state) {
                    if let Some(host) = tab.browser.host() {
                        host.set_focus(0);
                    }
                }
            }
        }
        Cmd::CloseDevTools => {
            close_devtools_session(state);
        }
        // The router unwraps these; run the inner command if one arrives.
        Cmd::InProfile { cmd, .. } => return process_cmd(state, *cmd),
        Cmd::DropParkedProfile { profile_id } => {
            drop_parked_profile(state, &profile_id);
        }
        Cmd::CancelDownload { id, .. } => {
            if let Some(cb) = state.download_cbs.borrow_mut().remove(&id) {
                use cef::ImplDownloadItemCallback;
                cb.cancel();
            }
        }
        Cmd::Agent(req) => handle_agent_cmd(state, req),
        Cmd::HelperDied { .. } => {}
        Cmd::Quit => {
            state.shutting_down.set(true);
            // Close browsers first so network/cookie backends settle,
            // then flush every profile store (live + parked + global).
            hide_all_tabs(state);
            {
                let tabs = std::mem::take(&mut *state.tabs.borrow_mut());
                for t in tabs {
                    if let Some(host) = t.browser.host() {
                        host.close_browser(1);
                    }
                }
            }
            {
                let parked = std::mem::take(&mut *state.parked.borrow_mut());
                for (_id, park) in parked {
                    destroy_parked(park);
                }
            }
            flush_all_cookie_stores(state);
            *state.request_context.borrow_mut() = None;
            cef::quit_message_loop();
            return false;
        }
        // CEF uses CPU OSR (memcpy in on_paint) — no buffer recycle token.
        Cmd::Release { .. } | Cmd::FrameDone { .. } => {}
    }
    true
}

/// Borrowed lookup of the active tab. Returns `None` if the
/// active id doesn't match any open tab — e.g. between
/// SetActiveTab on the iced side and the corresponding cmd
/// landing on the worker.
/// The tab commands act on: a [`Cmd::Target`]'s tab while one runs, else
/// the active tab.
fn active_tab(state: &CefThreadState) -> Option<std::cell::Ref<'_, CefTabState>> {
    tab_state_by_id(state, state.target.get().unwrap_or(state.active.get()))
}

/// A page's view size: its own (a window per page), else the shared one.
fn page_size(state: &CefThreadState, tab: &CefTabState) -> (u32, u32) {
    tab.own_size
        .get()
        .unwrap_or_else(|| *state.size.lock().unwrap())
}

/// Does this tab paint: active, a board, or a shown page window?
fn paints(state: &CefThreadState, tab: &CefTabState) -> bool {
    state.active.get() == tab.id || tab.board.get().is_some() || tab.shown.get()
}

/// A page window's size changed: the page takes its own size from now on.
fn resize_page(state: &CefThreadState, id: TabId, width: u32, height: u32) {
    let Some(tab) = tab_state_by_id(state, id) else {
        return;
    };
    // The same size again: the window got a frame at another size (a
    // stale paint), so repaint it whole at this one.
    let again = tab.own_size.replace(Some((width, height))) == Some((width, height));
    tracing::debug!(?id, width, height, again, "page window size");
    if state.is_front.get() && paints(state, &tab) {
        if let Some(host) = tab.browser.host() {
            host.was_resized();
            if again {
                host.invalidate(cef::PaintElementType::VIEW);
            }
        }
        watch_page_size(&tab);
    }
}

/// How long a page window waits for a frame at its size before the page
/// is nudged, and how many nudges it gets.
const SIZE_CHECK_MS: i64 = 300;
const SIZE_CHECK_TRIES: u32 = 3;

/// Check, in a moment, that page `tab` painted at its window's size.
fn watch_page_size(tab: &CefTabState) {
    let seq = tab.size_seq.get() + 1;
    tab.size_seq.set(seq);
    schedule_size_check(tab.id, seq, 1);
}

fn schedule_size_check(id: TabId, seq: u64, attempt: u32) {
    let mut task = PageSizeCheckTask::new(id.0, seq, attempt);
    cef::post_delayed_task(
        cef::ThreadId::from(cef::sys::cef_thread_id_t::TID_UI),
        Some(&mut task),
        SIZE_CHECK_MS,
    );
}

cef::wrap_task! {
    pub struct PageSizeCheckTask {
        tab: u64,
        seq: u64,
        attempt: u32,
    }

    impl Task {
        fn execute(&self) {
            check_page_size(&cef_state(), TabId(self.tab), self.seq, self.attempt);
        }
    }
}

/// A page window resized (or shown) and still without a frame at its size.
/// Resized several times in a row — a new window's default size, then its
/// zone — CEF can be left with no frame at the last size, and a page that
/// has stopped painting stays dark: `was_resized` and `invalidate` only
/// re-capture the old picture. Hiding and showing the page has its
/// renderer draw a new frame, at the size it has now.
fn check_page_size(state: &CefThreadState, id: TabId, seq: u64, attempt: u32) {
    let Some(tab) = tab_state_by_id(state, id) else {
        return;
    };
    if tab.size_seq.get() != seq
        || tab.board.get().is_some()
        || !state.is_front.get()
        || !paints(state, &tab)
    {
        return;
    }
    // A page that has not painted yet is still loading: its first frame
    // comes at the size it has.
    let want = page_size(state, &tab);
    let Some(got) = tab.last_frame.borrow().as_ref().map(|f| (f.width, f.height)) else {
        return;
    };
    if got.0.abs_diff(want.0) <= 1 && got.1.abs_diff(want.1) <= 1 {
        return;
    }
    let Some(host) = tab.browser.host() else {
        return;
    };
    tracing::info!(?id, ?got, ?want, attempt, "page has no frame at its window's size — nudging it");
    host.was_hidden(1);
    host.was_hidden(0);
    host.was_resized();
    host.invalidate(cef::PaintElementType::VIEW);
    if attempt < SIZE_CHECK_TRIES {
        schedule_size_check(id, seq, attempt + 1);
    }
}

/// A page window went on or off screen. A shown page paints whether or not
/// it is active; one off screen rests, the active tab too: hidden, CEF
/// slows it to a frame a second and Chromium pauses its silent videos.
fn show_page(state: &CefThreadState, id: TabId, shown: bool) {
    let Some(tab) = tab_state_by_id(state, id) else {
        return;
    };
    if tab.shown.replace(shown) == shown || tab.board.get().is_some() {
        return;
    }
    if !state.is_front.get() {
        return;
    }
    let visible = shown;
    tracing::debug!(?id, shown, size = ?tab.own_size.get(), "page shown");
    let Some(host) = tab.browser.host() else {
        return;
    };
    set_host_hidden(&host, !visible);
    if shown {
        // Instant content when the last composite still fits.
        let want = page_size(state, &tab);
        let replayed = tab.last_frame.borrow().clone().is_some_and(|mut frame| {
            let ok = frame.width.abs_diff(want.0) <= 1 && frame.height.abs_diff(want.1) <= 1;
            if ok {
                frame.dirty.clear();
                frame.drag = false;
                state.frames.push(TaggedFrame { tab_id: id, frame });
            }
            ok
        });
        if !replayed {
            host.was_resized();
            watch_page_size(&tab);
        }
        host.invalidate(cef::PaintElementType::VIEW);
    }
}

pub(super) fn host_for_browser_id(browser_id: i32) -> Option<cef::BrowserHost> {
    let state = cef_state();
    let tabs = state.tabs.borrow();
    tabs.iter()
        .find(|t| t.browser_id == browser_id)
        .and_then(|t| t.browser.host())
}

fn handle_agent_cmd(state: &CefThreadState, req: crate::agent::AgentRequest) {
    let tab_id = TabId(req.tab);
    let Some(tab) = tab_state_by_id(state, tab_id) else {
        if let Some(tx) = &state.ipc_events {
            let _ = tx.send(crate::cef::ipc::FromEngine::Agent(
                crate::agent::AgentReply::fail(req.id, req.tab, "unknown tab"),
            ));
        }
        return;
    };
    match &req.op {
        crate::agent::AgentOp::Nav(nav) => {
            dispatch_nav(&tab.browser, nav.clone());
            if let Some(tx) = &state.ipc_events {
                let _ = tx.send(crate::cef::ipc::FromEngine::Agent(
                    crate::agent::AgentReply {
                        id: req.id,
                        tab: req.tab,
                        ok: true,
                        error: None,
                        yaml: None,
                        refs: Vec::new(),
                        url: None,
                        title: None,
                        focused: None,
                        dialog_open: false,
                        json: false,
                        path: None,
                        ready: None,
                        data: None,
                    },
                ));
            }
        }
        crate::agent::AgentOp::FindPage {
            text,
            forward,
            next,
        } => {
            if let Some(host) = tab.browser.host() {
                let needle: cef::CefString = text.as_str().into();
                host.find(Some(&needle), *forward as _, 0, *next as _);
            }
            if let Some(tx) = &state.ipc_events {
                let _ = tx.send(crate::cef::ipc::FromEngine::Agent(
                    crate::agent::AgentReply {
                        id: req.id,
                        tab: req.tab,
                        ok: true,
                        error: None,
                        yaml: None,
                        refs: Vec::new(),
                        url: None,
                        title: None,
                        focused: None,
                        dialog_open: false,
                        json: false,
                        path: None,
                        ready: None,
                        data: None,
                    },
                ));
            }
        }
        _ => {
            // Board tabs paint at their pace (the app wakes one before it
            // asks); revealing one would also take focus.
            let needs_show = tab.board.get().is_none()
                && !matches!(
                    req.op,
                    crate::agent::AgentOp::Snapshot { .. }
                        | crate::agent::AgentOp::ReadyState
                        | crate::agent::AgentOp::Eval { .. }
                );
            let browser_id = tab.browser_id;
            let host = tab.browser.host();
            drop(tab);
            if needs_show {
                reveal_agent_tab(browser_id);
            }
            if let Some(host) = host {
                crate::cef::agent::begin(&host, browser_id, req);
            } else if let Some(tx) = &state.ipc_events {
                let _ = tx.send(crate::cef::ipc::FromEngine::Agent(
                    crate::agent::AgentReply::fail(req.id, req.tab, "no host"),
                ));
            }
        }
    }
}

fn tab_id_by_browser_id(state: &CefThreadState, browser_id: i32) -> Option<TabId> {
    state
        .tabs
        .borrow()
        .iter()
        .find(|t| t.browser_id == browser_id)
        .map(|t| t.id)
}

fn send_favicon(tab_id: TabId, png: Vec<u8>) {
    let state = cef_state();
    if let Some(tx) = &state.ipc_events {
        let _ = tx.send(crate::cef::ipc::FromEngine::Favicon {
            tab_id: tab_id.0,
            png,
        });
    }
}

/// `CefStringList::clone()` becomes a borrowed view that `into_iter`
/// cannot read (always empty). Rebuild from the raw pointer instead.
fn cef_list_strings(list: &mut cef::CefStringList) -> Vec<String> {
    let raw: *mut cef::sys::_cef_string_list_t = list.into();
    if raw.is_null() {
        Vec::new()
    } else {
        cef::CefStringList::from(raw).into_iter().collect()
    }
}

fn forget_tab_favicon(state: &CefThreadState, tab_id: TabId) {
    state.favicon_tracker.borrow_mut().on_tab_closed(tab_id.0);
    state
        .pending_favicon
        .borrow_mut()
        .retain(|&(tid, _), _| tid != tab_id.0);
}

fn start_favicon_download(
    state: &CefThreadState,
    browser: &cef::Browser,
    tab_id: TabId,
    urls: &[String],
) {
    let page = state
        .tabs
        .borrow()
        .iter()
        .find(|t| t.id == tab_id)
        .map(|t| t.url.lock().unwrap().clone())
        .unwrap_or_default();
    let action = state
        .favicon_tracker
        .borrow_mut()
        .on_urls(tab_id.0, &page, urls, std::time::Instant::now());
    execute_favicon_action(state, browser, tab_id, action);
}

fn execute_favicon_action(
    state: &CefThreadState,
    browser: &cef::Browser,
    tab_id: TabId,
    action: crate::favicon::FaviconAction,
) {
    match action {
        crate::favicon::FaviconAction::None => {}
        crate::favicon::FaviconAction::SendPng(png) => {
            tracing::debug!(?tab_id, png = png.len(), "favicon decoded inline");
            send_favicon(tab_id, png);
        }
        crate::favicon::FaviconAction::Download { seq, url, max_size } => {
            request_favicon(state, browser, tab_id, seq, &url, max_size);
        }
    }
}

fn request_favicon(
    state: &CefThreadState,
    browser: &cef::Browser,
    tab_id: TabId,
    seq: u64,
    url: &str,
    max_size: u32,
) {
    use cef::ImplBrowserHost;
    let Some(host) = browser.host() else { return };
    if crate::favicon::is_blob_url(url) || crate::favicon::is_data_url(url) {
        tracing::debug!(?tab_id, seq, max_size, %url, "favicon download");
    } else {
        tracing::info!(?tab_id, seq, max_size, %url, "favicon download");
    }
    let url_c = cef::CefString::from(url);
    let mut cb = FaviconCallback::new(tab_id.0, seq, url.to_string());
    // 0 = no pixel cap (32px skipped many apple-touch / 180px icons);
    // SVG retry passes 64px so Blink's SVG decoder rasterizes it.
    host.download_image(Some(&url_c), 1, max_size, 0, Some(&mut cb));
    state.pending_favicon.borrow_mut().insert((tab_id.0, seq), cb);
}

fn image_png_bytes(image: &mut cef::Image) -> Option<Vec<u8>> {
    use cef::{ImplBinaryValue, ImplImage};
    if image.is_empty() != 0 {
        return None;
    }
    for scale in [1.0_f32, 2.0] {
        let mut w = 0i32;
        let mut h = 0i32;
        let Some(bin) = image.as_png(scale, 1, Some(&mut w), Some(&mut h)) else {
            continue;
        };
        let n = bin.size();
        if n == 0 || n > 256 * 1024 {
            continue;
        }
        let mut buf = vec![0u8; n];
        let written = bin.data(Some(&mut buf), 0);
        if written == 0 {
            continue;
        }
        buf.truncate(written);
        return Some(buf);
    }
    None
}

cef::wrap_download_image_callback! {
    pub struct FaviconCallback {
        tab_id: u64,
        seq: u64,
        requested_url: String,
    }

    impl DownloadImageCallback {
        fn on_download_image_finished(
            &self,
            image_url: Option<&cef::CefString>,
            http_status_code: ::std::os::raw::c_int,
            image: Option<&mut cef::Image>,
        ) {
            let state = cef_state();
            state
                .pending_favicon
                .borrow_mut()
                .remove(&(self.tab_id, self.seq));
            let png = image.and_then(image_png_bytes).unwrap_or_default();
            let url = image_url
                .map(|u| u.to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| self.requested_url.clone());
            let png_len = png.len();
            let result = state.favicon_tracker.borrow_mut().on_download_finished(
                self.tab_id,
                self.seq,
                &url,
                http_status_code,
                png,
                std::time::Instant::now(),
            );
            if crate::favicon::is_blob_url(&url) || crate::favicon::is_data_url(&url) {
                tracing::debug!(
                    tab_id = self.tab_id,
                    seq = self.seq,
                    http_status_code,
                    png = png_len,
                    "favicon download finished"
                );
            } else {
                tracing::info!(
                    tab_id = self.tab_id,
                    seq = self.seq,
                    http_status_code,
                    png = png_len,
                    "favicon download finished"
                );
            }
            if let Some(png) = result.send_png {
                send_favicon(TabId(self.tab_id), png);
            }
            if let Some((retry_seq, retry_url, max_size)) = result.retry_download {
                let browser = state
                    .tabs
                    .borrow()
                    .iter()
                    .find(|t| t.id == TabId(self.tab_id))
                    .map(|t| t.browser.clone());
                if let Some(browser) = browser {
                    request_favicon(&state, &browser, TabId(self.tab_id), retry_seq, &retry_url, max_size);
                }
                return;
            }
            if let Some((svg_url, seq_guard, expected_seq)) = result.fetch_svg {
                if let Some(tx) = state.ipc_events.clone() {
                    let tab_id = self.tab_id;
                    crate::favicon_svg::fetch(svg_url, move |png| {
                        if seq_guard.load(std::sync::atomic::Ordering::Relaxed) == expected_seq {
                            let _ = tx.send(crate::cef::ipc::FromEngine::Favicon { tab_id, png });
                        }
                    });
                }
            }
            if !matches!(result.next_action, crate::favicon::FaviconAction::None) {
                let browser = state
                    .tabs
                    .borrow()
                    .iter()
                    .find(|t| t.id == TabId(self.tab_id))
                    .map(|t| t.browser.clone());
                if let Some(browser) = browser {
                    execute_favicon_action(&state, &browser, TabId(self.tab_id), result.next_action);
                }
            }
        }
    }
}

fn osr_view_size(state: &CefThreadState, browser: Option<&cef::Browser>) -> (u32, u32) {
    if let Some(b) = browser {
        if is_devtools_browser(state, b.identifier()) {
            return *state.devtools_size.lock().unwrap();
        }
    }
    if let Some(board) = board_view(state, browser) {
        return board.surface();
    }
    if let Some(size) = browser.and_then(|b| own_view_size(state, b.identifier())) {
        return size;
    }
    *state.size.lock().unwrap()
}

/// A page window's own view size. `try_borrow`, as for [`board_view`].
fn own_view_size(state: &CefThreadState, browser_id: i32) -> Option<(u32, u32)> {
    let tabs = state.tabs.try_borrow().ok()?;
    tabs.iter()
        .find(|t| t.browser_id == browser_id)
        .and_then(|t| t.own_size.get())
}

/// Board view for this browser, if it is a sola-design artboard. `try_borrow`
/// because CEF may ask for the view rect while a tab list edit is in flight.
fn board_view(state: &CefThreadState, browser: Option<&cef::Browser>) -> Option<BoardView> {
    let bid = browser?.identifier();
    let tabs = state.tabs.try_borrow().ok()?;
    match tabs.iter().find(|t| t.browser_id == bid) {
        Some(tab) => tab.board.get(),
        // Mid-`OpenBoard`: the new browser is not in `tabs` yet.
        None => state.pending_board.get(),
    }
}

fn is_devtools_browser(state: &CefThreadState, browser_id: i32) -> bool {
    state
        .devtools
        .borrow()
        .as_ref()
        .is_some_and(|d| d.tab.browser_id == browser_id)
}

fn with_paint_tab<R>(
    state: &CefThreadState,
    browser_id: i32,
    f: impl FnOnce(&CefTabState) -> R,
) -> Option<R> {
    {
        let tabs = state.tabs.borrow();
        if let Some(t) = tabs.iter().find(|t| t.browser_id == browser_id) {
            return Some(f(t));
        }
    }
    let dt = state.devtools.borrow();
    dt.as_ref()
        .filter(|d| d.tab.browser_id == browser_id)
        .map(|d| f(&d.tab))
}

fn emit_devtools(ev: crate::engine::DevToolsEvent) {
    if let Some(tx) = &cef_state().ipc_events {
        let _ = tx.send(crate::cef::ipc::FromEngine::DevTools(ev));
    }
}

fn attach_devtools(state: &CefThreadState, browser: &cef::Browser) {
    let bid = browser.identifier();
    let inspected = state
        .pending_devtools_for
        .take()
        .or_else(|| Some(state.active.get()))
        .filter(|id| id.0 != u64::MAX)
        .unwrap_or_else(|| state.active.get());
    if inspected.0 == u64::MAX {
        tracing::warn!("ShowDevTools: inspector created with no inspected tab");
        if let Some(host) = browser.host() {
            host.close_browser(1);
        }
        return;
    }
    if let Some(old) = state.devtools.borrow_mut().take() {
        if old.tab.browser_id != bid {
            if let Some(host) = old.tab.browser.host() {
                host.close_browser(1);
            }
            emit_devtools(crate::engine::DevToolsEvent::Closed {
                tab_id: old.inspected,
            });
        }
    }
    let paint_id = mint_engine_tab_id(state);
    let tab = CefTabState {
        id: paint_id,
        browser_id: bid,
        browser: browser.clone(),
        url: Arc::new(Mutex::new(String::from("devtools://devtools"))),
        title: Arc::new(Mutex::new(String::from("DevTools"))),
        is_loading: Cell::new(false),
        can_go_back: Cell::new(false),
        can_go_forward: Cell::new(false),
        load_progress: Cell::new(0.0),
        last_frame: RefCell::new(None),
        paint_bufs: RefCell::new(PixelRing::default()),
        popup: RefCell::new(OsrPopup::default()),
        agent_obs: RefCell::new(None),
        board: Cell::new(None),
        own_size: Cell::new(None),
        shown: Cell::new(false),
        app_site: RefCell::new(None),
        size_seq: Cell::new(0),
    };
    if let Some(host) = tab.browser.host() {
        let show = inspected == state.active.get() && state.is_front.get();
        set_host_hidden(&host, !show);
        if show {
            host.was_resized();
            host.invalidate(cef::PaintElementType::VIEW);
        }
    }
    *state.devtools.borrow_mut() = Some(DevToolsSession { inspected, tab });
    emit_devtools(crate::engine::DevToolsEvent::Opened {
        tab_id: inspected,
        paint_id,
    });
    tracing::info!(
        ?inspected,
        ?paint_id,
        browser_id = bid,
        "DevTools attached (docked, not a tab)"
    );
}

fn close_devtools_session(state: &CefThreadState) {
    let Some(dt) = state.devtools.borrow_mut().take() else {
        return;
    };
    state.devtools_focused.set(false);
    state.pending_devtools_for.set(None);
    let inspected = dt.inspected;
    if let Some(host) = dt.tab.browser.host() {
        host.close_browser(1);
    }
    emit_devtools(crate::engine::DevToolsEvent::Closed { tab_id: inspected });
    tracing::info!(?inspected, "DevTools closed");
}

fn close_devtools_browser(state: &CefThreadState, browser_id: i32) -> bool {
    let matches = state
        .devtools
        .borrow()
        .as_ref()
        .is_some_and(|d| d.tab.browser_id == browser_id);
    if !matches {
        return false;
    }
    let Some(dt) = state.devtools.borrow_mut().take() else {
        return true;
    };
    state.devtools_focused.set(false);
    emit_devtools(crate::engine::DevToolsEvent::Closed {
        tab_id: dt.inspected,
    });
    tracing::info!(inspected = ?dt.inspected, "DevTools browser closed");
    true
}

fn tab_state_by_id(state: &CefThreadState, id: TabId) -> Option<std::cell::Ref<'_, CefTabState>> {
    let tabs = state.tabs.borrow();
    let idx = tabs.iter().position(|t| t.id == id)?;
    Some(std::cell::Ref::map(tabs, |v| &v[idx]))
}

/// Look up the tab that owns a given CEF Browser identifier.
/// Called from RenderHandler::on_paint and DisplayHandler
/// callbacks, both of which receive the browser and need to
/// route per-tab. Live strip first; parked workspaces next
/// (should be rare — parked browsers are was_hidden).
fn tab_by_browser_id(state: &CefThreadState, browser_id: i32) -> Option<TabId> {
    if let Some(id) = state
        .tabs
        .borrow()
        .iter()
        .find(|t| t.browser_id == browser_id)
        .map(|t| t.id)
    {
        return Some(id);
    }
    for park in state.parked.borrow().values() {
        if let Some(t) = park.tabs.iter().find(|t| t.browser_id == browser_id) {
            return Some(t.id);
        }
    }
    None
}

/// Update url and/or title for a browser id in the live strip or any park.
fn set_tab_url_title_by_browser_id(
    state: &CefThreadState,
    browser_id: i32,
    url: Option<String>,
    title: Option<String>,
) -> bool {
    // Wayland set_title panics on NUL. Strip before the snapshot reaches chrome.
    let title = title.map(|t| crate::util::wayland_title_text(&t));
    for tab in state.tabs.borrow().iter() {
        if tab.browser_id == browser_id {
            if let Some(u) = url {
                *tab.url.lock().unwrap() = u;
            }
            if let Some(t) = title {
                *tab.title.lock().unwrap() = t;
            }
            return true;
        }
    }
    for park in state.parked.borrow().values() {
        for tab in &park.tabs {
            if tab.browser_id == browser_id {
                if let Some(u) = url {
                    *tab.url.lock().unwrap() = u;
                }
                if let Some(t) = title {
                    *tab.title.lock().unwrap() = t;
                }
                return true;
            }
        }
    }
    false
}

fn for_tab_by_browser_id(
    state: &CefThreadState,
    browser_id: i32,
    f: impl FnOnce(&CefTabState),
) -> bool {
    for tab in state.tabs.borrow().iter() {
        if tab.browser_id == browser_id {
            f(tab);
            return true;
        }
    }
    for park in state.parked.borrow().values() {
        for tab in &park.tabs {
            if tab.browser_id == browser_id {
                f(tab);
                return true;
            }
        }
    }
    false
}

fn set_tab_nav_state_by_browser_id(
    state: &CefThreadState,
    browser_id: i32,
    is_loading: bool,
    can_go_back: bool,
    can_go_forward: bool,
) -> bool {
    for_tab_by_browser_id(state, browser_id, |tab| {
        tab.is_loading.set(is_loading);
        tab.can_go_back.set(can_go_back);
        tab.can_go_forward.set(can_go_forward);
        if !is_loading {
            tab.load_progress.set(0.0);
        }
    })
}

fn set_tab_load_progress_by_browser_id(
    state: &CefThreadState,
    browser_id: i32,
    progress: f32,
) -> bool {
    for_tab_by_browser_id(state, browser_id, |tab| {
        tab.load_progress.set(progress.clamp(0.0, 1.0));
    })
}

/// Make `id` the OSR front tab: hide the previous browser, show + focus +
/// invalidate the new one, and immediately re-push a parked frame so iced
/// does not keep sampling the previous tab's texture while waiting for
/// CEF (static pages often produce no `on_paint` from `was_resized` alone).
fn osr_drag_mouse(x: i32, y: i32, modifiers: u32) -> cef::MouseEvent {
    let left = cef::sys::cef_event_flags_t::EVENTFLAG_LEFT_MOUSE_BUTTON.0 as u32;
    cef::MouseEvent {
        x,
        y,
        modifiers: modifiers | left,
    }
}

fn osr_drag_enter(host: &cef::BrowserHost, drag: &mut OsrDrag, x: i32, y: i32) {
    let me = osr_drag_mouse(x, y, 0);
    host.drag_target_drag_enter(Some(&mut drag.data), Some(&me), drag.allowed);
    drag.entered = true;
}

fn osr_drag_move(
    state: &CefThreadState,
    host: &cef::BrowserHost,
    x: i32,
    y: i32,
    modifiers: u32,
) -> bool {
    let mut slot = state.osr_drag.borrow_mut();
    let Some(drag) = slot.as_mut() else {
        return false;
    };
    if !drag.entered {
        osr_drag_enter(host, drag, x, y);
    }
    let me = osr_drag_mouse(x, y, modifiers);
    host.drag_target_drag_over(Some(&me), drag.allowed);
    drag.x = x;
    drag.y = y;
    drop(slot);
    state.osr.note_move();
    publish_drag_overlay(state, OverlayDamage::GhostOnly);
    true
}

fn osr_drag_drop(
    state: &CefThreadState,
    host: &cef::BrowserHost,
    x: i32,
    y: i32,
    modifiers: u32,
) -> bool {
    // The page's own view, not the shared size: a page window wider than
    // that took every drop on its right as off the page.
    let size = osr_view_size(state, host.browser().as_ref());
    let entered = state.osr_drag.borrow().as_ref().is_some_and(|d| d.entered);
    if !entered || x < 0 || y < 0 || x >= size.0 as i32 || y >= size.1 as i32 {
        return osr_drag_cancel(state, host, x, y);
    }
    let Some(drag) = state.osr_drag.borrow_mut().take() else {
        return false;
    };
    let me = osr_drag_mouse(x, y, modifiers);
    host.drag_target_drop(Some(&me));
    host.drag_source_ended_at(x, y, drag.allowed);
    host.drag_source_system_drag_ended();
    state.osr.note_drag_end("drop");
    push_clean_last_frame(state);
    true
}

fn osr_drag_cancel(state: &CefThreadState, host: &cef::BrowserHost, x: i32, y: i32) -> bool {
    let Some(drag) = state.osr_drag.borrow_mut().take() else {
        return false;
    };
    if drag.entered {
        host.drag_target_drag_leave();
    }
    host.drag_source_ended_at(x, y, cef::DragOperationsMask::default());
    host.drag_source_system_drag_ended();
    state.osr.note_drag_end("cancel");
    push_clean_last_frame(state);
    true
}

fn push_clean_last_frame(state: &CefThreadState) {
    let Some(tab) = active_tab(state) else {
        return;
    };
    if let Some(mut frame) = tab.last_frame.borrow().clone() {
        frame.drag = false;
        frame.dirty.clear();
        state.frames.push(TaggedFrame {
            tab_id: tab.id,
            frame,
        });
    }
}

fn drag_ghost_from_data(data: &cef::DragData) -> Option<DragGhost> {
    if data.has_image() == 0 {
        return None;
    }
    let img = data.image()?;
    let mut w = 0i32;
    let mut h = 0i32;
    let bin = img.as_bitmap(
        1.0,
        cef::ColorType::BGRA_8888,
        cef::AlphaType::PREMULTIPLIED,
        Some(&mut w),
        Some(&mut h),
    )?;
    if w <= 0 || h <= 0 {
        return None;
    }
    let n = (w as usize) * (h as usize) * 4;
    let ptr = bin.raw_data();
    if ptr.is_null() || bin.size() < n {
        return None;
    }
    let pixels = unsafe { std::slice::from_raw_parts(ptr as *const u8, n) }.to_vec();
    let hot = data.image_hotspot();
    Some(DragGhost {
        pixels,
        w: w as u32,
        h: h as u32,
        hot_x: hot.x,
        hot_y: hot.y,
    })
}

fn drag_ghost_from_last_frame(state: &CefThreadState, x: i32, y: i32) -> Option<DragGhost> {
    let tab = active_tab(state)?;
    let frame = tab.last_frame.borrow();
    let frame = frame.as_ref()?;
    let fw = frame.width as i32;
    let fh = frame.height as i32;
    if fw <= 0 || fh <= 0 {
        return None;
    }
    let gw = 240i32.min(fw);
    let gh = 80i32.min(fh);
    let x0 = (x - gw / 2).clamp(0, fw - gw);
    let y0 = (y - gh / 2).clamp(0, fh - gh);
    let mut pixels = vec![0u8; (gw * gh * 4) as usize];
    let src = frame.pixels.as_slice();
    for row in 0..gh as usize {
        let sy = (y0 as usize + row) * fw as usize * 4;
        let dy = row * gw as usize * 4;
        let sx = x0 as usize * 4;
        pixels[dy..dy + gw as usize * 4].copy_from_slice(&src[sy + sx..sy + sx + gw as usize * 4]);
    }
    // Slightly fade so it reads as a lift, not a second ticket.
    for px in pixels.chunks_exact_mut(4) {
        px[3] = px[3].saturating_mul(4) / 5;
    }
    Some(DragGhost {
        pixels,
        w: gw as u32,
        h: gh as u32,
        hot_x: x - x0,
        hot_y: y - y0,
    })
}

/// What changed besides the ghost. `View` with an empty slice is a full
/// CEF paint (must full-blit last_frame + ghost).
enum OverlayDamage<'a> {
    GhostOnly,
    View(&'a [DirtyRect]),
}

fn publish_drag_overlay(state: &CefThreadState, extra: OverlayDamage<'_>) {
    let Some(tab) = active_tab(state) else {
        return;
    };
    publish_drag_overlay_on(state, &tab, extra);
}

fn publish_drag_overlay_on(state: &CefThreadState, tab: &CefTabState, extra: OverlayDamage<'_>) {
    let Some(base) = tab.last_frame.borrow().clone() else {
        return;
    };
    let tab_id = tab.id;
    let view_w = base.width;
    let view_h = base.height;
    // Latest-wins would drop this overlay before chrome presents it, and
    // the next dirty (old∪new of consecutive helper frames) would not
    // erase the ghost still on the GPU → trails. Wait until the mailbox
    // is empty so each presented frame is consecutive — but keep the
    // skipped ghost/view damage so the next upload covers every hole.
    if state.frames.contains(tab_id.0) {
        note_overlay_skip(state, extra, view_w, view_h);
        return;
    }

    let (pixels, dirty, full, unique_buf) = {
        let mut slot = state.osr_drag.borrow_mut();
        let Some(drag) = slot.as_mut() else {
            return;
        };
        let Some(ghost) = drag.ghost.clone() else {
            return;
        };
        let gx = drag.x;
        let gy = drag.y;
        let new_rect = paint::overlay_dirty(
            gx - ghost.hot_x,
            gy - ghost.hot_y,
            ghost.w,
            ghost.h,
            view_w,
            view_h,
        );
        let old_rect = drag.last_ghost_rect;
        let mut dirty = overlay_damage_rects(extra, old_rect, new_rect, view_w, view_h);
        if let Some(pending) = drag.pending_dirty.take() {
            paint::merge_wire_damage(&mut dirty, &pending, view_w, view_h);
        }
        let need = (view_w as usize)
            .saturating_mul(view_h as usize)
            .saturating_mul(4);
        let (mut dst, unique_buf) = take_overlay_pixels(drag, need);
        // Recycled ring slots can contain a ghost from several moves ago.
        // Always rebuild from the clean CEF last_frame, then blit.
        dst.clear();
        let src = base.pixels.as_slice();
        if src.len() >= need {
            dst.extend_from_slice(&src[..need]);
        } else {
            dst.extend_from_slice(src);
            dst.resize(need, 0);
        }
        blit_ghost(&mut dst, view_w, view_h, &ghost, gx, gy);
        drag.last_ghost_rect = new_rect;
        let pixels = drag.overlay_ring.publish(dst);
        let full = paint::is_full_damage(&dirty, view_w, view_h);
        (pixels, dirty, full, unique_buf)
    };
    state.osr.note_overlay(
        full,
        unique_buf,
        crate::cef::osr_telem::dirty_px(&dirty, view_w, view_h),
    );
    if state.frames.push(TaggedFrame {
        tab_id,
        frame: CefFrame {
            pixels,
            width: view_w,
            height: view_h,
            dirty,
            drag: true,
            view: 0,
            board: false,
            patch: false,
        },
    }) {
        state.osr.note_mailbox_drop();
    }
}

fn note_overlay_skip(state: &CefThreadState, extra: OverlayDamage<'_>, view_w: u32, view_h: u32) {
    let mut slot = state.osr_drag.borrow_mut();
    let Some(drag) = slot.as_mut() else {
        return;
    };
    let Some(ghost) = drag.ghost.as_ref() else {
        return;
    };
    let new_rect = paint::overlay_dirty(
        drag.x - ghost.hot_x,
        drag.y - ghost.hot_y,
        ghost.w,
        ghost.h,
        view_w,
        view_h,
    );
    let extra_rects = overlay_damage_rects(extra, drag.last_ghost_rect, new_rect, view_w, view_h);
    paint::absorb_pending(&mut drag.pending_dirty, &extra_rects, view_w, view_h);
    drag.last_ghost_rect = new_rect;
}

fn overlay_damage_rects(
    extra: OverlayDamage<'_>,
    old_ghost: Option<DirtyRect>,
    new_ghost: Option<DirtyRect>,
    view_w: u32,
    view_h: u32,
) -> Vec<DirtyRect> {
    match extra {
        OverlayDamage::View(d) if paint::is_full_damage(d, view_w, view_h) => Vec::new(),
        OverlayDamage::View(d) => {
            let mut out = d.to_vec();
            if let Some(r) = old_ghost {
                out.push(r);
            }
            if let Some(r) = new_ghost {
                out.push(r);
            }
            out
        }
        OverlayDamage::GhostOnly => {
            let mut out = Vec::new();
            if let Some(r) = old_ghost {
                out.push(r);
            }
            if let Some(r) = new_ghost {
                out.push(r);
            }
            out
        }
    }
}

fn take_overlay_pixels(drag: &mut OsrDrag, need: usize) -> (Vec<u8>, bool) {
    drag.overlay_ring.take_recycled(need)
}

fn blit_ghost(dst: &mut [u8], dw: u32, dh: u32, ghost: &DragGhost, cx: i32, cy: i32) {
    let ox = cx - ghost.hot_x;
    let oy = cy - ghost.hot_y;
    for gy in 0..ghost.h as i32 {
        let dy = oy + gy;
        if dy < 0 || dy >= dh as i32 {
            continue;
        }
        for gx in 0..ghost.w as i32 {
            let dx = ox + gx;
            if dx < 0 || dx >= dw as i32 {
                continue;
            }
            let si = ((gy as u32 * ghost.w + gx as u32) * 4) as usize;
            let di = ((dy as u32 * dw + dx as u32) * 4) as usize;
            let a = ghost.pixels[si + 3] as u16;
            if a == 0 {
                continue;
            }
            if a >= 255 {
                dst[di..di + 4].copy_from_slice(&ghost.pixels[si..si + 4]);
                continue;
            }
            let ia = 255 - a;
            for c in 0..3 {
                dst[di + c] =
                    ((ghost.pixels[si + c] as u16 * a + dst[di + c] as u16 * ia) / 255) as u8;
            }
            dst[di + 3] = 255;
        }
    }
}

/// Docked inspector: a **normal OSR browser** loading the bundled frontend
/// over the helper's remote-debugging websocket.
///
/// Chrome-runtime CEF 147 `ShowDevTools` **cannot** be windowless
/// (`chrome_browser_delegate.cc`: "Windowless rendering is not supported
/// for this DevTools window") and instead maps a native Ozone toplevel
/// (`targetType=tab` + appspot `remoteBase`) that never `on_paint`s.
fn open_dev_tools(
    state: &CefThreadState,
    panel: &str,
    inspect_x: Option<i32>,
    inspect_y: Option<i32>,
) {
    let Some(tab) = active_tab(state) else {
        tracing::warn!("ShowDevTools: no active tab");
        return;
    };
    let tab_id = tab.id;
    let page_url = tab.url.lock().unwrap().clone();
    drop(tab);

    let inspect = matches!((inspect_x, inspect_y), (Some(_), Some(_)));
    let attached = state.devtools.borrow().as_ref().map(|d| d.inspected);
    match attached {
        Some(id) if id == tab_id && !inspect => {
            close_devtools_session(state);
            return;
        }
        Some(id) if id != tab_id => close_devtools_session(state),
        _ => {}
    }

    let port = state.debug_port.get();
    if port == 0 {
        tracing::warn!("ShowDevTools: no remote-debugging-port");
        return;
    }
    // Chromium serves /json on this process. A blocking GET on the CEF
    // UI thread deadlocks (empty body / timeout). Fetch off-thread.
    let jobs = state.devtools_jobs.clone();
    let panel = panel.to_string();
    let _ = std::thread::Builder::new()
        .name("devtools-json".into())
        .spawn(move || {
            let Some(frontend) = inspect_frontend_url_retry(port, &page_url, &panel) else {
                return;
            };
            jobs.lock().unwrap().push(DevToolsOpenJob {
                tab_id,
                frontend,
                inspect_x,
                inspect_y,
            });
            let mut task = DevToolsOpenTask::new();
            let _ = cef::post_task(
                cef::ThreadId::from(cef::sys::cef_thread_id_t::TID_UI),
                Some(&mut task),
            );
        });
}

fn create_devtools_browser(state: &CefThreadState, job: DevToolsOpenJob) {
    if state.shutting_down.get() {
        return;
    }
    if let (Some(x), Some(y)) = (job.inspect_x, job.inspect_y) {
        state.pending_inspect.set(Some((x, y, job.tab_id)));
    }
    let mut window_info = cef::WindowInfo::default();
    let (w, h) = *state.devtools_size.lock().unwrap();
    apply_osr_window_info(&mut window_info, w, h);

    let mut browser_settings = cef::BrowserSettings::default();
    browser_settings.background_color = 0xFF1E_1E1E;
    browser_settings.windowless_frame_rate = 60;

    let mut client = make_osr_client();
    state.pending_created_id.set(None);
    state.pending_devtools_for.set(Some(job.tab_id));
    let url_c = cef::CefString::from(job.frontend.as_str());
    let created = cef::browser_host_create_browser_sync(
        Some(&window_info),
        Some(&mut client),
        Some(&url_c),
        Some(&browser_settings),
        None,
        None,
    );
    if created.is_none() {
        state.pending_devtools_for.set(None);
        tracing::warn!(
            frontend = %job.frontend,
            "ShowDevTools: create_browser_sync returned None"
        );
        return;
    }
    tracing::info!(
        inspect = job.inspect_x.is_some(),
        tab_id = ?job.tab_id,
        frontend = %job.frontend,
        "ShowDevTools: OSR frontend over debug websocket"
    );
}

fn inspect_frontend_url_retry(port: u16, page_url: &str, panel: &str) -> Option<String> {
    let mut last_err = String::new();
    for attempt in 0..8 {
        match http_get_local(port, "/json/list") {
            Ok(body) => {
                if let Some(url) = frontend_url_from_json_list(&body, page_url, panel) {
                    return Some(url);
                }
                last_err = format!(
                    "no matching page in {} bytes: {}",
                    body.len(),
                    body.chars().take(180).collect::<String>()
                );
            }
            Err(e) => last_err = e,
        }
        if attempt + 1 < 8 {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }
    tracing::warn!(port, %page_url, error = %last_err, "ShowDevTools: /json/list failed");
    None
}

fn http_get_local(port: u16, path: &str) -> Result<String, String> {
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpStream};
    use std::time::{Duration, Instant};
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    // Off-thread: blocking connect. `connect_timeout` can leave the fd
    // non-blocking; Chromium's debug socket then returns EAGAIN on the
    // first read (same error as a receive timeout on Linux).
    let mut s = TcpStream::connect(addr).map_err(|e| format!("connect: {e}"))?;
    let _ = s.set_nonblocking(false);
    let _ = s.set_nodelay(true);
    let _ = s.set_read_timeout(Some(Duration::from_millis(250)));
    let _ = s.set_write_timeout(Some(Duration::from_secs(2)));
    let req = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    s.write_all(req.as_bytes())
        .map_err(|e| format!("write: {e}"))?;
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut buf = Vec::new();
    let mut tmp = [0u8; 8192];
    loop {
        match s.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                if json_array_slice(&String::from_utf8_lossy(&buf)).is_some() {
                    break;
                }
                if Instant::now() >= deadline {
                    if buf.is_empty() {
                        return Err(format!("read: {e}"));
                    }
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => return Err(format!("read: {e}")),
        }
    }
    let text = String::from_utf8_lossy(&buf);
    let raw = text
        .split_once("\r\n\r\n")
        .or_else(|| text.split_once("\n\n"))
        .map(|(_, b)| b)
        .unwrap_or(&text);
    if raw.trim().is_empty() {
        return Err(format!("no http body ({} bytes)", buf.len()));
    }
    Ok(decode_http_body(raw))
}

/// Strip Transfer-Encoding: chunked framing if present.
fn decode_http_body(raw: &str) -> String {
    if let Some(json) = json_array_slice(raw) {
        return json.to_string();
    }
    if let Some(decoded) = decode_chunked(raw) {
        if json_array_slice(&decoded).is_some() {
            return decoded;
        }
    }
    raw.to_string()
}

fn json_array_slice(s: &str) -> Option<&str> {
    let start = s.find('[')?;
    let end = s.rfind(']')?;
    (end > start).then(|| &s[start..=end])
}

fn decode_chunked(raw: &str) -> Option<String> {
    let mut rest = raw;
    let mut out = String::new();
    loop {
        let (hex, after) = rest.split_once("\r\n")?;
        let n = usize::from_str_radix(hex.trim(), 16).ok()?;
        if n == 0 {
            return Some(out);
        }
        if after.len() < n {
            return None;
        }
        out.push_str(&after[..n]);
        rest = after.get(n..)?;
        rest = rest.strip_prefix("\r\n").unwrap_or(rest);
    }
}

/// Pick the inspectable page websocket and point the **bundled** frontend
/// at it (never appspot `remoteBase` / `targetType=tab`).
fn frontend_url_from_json_list(body: &str, page_url: &str, panel: &str) -> Option<String> {
    let json = json_array_slice(body).unwrap_or(body.trim());
    let list: Vec<serde_json::Value> = serde_json::from_str(json).ok()?;
    let page_url = page_url.trim();
    let mut fallback = None;
    let mut ws = None;
    for t in &list {
        let ty = t.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let url = t.get("url").and_then(|v| v.as_str()).unwrap_or("");
        if crate::popup::is_devtools_url(url) {
            continue;
        }
        let Some(w) = t.get("webSocketDebuggerUrl").and_then(|v| v.as_str()) else {
            continue;
        };
        if !page_url.is_empty() && (url == page_url || url.starts_with(page_url)) {
            ws = Some(w);
            break;
        }
        if fallback.is_none() && (ty.is_empty() || ty == "page" || ty == "tab" || ty == "webview") {
            fallback = Some(w);
        }
    }
    let ws = ws.or(fallback)?;
    let ws = ws
        .strip_prefix("ws://")
        .or_else(|| ws.strip_prefix("wss://"))
        .unwrap_or(ws);
    let mut url = format!("devtools://devtools/bundled/devtools_app.html?ws={ws}");
    if !panel.is_empty() {
        url.push_str("&panel=");
        url.push_str(panel);
    }
    Some(url)
}

#[cfg(test)]
mod frame_absorb_tests {
    use super::*;
    use crate::cef::paint::DirtyRect;
    use crate::engine::AbsorbDamage;

    fn frame(dirty: Vec<DirtyRect>) -> CefFrame {
        CefFrame {
            pixels: Arc::new(vec![0; 16]),
            width: 2,
            height: 2,
            dirty,
            view: 0,
            drag: false,
            board: false,
            patch: false,
        }
    }

    fn rect(x: u32, y: u32, w: u32, h: u32) -> DirtyRect {
        DirtyRect { x, y, w, h }
    }

    fn patch(dirty: Vec<DirtyRect>, fill: u8) -> CefFrame {
        let len = dirty.iter().map(|r| r.pixel_bytes()).sum();
        CefFrame {
            pixels: Arc::new(vec![fill; len]),
            board: true,
            patch: true,
            ..frame(dirty)
        }
    }

    #[test]
    fn patches_keep_every_rect_when_coalesced() {
        let mut newer = patch(vec![rect(1, 1, 1, 1)], 9);
        newer.absorb_damage(patch(vec![rect(0, 0, 1, 1)], 5));
        assert!(newer.patch);
        assert_eq!(newer.dirty, vec![rect(0, 0, 1, 1), rect(1, 1, 1, 1)], "older first");
        assert_eq!(*newer.pixels, vec![5, 5, 5, 5, 9, 9, 9, 9]);
    }

    #[test]
    fn a_patch_over_a_whole_frame_becomes_a_whole_frame() {
        let mut newer = patch(vec![rect(1, 0, 1, 1)], 7);
        let base = CefFrame {
            pixels: Arc::new((0..16).collect()),
            ..frame(vec![])
        };
        newer.absorb_damage(base);
        assert!(!newer.patch);
        assert!(newer.dirty.is_empty(), "the base was a full frame");
        assert_eq!(&newer.pixels[..8], &[0, 1, 2, 3, 7, 7, 7, 7]);
        assert_eq!(&newer.pixels[8..], &(8..16).collect::<Vec<u8>>()[..]);
    }

    #[test]
    fn absorb_unions_partial() {
        let dropped = frame(vec![DirtyRect {
            x: 0,
            y: 0,
            w: 1,
            h: 1,
        }]);
        let mut kept = frame(vec![DirtyRect {
            x: 1,
            y: 0,
            w: 1,
            h: 1,
        }]);
        kept.absorb_damage(dropped);
        assert_eq!(kept.dirty.len(), 2);
    }

    #[test]
    fn absorb_full_kept_stays_full() {
        let dropped = frame(vec![DirtyRect {
            x: 0,
            y: 0,
            w: 1,
            h: 1,
        }]);
        let mut kept = frame(vec![]);
        kept.absorb_damage(dropped);
        assert!(kept.dirty.is_empty());
    }

    #[test]
    fn absorb_full_dropped_makes_full() {
        let dropped = frame(vec![]);
        let mut kept = frame(vec![DirtyRect {
            x: 0,
            y: 0,
            w: 1,
            h: 1,
        }]);
        kept.absorb_damage(dropped);
        assert!(kept.dirty.is_empty());
    }
}

#[cfg(test)]
mod devtools_frontend_tests {
    use super::frontend_url_from_json_list;

    #[test]
    fn picks_matching_page_and_uses_bundled_ws() {
        let json = r#"[{"description":"","devtoolsFrontendUrl":"https://chrome-devtools-frontend.appspot.com/serve_file/@abc/inspector.html?panel=elements","id":"A","title":"Pay","type":"page","url":"https://example.com/pay","webSocketDebuggerUrl":"ws://127.0.0.1:9222/devtools/page/A"},{"id":"B","type":"page","url":"devtools://devtools/bundled/devtools_app.html","webSocketDebuggerUrl":"ws://127.0.0.1:9222/devtools/page/B"}]"#;
        let u = frontend_url_from_json_list(json, "https://example.com/pay", "console").unwrap();
        assert!(u.starts_with(
            "devtools://devtools/bundled/devtools_app.html?ws=127.0.0.1:9222/devtools/page/A"
        ));
        assert!(u.contains("&panel=console"));
        assert!(!u.contains("appspot"));
        assert!(!u.contains("targetType=tab"));
    }

    #[test]
    fn extracts_json_from_chunked_body() {
        let chunked = "3e8\r\n[{\"type\":\"page\",\"url\":\"https://example.com/pay\",\"webSocketDebuggerUrl\":\"ws://127.0.0.1:9/devtools/page/A\"}]\r\n0\r\n\r\n";
        let u = frontend_url_from_json_list(chunked, "https://example.com/pay", "console").unwrap();
        assert!(u.contains("devtools/page/A"));
    }
}

fn inspect_element_via_cdp(host: &cef::BrowserHost, x: i32, y: i32) {
    let Some(mut params) = cef::dictionary_value_create() else {
        return;
    };
    let expr = format!("inspect(document.elementFromPoint({x}, {y}))");
    let k_expr = cef::CefString::from("expression");
    let v_expr = cef::CefString::from(expr.as_str());
    let k_cli = cef::CefString::from("includeCommandLineAPI");
    let _ = params.set_string(Some(&k_expr), Some(&v_expr));
    let _ = params.set_bool(Some(&k_cli), 1);
    let method = cef::CefString::from("Runtime.evaluate");
    let _ = host.execute_dev_tools_method(0, Some(&method), Some(&mut params));
}

fn pick_debug_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .ok()
        .and_then(|l| l.local_addr().ok())
        .map(|a| a.port())
        .unwrap_or(9222)
}

fn activate_tab(state: &CefThreadState, id: TabId) {
    let exists = state.tabs.borrow().iter().any(|t| t.id == id);
    if !exists {
        tracing::warn!(?id, "SetActiveTab: unknown tab");
        return;
    }
    let prev = state.active.get();
    if prev != id {
        if let Some(prev_tab) = tab_state_by_id(state, prev) {
            if let Some(host) = prev_tab.browser.host() {
                // OSR multi-browser: hide inactive so CEF stops painting them
                // and treats the next show as needing a full frame. Boards
                // and shown page windows stay shown.
                if prev_tab.board.get().is_none() && !prev_tab.shown.get() {
                    set_host_hidden(&host, true);
                }
            }
        }
    }

    state.active.set(id);
    state
        .active_atomic
        .store(id.0, std::sync::atomic::Ordering::Relaxed);

    // Instant content: replay last composite only when it matches the
    // live widget. A 1280×800 park buffer stretched into a wide view
    // is the half-width "slender" flash on tab switch. A page whose window
    // is off screen stays at rest; `show_page` wakes it when it shows.
    if let Some(tab) = tab_state_by_id(state, id).filter(|t| t.shown.get() || t.board.get().is_some())
    {
        let want = page_size(state, &tab);
        let replayed = if let Some(mut frame) = tab.last_frame.borrow().clone() {
            let ok = frame.width.abs_diff(want.0) <= 1 && frame.height.abs_diff(want.1) <= 1;
            if ok {
                // Parked buffer is a complete composite — never a dirty patch
                // against the previous tab's GPU texture.
                frame.dirty.clear();
                frame.drag = false;
                state.frames.push(TaggedFrame { tab_id: id, frame });
            }
            ok
        } else {
            false
        };
        if let Some(host) = tab.browser.host() {
            set_host_hidden(&host, false);
            // Same-size was_resized after profile switch was discarding
            // the parked compositor (tabs looked like they reloaded).
            if !replayed {
                host.was_resized();
            }
            host.invalidate(cef::PaintElementType::VIEW);
        }
    }
    if let Some(dt) = state.devtools.borrow().as_ref() {
        if let Some(host) = dt.tab.browser.host() {
            let show = dt.inspected == id && state.is_front.get();
            set_host_hidden(&host, !show);
            if show {
                host.was_resized();
                host.invalidate(cef::PaintElementType::VIEW);
            }
        }
    }
    tracing::debug!(?id, prev = ?prev, "CEF active tab");
}

/// Make `id` a sola-design artboard (or update its view). Resized and
/// repainted at its own size and raster scale at its pace; never hidden by
/// a tab switch. `notify_screen_info_changed` re-reads the device scale.
fn set_board(state: &CefThreadState, id: TabId, size: crate::engine::BoardSize) {
    let (host, browser_id, view) = {
        let Some(tab) = tab_state_by_id(state, id) else {
            tracing::warn!(?id, "SetBoard: unknown tab");
            return;
        };
        let Some(prev) = tab.board.get() else {
            return;
        };
        let view = BoardView {
            want: prev.want,
            tag: prev.tag,
            pace: prev.pace,
            ..BoardView::new(size)
        };
        if view == prev {
            return;
        }
        tab.board.set(Some(view));
        (tab.browser.host(), tab.browser_id, view)
    };
    let Some(host) = host else {
        return;
    };
    apply_board_pace(&host, view.pace);
    apply_board_zoom(&host, &view);
    // The pinned layout follows the new size; the view in force is re-sent.
    crate::cef::board::request(&host, browser_id, id, &view);
    host.was_resized();
    host.invalidate(cef::PaintElementType::VIEW);
    tracing::debug!(?id, size = ?view.size, "board view");
}

/// How often board `id` paints (`Cmd::BoardPace`).
fn set_board_pace(state: &CefThreadState, id: TabId, pace: crate::engine::BoardPace) {
    let Some(tab) = tab_state_by_id(state, id) else {
        return;
    };
    let Some(mut view) = tab.board.get() else {
        return;
    };
    if view.pace == pace {
        return;
    }
    view.pace = pace;
    tab.board.set(Some(view));
    let Some(host) = tab.browser.host() else {
        return;
    };
    apply_board_pace(&host, pace);
    tracing::debug!(?id, ?pace, "board pace");
}

/// A board is never `was_hidden`: Chromium keeps the last frame of only a
/// few hidden views (5 here) and evicts the rest, and an evicted OSR view
/// that is shown again gets no BeginFrames — its board stays CEF's white
/// background for good. A board nobody looks at only paints slowly.
fn apply_board_pace(host: &cef::BrowserHost, pace: crate::engine::BoardPace) {
    use crate::engine::BoardPace;
    host.was_hidden(0);
    host.set_windowless_frame_rate(if pace == BoardPace::Live { 60 } else { 1 });
}

/// A board's view request (`Cmd::BoardDetail`).
fn set_board_detail(
    state: &CefThreadState,
    id: TabId,
    seq: u32,
    detail: Option<crate::engine::BoardDetail>,
) {
    let target = tab_state_by_id(state, id).and_then(|tab| {
        let mut view = tab.board.get()?;
        view.want = (seq, detail);
        tab.board.set(Some(view));
        Some((tab.browser.host()?, tab.browser_id, view))
    });
    if let Some((host, browser_id, view)) = target {
        crate::cef::board::request(&host, browser_id, id, &view);
    }
}

/// A DevTools answer for a board call (see [`crate::cef::board`]). False
/// when the call was not a board's.
pub(crate) fn on_board_cdp_result(browser_id: i32, message_id: i32, success: bool, json: &str) -> bool {
    use crate::cef::board::{self, Answer};
    let answer = board::on_result(browser_id, message_id, success, json);
    let state = cef_state();
    match answer {
        Answer::NotOurs => return false,
        Answer::Done => {}
        Answer::Applied { tab, seq } => {
            if let Some(t) = tab_state_by_id(&state, tab) {
                if let Some(mut view) = t.board.get() {
                    // Answers can overtake each other; requests only grow.
                    view.tag = view.tag.max(seq);
                    t.board.set(Some(view));
                }
            }
        }
        Answer::Scroll { tab, seq, scroll } => {
            let target = tab_state_by_id(&state, tab).and_then(|t| {
                let view = t.board.get()?;
                (view.want.0 == seq).then_some((t.browser.host()?, t.browser_id, view))
            });
            if let Some((host, bid, view)) = target {
                board::send_detail(&host, bid, tab, &view, scroll);
            }
        }
    }
    true
}

/// View `seq` a board frame shows (0 for every other tab).
fn board_tag(tab: &CefTabState) -> u32 {
    tab.board.get().map_or(0, |b| b.tag)
}

fn is_board_browser(state: &CefThreadState, browser_id: i32) -> bool {
    state
        .tabs
        .borrow()
        .iter()
        .any(|t| t.browser_id == browser_id && t.board.get().is_some())
}

/// Absolute path string for CEF cache dirs (must be absolute per CEF docs).
fn cef_abs_path(path: &std::path::Path) -> String {
    let _ = std::fs::create_dir_all(path);
    std::fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

fn cef_string_userfree_display(s: &cef::CefStringUserfree) -> String {
    cef::CefString::from(s).to_string()
}

fn log_request_context(tag: &str, ctx: &cef::RequestContext) {
    use cef::ImplRequestContext;
    let is_global = ctx.is_global() != 0;
    let path = cef_string_userfree_display(&ctx.cache_path());
    if path.is_empty() {
        tracing::error!(
            tag,
            is_global,
            "CEF request context has empty cache_path — cookies will not persist"
        );
    } else {
        tracing::info!(tag, is_global, path = %path, "CEF request context ok");
    }
}

#[allow(dead_code)]
fn make_profile_request_context(cache_path: &std::path::Path) -> cef::RequestContext {
    let abs = cef_abs_path(cache_path);
    // Leak settings for the process lifetime. cef-rs converts CefString via a
    // shallow Borrowed copy of the UTF-16 buffer; if CEF retains the path
    // pointer past the CreateContext call, a stack settings drop would free
    // the buffer and leave the context with an empty/incognito path.
    let settings = Box::leak(Box::new({
        let mut s = cef::RequestContextSettings::default();
        s.cache_path = cef::CefString::from(abs.as_str());
        s.persist_session_cookies = 1;
        s
    }));
    tracing::info!(path = %abs, "CEF request context (profile) creating");
    let ctx = cef::request_context_create_context(Some(settings), None)
        .expect("cef request_context_create_context failed");
    log_request_context("created", &ctx);
    ctx
}

fn flush_cookie_manager(ctx: &cef::RequestContext) {
    use cef::ImplCookieManager;
    use cef::ImplRequestContext;
    if let Some(cm) = ctx.cookie_manager(None) {
        let _ = cm.flush_store(None);
    }
}

fn flush_all_cookie_stores(state: &CefThreadState) {
    if let Some(ctx) = state.request_context.borrow().as_ref() {
        flush_cookie_manager(ctx);
    }
    for park in state.parked.borrow().values() {
        if let Some(ctx) = park.request_context.as_ref() {
            flush_cookie_manager(ctx);
        }
    }
    // Global context (installation default) — may hold cookies if a tab
    // fell back off the profile request context.
    if let Some(global) = cef::request_context_get_global_context() {
        flush_cookie_manager(&global);
    }
}

fn hide_all_tabs(state: &CefThreadState) {
    for tab in state.tabs.borrow().iter() {
        if let Some(host) = tab.browser.host() {
            set_host_hidden(&host, true);
        }
    }
    if let Some(dt) = state.devtools.borrow().as_ref() {
        if let Some(host) = dt.tab.browser.host() {
            set_host_hidden(&host, true);
        }
    }
}

fn set_front(state: &CefThreadState, front: bool) {
    let was = state.is_front.get();
    state.is_front.set(front);
    if !front {
        cancel_js_dialogs(None);
        hide_all_tabs(state);
        tracing::debug!("helper parked (not front)");
        return;
    }
    if !was {
        tracing::debug!("helper front — showing active tab");
    }
    let id = state.active.get();
    if state.tabs.borrow().iter().any(|t| t.id == id) {
        activate_tab(state, id);
    }
    let shown: Vec<TabId> = state
        .tabs
        .borrow()
        .iter()
        .filter(|t| t.shown.get() && t.id != id)
        .map(|t| t.id)
        .collect();
    for page in shown {
        if let Some(tab) = tab_state_by_id(state, page) {
            if let Some(host) = tab.browser.host() {
                set_host_hidden(&host, false);
                host.invalidate(cef::PaintElementType::VIEW);
            }
        }
    }
}

#[allow(dead_code)]
fn switch_profile_workspace(
    state: &CefThreadState,
    park_as_profile_id: &str,
    resume_profile_id: &str,
    cef_cache_path: &str,
    create_tabs: Option<Vec<(TabId, String, String)>>,
    active: TabId,
) {
    // Durable cookies require the active profile to be CEF's root_cache_path.
    // That cannot change without recycle. Flush, drop live/parked browsers,
    // quit the message loop; worker_main re-inits CEF for the new profile
    // and reopens `create_tabs`. The iced window is untouched.
    let _ = park_as_profile_id;
    flush_all_cookie_stores(state);
    teardown_all_browsers(state);
    let tabs = create_tabs.unwrap_or_default();
    *state.pending_recycle.borrow_mut() = Some(PendingRecycle {
        profile_id: resume_profile_id.to_string(),
        tabs,
        active,
    });
    state.recycle.set(true);
    tracing::info!(
        profile = %resume_profile_id,
        path = %cef_cache_path,
        "recycling CEF for profile cookie store"
    );
    cef::quit_message_loop();
}

fn destroy_parked(park: ParkedWorkspace) {
    for t in park.tabs {
        if let Some(host) = t.browser.host() {
            host.close_browser(1);
        }
    }
    // request_context drops with park
}

fn drop_parked_profile(state: &CefThreadState, profile_id: &str) {
    if let Some(park) = state.parked.borrow_mut().remove(profile_id) {
        let n = park.tab_count;
        destroy_parked(park);
        tracing::info!(profile = %profile_id, tabs = n, "dropped parked profile workspace");
    }
}

fn open_tab(state: &CefThreadState, id: TabId, initial_url: String, initial_title: String) {
    let initial_title = crate::util::wayland_title_text(&initial_title);
    let mut window_info = cef::WindowInfo::default();
    let (w, h) = match state.pending_board.get() {
        Some(b) => b.surface(),
        None => *state.size.lock().unwrap(),
    };
    apply_osr_window_info(&mut window_info, w, h);

    let mut browser_settings = cef::BrowserSettings::default();
    browser_settings.background_color = 0xFFFF_FFFF;
    browser_settings.windowless_frame_rate = 60;

    let mut client = make_osr_client();
    state.pending_created_id.set(Some(id));
    *state.pending_created_url.borrow_mut() = initial_url.clone();
    *state.pending_created_title.borrow_mut() = initial_title.clone();

    let url_c = cef::CefString::from(initial_url.as_str());
    // Global context: Settings.cache_path is the active profile cef dir.
    let browser = match cef::browser_host_create_browser_sync(
        Some(&window_info),
        Some(&mut client),
        Some(&url_c),
        Some(&browser_settings),
        None,
        None,
    ) {
        Some(b) => b,
        None => {
            state.pending_created_id.set(None);
            tracing::warn!(?id, "browser_host_create_browser_sync returned None");
            return;
        }
    };
    state.pending_created_id.set(None);
    if let Some(host) = browser.host() {
        use cef::ImplBrowserHost;
        if let Some(ctx) = host.request_context() {
            log_request_context("browser", &ctx);
        }
    }
    let browser_id = browser.identifier();
    if !state
        .tabs
        .borrow()
        .iter()
        .any(|t| t.browser_id == browser_id)
    {
        push_tab(state, id, browser_id, browser, initial_url, initial_title);
    }
}

fn push_tab(
    state: &CefThreadState,
    id: TabId,
    browser_id: i32,
    browser: cef::Browser,
    initial_url: String,
    initial_title: String,
) {
    let url = Arc::new(Mutex::new(initial_url.clone()));
    let title = Arc::new(Mutex::new(initial_title));

    // Background tabs start hidden so only the active OSR surface paints.
    // A board (mid-`OpenBoard`) is born shown at its own view.
    let is_active = state.active.get() == id;
    let board = state.pending_board.take();
    let agent_obs = if let Some(mut host) = browser.host() {
        // Even the "active" tab stays hidden until this helper is front.
        // (Prewarm / parked profiles must not composite.)
        let show = (is_active || board.is_some()) && state.is_front.get();
        set_host_hidden(&host, !show);
        let obs = crate::cef::agent::attach(&mut host);
        if let Some(light) = state.light.get() {
            emulate_color_scheme(&host, light);
        }
        if let Some(b) = board {
            apply_board_zoom(&host, &b);
            // Pin the layout to the board before the page lays out.
            crate::cef::board::request(&host, browser_id, id, &b);
        }
        obs
    } else {
        None
    };

    state.tabs.borrow_mut().push(CefTabState {
        id,
        browser_id,
        browser,
        url,
        title,
        is_loading: Cell::new(false),
        can_go_back: Cell::new(false),
        can_go_forward: Cell::new(false),
        load_progress: Cell::new(0.0),
        last_frame: RefCell::new(None),
        paint_bufs: RefCell::new(PixelRing::default()),
        popup: RefCell::new(OsrPopup::default()),
        agent_obs: RefCell::new(agent_obs),
        board: Cell::new(board),
        own_size: Cell::new(None),
        shown: Cell::new(false),
        app_site: RefCell::new(None),
        size_seq: Cell::new(0),
    });
    rebuild_snapshot(state);
    tracing::info!(?id, browser_id, url = %initial_url, active = is_active, "opened tab");
}

fn close_tab(state: &CefThreadState, id: TabId) {
    if state
        .devtools
        .borrow()
        .as_ref()
        .is_some_and(|d| d.inspected == id)
    {
        close_devtools_session(state);
    }
    let removed = {
        let mut tabs = state.tabs.borrow_mut();
        let Some(pos) = tabs.iter().position(|t| t.id == id) else {
            return;
        };
        tabs.remove(pos)
    };
    forget_tab_favicon(state, id);
    state
        .pending_favicon_urls
        .borrow_mut()
        .remove(&removed.browser_id);
    // Ask CEF to actually close the browser. The browser handle
    // will drop with `removed` going out of scope; CEF tears down
    // the renderer process when the last reference is gone.
    if let Some(host) = removed.browser.host() {
        host.close_browser(1);
    }
    drop(removed);
    rebuild_snapshot(state);
    tracing::info!(?id, "closed tab");
}

fn rebuild_snapshot(state: &CefThreadState) {
    let new: Vec<TabInfo> = state
        .tabs
        .borrow()
        .iter()
        .map(|t| {
            let (history, history_index) = if t.id == state.active.get() || t.shown.get() {
                collect_history(&t.browser)
            } else {
                (Vec::new(), 0)
            };
            TabInfo {
                id: t.id,
                url: t.url.lock().unwrap().clone(),
                title: t.title.lock().unwrap().clone(),
                is_loading: t.is_loading.get(),
                can_go_back: t.can_go_back.get(),
                can_go_forward: t.can_go_forward.get(),
                load_progress: t.load_progress.get(),
                history,
                history_index,
                // The router tags each page with its helper's profile.
                profile: String::new(),
            }
        })
        .collect();
    *state.tabs_snapshot.lock().unwrap() = new.clone();
    if let Some(tx) = &state.ipc_events {
        let _ = tx.send(crate::cef::ipc::FromEngine::Tabs(new));
        let _ = tx.send(crate::cef::ipc::FromEngine::Active(state.active.get().0));
    }
}

// ── Input dispatch (runs on CEF UI thread via CmdPumpTask) ────────

fn send_mouse_click(
    host: &cef::BrowserHost,
    x: i32,
    y: i32,
    button: u32,
    modifiers: u32,
    click_count: u32,
    down: bool,
) {
    use cef::{MouseButtonType, MouseEvent};
    let me = MouseEvent { x, y, modifiers };
    let bt = match button {
        1 => MouseButtonType::LEFT,
        2 => MouseButtonType::MIDDLE,
        3 => MouseButtonType::RIGHT,
        _ => return,
    };
    // OSR does not infer multi-click. Pass 1/2/3 so Chromium
    // can word-select (double) and line/all-select (triple).
    let n = click_count.max(1) as i32;
    host.send_mouse_click_event(Some(&me), bt, if down { 0 } else { 1 }, n);
}

/// `__sola_linkhit__`: ask chrome to open a background tab. Chrome mints
/// the id — helper `next_id` starts at 1 and would collide with the session.
fn handle_link_hit(state: &CefThreadState, href: String) {
    let _ = state.pending_new_tab_click.take();
    tracing::info!(href = %href, already = state.cmd_click_opened.get(), "cmd-click link hit");
    if state.cmd_click_opened.get() {
        return;
    }
    if crate::util::href_is_new_tab_target(&href) {
        state.cmd_click_opened.set(true);
        request_chrome_tab(state, href, false);
    }
}

/// Browser `browser_id` is a web app's page and `url` is on another site.
fn leaves_app_site(browser_id: i32, url: &str) -> bool {
    let state = cef_state();
    let tabs = state.tabs.borrow();
    let Some(tab) = tabs.iter().find(|t| t.browser_id == browser_id) else {
        return false;
    };
    let start = tab.app_site.borrow();
    start
        .as_deref()
        .is_some_and(|start| crate::popup::is_offsite_http(start, url))
}

/// True when `browser_id` is a web app window already showing a different page
/// (so opening an MP3 should open a new window rather than replacing the app).
pub(super) fn should_open_mp3_in_new_tab(browser_id: i32, target_url: &str) -> bool {
    let state = cef_state();
    let tabs = state.tabs.borrow();
    let Some(tab) = tabs.iter().find(|t| t.browser_id == browser_id) else {
        return false;
    };
    if tab.app_site.borrow().is_none() {
        return false;
    }
    let cur = tab
        .browser
        .main_frame()
        .map(|f| cef_string_userfree_display(&f.url()))
        .unwrap_or_default();
    let cur = cur.trim();
    !cur.is_empty()
        && !cur.eq_ignore_ascii_case("about:blank")
        && crate::mp3_player::strip_fragment(cur) != crate::mp3_player::strip_fragment(target_url)
}

pub(super) fn open_mp3_chrome_tab(url: String) {
    request_chrome_tab(&cef_state(), url, true);
}

fn try_intercept_mp3_download(
    browser: Option<&cef::Browser>,
    item: &cef::DownloadItem,
    suggested: &str,
) -> bool {
    use cef::ImplDownloadItem;
    let Some(browser) = browser else {
        return false;
    };
    let bid = browser.identifier();
    let url = cef_string_userfree_display(&item.url());
    let original_url = cef_string_userfree_display(&item.original_url());
    if crate::cef::mp3::take_allowed_download(bid, &url, &original_url) {
        return false;
    }
    if crate::cef::mp3::is_non_get_download(bid, &url, &original_url) {
        return false;
    }
    let mime = cef_string_userfree_display(&item.mime_type());
    if !crate::mp3_player::is_mp3_download(&mime, suggested, &url, &original_url) {
        return false;
    }
    let player_url = if crate::mp3_player::is_supported_scheme(&url) {
        url.clone()
    } else if crate::mp3_player::is_supported_scheme(&original_url) {
        original_url.clone()
    } else {
        return false;
    };
    let disp = cef_string_userfree_display(&item.content_disposition());
    let name_hint = if !suggested.is_empty() {
        suggested.to_string()
    } else {
        crate::mp3_player::filename_from_disposition(&disp).unwrap_or_default()
    };
    let title = crate::mp3_player::display_title(&name_hint, &url, &original_url);
    let total_bytes = u64::try_from(item.total_bytes()).ok().filter(|&n| n > 0);
    let downloadable = !player_url.to_ascii_lowercase().starts_with("file://");
    let spec = crate::mp3_player::Mp3PlayerSpec {
        audio_url: player_url.clone(),
        title: title.clone(),
        total_bytes,
        autoplay: true,
        downloadable,
        resume_secs: None,
    };
    tracing::info!(
        browser_id = bid,
        %player_url,
        %title,
        %mime,
        "MP3 download intercepted → in-browser player"
    );
    if should_open_mp3_in_new_tab(bid, &player_url) {
        crate::cef::mp3::register_pending_any(spec);
        request_chrome_tab(&cef_state(), player_url, true);
    } else {
        crate::cef::mp3::register_pending(bid, spec);
        crate::cef::mp3::post_load_player(browser.clone(), player_url, false);
    }
    true
}

fn request_chrome_tab(state: &CefThreadState, url: String, activate: bool) {
    if let Some(tx) = &state.ipc_events {
        let _ = tx.send(crate::cef::ipc::FromEngine::OpenBackgroundTab { url, activate });
    }
}

/// Helper-minted ids must not collide with chrome session tabs. `next_id`
/// is bumped on `OpenTab`, but skip any leftover that is still live.
fn mint_engine_tab_id(state: &CefThreadState) -> TabId {
    let max_tabs = state
        .tabs
        .borrow()
        .iter()
        .map(|t| t.id.0)
        .max()
        .unwrap_or(0);
    let max_dt = state
        .devtools
        .borrow()
        .as_ref()
        .map(|d| d.tab.id.0)
        .unwrap_or(0);
    let max_existing = max_tabs.max(max_dt);
    loop {
        let id = state
            .next_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if id > max_existing && id != 0 {
            return TabId(id);
        }
    }
}

/// Materialize an `InputEvent` as CEF `MouseEvent` / `KeyEvent`
/// and hand it to the browser host. Per CEF's docs a key press
/// is three events: RAWKEYDOWN → optional CHAR (for printable
/// input) → KEYUP. KeyEvent::default() sets `size` correctly so
/// CEF accepts it.
fn dispatch_input(
    state: &CefThreadState,
    browser_id: i32,
    host: &cef::BrowserHost,
    ev: InputEvent,
) {
    use cef::{KeyEvent, KeyEventType, MouseEvent};
    match ev {
        InputEvent::PointerMove { x, y, modifiers } => {
            if osr_drag_move(state, host, x, y, modifiers) {
                return;
            }
            let me = MouseEvent { x, y, modifiers };
            host.send_mouse_move_event(Some(&me), 0);
        }
        InputEvent::DragCancel { x, y } => {
            osr_drag_cancel(state, host, x, y);
        }
        InputEvent::PointerButton {
            down,
            x,
            y,
            button,
            modifiers,
            click_count,
        } => {
            if down && modifiers != 0 {
                tracing::debug!(
                    button,
                    modifiers = format_args!("{modifiers:#x}"),
                    "pointer button down"
                );
            }
            // ⌘/Ctrl+left: do **not** send the click to CEF (OSR treats
            // ctrl-click as same-tab nav). JS-hit-test the href; chrome
            // opens a background tab. Swallow the matching button-up.
            if down && button == 1 && crate::cef::input::mouse_is_new_tab(modifiers) {
                state.new_tab_click_armed.set(true);
                state.cmd_click_opened.set(false);
                state
                    .pending_new_tab_click
                    .set(Some((x, y, modifiers, click_count)));
                if let Some(tab) = active_tab(state) {
                    eval_js_main(&tab.browser, &crate::paste_js::link_hit_script(x, y));
                }
                tracing::info!(
                    x,
                    y,
                    modifiers = format_args!("{modifiers:#x}"),
                    "cmd-click href (no CEF click)"
                );
                return;
            }
            if !down && button == 1 && state.new_tab_click_armed.get() {
                state.new_tab_click_armed.set(false);
                return;
            }
            if !down && button == 1 && osr_drag_drop(state, host, x, y, modifiers) {
                return;
            }
            send_mouse_click(host, x, y, button, modifiers, click_count, down);
        }
        InputEvent::Scroll {
            x,
            y,
            delta_x,
            delta_y,
            precise,
            modifiers,
        } => {
            let mut me = MouseEvent { x, y, modifiers };
            if precise {
                me.modifiers |= cef::sys::cef_event_flags_t::EVENTFLAG_PRECISION_SCROLLING_DELTA.0;
            }
            host.send_mouse_wheel_event(Some(&me), delta_x, delta_y);
        }
        InputEvent::PointerLeave { x, y, modifiers } => {
            if let Some(drag) = state.osr_drag.borrow_mut().as_mut() {
                if drag.entered {
                    host.drag_target_drag_leave();
                    drag.entered = false;
                }
            }
            let me = MouseEvent { x, y, modifiers };
            host.send_mouse_move_event(Some(&me), 1);
        }
        InputEvent::ImeSetComposition {
            text,
            selection_from,
            selection_to,
        } => {
            dispatch_ime_set(host, &text, selection_from, selection_to);
        }
        InputEvent::ImeCommit { text } => {
            let s = cef::CefString::from(text.as_str());
            host.ime_commit_text(Some(&s), None, 0);
        }
        InputEvent::ImeCancel => {
            host.ime_cancel_composition();
        }
        InputEvent::Key {
            down,
            vk,
            character,
            modifiers,
        } => {
            // RAWKEYDOWN / KEYUP carry the VK code. CHAR carries
            // the produced text character (post-shift). For
            // printable input we send RAWKEYDOWN then CHAR on the
            // way down; for non-printable (arrows, function keys)
            // we send only RAWKEYDOWN/KEYUP.
            let mut ke = KeyEvent::default();
            ke.modifiers = modifiers;
            ke.windows_key_code = vk as i32;
            ke.native_key_code = 0;
            ke.is_system_key = 0;
            if down {
                if vk == 0x1B {
                    osr_drag_cancel(state, host, 0, 0);
                }
                if let Some(binding) = crate::cef::emacs_keys::lookup(vk, modifiers) {
                    ke.native_key_code = binding.xkb_keycode;
                }
                state.emacs_intercepted.set(None);
                ke.type_ = KeyEventType::RAWKEYDOWN;
                host.send_key_event(Some(&ke));
                if state.emacs_intercepted.take() == Some((browser_id, vk)) {
                    state.emacs_active_keys.borrow_mut().insert((browser_id, vk));
                } else if let Some(ch) = character {
                    let mut char_ev = ke.clone();
                    char_ev.type_ = KeyEventType::CHAR;
                    char_ev.character = ch;
                    char_ev.unmodified_character = ch;
                    host.send_key_event(Some(&char_ev));
                }
            } else {
                let was_emacs = state
                    .emacs_active_keys
                    .borrow_mut()
                    .remove(&(browser_id, vk));
                let emacs_binding = was_emacs.then(|| crate::cef::emacs_keys::by_vk(vk)).flatten();
                if let Some(binding) = emacs_binding {
                    // Match RAWKEYDOWN's DomCode so JS `event.code` pairs with
                    // the CDP keydown (and any suppressed_keys_ entry matches
                    // this key alone, never Control's DomCode::NONE).
                    ke.native_key_code = binding.xkb_keycode;
                }
                ke.type_ = KeyEventType::KEYUP;
                host.send_key_event(Some(&ke));
            }
        }
    }
}

fn dispatch_ime_set(host: &cef::BrowserHost, text: &str, selection_from: u32, selection_to: u32) {
    let s = cef::CefString::from(text);
    let utf16_len = text.encode_utf16().count() as u32;
    let mut underline = cef::CompositionUnderline::default();
    underline.range = cef::Range {
        from: 0,
        to: utf16_len,
    };
    underline.color = 0xFF_00_00_00;
    underline.background_color = 0x00_00_00_00;
    underline.thick = 0;
    underline.style = cef::CompositionUnderlineStyle::SOLID;
    let sel = cef::Range {
        from: selection_from.min(utf16_len),
        to: selection_to.min(utf16_len),
    };
    host.ime_set_composition(Some(&s), Some(&[underline]), None, Some(&sel));
}

/// Dispatch a `NavCmd` to the live CEF browser. Runs on the CEF
/// UI thread (called from the cmd pump).
fn dispatch_nav(browser: &cef::Browser, nav: NavCmd) {
    match nav {
        NavCmd::Back => browser.go_back(),
        NavCmd::Forward => browser.go_forward(),
        NavCmd::Reload => browser.reload(),
        NavCmd::ReloadIgnoreCache => browser.reload_ignore_cache(),
        NavCmd::Stop => browser.stop_load(),
        NavCmd::LoadUrl(url) => {
            if let Some(frame) = browser.main_frame() {
                let url_c = cef::CefString::from(url.as_str());
                frame.load_url(Some(&url_c));
                tracing::info!(url = %url, "Nav::LoadUrl");
            }
        }
        NavCmd::GoHistory { delta } => {
            if delta == 0 {
                return;
            }
            eval_js_main(browser, &format!("history.go({delta});"));
            tracing::info!(delta, "Nav::GoHistory");
        }
    }
}

// ── CEF initialization (paths + Settings) ─────────────────────────

/// Directory that contains `Release/libcef.so` (cache layout) or a
/// flat `libcef.so` (publish layout).
///
/// Order: `SOLA_CEF_DIR`, then `<prefix>/cef` next to `bin/` /
/// `libexec/` (`/opt/sola/cef`, `/oath/store/pkg/sola/cef`, …), then
/// the compile-time `install-cef` cache. Do not bake a host home
/// path into a relocated tree.
fn resolve_cef_dir() -> PathBuf {
    let has_libcef = |dir: &PathBuf| {
        dir.join("Release").join("libcef.so").is_file() || dir.join("libcef.so").is_file()
    };

    if let Ok(p) = std::env::var("SOLA_CEF_DIR") {
        let p = PathBuf::from(p);
        if has_libcef(&p) {
            return p;
        }
        tracing::warn!(
            path = %p.display(),
            "SOLA_CEF_DIR set but libcef.so missing; trying prefix then cache"
        );
    }

    if let Ok(exe) = std::env::current_exe() {
        if let Some(prefix) = exe.parent().and_then(|p| p.parent()) {
            let cand = prefix.join("cef");
            if has_libcef(&cand) {
                return cand;
            }
        }
    }

    PathBuf::from(env!("SOLA_BROWSER_CEF_DIR"))
}

fn cef_release_and_resources(cef_dir: &PathBuf) -> (PathBuf, PathBuf) {
    let release = cef_dir.join("Release");
    if release.join("libcef.so").is_file() {
        let resources = cef_dir.join("Resources");
        let resources = if resources.is_dir() {
            resources
        } else {
            release.clone()
        };
        (release, resources)
    } else {
        (cef_dir.clone(), cef_dir.clone())
    }
}

fn initialize_cef(app_id: &'static str) {
    let cef_dir = resolve_cef_dir();
    let (release, resources) = cef_release_and_resources(&cef_dir);
    tracing::info!(
        dir = %cef_dir.display(),
        release = %release.display(),
        "CEF framework dir"
    );
    let locales = resources.join("locales");
    let exe = std::env::current_exe().expect("current_exe");

    // Active profile owns the CEF user-data tree (cookies, localStorage).
    // Multi RequestContext under a shared process root does not persist
    // cookies (dogfood: YouTube login lost every restart). Profile switch
    // recycles CEF (shutdown + initialize) with this path; iced stays up.
    let cache_root = cef_abs_path(&crate::profiles::active().cef_user_data_dir());
    tracing::info!(
        path = %cache_root,
        profile = %crate::profiles::active().id,
        "CEF root_cache_path + cache_path (active profile)"
    );

    let port = pick_debug_port();
    cef_state().debug_port.set(port);
    tracing::info!(port, "CEF remote debugging");

    // Leak CEF Settings so CefString UTF-16 buffers for paths stay valid for
    // the whole process (cef-rs shallow-copies string structs on into()).
    let settings = Box::leak(Box::new({
        let mut settings = cef::Settings::default();
        settings.framework_dir_path = cef::CefString::from(&*release.to_string_lossy());
        settings.resources_dir_path = cef::CefString::from(&*resources.to_string_lossy());
        settings.locales_dir_path = cef::CefString::from(&*locales.to_string_lossy());
        settings.browser_subprocess_path = cef::CefString::from(&*exe.to_string_lossy());
        settings.root_cache_path = cef::CefString::from(cache_root.as_str());
        // Equal to root — this is the only layout that persists cookies.
        // (RequestContext under a shared process root never wrote Cookies.)
        settings.cache_path = cef::CefString::from(cache_root.as_str());
        settings.persist_session_cookies = 1;
        settings.no_sandbox = 1;
        settings.windowless_rendering_enabled = 1;
        settings.external_message_pump = 0;
        settings.multi_threaded_message_loop = 0;
        // Silence Chromium's WARNING/ERROR stderr noise (UPower probe,
        // first-run warnings, etc.). FATAL still surfaces.
        settings.log_severity = cef::LogSeverity::DISABLE;
        settings.remote_debugging_port = port as _;
        settings
    }));

    let args = cef::args::Args::new();
    let main_args = args.as_main_args();
    let mut app = BrowserCefApp::new(app_id, BrowserRenderProcessHandler::new(), port);

    let rc = cef::initialize(
        Some(main_args),
        Some(settings),
        Some(&mut app),
        std::ptr::null_mut(),
    );
    if rc <= 0 {
        panic!("cef::initialize failed (return code {rc})");
    }
    tracing::info!("CEF initialized");
}
