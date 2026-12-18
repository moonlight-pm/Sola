//! Dynamic favicon URL selection, inline `data:` decoding, and per-tab download
//! coordination for the CEF engine.
//!
//! Pages (such as embedded-agent dashboards and chat apps) frequently mutate
//! `<link rel="icon">` with `blob:` or `data:` URLs — sometimes at 10–15 Hz for
//! animated spinners. This module:
//! - Decodes `data:` favicon URLs directly in Rust (raster PNG/JPEG/GIF/WebP/BMP
//!   and SVG via [`crate::favicon_svg`]), falling back to CEF only for formats
//!   our `image` build omits (such as `.ico`).
//! - Coordinates per-tab async CEF `download_image` requests with at most one
//!   in-flight download per tab, coalescing bursts to the newest URL, ignoring
//!   stale out-of-order completions via a per-tab generation counter, and
//!   deduplicating identical consecutive PNG payloads.
//! - Guards `/favicon.ico` fallback to at most once per navigation/origin so
//!   dynamic icon mutations can never trigger a 404 request storm.

use std::collections::HashMap;
use std::io::Cursor;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use base64::Engine as _;

/// Upper bound on an inline `data:` favicon URL we will parse.
const MAX_DATA_URL_BYTES: usize = 512 * 1024;
/// Upper bound on emitted PNG payload (matches `engine::image_png_bytes`).
const MAX_PNG_BYTES: usize = 256 * 1024;
/// Maximum icon edge when re-encoding oversized or non-PNG rasters.
const MAX_ICON_SIDE: u32 = 64;
/// Pixel size passed to CEF when retrying an HTTP-200 empty raster (e.g. an SVG
/// delivered via `blob:` or an extensionless URL) so Blink's SVG decoder draws it.
pub const SVG_RETRY_SIZE: u32 = 64;
/// If an in-flight remote download stalls this long, allow a newer favicon URL
/// to supersede it rather than waiting indefinitely.
const IN_FLIGHT_SUPERSEDE: Duration = Duration::from_secs(2);

/// Result of decoding a `data:` favicon URL directly in Rust.
#[derive(Debug, PartialEq, Eq)]
pub enum DataFavicon {
    /// Valid PNG bytes ready to send to chrome.
    Png(Vec<u8>),
    /// Intentionally empty payload (e.g. `data:,`).
    Empty,
    /// Valid binary payload in a format our `image` features don't decode (e.g. ICO);
    /// caller may fall back to CEF's `download_image`.
    UnsupportedFormat,
    /// Malformed or oversized `data:` URL.
    Invalid,
}

/// Action the CEF helper should execute after [`FaviconTracker::on_urls`] or a
/// coalesced drain.
#[derive(Debug, PartialEq, Eq)]
pub enum FaviconAction {
    /// Nothing to do right now.
    None,
    /// Emit decoded PNG bytes to chrome immediately.
    SendPng(Vec<u8>),
    /// Issue `host.download_image(url, is_favicon=1, max_image_size=max_size, bypass_cache=0)`.
    Download {
        seq: u64,
        url: String,
        max_size: u32,
    },
}

/// Outcome of [`FaviconTracker::on_download_finished`].
#[derive(Debug)]
pub struct FinishResult {
    /// Decoded PNG bytes to emit to chrome (if non-empty, fresh, and changed).
    pub send_png: Option<Vec<u8>>,
    /// Retry the same URL with a non-zero `max_size` (e.g. SVG inside a `blob:` URL).
    pub retry_download: Option<(u64, String, u32)>,
    /// Fetch & rasterize an HTTP(S) `.svg` icon off-thread, checking `seq_guard == seq`.
    pub fetch_svg: Option<(String, Arc<AtomicU64>, u64)>,
    /// Coalesced newer URL that arrived while this download was in flight.
    pub next_action: FaviconAction,
}

