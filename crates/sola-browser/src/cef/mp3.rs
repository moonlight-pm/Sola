//! CEF integration for the in-browser MP3 player.
//!
//! Coordinates two CEF threads safely via a process-wide mutex registry:
//! - **UI thread (`TID_UI`)**: `DownloadHandler`, `DisplayHandler`,
//!   `RequestHandler::on_before_browse`, `LifeSpanHandler::on_before_close`,
//!   and `LoadMp3Task`.
//! - **IO thread (`TID_IO`)**: `RequestHandler::resource_request_handler`,
//!   `Mp3ServeResourceRequestHandler`, `Mp3SniffResourceRequestHandler`, and
//!   `HtmlResourceHandler`.
//!
//! Never touches `cef_state()` from `TID_IO`.

use std::collections::HashMap;
use std::os::raw::c_int;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use cef::rc::Rc;
use cef::{
    ImplBrowser, ImplBrowserHost, ImplFrame, ImplRequest, ImplResourceHandler,
    ImplResourceRequestHandler, ImplResponse, ImplTask, ResourceHandler, ResourceRequestHandler,
    Task, WrapResourceHandler, WrapResourceRequestHandler, WrapTask,
};

use crate::mp3_player::{
    self, Mp3PlayerSpec, display_title, filename_from_disposition, is_attachment_disposition,
    is_mp3_mime, parse_local_mp3_path, render_player_html, strip_fragment,
};

const PENDING_ANY_TTL: Duration = Duration::from_secs(15);
const ALLOW_DOWNLOAD_TTL: Duration = Duration::from_secs(30);
const METHOD_TTL: Duration = Duration::from_secs(30);
const INLINE_DEDUP_TTL: Duration = Duration::from_secs(5);

#[derive(Clone)]
struct ActivePlayer {
    norm_url: String,
    download_url: String,
    download_token: String,
    spec: Mp3PlayerSpec,
}

struct PendingAny {
    spec: Mp3PlayerSpec,
    created: Instant,
}

struct TimedMethod {
    method: String,
    created: Instant,
}

#[derive(Default)]
struct Registry {
    /// Queued player navigation for a known `browser_id`: `(browser_id, norm_url)`.
    pending: HashMap<(i32, String), Mp3PlayerSpec>,
    /// Queued player navigation for a newly opened tab whose `browser_id` is
    /// not minted yet (e.g. a web app opening a same-site MP3 in a new window).
    pending_any: HashMap<String, PendingAny>,
    /// Currently active MP3 player tabs, keyed by `browser_id`.
    active: HashMap<i32, ActivePlayer>,
    /// Explicitly approved downloads triggered by the player's Download button.
    allowed_downloads: HashMap<(i32, String), Instant>,
    /// Request method observed in `DownloadHandler::can_download`.
    download_methods: HashMap<(i32, String), TimedMethod>,
    /// Short-lived deduplication for inline `on_resource_response` reloads.
    inline_redirecting: HashMap<(i32, String), Instant>,
}

impl Registry {
    fn prune(&mut self, now: Instant) {
        self.pending_any
            .retain(|_, v| now.saturating_duration_since(v.created) < PENDING_ANY_TTL);
        self.allowed_downloads
            .retain(|_, t| now.saturating_duration_since(*t) < ALLOW_DOWNLOAD_TTL);
        self.download_methods
            .retain(|_, v| now.saturating_duration_since(v.created) < METHOD_TTL);
        self.inline_redirecting
            .retain(|_, t| now.saturating_duration_since(*t) < INLINE_DEDUP_TTL);
    }
}

fn registry() -> &'static Mutex<Registry> {
    static REG: OnceLock<Mutex<Registry>> = OnceLock::new();
    REG.get_or_init(|| Mutex::new(Registry::default()))
}

fn cef_userfree_str(s: &cef::CefStringUserfree) -> String {
    cef::CefString::from(s).to_string()
}

fn norm_key(url: &str) -> String {
    strip_fragment(url).to_string()
}

/// Record the HTTP method from `DownloadHandler::can_download` (`TID_UI`).
pub(super) fn note_download_method(browser_id: i32, url: &str, method: &str) {
    if url.is_empty() || method.is_empty() {
        return;
    }
    let now = Instant::now();
    let mut reg = registry().lock().unwrap();
    reg.prune(now);
    reg.download_methods.insert(
        (browser_id, norm_key(url)),
        TimedMethod {
            method: method.to_ascii_uppercase(),
            created: now,
        },
    );
}

