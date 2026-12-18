//! Pure string helpers for the browser chrome.

use crate::engine::EditCmd;

/// Whether a link click should open a background tab instead of navigating
/// in place: a left click (button 1) with Ctrl or Super held. Middle-click is
/// intentionally inert in Sola — it is filtered before it ever reaches the
/// engine, so it never opens a tab.
pub fn is_new_tab_click(mouse_button: u32, ctrl: bool, super_key: bool) -> bool {
    mouse_button == 1 && (ctrl || super_key)
}

/// Whether a hit-tested `href` should open as a background tab.
/// Drops empty / `javascript:` / `data:` so a miss can fall through to a
/// normal click instead of spawning a junk tab.
pub fn href_is_new_tab_target(href: &str) -> bool {
    let t = href.trim();
    if t.is_empty() {
        return false;
    }
    let lower = t.to_ascii_lowercase();
    if lower.starts_with("javascript:") || lower.starts_with("data:") {
        return false;
    }
    true
}

/// The WebKit editing-command string for an [`EditCmd`]. WebKit command
/// names are case-sensitive.
pub fn editing_command_name(cmd: EditCmd) -> &'static str {
    match cmd {
        EditCmd::Copy => "Copy",
        EditCmd::Cut => "Cut",
        EditCmd::Paste => "Paste",
        EditCmd::SelectAll => "SelectAll",
        EditCmd::Undo => "Undo",
        EditCmd::Redo => "Redo",
    }
}

/// URL the chrome Copy button should put on the clipboard.
///
/// Prefers the committed page URL; skips empty / `about:blank` so a
/// mid-navigation flash does not overwrite a real address. Falls back to
/// the omnibox only when that is the only non-blank candidate (typed,
/// not yet loaded).
pub fn copyable_page_url(page_url: &str, last_seen: &str, url_field: &str) -> Option<String> {
    for candidate in [page_url, last_seen, url_field] {
        let t = candidate.trim();
        if t.is_empty() || t == "about:blank" {
            continue;
        }
        return usable_clipboard_text(Some(t.to_string()));
    }
    None
}

/// Idle omnibox label: drop `https://` (and a lone trailing slash on the
/// origin). Keep `http://` so an insecure origin is still obvious.
pub fn display_url(url: &str) -> String {
    let t = url.trim();
    if t.is_empty() || t == "about:blank" {
        return String::new();
    }
    let (insecure, rest) = if let Some(rest) = t.strip_prefix("https://") {
        (false, rest)
    } else if let Some(rest) = t.strip_prefix("http://") {
        (true, rest)
    } else {
        return t.to_string();
    };
    let rest = rest.strip_prefix("www.").unwrap_or(rest);
    let rest = match rest.strip_suffix('/') {
        Some(s) if !s.contains('/') => s,
        _ => rest,
    };
    if insecure {
        format!("http://{rest}")
    } else {
        rest.to_string()
    }
}

/// Idle location-bar text: [`display_url`] without query or fragment.
/// The edit field still holds the full URL; this is display-only.
pub fn idle_display_url(url: &str) -> String {
    let shown = display_url(url);
    shown.split(['?', '#']).next().unwrap_or(&shown).to_string()
}

/// Clipboard text that is safe to apply to a field. Drops `None`, empty,
/// and control-only payloads so a failed / consumed Wayland read cannot
/// wipe the field or get written back as an empty selection.
pub fn usable_clipboard_text(text: Option<String>) -> Option<String> {
    // Keep newline / tab — markdown copy buttons and ⌘C of a block
    // would otherwise flatten to one line. Drop the rest (NUL, etc.).
    let cleaned: String = text?
        .chars()
        .filter(|c| matches!(c, '\n' | '\r' | '\t') || !c.is_control())
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(cleaned)
    }
}

/// Text safe for Wayland `xdg_toplevel.set_title`.
///
/// winit builds a `CString` and unwraps. An interior NUL — seen on a
/// restored page title (`magick-tg-…\0` from a download viewer) — aborts
/// the whole chrome process, including on the next launch.
pub fn wayland_title_text(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).collect()
}