/// Deterministic 64-bit FNV-1a hash of PNG bytes for deduplication.
pub fn png_hash(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

pub fn is_http_url(url: &str) -> bool {
    let s = url.trim();
    s.len() >= 7
        && (s[..7].eq_ignore_ascii_case("http://")
            || (s.len() >= 8 && s[..8].eq_ignore_ascii_case("https://")))
}

pub fn is_blob_url(url: &str) -> bool {
    let s = url.trim();
    s.len() > 5 && s[..5].eq_ignore_ascii_case("blob:")
}

pub fn is_data_url(url: &str) -> bool {
    let s = url.trim();
    s.len() > 5 && s[..5].eq_ignore_ascii_case("data:") && s.contains(',')
}

/// Pick the active favicon URL when `urls` updates from `prev_urls`.
///
/// When a page dynamically mutates one `<link rel="icon">` while another static
/// `<link rel="icon">` remains later in `<head>`, comparing against `prev_urls`
/// ensures the newly introduced/changed URL wins over the untouched static icon.
/// When a dynamic link is removed (no newly added URLs), this falls back to
/// [`crate::util::pick_favicon_url`] over the remaining list so the default icon
/// is cleanly restored.
pub fn select_favicon_url<'a>(prev_urls: &[String], urls: &'a [String]) -> Option<&'a str> {
    if !prev_urls.is_empty() {
        let added: Vec<&'a str> = urls
            .iter()
            .map(String::as_str)
            .filter(|u| !prev_urls.iter().any(|p| p == u))
            .collect();
        if let Some(picked) = crate::util::pick_favicon_url_strs(&added) {
            return Some(picked);
        }
    }
    crate::util::pick_favicon_url(urls)
}

/// Decode a `data:` favicon URL directly to PNG bytes when possible.
pub fn decode_data_url(url: &str) -> DataFavicon {
    let trimmed = url.trim();
    if trimmed.len() > MAX_DATA_URL_BYTES || trimmed.len() < 6 {
        return DataFavicon::Invalid;
    }
    if !trimmed[..5].eq_ignore_ascii_case("data:") {
        return DataFavicon::Invalid;
    }
    let Some((meta, payload)) = trimmed[5..].split_once(',') else {
        return DataFavicon::Invalid;
    };

    let mut parts = meta.split(';').map(str::trim);
    let mime = parts.next().unwrap_or("").to_ascii_lowercase();
    let is_base64 = meta
        .rsplit(';')
        .next()
        .is_some_and(|p| p.trim().eq_ignore_ascii_case("base64"));

    let raw = if is_base64 {
        let decoded_pct = if payload.contains('%') {
            percent_decode_bytes(payload)
        } else {
            payload.as_bytes().to_vec()
        };
        let cleaned: Vec<u8> = decoded_pct
            .into_iter()
            .filter(|b| !b.is_ascii_whitespace())
            .collect();
        if cleaned.is_empty() {
            return DataFavicon::Empty;
        }
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(&cleaned)
            .or_else(|_| {
                let unpadded = cleaned
                    .iter()
                    .copied()
                    .take_while(|&b| b != b'=')
                    .collect::<Vec<_>>();
                base64::engine::general_purpose::STANDARD_NO_PAD.decode(&unpadded)
            });
        match decoded {
            Ok(bytes) => bytes,
            Err(_) => return DataFavicon::Invalid,
        }
    } else {
        percent_decode_bytes(payload)
    };

    if raw.is_empty() {
        return DataFavicon::Empty;
    }
    if raw.len() > MAX_DATA_URL_BYTES {
        return DataFavicon::Invalid;
    }

    if mime == "image/svg+xml" || looks_like_svg(&raw) {
        return match crate::favicon_svg::png(&raw) {
            Some(png) if png.len() <= MAX_PNG_BYTES => DataFavicon::Png(png),
            _ => DataFavicon::Invalid,
        };
    }

    // Fast path for valid PNGs: verify header + decode so we never emit corrupt
    // bytes, then keep the original bytes verbatim when under the size cap to
    // preserve exact content hashes.
    if raw.starts_with(b"\x89PNG\r\n\x1a\n") {
        let Ok(img) = image::load_from_memory_with_format(&raw, image::ImageFormat::Png) else {
            return DataFavicon::Invalid;
        };
        if raw.len() <= MAX_PNG_BYTES {
            return DataFavicon::Png(raw);
        }
        return encode_resized_png(img);
    }

    if let Ok(img) = image::load_from_memory(&raw) {
        return encode_resized_png(img);
    }

    if is_ico_mime(&mime) || looks_like_ico(&raw) {
        return DataFavicon::UnsupportedFormat;
    }

    DataFavicon::Invalid
}

