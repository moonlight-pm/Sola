//! Open http(s) URLs in **sola-browser** (Sola's product browser).
//!
//! All Sola surfaces that open links should call [`open`] so behaviour
//! stays consistent:
//!
//! - `solactl open` (and `xdg-open` / terminal `open` when MIME points here)
//! - sola-shell handling of `Topic::OpenUrl`
//! - terminal / mail clickable links
//!
//! Spawns `paths::bin_path("sola-browser")` (`/bin` on Oath, `/opt/sola/bin`
//! on NixOS). Override the binary with `SOLA_BROWSER`. No other browser
//! fallback.
//!
//! When sola-browser is already running, [`open`] first writes the URL to
//! `chrome.sock` (the iced singleton). Only if that fails does it start
//! `sola-browser --open <url>` ([`crate::opener`]), which has the session
//! start the browser and hands it the URL.

use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Env override for the sola-browser binary (defaults to
/// [`crate::paths::bin_path`] `"sola-browser"`).
pub const SOLA_BROWSER_ENV: &str = "SOLA_BROWSER";

/// Open `uri` in sola-browser. Spawns detached; returns after spawn (not
/// after the browser finishes). Local file paths are converted to absolute
/// `file://` URLs first (xdg-open `%u` is often a cwd-relative HTML path).
pub fn open(uri: &str) -> Result<(), String> {
    let uri = uri.trim();
    if uri.is_empty() {
        return Err("empty URL".into());
    }
    let uri = file_url_from_local_path(uri).unwrap_or_else(|| uri.to_string());

    if try_handoff_running_chrome(&uri) {
        return Ok(());
    }

    let bin = sola_browser_bin().ok_or_else(|| {
        format!(
            "sola-browser not found at {} \
             (install it, or set {SOLA_BROWSER_ENV} to the binary path)",
            crate::paths::bin_path("sola-browser").display()
        )
    })?;
    crate::opener::spawn(&bin, &uri)
}

/// Open `uri` as a Browser page even when it is on a web app's site: the
/// user asked for the browser (the launcher's Browser field). [`open`] lets
/// the browser send a link to the app its site belongs to. With no browser
/// up it starts as [`open`] does, and the link goes the usual way.
pub fn open_page(uri: &str) -> Result<(), String> {
    let uri = uri.trim();
    if !uri.is_empty() && try_handoff_running_chrome(&format!("{OPEN_PAGE} {uri}")) {
        return Ok(());
    }
    open(uri)
}

/// The `chrome.sock` line for [`open_page`]. Must match `sola-browser`
/// `instance::OPEN_PAGE`.
const OPEN_PAGE: &str = "@page";

/// If `s` is a local file path, return an absolute `file://` URL.
///
/// `xdg-open` / terminal `open` pass `%u` as the original argument — often a
/// relative path like `apocrypha/warehouse/viz/mapping.html`. Chrome.sock
/// handoff must not send that string to a running browser (different cwd) or
/// it becomes `https://apocrypha/…`.
///
/// Absolute Unix paths become `file://` even if the file is missing.
/// Relative paths resolve against this process's cwd when the file exists,
/// or when they start with `./` / `../`.
pub fn file_url_from_local_path(s: &str) -> Option<String> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return None;
    }
    let path = Path::new(trimmed);
    if path.is_absolute() {
        return Some(file_url(trimmed));
    }
    if trimmed.starts_with("./") || trimmed.starts_with("../") || path.is_file() {
        let abs = path
            .canonicalize()
            .ok()
            .or_else(|| std::env::current_dir().ok().map(|cwd| cwd.join(path)))?;
        return Some(file_url(&abs.to_string_lossy()));
    }
    None
}

/// Format an absolute filesystem path as a `file://` URL, percent-encoding
/// characters that would be parsed as URL syntax (`#`, `?`, `%`, spaces,
/// controls, non-ASCII bytes).
fn file_url(abs_path: &str) -> String {
    let mut out = String::with_capacity("file://".len() + abs_path.len());
    out.push_str("file://");
    for &b in abs_path.as_bytes() {
        if b <= 0x20
            || b >= 0x7F
            || matches!(b, b'%' | b'#' | b'?' | b'"' | b'<' | b'>' | b'`' | b'{' | b'}')
        {
            use std::fmt::Write;
            let _ = write!(out, "%{b:02X}");
        } else {
            out.push(b as char);
        }
    }
    out
}