/// True if `can_download` saw a non-GET request (e.g. `POST`) for this URL.
pub(super) fn is_non_get_download(browser_id: i32, url: &str, original_url: &str) -> bool {
    let now = Instant::now();
    let mut reg = registry().lock().unwrap();
    reg.prune(now);
    for candidate in [url, original_url] {
        if candidate.is_empty() {
            continue;
        }
        if let Some(rec) = reg.download_methods.remove(&(browser_id, norm_key(candidate))) {
            return rec.method != "GET";
        }
    }
    false
}

/// Consume an explicit Download-button allowance if present (`TID_UI`).
pub(super) fn take_allowed_download(browser_id: i32, url: &str, original_url: &str) -> bool {
    let now = Instant::now();
    let mut reg = registry().lock().unwrap();
    reg.prune(now);
    for candidate in [url, original_url] {
        if candidate.is_empty() {
            continue;
        }
        if reg
            .allowed_downloads
            .remove(&(browser_id, norm_key(candidate)))
            .is_some()
        {
            return true;
        }
    }
    false
}

/// Queue an MP3 player load for a specific `browser_id` (`TID_UI` or `TID_IO`).
pub(super) fn register_pending(browser_id: i32, spec: Mp3PlayerSpec) {
    let key = (browser_id, norm_key(&spec.audio_url));
    let mut reg = registry().lock().unwrap();
    reg.pending.insert(key, spec);
}

/// Queue an MP3 player load for the next tab navigating to `spec.audio_url`.
pub(super) fn register_pending_any(spec: Mp3PlayerSpec) {
    let now = Instant::now();
    let key = norm_key(&spec.audio_url);
    let mut reg = registry().lock().unwrap();
    reg.prune(now);
    reg.pending_any.insert(key, PendingAny { spec, created: now });
}

/// Move a pending spec from `(browser_id, url)` into `pending_any` when a web
/// app tab delegates the MP3 to a new Browser window.
fn promote_pending_to_any(browser_id: i32, url: &str) {
    let key = norm_key(url);
    let now = Instant::now();
    let mut reg = registry().lock().unwrap();
    reg.prune(now);
    if let Some(spec) = reg.pending.remove(&(browser_id, key.clone())) {
        reg.pending_any.insert(key, PendingAny { spec, created: now });
    }
}

/// Clear active MP3 player state when a tab navigates to a different URL (`TID_UI`).
pub(super) fn on_main_frame_navigate(browser_id: i32, url: &str) {
    let norm = norm_key(url);
    let mut reg = registry().lock().unwrap();
    if let Some(active) = reg.active.get(&browser_id) {
        if active.norm_url != norm {
            reg.active.remove(&browser_id);
        }
    }
    reg.inline_redirecting
        .retain(|(bid, u), _| *bid != browser_id || *u == norm);
}

/// Drop all state for a closed browser (`TID_UI`).
pub(super) fn forget_browser(browser_id: i32) {
    let mut reg = registry().lock().unwrap();
    reg.active.remove(&browser_id);
    reg.pending.retain(|(bid, _), _| *bid != browser_id);
    reg.allowed_downloads.retain(|(bid, _), _| *bid != browser_id);
    reg.download_methods.retain(|(bid, _), _| *bid != browser_id);
    reg.inline_redirecting.retain(|(bid, _), _| *bid != browser_id);
}

/// Handle a play-position report from our MP3 player page (`TID_UI`).
pub(super) fn handle_position_update(browser: Option<&cef::Browser>, payload: &str) {
    let Some(browser) = browser else { return };
    let Some((token, secs)) = mp3_player::parse_position_message(payload) else {
        return;
    };
    let bid = browser.identifier();
    let url = {
        let reg = registry().lock().unwrap();
        let Some(active) = reg.active.get(&bid) else {
            return;
        };
        if active.download_token != token {
            return;
        }
        active.spec.audio_url.clone()
    };
    mp3_player::save_position(&url, secs);
}