fn encode_resized_png(img: image::DynamicImage) -> DataFavicon {
    let img = if img.width() > MAX_ICON_SIDE || img.height() > MAX_ICON_SIDE {
        img.thumbnail(MAX_ICON_SIDE, MAX_ICON_SIDE)
    } else {
        img
    };
    let mut out = Cursor::new(Vec::new());
    if img.write_to(&mut out, image::ImageFormat::Png).is_err() {
        return DataFavicon::Invalid;
    }
    let bytes = out.into_inner();
    if bytes.is_empty() || bytes.len() > MAX_PNG_BYTES {
        DataFavicon::Invalid
    } else {
        DataFavicon::Png(bytes)
    }
}

fn looks_like_svg(bytes: &[u8]) -> bool {
    let trimmed = bytes
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .map_or(&[][..], |i| &bytes[i..]);
    trimmed.len() >= 4
        && (trimmed[..4].eq_ignore_ascii_case(b"<svg")
            || (trimmed.len() >= 5 && trimmed[..5].eq_ignore_ascii_case(b"<?xml")))
}

fn is_ico_mime(mime: &str) -> bool {
    matches!(mime, "image/x-icon" | "image/vnd.microsoft.icon")
}

fn looks_like_ico(bytes: &[u8]) -> bool {
    bytes.len() >= 4 && (bytes[..4] == [0, 0, 1, 0] || bytes[..4] == [0, 0, 2, 0])
}

/// RFC 2397 percent-decoding (`%XX` -> byte; `+` remains literal `+`).
fn percent_decode_bytes(s: &str) -> Vec<u8> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Extract `scheme://host[:port]` (lowercased) for origin-change detection.
fn origin_of(url: &str) -> Option<String> {
    let t = url.trim();
    let lower = t.to_ascii_lowercase();
    let (scheme, rest) = if lower.starts_with("https://") {
        ("https", &t[8..])
    } else if lower.starts_with("http://") {
        ("http", &t[7..])
    } else {
        return None;
    };
    let hostport = rest.split(['/', '?', '#']).next()?.trim();
    if hostport.is_empty() {
        return None;
    }
    Some(format!("{scheme}://{}", hostport.to_ascii_lowercase()))
}

struct InFlightMeta {
    seq: u64,
    url: String,
    started: Instant,
    svg_retry: bool,
}

struct TabFaviconState {
    seq: u64,
    seq_guard: Arc<AtomicU64>,
    last_origin: Option<String>,
    last_urls: Vec<String>,
    active_url: Option<String>,
    last_png_hash: Option<u64>,
    fallback_tried: Option<String>,
    in_flight: Option<InFlightMeta>,
    queued_url: Option<String>,
}

impl TabFaviconState {
    fn new() -> Self {
        Self {
            seq: 0,
            seq_guard: Arc::new(AtomicU64::new(0)),
            last_origin: None,
            last_urls: Vec::new(),
            active_url: None,
            last_png_hash: None,
            fallback_tried: None,
            in_flight: None,
            queued_url: None,
        }
    }

    fn bump_seq(&mut self) -> u64 {
        self.seq = self.seq.wrapping_add(1).max(1);
        self.seq_guard.store(self.seq, Ordering::Relaxed);
        self.seq
    }

    fn reset_document(&mut self, origin: Option<String>, clear_hash: bool) {
        self.bump_seq();
        self.last_origin = origin;
        self.last_urls.clear();
        self.active_url = None;
        self.fallback_tried = None;
        self.queued_url = None;
        if clear_hash {
            self.last_png_hash = None;
        }
    }
}

/// Per-tab coordinator for favicon selection, coalescing, fallback guarding,
/// and stale-callback rejection.
#[derive(Default)]
pub struct FaviconTracker {
    tabs: HashMap<u64, TabFaviconState>,
}

impl FaviconTracker {
    /// Reset per-document favicon state on a full main-frame load or an origin
    /// change. Same-origin SPA route changes (`history.pushState`) keep state
    /// intact so dynamic icons and fallback guards aren't disturbed.
    pub fn on_navigation(&mut self, tab_id: u64, page_url: &str, is_load_start: bool) {
        let new_origin = origin_of(page_url);
        let entry = self.tabs.entry(tab_id).or_insert_with(TabFaviconState::new);
        if is_load_start {
            entry.reset_document(new_origin, true);
            return;
        }
        if new_origin.is_some() && entry.last_origin.is_some() && entry.last_origin != new_origin {
            entry.reset_document(new_origin, false);
        } else if entry.last_origin.is_none() && new_origin.is_some() {
            entry.last_origin = new_origin;
        }
    }