/// Chrome window title: the page's title, else its URL, else "Browser".
/// No profile: a workspace has one, so the tab's place already says it.
/// [`wayland_title_text`] either way.
pub fn browser_window_title(page_title: &str, page_url: &str) -> String {
    [page_title, page_url]
        .into_iter()
        .map(wayland_title_text)
        .find(|t| !t.is_empty())
        .unwrap_or_else(|| "Browser".to_string())
}

pub fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

/// Pick one CEF favicon URL. Accepts `http(s)://`, `blob:`, and `data:`.
/// Prefers dynamic `blob:` icons, then raster (`png`/`ico`/`gif`/`jpg`/`webp`/`bmp`
/// or raster `data:image/*`) over SVG, taking the latest matching entry.
pub fn pick_favicon_url(urls: &[String]) -> Option<&str> {
    let refs: Vec<&str> = urls.iter().map(String::as_str).collect();
    pick_favicon_url_strs(&refs)
}

pub(crate) fn pick_favicon_url_strs<'a>(urls: &[&'a str]) -> Option<&'a str> {
    let usable: Vec<&'a str> = urls
        .iter()
        .copied()
        .map(str::trim)
        .filter(|s| {
            crate::favicon::is_http_url(s)
                || crate::favicon::is_blob_url(s)
                || crate::favicon::is_data_url(s)
        })
        .collect();
    if usable.is_empty() {
        return None;
    }
    // `blob:` URLs can only be created dynamically by script (e.g. canvas
    // spinners / status indicators), so prefer the latest `blob:` over static
    // `<link rel="icon">` entries that may remain later in `<head>`.
    if let Some(blob) = usable.iter().copied().rev().find(|s| crate::favicon::is_blob_url(s)) {
        return Some(blob);
    }
    let raster = usable.iter().copied().rev().find(|s| is_raster_favicon_url(s));
    raster.or_else(|| usable.last().copied())
}

fn is_raster_favicon_url(url: &str) -> bool {
    if crate::favicon::is_data_url(url) {
        let meta = url[5..].split(',').next().unwrap_or("");
        let mime = meta.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
        return mime.starts_with("image/") && mime != "image/svg+xml";
    }
    let l = url.to_ascii_lowercase();
    l.contains(".png")
        || l.contains(".ico")
        || l.contains(".gif")
        || l.contains(".jpg")
        || l.contains(".jpeg")
        || l.contains(".webp")
        || l.contains(".bmp")
}

/// `https://host/path` → `https://host/favicon.ico` when CEF only lists
/// `chrome://` or SVG icons that `download_image` will not decode.
pub fn fallback_favicon_url(page: &str) -> Option<String> {
    let t = page.trim();
    let lower = t.to_ascii_lowercase();
    let rest = if lower.starts_with("https://") {
        &t[8..]
    } else if lower.starts_with("http://") {
        &t[7..]
    } else {
        return None;
    };
    let hostport = rest
        .split(['/', '?', '#'])
        .next()
        .filter(|s| !s.is_empty())?;
    let host = if let Some(rest) = hostport.strip_prefix('[') {
        rest.split(']').next().unwrap_or(hostport)
    } else {
        hostport.split(':').next().unwrap_or(hostport)
    };
    if host == "127.0.0.1" || host.eq_ignore_ascii_case("localhost") {
        return None;
    }
    let scheme = if lower.starts_with("https://") {
        "https"
    } else {
        "http"
    };
    Some(format!("{scheme}://{hostport}/favicon.ico"))
}

/// Built-in scroll/tile stress page (fixed nav + tall image grid).
pub const SCROLL_STRESS_URL: &str = "sola:scroll-stress";

/// Normalize input into a navigable URL. An explicit scheme (`https:`,
/// `about:`, `mailto:`, `file:`, `sola:` …) is left intact. A local file
/// path (xdg-open `%u` for HTML — absolute, `./`, `../`, or an existing
/// relative path) becomes an absolute `file://` URL. Everything else gets
/// a scheme prefix: `http://` for localhost / loopback (local servers almost
/// never present a trusted cert), `https://` otherwise. `host:port` (digits
/// after the colon) counts as a bare host, not a scheme.
pub fn normalize_url(s: &str) -> String {
    // Shortcuts → built-in stress page.
    let lower = s.trim().to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "sola:scroll-stress" | "sola://scroll-stress" | "about:scroll-stress" | "scroll-stress"
    ) {
        return SCROLL_STRESS_URL.to_string();
    }
    sola_core::omnibox::normalize_url(s)
}