/// Handle a Download button click from our MP3 player page (`TID_UI`).
pub(super) fn handle_download_request(browser: Option<&cef::Browser>, token: &str) {
    let Some(browser) = browser else { return };
    if token.is_empty() {
        return;
    }
    let bid = browser.identifier();
    let download_url = {
        let now = Instant::now();
        let mut reg = registry().lock().unwrap();
        reg.prune(now);
        let Some(active) = reg.active.get(&bid) else {
            return;
        };
        if active.download_token != token || !active.spec.downloadable {
            tracing::warn!(browser_id = bid, "mp3 player: rejected download token");
            return;
        }
        let url = active.download_url.clone();
        reg.allowed_downloads.insert((bid, norm_key(&url)), now);
        url
    };
    if let Some(host) = browser.host() {
        tracing::info!(browser_id = bid, url = %download_url, "mp3 player: starting requested download");
        let s = cef::CefString::from(download_url.as_str());
        host.start_download(Some(&s));
    }
}

/// Schedule navigating `browser` to our MP3 player on `TID_UI`.
pub(super) fn post_load_player(browser: cef::Browser, url: String, stop_first: bool) {
    let mut task = LoadMp3Task::new(browser, url, stop_first);
    cef::post_task(
        cef::ThreadId::from(cef::sys::cef_thread_id_t::TID_UI),
        Some(&mut task),
    );
}

cef::wrap_task! {
    struct LoadMp3Task {
        browser: cef::Browser,
        url: String,
        stop_first: bool,
    }

    impl Task {
        fn execute(&self) {
            let bid = self.browser.identifier();
            if super::engine::should_open_mp3_in_new_tab(bid, &self.url) {
                if self.stop_first {
                    self.browser.stop_load();
                }
                promote_pending_to_any(bid, &self.url);
                super::engine::open_mp3_chrome_tab(self.url.clone());
                return;
            }
            if self.stop_first {
                self.browser.stop_load();
            }
            if let Some(frame) = self.browser.main_frame() {
                if frame.is_valid() != 0 {
                    let s = cef::CefString::from(self.url.as_str());
                    frame.load_url(Some(&s));
                }
            }
        }
    }
}

/// Entry point from `BrowserRequestHandler::resource_request_handler` (`TID_IO`).
///
/// Only touches top-level main-frame navigations (`is_navigation != 0`,
/// `is_download == 0`, `frame.is_main() != 0`). Media subresources (`<audio>`)
/// have `is_navigation == 0` and always return `None` so Chromium's normal
/// network/file loader streams them with full cookies, auth, and Range support.
pub(super) fn resource_request_handler(
    browser: Option<&mut cef::Browser>,
    frame: Option<&mut cef::Frame>,
    request: Option<&mut cef::Request>,
    is_navigation: c_int,
    is_download: c_int,
) -> Option<cef::ResourceRequestHandler> {
    if crate::profiles::is_external() {
        return None;
    }
    if is_navigation == 0 || is_download != 0 {
        return None;
    }
    let (Some(browser), Some(frame), Some(request)) = (browser, frame, request) else {
        return None;
    };
    if frame.is_main() == 0 {
        return None;
    }
    let url = cef_userfree_str(&request.url());
    if !mp3_player::is_supported_scheme(&url) {
        return None;
    }
    let method = cef_userfree_str(&request.method());
    if !method.eq_ignore_ascii_case("GET") {
        return None;
    }
    let bid = browser.identifier();

    // 1. Queued player navigation (from on_before_download / inline sniff / reload).
    if let Some(spec) = take_spec_for_serve(bid, &url) {
        return Some(build_serve_handler(bid, spec));
    }

    // 2. Direct local `file://.../*.mp3` file (only when the file exists).
    if let Some(path) = parse_local_mp3_path(&url) {
        if path.is_file() {
            let total_bytes = std::fs::metadata(&path).ok().map(|m| m.len());
            let title = path
                .file_name()
                .and_then(|n| n.to_str())
                .map(str::to_string)
                .unwrap_or_else(|| display_title("", &url, ""));
            let spec = Mp3PlayerSpec {
                audio_url: url,
                title,
                total_bytes,
                autoplay: true,
                downloadable: false,
                resume_secs: None,
            };
            return Some(build_serve_handler(bid, spec));
        }
    }

    // 3. HTTP(S) main-frame GET navigation: sniff response headers for inline audio/mpeg.
    let lower = url.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        return Some(Mp3SniffResourceRequestHandler::new(bid));
    }

    None
}