    /// Forget all state when a tab closes.
    pub fn on_tab_closed(&mut self, tab_id: u64) {
        if let Some(entry) = self.tabs.remove(&tab_id) {
            // Invalidate any background SVG fetch still holding `seq_guard`.
            entry.seq_guard.store(u64::MAX, Ordering::Relaxed);
        }
    }

    /// Process a CEF `on_favicon_urlchange` candidate list for `tab_id`.
    pub fn on_urls(
        &mut self,
        tab_id: u64,
        page_url: &str,
        urls: &[String],
        now: Instant,
    ) -> FaviconAction {
        let entry = self.tabs.entry(tab_id).or_insert_with(TabFaviconState::new);
        if entry.last_origin.is_none() {
            entry.last_origin = origin_of(page_url);
        }

        // Exact duplicate list from CEF when we already have an active URL for it.
        if !urls.is_empty() && entry.last_urls == urls && entry.active_url.is_some() {
            return FaviconAction::None;
        }

        let picked = select_favicon_url(&entry.last_urls, urls).map(str::to_string);
        entry.last_urls = urls.to_vec();

        let target = match picked {
            Some(url) => url,
            None => {
                // Only fall back to `/favicon.ico` at most once per navigation/origin,
                // and only when CEF reported no usable http(s)/blob/data URL.
                let Some(fb) = crate::util::fallback_favicon_url(page_url) else {
                    return FaviconAction::None;
                };
                if entry.fallback_tried.as_deref() == Some(fb.as_str()) {
                    return FaviconAction::None;
                }
                entry.fallback_tried = Some(fb.clone());
                fb
            }
        };

        if entry.active_url.as_deref() == Some(target.as_str())
            && entry.queued_url.is_none()
        {
            return FaviconAction::None;
        }

        Self::dispatch_or_queue(entry, target, now)
    }

    /// Process a completed CEF `download_image` callback.
    pub fn on_download_finished(
        &mut self,
        tab_id: u64,
        seq: u64,
        url: &str,
        http_status: i32,
        png: Vec<u8>,
        now: Instant,
    ) -> FinishResult {
        let mut out = FinishResult {
            send_png: None,
            retry_download: None,
            fetch_svg: None,
            next_action: FaviconAction::None,
        };
        let Some(entry) = self.tabs.get_mut(&tab_id) else {
            return out;
        };

        let mut was_svg_retry = false;
        let finished_active_flight = entry
            .in_flight
            .as_ref()
            .is_some_and(|f| f.seq == seq);
        if finished_active_flight {
            if let Some(meta) = entry.in_flight.take() {
                was_svg_retry = meta.svg_retry;
            }
        }

        let is_current = seq == entry.seq;
        if is_current {
            if !png.is_empty() {
                let hash = png_hash(&png);
                if entry.last_png_hash != Some(hash) {
                    entry.last_png_hash = Some(hash);
                    out.send_png = Some(png);
                }
            } else if entry.queued_url.is_none() {
                // Blink's `WebImage::DecodeSVG` returns an empty bitmap when
                // `max_image_size == 0`, which happens for SVG favicons served
                // over `blob:` or extensionless HTTP URLs as well as `.svg`.
                // Retry once with an explicit 64px size so Blink rasterizes it.
                let ok_status = http_status == 200 || (is_data_url(url) && http_status == 0);
                if ok_status && !was_svg_retry && (is_blob_url(url) || crate::favicon_svg::is_svg(url)) {
                    let retry_seq = entry.bump_seq();
                    entry.in_flight = Some(InFlightMeta {
                        seq: retry_seq,
                        url: url.to_string(),
                        started: now,
                        svg_retry: true,
                    });
                    out.retry_download = Some((retry_seq, url.to_string(), SVG_RETRY_SIZE));
                    return out;
                }
                if http_status == 200 && is_http_url(url) && crate::favicon_svg::is_svg(url) {
                    out.fetch_svg = Some((url.to_string(), entry.seq_guard.clone(), seq));
                }
            }
        }

        if finished_active_flight {
            if let Some(next_url) = entry.queued_url.take() {
                out.next_action = Self::dispatch_or_queue(entry, next_url, now);
            }
        }

        out
    }

