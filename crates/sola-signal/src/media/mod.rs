//! In-app media support: classification of attachments and message links,
//! on-demand remote URL fetching with size/type guards, audio playback,
//! MP4 video playback, and pure-Rust PDF rendering.

pub mod audio;
pub mod pdf;
pub mod pulse;
pub mod video;

use std::fmt;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Once;
use std::time::Duration;

use sha2::{Digest, Sha256};

use crate::store::Store;

/// Maximum bytes downloaded when opening a remote media/PDF link in-app (100 MiB).
pub const MAX_REMOTE_BYTES: u64 = 100 * 1024 * 1024;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const TOTAL_TIMEOUT: Duration = Duration::from_secs(300);

static TLS_INIT: Once = Once::new();

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaKind {
    Audio,
    Video,
    Pdf,
}

impl MediaKind {
    pub fn default_extension(self) -> &'static str {
        match self {
            MediaKind::Audio => "mp3",
            MediaKind::Video => "mp4",
            MediaKind::Pdf => "pdf",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            MediaKind::Audio => "Audio",
            MediaKind::Video => "Video",
            MediaKind::Pdf => "PDF",
        }
    }
}

/// Where an in-app media item came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaSource {
    Local {
        path: PathBuf,
        name: Option<String>,
    },
    Remote {
        url: String,
        name: String,
        path: Option<PathBuf>,
    },
}

impl MediaSource {
    pub fn title<'a>(&'a self, fallback: &'a str) -> &'a str {
        match self {
            MediaSource::Local { name, path } => name
                .as_deref()
                .filter(|s| !s.is_empty())
                .or_else(|| path.file_name().and_then(|s| s.to_str()))
                .unwrap_or(fallback),
            MediaSource::Remote { name, .. } => {
                if name.is_empty() { fallback } else { name.as_str() }
            }
        }
    }

    pub fn local_path(&self) -> Option<&Path> {
        match self {
            MediaSource::Local { path, .. } => Some(path.as_path()),
            MediaSource::Remote { path, .. } => path.as_deref(),
        }
    }

    pub fn remote_url(&self) -> Option<&str> {
        match self {
            MediaSource::Local { .. } => None,
            MediaSource::Remote { url, .. } => Some(url.as_str()),
        }
    }

    pub fn suggested_save_name(&self, kind: MediaKind) -> String {
        let name = match self {
            MediaSource::Local { name, path } => name
                .as_deref()
                .filter(|s| !s.is_empty())
                .or_else(|| path.file_name().and_then(|s| s.to_str())),
            MediaSource::Remote { name, .. } => (!name.is_empty()).then_some(name.as_str()),
        };
        if let Some(name) = name {
            return sanitize_filename(name, kind);
        }
        let ext = self
            .local_path()
            .and_then(|p| p.extension())
            .and_then(|e| e.to_str())
            .unwrap_or_else(|| kind.default_extension());
        match kind {
            MediaKind::Audio => format!("signal-audio.{ext}"),
            MediaKind::Video => format!("signal-video.{ext}"),
            MediaKind::Pdf => format!("signal-document.{ext}"),
        }
    }
}

/// Classify a file extension (without leading dot, any case) into an in-app media kind.
pub fn extension_kind(ext: &str) -> Option<MediaKind> {
    match ext.to_ascii_lowercase().as_str() {
        "mp3" | "m4a" | "aac" | "ogg" | "oga" | "wav" | "flac" => Some(MediaKind::Audio),
        "mp4" | "m4v" | "mov" => Some(MediaKind::Video),
        "pdf" => Some(MediaKind::Pdf),
        _ => None,
    }
}

/// Classify a Signal attachment (images are handled separately by the image lightbox).
pub fn attachment_kind(content_type: &str, file_name: Option<&str>, path: Option<&str>) -> Option<MediaKind> {
    let mime = content_type.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    if mime.starts_with("image/") {
        return None;
    }
    if mime == "application/pdf" || mime == "application/x-pdf" {
        return Some(MediaKind::Pdf);
    }
    if matches!(mime.as_str(), "video/mp4" | "video/quicktime" | "video/x-m4v") {
        return Some(MediaKind::Video);
    }
    if mime.starts_with("audio/") {
        return Some(MediaKind::Audio);
    }
    for candidate in [file_name, path].into_iter().flatten() {
        if let Some(ext) = Path::new(candidate).extension().and_then(|e| e.to_str())
            && let Some(kind) = extension_kind(ext)
        {
            return Some(kind);
        }
    }
    None
}