fn take_spec_for_serve(browser_id: i32, url: &str) -> Option<Mp3PlayerSpec> {
    let norm = norm_key(url);
    let now = Instant::now();
    let mut reg = registry().lock().unwrap();
    reg.prune(now);

    if let Some(spec) = reg.pending.remove(&(browser_id, norm.clone())) {
        reg.inline_redirecting.remove(&(browser_id, norm));
        return Some(spec);
    }
    if let Some(entry) = reg.pending_any.remove(&norm) {
        reg.inline_redirecting.remove(&(browser_id, norm));
        return Some(entry.spec);
    }
    // Reload (⌘R) of an already-open MP3 player tab: re-serve cleanly without
    // re-triggering a download cancel round-trip.
    if let Some(active) = reg.active.get(&browser_id) {
        if active.norm_url == norm {
            let mut spec = active.spec.clone();
            spec.audio_url = url.to_string();
            return Some(spec);
        }
    }
    None
}

fn build_serve_handler(browser_id: i32, mut spec: Mp3PlayerSpec) -> cef::ResourceRequestHandler {
    spec.resume_secs = mp3_player::load_position(&spec.audio_url);
    let rendered = render_player_html(&spec);
    let url = spec.audio_url.clone();
    let resume_secs = spec.resume_secs;
    let active = ActivePlayer {
        norm_url: norm_key(&url),
        download_url: url.clone(),
        download_token: rendered.download_token,
        spec,
    };
    registry().lock().unwrap().active.insert(browser_id, active);
    tracing::info!(browser_id, %url, ?resume_secs, "serving in-browser MP3 player");
    Mp3ServeResourceRequestHandler::new(
        Arc::<[u8]>::from(rendered.html.into_bytes()),
        Arc::<str>::from(rendered.csp),
    )
}

cef::wrap_resource_request_handler! {
    struct Mp3ServeResourceRequestHandler {
        html: Arc<[u8]>,
        csp: Arc<str>,
    }

    impl ResourceRequestHandler {
        fn on_before_resource_load(
            &self,
            _browser: Option<&mut cef::Browser>,
            _frame: Option<&mut cef::Frame>,
            _request: Option<&mut cef::Request>,
            _callback: Option<&mut cef::Callback>,
        ) -> cef::ReturnValue {
            // IMPORTANT: `ReturnValue::default()` in cef-rs is `CANCEL`.
            cef::ReturnValue::CONTINUE
        }

        fn resource_handler(
            &self,
            _browser: Option<&mut cef::Browser>,
            _frame: Option<&mut cef::Frame>,
            _request: Option<&mut cef::Request>,
        ) -> Option<cef::ResourceHandler> {
            Some(HtmlResourceHandler::new(
                self.html.clone(),
                self.csp.clone(),
                Arc::new(Mutex::new(0usize)),
            ))
        }
    }
}

cef::wrap_resource_request_handler! {
    struct Mp3SniffResourceRequestHandler {
        browser_id: i32,
    }

    impl ResourceRequestHandler {
        fn on_before_resource_load(
            &self,
            _browser: Option<&mut cef::Browser>,
            _frame: Option<&mut cef::Frame>,
            _request: Option<&mut cef::Request>,
            _callback: Option<&mut cef::Callback>,
        ) -> cef::ReturnValue {
            // IMPORTANT: `ReturnValue::default()` in cef-rs is `CANCEL`.
            cef::ReturnValue::CONTINUE
        }

        fn on_resource_response(
            &self,
            browser: Option<&mut cef::Browser>,
            frame: Option<&mut cef::Frame>,
            request: Option<&mut cef::Request>,
            response: Option<&mut cef::Response>,
        ) -> c_int {
            let (Some(browser), Some(frame), Some(request), Some(response)) =
                (browser, frame, request, response)
            else {
                return 0;
            };
            if frame.is_main() == 0 {
                return 0;
            }
            let status = response.status();
            if !(200..300).contains(&status) {
                return 0;
            }
            let method = cef_userfree_str(&request.method());
            if !method.eq_ignore_ascii_case("GET") {
                return 0;
            }
            let mime = cef_userfree_str(&response.mime_type());
            if !is_mp3_mime(&mime) {
                return 0;
            }
            let cd_name = cef::CefString::from("Content-Disposition");
            let cd = cef_userfree_str(&response.header_by_name(Some(&cd_name)));
            // Attachments flow through DownloadHandler::on_before_download.
            if is_attachment_disposition(&cd) {
                return 0;
            }
            let url = cef_userfree_str(&request.url());
            if !mp3_player::is_supported_scheme(&url) {
                return 0;
            }
            let bid = self.browser_id;
            let norm = norm_key(&url);
            {
                let now = Instant::now();
                let mut reg = registry().lock().unwrap();
                reg.prune(now);
                if reg.inline_redirecting.contains_key(&(bid, norm.clone())) {
                    return 0;
                }
                reg.inline_redirecting.insert((bid, norm), now);
            }
            let cl_name = cef::CefString::from("Content-Length");
            let total_bytes = cef_userfree_str(&response.header_by_name(Some(&cl_name)))
                .trim()
                .parse::<u64>()
                .ok()
                .filter(|&n| n > 0);
            let disp_name = filename_from_disposition(&cd).unwrap_or_default();
            let title = display_title(&disp_name, &url, "");
            let spec = Mp3PlayerSpec {
                audio_url: url.clone(),
                title,
                total_bytes,
                autoplay: true,
                downloadable: true,
                resume_secs: None,
            };
            tracing::info!(browser_id = bid, %url, %mime, "inline MP3 response → player");
            register_pending(bid, spec);
            post_load_player(browser.clone(), url, true);
            0
        }
    }
}