    fn dispatch_or_queue(
        entry: &mut TabFaviconState,
        url: String,
        now: Instant,
    ) -> FaviconAction {
        if is_data_url(&url) {
            match decode_data_url(&url) {
                DataFavicon::Png(png) => {
                    entry.bump_seq();
                    entry.active_url = Some(url);
                    entry.queued_url = None;
                    let hash = png_hash(&png);
                    if entry.last_png_hash == Some(hash) {
                        return FaviconAction::None;
                    }
                    entry.last_png_hash = Some(hash);
                    return FaviconAction::SendPng(png);
                }
                DataFavicon::Empty | DataFavicon::Invalid => {
                    entry.bump_seq();
                    entry.active_url = Some(url);
                    entry.queued_url = None;
                    return FaviconAction::None;
                }
                DataFavicon::UnsupportedFormat => {
                    // Fall through to CEF's `download_image` (e.g. ICO inside data:).
                }
            }
        }

        // Serialize at most one active CEF download per tab; coalesce bursts to
        // the latest URL unless the in-flight request is stale or stalled.
        if let Some(flight) = &entry.in_flight {
            let fresh = flight.seq == entry.seq
                && now.saturating_duration_since(flight.started) < IN_FLIGHT_SUPERSEDE;
            if fresh {
                if flight.url != url {
                    entry.queued_url = Some(url);
                } else {
                    entry.queued_url = None;
                }
                return FaviconAction::None;
            }
        }

        let seq = entry.bump_seq();
        entry.active_url = Some(url.clone());
        entry.queued_url = None;
        entry.in_flight = Some(InFlightMeta {
            seq,
            url: url.clone(),
            started: now,
            svg_retry: false,
        });
        FaviconAction::Download {
            seq,
            url,
            max_size: 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tiny_png(rgba: [u8; 4]) -> Vec<u8> {
        let img = image::RgbaImage::from_pixel(2, 2, image::Rgba(rgba));
        let mut out = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut out, image::ImageFormat::Png)
            .unwrap();
        out.into_inner()
    }

    fn tiny_gif(rgba: [u8; 4]) -> Vec<u8> {
        let img = image::RgbaImage::from_pixel(2, 2, image::Rgba(rgba));
        let mut out = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut out, image::ImageFormat::Gif)
            .unwrap();
        out.into_inner()
    }

    #[test]
    fn decode_data_url_png_base64_and_whitespace() {
        let png = tiny_png([255, 0, 0, 255]);
        let b64 = base64::engine::general_purpose::STANDARD.encode(&png);
        let url = format!("data:image/png;base64, {} \n", b64);
        assert_eq!(decode_data_url(&url), DataFavicon::Png(png.clone()));

        // Unpadded base64 is also accepted by browsers.
        let unpadded = b64.trim_end_matches('=');
        let url2 = format!("DATA:image/png;charset=utf-8;BASE64,{unpadded}");
        assert_eq!(decode_data_url(&url2), DataFavicon::Png(png));
    }

    #[test]
    fn decode_data_url_gif_transcodes_to_png() {
        let gif = tiny_gif([0, 255, 0, 255]);
        let b64 = base64::engine::general_purpose::STANDARD.encode(&gif);
        let url = format!("data:image/gif;base64,{b64}");
        match decode_data_url(&url) {
            DataFavicon::Png(bytes) => assert_eq!(&bytes[1..4], b"PNG"),
            other => panic!("expected Png, got {other:?}"),
        }
    }

    #[test]
    fn decode_data_url_svg_percent_and_base64() {
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16"><circle cx="8" cy="8" r="6" fill="#f80"/></svg>"##;
        let b64 = base64::engine::general_purpose::STANDARD.encode(svg.as_bytes());
        match decode_data_url(&format!("data:image/svg+xml;base64,{b64}")) {
            DataFavicon::Png(bytes) => assert_eq!(&bytes[1..4], b"PNG"),
            other => panic!("expected Png from base64 svg, got {other:?}"),
        }
        let pct = svg.replace('#', "%23").replace(' ', "%20");
        match decode_data_url(&format!("data:image/svg+xml,{pct}")) {
            DataFavicon::Png(bytes) => assert_eq!(&bytes[1..4], b"PNG"),
            other => panic!("expected Png from percent svg, got {other:?}"),
        }
    }