/// Find every `http://` or `https://` URL span in `text`, trimming trailing sentence punctuation.
pub fn find_urls(text: &str) -> Vec<(usize, usize, &str)> {
    let mut out = Vec::new();
    let mut offset = 0;
    while offset < text.len() {
        let rest = &text[offset..];
        let next = match (rest.find("https://"), rest.find("http://")) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) | (None, Some(a)) => Some(a),
            (None, None) => None,
        };
        let Some(rel_start) = next else { break };
        let start = offset + rel_start;
        let raw_end = text[start..].find(char::is_whitespace).map_or(text.len(), |n| start + n);
        let url = text[start..raw_end].trim_end_matches(['.', ',', ')', ']', '!', '?', ';', ':', '"', '\'']);
        let end = start + url.len();
        if !url.is_empty() {
            out.push((start, end, url));
        }
        offset = raw_end.max(start + 1);
    }
    out
}

/// Classify a direct HTTP/HTTPS link by the file extension of its URL path.
pub fn link_kind(url: &str) -> Option<MediaKind> {
    let path = url_path(url)?;
    let last_segment = path.rsplit('/').next()?;
    let (_, ext) = last_segment.rsplit_once('.')?;
    extension_kind(ext)
}

/// Extract deduplicated in-app playable/viewable media links from a message body.
pub fn extract_media_links(text: &str) -> Vec<(String, MediaKind, String)> {
    let mut out = Vec::new();
    for (_, _, url) in find_urls(text) {
        if let Some(kind) = link_kind(url)
            && !out.iter().any(|(existing, _, _): &(String, MediaKind, String)| existing == url)
        {
            out.push((url.to_owned(), kind, link_display_name(url, kind)));
        }
    }
    out
}

/// Derive a clean display filename from a URL path.
pub fn link_display_name(url: &str, kind: MediaKind) -> String {
    if let Some(path) = url_path(url)
        && let Some(segment) = path.rsplit('/').next()
        && !segment.is_empty()
    {
        let decoded = percent_decode(segment);
        let clean = sanitize_filename(&decoded, kind);
        if !clean.is_empty() {
            return clean;
        }
    }
    format!("media.{}", kind.default_extension())
}

fn url_path(url: &str) -> Option<&str> {
    let after_scheme = if let Some(rest) = url.strip_prefix("https://") {
        rest
    } else if let Some(rest) = url.strip_prefix("http://") {
        rest
    } else {
        let lower = url.to_ascii_lowercase();
        if lower.starts_with("https://") {
            &url[8..]
        } else if lower.starts_with("http://") {
            &url[7..]
        } else {
            return None;
        }
    };
    let no_frag = after_scheme.split('#').next().unwrap_or(after_scheme);
    let no_query = no_frag.split('?').next().unwrap_or(no_frag);
    let slash = no_query.find('/')?;
    Some(&no_query[slash..])
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn sanitize_filename(name: &str, kind: MediaKind) -> String {
    let trimmed = name
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(name)
        .trim()
        .trim_matches('\0');
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        format!("file.{}", kind.default_extension())
    } else {
        trimmed.to_owned()
    }
}

/// Format seconds as `m:ss` (or `h:mm:ss` when >= 1 hour).
pub fn format_time(secs: f64) -> String {
    if !secs.is_finite() || secs <= 0.0 {
        return "0:00".into();
    }
    let total = secs.floor() as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 { format!("{h}:{m:02}:{s:02}") } else { format!("{m}:{s:02}") }
}

/// Directory for on-demand downloaded remote links; cleared on app startup.
pub fn link_cache_dir() -> PathBuf {
    Store::files_dir().join("link-cache")
}