/// Schemes the browser loads itself. A navigation to any other (`mailto:`,
/// `claude-cli:`, `steam:`) goes to Sola's opener instead.
const OWN_SCHEMES: &[&str] = &[
    "http", "https", "file", "about", "data", "blob", "javascript", "view-source",
    "chrome", "chrome-extension", "chrome-error", "devtools", "filesystem", "ws", "wss", "sola",
];

/// The scheme of `url` when the browser does not load it.
pub fn outside_scheme(url: &str) -> Option<String> {
    match sola_kit::sola_open::Target::parse(url, std::path::Path::new("/"))? {
        sola_kit::sola_open::Target::Link { scheme, .. } => {
            (!OWN_SCHEMES.contains(&scheme.as_str())).then_some(scheme)
        }
        sola_kit::sola_open::Target::File { .. } => None,
    }
}

/// HTML for [`SCROLL_STRESS_URL`] (embedded asset).
pub fn scroll_stress_html() -> &'static str {
    include_str!("../assets/scroll-stress.html")
}

// Address-or-search and Kagi URLs are shared with the launcher's Browser
// field: `sola_core::omnibox`.
pub use sola_core::omnibox::{is_kagi_search_url, kagi_lucky_url, kagi_search_url, looks_like_url};

/// Turn chrome input into a final navigation target: the URL itself when it
/// looks like one, otherwise a Kagi search for the text. Empty input yields an
/// empty string (the caller does nothing).
pub fn resolve_query(s: &str) -> String {
    let t = s.trim();
    if t.is_empty() {
        return String::new();
    }
    if looks_like_url(t) {
        normalize_url(t)
    } else {
        kagi_search_url(t)
    }
}

/// Enter / Shift+Enter target for the location bar.
///
/// `highlighted` is a history row the user actually selected. Pass `None`
/// otherwise — the first search hit must not replace the typed URL.
/// A URL-like token navigates, and a search query uses Kagi lucky.
/// Shift+Enter (`search_results`) always opens the Kagi results page.
pub fn omnibox_submit_url(typed: &str, highlighted: Option<&str>, search_results: bool) -> String {
    let typed = typed.trim();
    if typed.is_empty() {
        return String::new();
    }
    if search_results {
        return kagi_search_url(typed);
    }
    if let Some(url) = highlighted.filter(|u| !u.is_empty()) {
        return url.to_string();
    }
    if looks_like_url(typed) {
        resolve_query(typed)
    } else {
        kagi_lucky_url(typed)
    }
}