    #[test]
    fn decode_data_url_handles_empty_ico_and_invalid() {
        assert_eq!(decode_data_url("data:,"), DataFavicon::Empty);
        assert_eq!(decode_data_url("data:image/png;base64,"), DataFavicon::Empty);

        // ICO header (00 00 01 00) signals CEF fallback.
        let ico = base64::engine::general_purpose::STANDARD.encode([0u8, 0, 1, 0, 1, 0]);
        assert_eq!(
            decode_data_url(&format!("data:image/x-icon;base64,{ico}")),
            DataFavicon::UnsupportedFormat
        );

        assert_eq!(
            decode_data_url("data:image/png;base64,not-valid-png!!"),
            DataFavicon::Invalid
        );
    }

    #[test]
    fn select_favicon_url_prefers_mutated_url_then_restores() {
        let initial = vec![
            "https://example.com/icon-16.png".to_string(),
            "https://example.com/icon-32.png".to_string(),
        ];
        assert_eq!(
            select_favicon_url(&[], &initial),
            Some("https://example.com/icon-32.png")
        );

        // Mutating the first <link> to a data: URL wins even though icon-32.png is last.
        let mutated = vec![
            "data:image/png;base64,AAA".to_string(),
            "https://example.com/icon-32.png".to_string(),
        ];
        assert_eq!(
            select_favicon_url(&initial, &mutated),
            Some("data:image/png;base64,AAA")
        );

        // Removing a dynamically appended link restores the remaining static icon.
        let appended = vec![
            "https://example.com/icon-32.png".to_string(),
            "blob:https://example.com/frame-1".to_string(),
        ];
        let restored = vec!["https://example.com/icon-32.png".to_string()];
        assert_eq!(
            select_favicon_url(&appended, &restored),
            Some("https://example.com/icon-32.png")
        );
    }

    #[test]
    fn tracker_never_hammers_fallback_favicon_ico() {
        let mut tracker = FaviconTracker::default();
        let t0 = Instant::now();

        // Unusable chrome:// URL falls back to /favicon.ico exactly once.
        let a1 = tracker.on_urls(1, "https://illuno.io/app", &["chrome://icon".into()], t0);
        let seq1 = match a1 {
            FaviconAction::Download { seq, url, .. } => {
                assert_eq!(url, "https://illuno.io/favicon.ico");
                seq
            }
            other => panic!("expected fallback download, got {other:?}"),
        };
        let _ = tracker.on_download_finished(1, seq1, "https://illuno.io/favicon.ico", 404, vec![], t0);

        // Another unusable update on the same origin does NOT re-request /favicon.ico.
        let a2 = tracker.on_urls(1, "https://illuno.io/app", &["chrome://icon2".into()], t0);
        assert_eq!(a2, FaviconAction::None);

        // Empty `data:,` never falls back to /favicon.ico either.
        let a3 = tracker.on_urls(1, "https://illuno.io/app", &["data:,".into()], t0);
        assert_eq!(a3, FaviconAction::None);

        // Dynamic blob: URLs request the blob directly, never /favicon.ico.
        let a4 = tracker.on_urls(
            1,
            "https://illuno.io/app",
            &["blob:https://illuno.io/frame-1".into()],
            t0,
        );
        match a4 {
            FaviconAction::Download { url, .. } => {
                assert_eq!(url, "blob:https://illuno.io/frame-1");
            }
            other => panic!("expected blob download, got {other:?}"),
        }
    }