/// Remove cached remote media files from previous sessions.
pub fn cleanup_link_cache() {
    let _ = std::fs::remove_dir_all(link_cache_dir());
}

#[derive(Debug, Clone)]
pub struct FetchedMedia {
    pub path: PathBuf,
}

#[derive(Debug, Clone)]
pub enum FetchError {
    /// The URL returned an HTML webpage rather than a direct media/PDF file.
    HtmlPage,
    /// The file exceeds `MAX_REMOTE_BYTES`.
    TooLarge,
    /// Network, TLS, HTTP status, or I/O failure.
    Failed(String),
}

impl fmt::Display for FetchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FetchError::HtmlPage => {
                write!(f, "This link points to a webpage rather than a direct media file.")
            }
            FetchError::TooLarge => {
                write!(f, "This file is larger than the {} MB in-app limit.", MAX_REMOTE_BYTES / (1024 * 1024))
            }
            FetchError::Failed(why) => write!(f, "{why}"),
        }
    }
}

/// Fetch a remote `http://` or `https://` media/PDF link on demand into the local link cache.
pub fn fetch_url(url: &str, kind: MediaKind) -> Result<FetchedMedia, FetchError> {
    let lower = url.to_ascii_lowercase();
    if !(lower.starts_with("http://") || lower.starts_with("https://")) {
        return Err(FetchError::Failed("Only http:// and https:// links can be fetched.".into()));
    }

    let name = link_display_name(url, kind);
    let ext = Path::new(&name)
        .extension()
        .and_then(|e| e.to_str())
        .filter(|e| e.len() <= 8 && e.bytes().all(|b| b.is_ascii_alphanumeric()))
        .unwrap_or_else(|| kind.default_extension());

    let hash = Sha256::digest(url.as_bytes());
    let hex: String = hash.iter().map(|b| format!("{b:02x}")).collect();
    let dir = link_cache_dir();
    let dest = dir.join(format!("{hex}.{ext}"));

    if let Ok(meta) = std::fs::metadata(&dest)
        && meta.len() > 0
    {
        return Ok(FetchedMedia { path: dest });
    }

    std::fs::create_dir_all(&dir).map_err(|e| FetchError::Failed(format!("Creating cache directory: {e}")))?;
    let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));

    TLS_INIT.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });

    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_connect(Some(CONNECT_TIMEOUT))
        .timeout_global(Some(TOTAL_TIMEOUT))
        .max_redirects(8)
        .user_agent("Mozilla/5.0 (X11; Linux x86_64) Sola Signal")
        .build()
        .into();

    let mut response = agent
        .get(url)
        .call()
        .map_err(|e| FetchError::Failed(format!("Could not download file: {e}")))?;

    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();

    if content_type == "text/html" || content_type == "application/xhtml+xml" {
        return Err(FetchError::HtmlPage);
    }

    if let Some(len) = response
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        && len > MAX_REMOTE_BYTES
    {
        return Err(FetchError::TooLarge);
    }

    let part = dir.join(format!("{hex}.{ext}.part.{}", uuid::Uuid::new_v4()));
    let mut file = std::fs::File::create(&part)
        .map_err(|e| FetchError::Failed(format!("Creating temporary cache file: {e}")))?;
    let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));

    let mut reader = response.body_mut().as_reader();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    let mut first_chunk_checked = false;

    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => {
                let _ = std::fs::remove_file(&part);
                return Err(FetchError::Failed(format!("Download interrupted: {e}")));
            }
        };
        if !first_chunk_checked {
            first_chunk_checked = true;
            if looks_like_html(&buf[..n]) {
                let _ = std::fs::remove_file(&part);
                return Err(FetchError::HtmlPage);
            }
        }
        total += n as u64;
        if total > MAX_REMOTE_BYTES {
            let _ = std::fs::remove_file(&part);
            return Err(FetchError::TooLarge);
        }
        if let Err(e) = file.write_all(&buf[..n]) {
            let _ = std::fs::remove_file(&part);
            return Err(FetchError::Failed(format!("Writing cache file: {e}")));
        }
    }

    if total == 0 {
        let _ = std::fs::remove_file(&part);
        return Err(FetchError::Failed("The server returned an empty file.".into()));
    }

    drop(file);
    std::fs::rename(&part, &dest).map_err(|e| {
        let _ = std::fs::remove_file(&part);
        FetchError::Failed(format!("Saving cached file: {e}"))
    })?;

    Ok(FetchedMedia { path: dest })
}