cef::wrap_resource_handler! {
    struct HtmlResourceHandler {
        bytes: Arc<[u8]>,
        csp: Arc<str>,
        offset: Arc<Mutex<usize>>,
    }

    impl ResourceHandler {
        fn open(
            &self,
            _request: Option<&mut cef::Request>,
            handle_request: Option<&mut c_int>,
            _callback: Option<&mut cef::Callback>,
        ) -> c_int {
            if let Some(flag) = handle_request {
                *flag = 1;
            }
            1
        }

        fn response_headers(
            &self,
            response: Option<&mut cef::Response>,
            response_length: Option<&mut i64>,
            _redirect_url: Option<&mut cef::CefString>,
        ) {
            if let Some(resp) = response {
                resp.set_status(200);
                let ok = cef::CefString::from("OK");
                resp.set_status_text(Some(&ok));
                let mime = cef::CefString::from("text/html");
                resp.set_mime_type(Some(&mime));
                let charset = cef::CefString::from("utf-8");
                resp.set_charset(Some(&charset));
                let cc_k = cef::CefString::from("Cache-Control");
                let cc_v = cef::CefString::from("no-store");
                resp.set_header_by_name(Some(&cc_k), Some(&cc_v), 1);
                let csp_k = cef::CefString::from("Content-Security-Policy");
                let csp_v = cef::CefString::from(self.csp.as_ref());
                resp.set_header_by_name(Some(&csp_k), Some(&csp_v), 1);
            }
            if let Some(len) = response_length {
                *len = self.bytes.len() as i64;
            }
        }

        fn skip(
            &self,
            bytes_to_skip: i64,
            bytes_skipped: Option<&mut i64>,
            _callback: Option<&mut cef::ResourceSkipCallback>,
        ) -> c_int {
            let mut off = self.offset.lock().unwrap();
            let remaining = self.bytes.len().saturating_sub(*off);
            let step = (bytes_to_skip.max(0) as usize).min(remaining);
            *off += step;
            if let Some(out) = bytes_skipped {
                *out = step as i64;
            }
            1
        }

        fn read(
            &self,
            data_out: *mut u8,
            bytes_to_read: c_int,
            bytes_read: Option<&mut c_int>,
            _callback: Option<&mut cef::ResourceReadCallback>,
        ) -> c_int {
            let mut off = self.offset.lock().unwrap();
            let remaining = self.bytes.len().saturating_sub(*off);
            if remaining == 0 || bytes_to_read <= 0 || data_out.is_null() {
                if let Some(out) = bytes_read {
                    *out = 0;
                }
                return 0;
            }
            let n = remaining.min(bytes_to_read as usize);
            unsafe {
                std::ptr::copy_nonoverlapping(self.bytes.as_ptr().add(*off), data_out, n);
            }
            *off += n;
            if let Some(out) = bytes_read {
                *out = n as c_int;
            }
            1
        }
    }
}