    #[test]
    fn tracker_coalesces_in_flight_bursts_and_rejects_stale_callbacks() {
        let mut tracker = FaviconTracker::default();
        let t0 = Instant::now();
        let p1 = tiny_png([10, 20, 30, 255]);
        let p3 = tiny_png([40, 50, 60, 255]);

        // Frame 1 starts downloading.
        let seq1 = match tracker.on_urls(1, "https://illuno.io/", &["blob:https://illuno.io/1".into()], t0) {
            FaviconAction::Download { seq, url, .. } => {
                assert_eq!(url, "blob:https://illuno.io/1");
                seq
            }
            other => panic!("expected download, got {other:?}"),
        };

        // Frames 2 and 3 arrive before frame 1 finishes: coalesced to frame 3 only.
        assert_eq!(
            tracker.on_urls(1, "https://illuno.io/", &["blob:https://illuno.io/2".into()], t0),
            FaviconAction::None
        );
        assert_eq!(
            tracker.on_urls(1, "https://illuno.io/", &["blob:https://illuno.io/3".into()], t0),
            FaviconAction::None
        );

        // Frame 1 finishes: sends frame 1 and immediately dispatches frame 3 (skipping frame 2).
        let r1 = tracker.on_download_finished(1, seq1, "blob:https://illuno.io/1", 200, p1.clone(), t0);
        assert_eq!(r1.send_png, Some(p1.clone()));
        let seq3 = match r1.next_action {
            FaviconAction::Download { seq, url, .. } => {
                assert_eq!(url, "blob:https://illuno.io/3");
                seq
            }
            other => panic!("expected coalesced download for frame 3, got {other:?}"),
        };

        // A synchronous data: URL supersedes frame 3 while frame 3 is in flight.
        let p_data = tiny_png([200, 100, 0, 255]);
        let data_url = format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&p_data)
        );
        assert_eq!(
            tracker.on_urls(1, "https://illuno.io/", &[data_url], t0),
            FaviconAction::SendPng(p_data)
        );

        // When frame 3 finishes late, its stale PNG must be ignored.
        let r3 = tracker.on_download_finished(1, seq3, "blob:https://illuno.io/3", 200, p3, t0);
        assert_eq!(r3.send_png, None);
    }

    #[test]
    fn tracker_deduplicates_identical_png_and_retries_blob_svg_with_size() {
        let mut tracker = FaviconTracker::default();
        let t0 = Instant::now();
        let png = tiny_png([1, 2, 3, 255]);

        let seq1 = match tracker.on_urls(1, "https://illuno.io/", &["blob:https://illuno.io/a".into()], t0) {
            FaviconAction::Download { seq, .. } => seq,
            other => panic!("{other:?}"),
        };
        let r1 = tracker.on_download_finished(1, seq1, "blob:https://illuno.io/a", 200, png.clone(), t0);
        assert_eq!(r1.send_png, Some(png.clone()));

        // Different blob URL with identical bytes is deduplicated.
        let seq2 = match tracker.on_urls(1, "https://illuno.io/", &["blob:https://illuno.io/b".into()], t0) {
            FaviconAction::Download { seq, .. } => seq,
            other => panic!("{other:?}"),
        };
        let r2 = tracker.on_download_finished(1, seq2, "blob:https://illuno.io/b", 200, png.clone(), t0);
        assert_eq!(r2.send_png, None);

        // Blob SVG returns HTTP 200 + empty PNG at max_size=0 -> retries once at SVG_RETRY_SIZE.
        let seq3 = match tracker.on_urls(1, "https://illuno.io/", &["blob:https://illuno.io/svg".into()], t0) {
            FaviconAction::Download { seq, max_size, .. } => {
                assert_eq!(max_size, 0);
                seq
            }
            other => panic!("{other:?}"),
        };
        let r3 = tracker.on_download_finished(1, seq3, "blob:https://illuno.io/svg", 200, vec![], t0);
        let (retry_seq, retry_url, retry_size) = r3.retry_download.expect("expected SVG retry");
        assert_eq!(retry_url, "blob:https://illuno.io/svg");
        assert_eq!(retry_size, SVG_RETRY_SIZE);

        // If the retry also returns empty, do not loop.
        let r4 = tracker.on_download_finished(1, retry_seq, "blob:https://illuno.io/svg", 200, vec![], t0);
        assert!(r4.retry_download.is_none());
    }

    #[test]
    fn tracker_preserves_state_on_same_origin_spa_nav_and_resets_on_load_start() {
        let mut tracker = FaviconTracker::default();
        let t0 = Instant::now();
        let _ = tracker.on_urls(1, "https://illuno.io/a", &["chrome://x".into()], t0);
        // Same-origin SPA route change keeps fallback_tried intact.
        tracker.on_navigation(1, "https://illuno.io/b", false);
        assert_eq!(
            tracker.on_urls(1, "https://illuno.io/b", &["chrome://y".into()], t0),
            FaviconAction::None
        );

        // Full reload (`is_load_start = true`) resets state so fallback may run once again.
        tracker.on_navigation(1, "https://illuno.io/b", true);
        assert!(matches!(
            tracker.on_urls(1, "https://illuno.io/b", &["chrome://y".into()], t0),
            FaviconAction::Download { url, .. } if url == "https://illuno.io/favicon.ico"
        ));
    }
}