fn looks_like_html(prefix: &[u8]) -> bool {
    let trimmed = prefix
        .iter()
        .copied()
        .skip_while(|b| b.is_ascii_whitespace())
        .take(32)
        .map(|b| b.to_ascii_lowercase())
        .collect::<Vec<_>>();
    trimmed.starts_with(b"<!doctype html") || trimmed.starts_with(b"<html")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_direct_media_and_pdf_links() {
        assert_eq!(link_kind("https://example.com/audio/song.mp3"), Some(MediaKind::Audio));
        assert_eq!(link_kind("https://example.com/clip.MP4?token=abc#t=10"), Some(MediaKind::Video));
        assert_eq!(link_kind("https://cdn.example.org/files/report%20v2.pdf?dl=1"), Some(MediaKind::Pdf));
        assert_eq!(link_kind("http://example.com/voice.m4a"), Some(MediaKind::Audio));
        assert_eq!(link_kind("https://example.com/movie.mov"), Some(MediaKind::Video));

        assert_eq!(link_kind("https://example.com/page.html"), None);
        assert_eq!(link_kind("https://example.com/photo.png"), None);
        assert_eq!(link_kind("https://mp3.example.com"), None);
        assert_eq!(link_kind("https://example.com/watch?v=file.mp4"), None);
        assert_eq!(link_kind("ftp://example.com/song.mp3"), None);
    }

    #[test]
    fn extracts_deduplicated_links_with_clean_names() {
        let msg = "Listen to https://a.test/my%20track.mp3, watch (https://b.test/demo.mp4?x=1). \
                   Read https://c.test/spec.pdf! Duplicate: https://a.test/my%20track.mp3 and normal https://example.com.";
        let links = extract_media_links(msg);
        assert_eq!(
            links,
            vec![
                ("https://a.test/my%20track.mp3".into(), MediaKind::Audio, "my track.mp3".into()),
                ("https://b.test/demo.mp4?x=1".into(), MediaKind::Video, "demo.mp4".into()),
                ("https://c.test/spec.pdf".into(), MediaKind::Pdf, "spec.pdf".into()),
            ]
        );
    }

    #[test]
    fn classifies_attachments_by_mime_and_extension() {
        assert_eq!(attachment_kind("audio/mpeg", None, None), Some(MediaKind::Audio));
        assert_eq!(attachment_kind("audio/aac", Some("voice.m4a"), None), Some(MediaKind::Audio));
        assert_eq!(attachment_kind("video/mp4", None, None), Some(MediaKind::Video));
        assert_eq!(attachment_kind("application/pdf", None, None), Some(MediaKind::Pdf));
        assert_eq!(attachment_kind("application/octet-stream", Some("slides.PDF"), None), Some(MediaKind::Pdf));
        assert_eq!(attachment_kind("application/octet-stream", Some("clip.mp4"), None), Some(MediaKind::Video));
        assert_eq!(attachment_kind("image/png", Some("weird.pdf"), None), None);
        assert_eq!(attachment_kind("text/plain", Some("notes.txt"), None), None);
    }

    #[test]
    fn formats_playback_times() {
        assert_eq!(format_time(-1.0), "0:00");
        assert_eq!(format_time(f64::NAN), "0:00");
        assert_eq!(format_time(0.0), "0:00");
        assert_eq!(format_time(7.9), "0:07");
        assert_eq!(format_time(65.2), "1:05");
        assert_eq!(format_time(3661.0), "1:01:01");
    }

    #[test]
    fn detects_html_prefixes() {
        assert!(looks_like_html(b"  \n<!DOCTYPE html><html>"));
        assert!(looks_like_html(b"<html><body>404</body></html>"));
        assert!(!looks_like_html(b"%PDF-1.7\n"));
        assert!(!looks_like_html(b"ID3\x04\x00"));
    }
}