/// Path must match `sola-browser` `instance::chrome_sock_path`.
fn chrome_sock_path() -> PathBuf {
    let root = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
        .unwrap_or_else(|| PathBuf::from(".local/share"));
    root.join("sola/browser/chrome.sock")
}

fn try_handoff_running_chrome(uri: &str) -> bool {
    let sock = chrome_sock_path();
    let Ok(mut stream) = UnixStream::connect(&sock) else {
        return false;
    };
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    if stream.write_all(format!("{uri}\n").as_bytes()).is_err() {
        return false;
    }
    tracing::info!(%uri, path = %sock.display(), "handed URL to running sola-browser");
    true
}

/// True when iced chrome is bound to `chrome.sock`.
///
/// Connect-only: the chrome treats an empty read as a probe, not an
/// activate / open (see `sola-browser` `instance::read_handoff`).
pub fn chrome_is_running() -> bool {
    UnixStream::connect(chrome_sock_path()).is_ok()
}

/// Best-effort open: log failures, never panic. For UI event handlers.
pub fn open_logged(uri: &str) {
    match open(uri) {
        Ok(()) => tracing::info!(%uri, "opened URL in sola-browser"),
        Err(e) => tracing::warn!(%uri, error = %e, "failed to open URL"),
    }
}

/// Path to the sola-browser binary, if present on disk.
pub fn sola_browser_bin() -> Option<PathBuf> {
    if let Ok(p) = std::env::var(SOLA_BROWSER_ENV) {
        let path = PathBuf::from(p);
        if path.is_file() {
            return Some(path);
        }
        tracing::warn!(
            path = %path.display(),
            "{SOLA_BROWSER_ENV} set but file missing; falling back to default"
        );
    }
    let path = crate::paths::bin_path("sola-browser");
    path.is_file().then_some(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_url_errors() {
        assert!(open("").is_err());
        assert!(open("   ").is_err());
    }

    #[test]
    fn sola_browser_default_when_present() {
        // SAFETY: test-only, single-threaded unit test process.
        unsafe { std::env::remove_var(SOLA_BROWSER_ENV) };
        let path = crate::paths::bin_path("sola-browser");
        if !path.is_file() {
            return;
        }
        assert_eq!(sola_browser_bin().as_deref(), Some(path.as_path()));
    }

    #[test]
    fn absolute_path_becomes_file_url() {
        assert_eq!(
            file_url_from_local_path("/tmp/index.html").as_deref(),
            Some("file:///tmp/index.html")
        );
        assert_eq!(
            file_url_from_local_path("  /home/me/page.html  ").as_deref(),
            Some("file:///home/me/page.html")
        );
        assert_eq!(
            file_url_from_local_path("/home/me/Invoice #1 (100%)?.pdf").as_deref(),
            Some("file:///home/me/Invoice%20%231%20(100%25)%3F.pdf")
        );
    }

    #[test]
    fn http_url_is_not_a_file_path() {
        assert_eq!(file_url_from_local_path("https://example.com"), None);
        assert_eq!(file_url_from_local_path("example.com"), None);
        assert_eq!(
            file_url_from_local_path("no-such-host.example/mapping.html"),
            None
        );
    }

    #[test]
    fn relative_existing_file_becomes_absolute_file_url() {
        let cwd = std::env::current_dir().unwrap();
        let dir = cwd.join("target");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("open-url-relative.html");
        std::fs::write(&path, "<html></html>").unwrap();
        let rel = path.strip_prefix(&cwd).unwrap();
        let rel = rel.to_str().expect("utf-8 path");
        let url = file_url_from_local_path(rel).expect("relative file");
        let canon = path.canonicalize().unwrap();
        assert_eq!(url, format!("file://{}", canon.display()));
        assert!(
            !url.starts_with("https://"),
            "must not https-prefix a local HTML path: {url}"
        );
    }
}