/// One-line history subtitle: no query string, middle-ellipsis if long.
pub fn compact_history_url(url: &str) -> String {
    truncate(&idle_display_url(url), 72)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_tab_click_rules() {
        // Left-click with ctrl or super opens a background tab.
        assert!(is_new_tab_click(1, true, false));
        assert!(is_new_tab_click(1, false, true));
        // Plain left-click navigates in place.
        assert!(!is_new_tab_click(1, false, false));
        // Middle-click is inert — never a new tab, with or without modifiers.
        assert!(!is_new_tab_click(2, false, false));
        assert!(!is_new_tab_click(2, true, true));
        // Right-click is the context menu, not a new tab.
        assert!(!is_new_tab_click(3, true, true));
    }

    #[test]
    fn href_is_new_tab_target_rejects_junk() {
        assert!(href_is_new_tab_target("https://imdb.com/title/tt1"));
        assert!(href_is_new_tab_target("https://imdb.com/title/tt1#top"));
        assert!(!href_is_new_tab_target(""));
        assert!(!href_is_new_tab_target("   "));
        assert!(!href_is_new_tab_target("javascript:void(0)"));
        assert!(!href_is_new_tab_target("data:text/html,hi"));
    }

    #[test]
    fn window_title_strips_interior_nul() {
        let raw = "magick-tg-P98v8XUbFBC6uv9Jd58pTwIuN1fnM\0";
        let title =
            browser_window_title(raw, "https://digitalarchives.wa.gov/DigitalObject/Download/abc");
        assert_eq!(title, "magick-tg-P98v8XUbFBC6uv9Jd58pTwIuN1fnM");
        assert!(std::ffi::CString::new(title).is_ok());
    }

    #[test]
    fn window_title_nul_only_falls_back_to_url() {
        let title = browser_window_title("\0", "https://example.com/a");
        assert_eq!(title, "https://example.com/a");
        assert!(std::ffi::CString::new(title.clone()).is_ok());
        assert_eq!(browser_window_title("\0", ""), "Browser");
    }

    #[test]
    fn display_url_strips_https() {
        assert_eq!(display_url("https://example.com/"), "example.com");
        assert_eq!(
            display_url("https://www.example.com/path"),
            "example.com/path"
        );
        assert_eq!(display_url("http://example.com/x"), "http://example.com/x");
        assert_eq!(display_url("about:blank"), "");
        assert_eq!(display_url(""), "");
    }

    #[test]
    fn idle_display_url_drops_query_and_fragment() {
        assert_eq!(
            idle_display_url(
                "https://exitgroup.dev/authorize?response_type=code&client_id=wl-long"
            ),
            "exitgroup.dev/authorize"
        );
        assert_eq!(
            idle_display_url("https://example.com/path#section"),
            "example.com/path"
        );
        assert_eq!(idle_display_url("https://example.com/"), "example.com");
        assert_eq!(
            idle_display_url("http://example.com/login?next=/app"),
            "http://example.com/login"
        );
    }

    #[test]
    fn copyable_page_url_prefers_committed() {
        assert_eq!(
            copyable_page_url(
                "https://example.com/page",
                "https://example.com/page",
                "typed-draft",
            ),
            Some("https://example.com/page".into())
        );
    }

    #[test]
    fn copyable_page_url_skips_blank_and_uses_last_seen() {
        assert_eq!(
            copyable_page_url("about:blank", "https://example.com/", ""),
            Some("https://example.com/".into())
        );
        assert_eq!(
            copyable_page_url("", "", "github.com"),
            Some("github.com".into())
        );
        assert_eq!(copyable_page_url("about:blank", "", ""), None);
        assert_eq!(copyable_page_url("", "", "   "), None);
    }

    #[test]
    fn usable_clipboard_text_rejects_empty() {
        assert_eq!(usable_clipboard_text(None), None);
        assert_eq!(usable_clipboard_text(Some(String::new())), None);
        assert_eq!(usable_clipboard_text(Some(" \t\n".into())), None);
        assert_eq!(
            usable_clipboard_text(Some("hello".into())),
            Some("hello".into())
        );
        assert_eq!(
            usable_clipboard_text(Some("a\u{0}b".into())),
            Some("ab".into())
        );
        assert_eq!(
            usable_clipboard_text(Some("a\nb\t c".into())),
            Some("a\nb\t c".into())
        );
    }

    #[test]
    fn editing_command_names_match_webkit() {
        use crate::engine::EditCmd;
        assert_eq!(editing_command_name(EditCmd::Copy), "Copy");
        assert_eq!(editing_command_name(EditCmd::Cut), "Cut");
        assert_eq!(editing_command_name(EditCmd::Paste), "Paste");
        assert_eq!(editing_command_name(EditCmd::SelectAll), "SelectAll");
        assert_eq!(editing_command_name(EditCmd::Undo), "Undo");
        assert_eq!(editing_command_name(EditCmd::Redo), "Redo");
    }

    #[test]
    fn truncate_leaves_short_strings_untouched() {
        assert_eq!(truncate("hi", 20), "hi");
    }

    #[test]
    fn truncate_shortens_long_strings_within_budget() {
        let out = truncate("a very long tab title indeed", 10);
        assert_eq!(out, "a very lo…");
        assert!(out.chars().count() <= 10, "got {out:?}");
    }

    #[test]
    fn pick_favicon_url_prefers_raster() {
        let urls = [
            "https://example.com/favicon.svg".into(),
            "https://example.com/favicon-32.png".into(),
        ];
        assert_eq!(
            pick_favicon_url(&urls),
            Some("https://example.com/favicon-32.png")
        );
    }

    #[test]
    fn pick_favicon_url_accepts_blob_and_data_and_skips_internal() {
        let urls = [
            "data:image/png;base64,xx".into(),
            "https://a/favicon.ico".into(),
        ];
        // Both are raster; the later entry wins.
        assert_eq!(pick_favicon_url(&urls), Some("https://a/favicon.ico"));

        // Dynamic data: URL placed last (or alone) is accepted.
        let data_last = [
            "https://a/favicon.ico".into(),
            "data:image/png;base64,xx".into(),
        ];
        assert_eq!(
            pick_favicon_url(&data_last),
            Some("data:image/png;base64,xx")
        );
        assert_eq!(
            pick_favicon_url(&["data:image/svg+xml,%3Csvg%3E%3C/svg%3E".into()]),
            Some("data:image/svg+xml,%3Csvg%3E%3C/svg%3E")
        );

        // Dynamic blob: URL wins even when a static raster link appears after it.
        let blob_first = [
            "blob:https://illuno.io/abc-123".into(),
            "https://illuno.io/icon.png".into(),
        ];
        assert_eq!(
            pick_favicon_url(&blob_first),
            Some("blob:https://illuno.io/abc-123")
        );
        let blob_last = [
            "https://illuno.io/icon.png".into(),
            "blob:https://illuno.io/def-456".into(),
        ];
        assert_eq!(
            pick_favicon_url(&blob_last),
            Some("blob:https://illuno.io/def-456")
        );

        // Internal browser schemes are still skipped.
        assert_eq!(pick_favicon_url(&["chrome://theme/IDR".into()]), None);
    }

    #[test]
    fn fallback_favicon_url_uses_origin() {
        assert_eq!(
            fallback_favicon_url("https://github.com/sola/sola"),
            Some("https://github.com/favicon.ico".into())
        );
        assert_eq!(fallback_favicon_url("about:blank"), None);
        assert_eq!(fallback_favicon_url("http://127.0.0.1:9222/"), None);
    }

    #[test]
    fn normalize_url_adds_scheme_to_bare_host() {
        assert_eq!(normalize_url("example.com"), "https://example.com");
    }

    #[test]
    fn normalize_url_keeps_explicit_scheme() {
        assert_eq!(normalize_url("https://example.com"), "https://example.com");
        assert_eq!(normalize_url("about:blank"), "about:blank");
        assert_eq!(normalize_url("file:///home/x"), "file:///home/x");
    }

    #[test]
    fn normalize_url_treats_absolute_path_as_file() {
        assert_eq!(normalize_url("/tmp/index.html"), "file:///tmp/index.html");
        assert_eq!(
            normalize_url("  /home/me/page.html  "),
            "file:///home/me/page.html"
        );
    }

    #[test]
    fn normalize_url_treats_relative_existing_file_as_file() {
        let cwd = std::env::current_dir().unwrap();
        let dir = cwd.join("target");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("normalize-url-relative.html");
        std::fs::write(&path, "<html></html>").unwrap();
        let rel = path.strip_prefix(&cwd).unwrap().to_str().unwrap();
        let url = normalize_url(rel);
        let canon = path.canonicalize().unwrap();
        assert_eq!(url, format!("file://{}", canon.display()));
        assert!(
            !url.starts_with("https://"),
            "relative HTML must not become https://…: {url}"
        );
    }

    #[test]
    fn normalize_url_does_not_https_prefix_dot_slash_path() {
        let url = normalize_url("./no-such-sola-page.html");
        assert!(
            url.starts_with("file://"),
            "explicit relative path is a file URL, got {url}"
        );
        assert!(!url.starts_with("https://"));
    }

    #[test]
    fn normalize_url_treats_host_port_as_bare_host() {
        assert_eq!(normalize_url("localhost:3000"), "http://localhost:3000");
        assert_eq!(
            normalize_url("192.168.1.1:8080"),
            "https://192.168.1.1:8080"
        );
    }

    #[test]
    fn normalize_url_uses_http_for_loopback() {
        assert_eq!(normalize_url("localhost"), "http://localhost");
        assert_eq!(normalize_url("LocalHost/path"), "http://LocalHost/path");
        assert_eq!(
            normalize_url("app.localhost:5173"),
            "http://app.localhost:5173"
        );
        assert_eq!(normalize_url("127.0.0.1"), "http://127.0.0.1");
        assert_eq!(normalize_url("127.0.0.1:8080"), "http://127.0.0.1:8080");
        assert_eq!(normalize_url("[::1]"), "http://[::1]");
        assert_eq!(normalize_url("[::1]:3000"), "http://[::1]:3000");
        assert_eq!(normalize_url("::1"), "http://[::1]");
    }

    #[test]
    fn normalize_url_keeps_explicit_http_on_loopback() {
        assert_eq!(
            normalize_url("https://localhost:3000"),
            "https://localhost:3000"
        );
    }

    #[test]
    fn looks_like_url_accepts_hosts_schemes_and_localhost() {
        assert!(looks_like_url("github.com"));
        assert!(looks_like_url("https://github.com"));
        assert!(looks_like_url("about:blank"));
        assert!(looks_like_url("192.168.1.1"));
        assert!(looks_like_url("localhost"));
        assert!(looks_like_url("localhost:3000"));
        assert!(looks_like_url("127.0.0.1:8080"));
        assert!(looks_like_url("[::1]"));
        assert!(looks_like_url("::1"));
    }

    #[test]
    fn looks_like_url_rejects_searches() {
        assert!(!looks_like_url("weather"));
        assert!(!looks_like_url("rust programming language"));
        assert!(!looks_like_url("how to tie a tie"));
        assert!(!looks_like_url(""));
        assert!(!looks_like_url(".")); // lone dot is not a host
    }

    #[test]
    fn resolve_query_navigates_to_urls() {
        assert_eq!(resolve_query("github.com"), "https://github.com");
        assert_eq!(resolve_query("https://slate.auto"), "https://slate.auto");
        assert_eq!(resolve_query("localhost:3000"), "http://localhost:3000");
    }

    #[test]
    fn resolve_query_searches_kagi_for_text() {
        assert_eq!(
            resolve_query("how to tie a tie"),
            "https://kagi.com/search?q=how%20to%20tie%20a%20tie"
        );
        assert_eq!(
            resolve_query("weather"),
            "https://kagi.com/search?q=weather"
        );
        assert_eq!(
            kagi_lucky_url("weather"),
            "https://kagi.com/search?q=%5Cweather"
        );
    }

    #[test]
    fn resolve_query_encodes_reserved_characters() {
        assert_eq!(
            resolve_query("rust & c++"),
            "https://kagi.com/search?q=rust%20%26%20c%2B%2B"
        );
    }

    #[test]
    fn resolve_query_empty_is_empty() {
        assert_eq!(resolve_query("   "), "");
    }

    #[test]
    fn omnibox_enter_is_lucky_for_search() {
        assert_eq!(
            omnibox_submit_url("weather", None, false),
            kagi_lucky_url("weather")
        );
        assert_eq!(
            omnibox_submit_url("weather", None, true),
            kagi_search_url("weather")
        );
        assert_eq!(
            omnibox_submit_url("weather", Some("https://weather.gov/"), false),
            "https://weather.gov/"
        );
        assert_eq!(
            omnibox_submit_url("weather", Some("https://weather.gov/"), true),
            kagi_search_url("weather")
        );
        assert_eq!(
            omnibox_submit_url("github.com", None, false),
            "https://github.com"
        );
        assert!(is_kagi_search_url(&kagi_lucky_url("rust")));
        assert!(is_kagi_search_url(&kagi_search_url("rust")));
        assert!(!is_kagi_search_url("https://kagi.com/"));
    }
}
