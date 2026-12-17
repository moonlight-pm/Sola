//! In-browser MP3 player: detection helpers and self-contained HTML page.
//!
//! Pure Rust (no CEF dependency) so detection, URL/filename parsing, escaping,
//! and rendered HTML are unit-testable under `cargo test -p sola-browser`.
//!
//! The CEF glue (`crate::cef::mp3`) serves [`render_player_html`] as the
//! top-level `text/html` document at the MP3's own URL/origin so the `<audio>`
//! subresource keeps same-origin cookies, HTTP auth, CORP, Range seeking, and
//! browser history/location-bar semantics without dumping a file in
//! `~/Downloads`.

use std::path::PathBuf;

/// Console prefix emitted by the player's Download button. Only honored when
/// the payload matches the 128-bit per-page token recorded for that browser id.
pub const DOWNLOAD_CONSOLE_PREFIX: &str = "__sola_mp3_download__:";

/// Metadata needed to synthesize a player document for one MP3 URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mp3PlayerSpec {
    /// Final URL to load as the document and `<audio src>`.
    pub audio_url: String,
    /// Human-friendly track/file name shown in the player and window title.
    pub title: String,
    /// Total size in bytes if known from headers / download item / local file.
    pub total_bytes: Option<u64>,
    /// Attempt playback automatically when the tab is visible.
    pub autoplay: bool,
    /// Whether the player should offer a Download button (false for `file://`).
    pub downloadable: bool,
}

/// Rendered HTML document plus the per-page secrets bound to it.
#[derive(Debug, Clone)]
pub struct RenderedPlayer {
    pub html: String,
    pub csp: String,
    pub download_token: String,
}

/// Strip `#fragment` so UI-thread URLs and IO-thread network request URLs match.
pub fn strip_fragment(url: &str) -> &str {
    url.split('#').next().unwrap_or(url)
}

/// Schemes our in-browser MP3 player handles. Excludes `blob:` / `data:` (which
/// web apps typically synthesize for explicit "Export MP3" downloads).
pub fn is_supported_scheme(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    lower.starts_with("https://") || lower.starts_with("http://") || lower.starts_with("file://")
}

/// Normalize a MIME type header value (`"audio/mpeg; charset=binary"` → `"audio/mpeg"`).
pub fn base_mime(raw: &str) -> String {
    raw.split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

/// True for standard and legacy MP3 MIME types.
pub fn is_mp3_mime(raw: &str) -> bool {
    matches!(
        base_mime(raw).as_str(),
        "audio/mpeg"
            | "audio/mp3"
            | "audio/x-mp3"
            | "audio/mpeg3"
            | "audio/x-mpeg-3"
            | "audio/x-mpeg"
    )
}

/// True when the server did not commit to a non-audio type (empty or generic
/// binary/download MIME), so a `.mp3` filename/extension is authoritative.
pub fn is_generic_binary_mime(raw: &str) -> bool {
    matches!(
        base_mime(raw).as_str(),
        "" | "application/octet-stream"
            | "binary/octet-stream"
            | "application/force-download"
            | "application/download"
            | "application/x-download"
    )
}

/// True when a filename or URL path ends in `.mp3` (case-insensitive), ignoring
/// query strings and fragments.
pub fn has_mp3_extension(name_or_url: &str) -> bool {
    let trimmed = name_or_url.trim();
    if trimmed.is_empty() {
        return false;
    }
    let without_qf = trimmed.split(['?', '#']).next().unwrap_or(trimmed);
    let last = without_qf
        .replace('\\', "/")
        .rsplit('/')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    last.len() > 4 && last.ends_with(".mp3")
}

/// True when a `Content-Disposition` header asks for a download attachment.
pub fn is_attachment_disposition(header: &str) -> bool {
    header
        .split(';')
        .next()
        .map(str::trim)
        .is_some_and(|kind| kind.eq_ignore_ascii_case("attachment"))
}

/// Whether a download intercepted in `DownloadHandler::on_before_download`
/// should open in the MP3 player instead of saving to `~/Downloads`.
pub fn is_mp3_download(mime: &str, suggested_name: &str, url: &str, original_url: &str) -> bool {
    if !is_supported_scheme(url) && !is_supported_scheme(original_url) {
        return false;
    }
    if is_mp3_mime(mime) {
        return true;
    }
    if is_generic_binary_mime(mime) {
        return has_mp3_extension(suggested_name)
            || has_mp3_extension(url)
            || has_mp3_extension(original_url);
    }
    false
}

/// Extract a filename from a `Content-Disposition` header (`filename*=` or `filename=`).
pub fn filename_from_disposition(header: &str) -> Option<String> {
    let mut plain: Option<String> = None;
    for part in header.split(';').skip(1) {
        let Some((k, v)) = part.split_once('=') else {
            continue;
        };
        let key = k.trim().to_ascii_lowercase();
        let val = v.trim().trim_matches('"');
        if key == "filename*" {
            // RFC 5987: charset'lang'percent-encoded
            let encoded = val.splitn(3, '\'').nth(2).unwrap_or(val);
            let decoded = sanitize_title(&percent_decode(encoded));
            if !decoded.is_empty() {
                return Some(decoded);
            }
        } else if key == "filename" && plain.is_none() {
            let decoded = sanitize_title(&percent_decode(val));
            if !decoded.is_empty() {
                plain = Some(decoded);
            }
        }
    }
    plain
}

/// Extract the final path segment of a URL, percent-decoded.
pub fn filename_from_url(url: &str) -> Option<String> {
    let without_qf = url.trim().split(['?', '#']).next()?;
    // Strip scheme://authority so bare hosts don't become a filename.
    let path = if let Some(idx) = without_qf.find("://") {
        let after = &without_qf[idx + 3..];
        let slash = after.find('/')?;
        &after[slash + 1..]
    } else {
        without_qf
    };
    let seg = path.rsplit('/').find(|s| !s.is_empty())?;
    let decoded = sanitize_title(&percent_decode(seg));
    (!decoded.is_empty()).then_some(decoded)
}

/// Pick the best display title for an MP3 player page.
pub fn display_title(suggested: &str, url: &str, original_url: &str) -> String {
    let clean_suggested = sanitize_title(suggested);
    if !clean_suggested.is_empty() && !clean_suggested.eq_ignore_ascii_case("download") {
        return clean_suggested;
    }
    for candidate in [url, original_url] {
        if let Some(name) = filename_from_url(candidate) {
            if !name.eq_ignore_ascii_case("download") {
                return name;
            }
        }
    }
    if !clean_suggested.is_empty() {
        clean_suggested
    } else {
        "Audio".into()
    }
}

/// Parse a `file://` URL pointing at a `.mp3` path (without touching disk).
pub fn parse_local_mp3_path(url: &str) -> Option<PathBuf> {
    let trimmed = url.trim();
    if trimmed.len() < 7 || !trimmed[..7].eq_ignore_ascii_case("file://") {
        return None;
    }
    if !has_mp3_extension(trimmed) {
        return None;
    }
    let without_qf = trimmed[7..].split(['?', '#']).next()?;
    let path_part = if let Some(rest) = without_qf.strip_prefix("localhost/") {
        format!("/{rest}")
    } else if without_qf.starts_with('/') {
        without_qf.to_string()
    } else {
        return None;
    };
    let decoded = percent_decode(&path_part);
    if decoded.is_empty() {
        return None;
    }
    Some(PathBuf::from(decoded))
}

/// Display host / source subtitle shown beneath the track name.
pub fn display_source(url: &str) -> String {
    let t = url.trim();
    let lower = t.to_ascii_lowercase();
    if lower.starts_with("file://") {
        return "Local file".into();
    }
    let rest = if lower.starts_with("https://") {
        &t[8..]
    } else if lower.starts_with("http://") {
        &t[7..]
    } else {
        return String::new();
    };
    let hostport = rest.split(['/', '?', '#']).next().unwrap_or("");
    let hostport = hostport.rsplit('@').next().unwrap_or(hostport);
    let host = if let Some(r) = hostport.strip_prefix('[') {
        r.split(']').next().unwrap_or(hostport)
    } else {
        hostport.split(':').next().unwrap_or(hostport)
    };
    host.strip_prefix("www.").unwrap_or(host).to_string()
}

/// Cryptographic 128-bit lowercase hex token (for CSP nonce + download bridge).
pub fn new_token() -> String {
    let mut b = [0u8; 16];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        use std::io::Read;
        let _ = f.read_exact(&mut b);
    } else {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(1);
        b.copy_from_slice(&nanos.to_le_bytes());
    }
    let mut out = String::with_capacity(32);
    for byte in b {
        use std::fmt::Write;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Render the self-contained Sola MP3 player HTML document.
///
/// All dynamic values are passed through an escaped JSON data island and
/// applied with `.textContent` (never `.innerHTML`), protected by a strict
/// nonce-based CSP so untrusted filenames/URLs cannot execute script on the
/// MP3 host's origin.
pub fn render_player_html(spec: &Mp3PlayerSpec) -> RenderedPlayer {
    let csp_nonce = new_token();
    let download_token = new_token();
    let title = sanitize_title(&spec.title);
    let title = if title.is_empty() {
        "Audio".to_string()
    } else {
        title
    };
    let source = display_source(&spec.audio_url);
    let size_label = spec
        .total_bytes
        .filter(|&n| n > 0)
        .map(crate::downloads::format_bytes)
        .unwrap_or_default();

    let payload = serde_json::json!({
        "audioUrl": spec.audio_url,
        "title": title,
        "source": source,
        "sizeLabel": size_label,
        "autoplay": spec.autoplay,
        "downloadable": spec.downloadable,
        "downloadPrefix": DOWNLOAD_CONSOLE_PREFIX,
        "downloadToken": download_token,
    });
    let safe_json = escape_json_for_script(&payload.to_string());
    let escaped_title = escape_html(&title);

    let csp = format!(
        "default-src 'none'; media-src 'self' http: https: file:; style-src 'nonce-{csp_nonce}'; script-src 'nonce-{csp_nonce}'; img-src data:;"
    );

    let html = PLAYER_TEMPLATE
        .replace("__TITLE__", &escaped_title)
        .replace("__NONCE__", &csp_nonce)
        .replace("__DATA_JSON__", &safe_json);

    RenderedPlayer {
        html,
        csp,
        download_token,
    }
}

fn sanitize_title(raw: &str) -> String {
    let normalized = raw.replace('\\', "/");
    let base = normalized.rsplit('/').next().unwrap_or(&normalized);
    base.chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .to_string()
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = bytes
            .get(i + 1..i + 3)
            .and_then(|h| std::str::from_utf8(h).ok())
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        match (bytes[i], hex) {
            (b'%', Some(b)) => {
                out.push(b);
                i += 3;
            }
            (b, _) => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

fn escape_json_for_script(json: &str) -> String {
    let mut out = String::with_capacity(json.len());
    for c in json.chars() {
        match c {
            '<' => out.push_str("\\u003c"),
            '>' => out.push_str("\\u003e"),
            '&' => out.push_str("\\u0026"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            _ => out.push(c),
        }
    }
    out
}

const PLAYER_TEMPLATE: &str = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="color-scheme" content="dark light">
<title>__TITLE__</title>
<style nonce="__NONCE__">
  :root {
    --bg: #0b0b0b;
    --card: #151515;
    --hover: #1f1f1f;
    --active: #292929;
    --border: #2a2a2a;
    --fg: #ececec;
    --muted: #949494;
    --accent: #3dd6f5;
    --accent-fg: #0b0b0b;
    --accent-wash: rgba(61, 214, 245, 0.12);
    --track: #262626;
    --buffered: #3a3a3a;
    --danger: #f07178;
    --danger-wash: rgba(240, 113, 120, 0.12);
    --shadow: 0 20px 50px rgba(0, 0, 0, 0.45);
    --font-ui: "SF Pro Text", "Inter", system-ui, -apple-system, sans-serif;
    --font-mono: "Iosevka Term Slab", "JetBrains Mono", ui-monospace, monospace;
  }

  @media (prefers-color-scheme: light) {
    :root {
      --bg: #f3f3f3;
      --card: #ffffff;
      --hover: #ebebeb;
      --active: #dfdfdf;
      --border: #dcdcdc;
      --fg: #161616;
      --muted: #666666;
      --accent: #0b84a5;
      --accent-fg: #ffffff;
      --accent-wash: rgba(11, 132, 165, 0.11);
      --track: #e2e2e2;
      --buffered: #c8c8c8;
      --danger: #c63541;
      --danger-wash: rgba(198, 53, 65, 0.1);
      --shadow: 0 16px 40px rgba(0, 0, 0, 0.08);
    }
  }

  * { box-sizing: border-box; }

  html, body {
    margin: 0;
    padding: 0;
    height: 100%;
    background: var(--bg);
    color: var(--fg);
    font-family: var(--font-ui);
    -webkit-font-smoothing: antialiased;
  }

  body {
    display: flex;
    align-items: center;
    justify-content: center;
    padding: 28px;
    user-select: none;
  }

  .player {
    width: 100%;
    max-width: 560px;
    background: var(--card);
    border: 1px solid var(--border);
    border-radius: 14px;
    padding: 24px 24px 20px;
    box-shadow: var(--shadow);
  }

  .head {
    display: flex;
    align-items: flex-start;
    gap: 14px;
    margin-bottom: 22px;
  }

  .artwork {
    width: 46px;
    height: 46px;
    flex: 0 0 46px;
    border-radius: 10px;
    background: var(--accent-wash);
    border: 1px solid var(--border);
    color: var(--accent);
    display: flex;
    align-items: center;
    justify-content: center;
  }

  .meta {
    min-width: 0;
    flex: 1;
  }

  .title {
    margin: 0;
    font-size: 16px;
    font-weight: 600;
    line-height: 1.35;
    color: var(--fg);
    word-break: break-word;
    user-select: text;
  }

  .sub {
    margin-top: 5px;
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 8px;
    font-size: 12px;
    color: var(--muted);
  }

  .badge {
    font-family: var(--font-mono);
    font-size: 10.5px;
    font-weight: 600;
    letter-spacing: 0.04em;
    padding: 2px 6px;
    border-radius: 5px;
    background: var(--hover);
    border: 1px solid var(--border);
    color: var(--fg);
  }

  .dot::before {
    content: "·";
    margin-right: 8px;
    opacity: 0.6;
  }

  .status-playing {
    color: var(--accent);
  }

  .timeline {
    margin-bottom: 18px;
  }

  .scrub {
    position: relative;
    height: 24px;
    display: flex;
    align-items: center;
    cursor: pointer;
    touch-action: none;
  }

  .scrub-rail {
    position: relative;
    width: 100%;
    height: 5px;
    border-radius: 999px;
    background: var(--track);
    overflow: hidden;
  }

  .scrub-buffered {
    position: absolute;
    inset: 0 auto 0 0;
    width: 0%;
    background: var(--buffered);
    border-radius: 999px;
  }

  .scrub-fill {
    position: absolute;
    inset: 0 auto 0 0;
    width: 0%;
    background: var(--accent);
    border-radius: 999px;
  }

  .scrub-thumb {
    position: absolute;
    top: 50%;
    left: 0%;
    width: 13px;
    height: 13px;
    border-radius: 50%;
    background: var(--accent);
    transform: translate(-50%, -50%) scale(0.85);
    box-shadow: 0 1px 4px rgba(0, 0, 0, 0.35);
    opacity: 0;
    transition: opacity 120ms ease, transform 120ms ease;
    pointer-events: none;
  }

  .scrub:hover .scrub-thumb,
  .scrub.dragging .scrub-thumb,
  .scrub:focus-visible .scrub-thumb {
    opacity: 1;
    transform: translate(-50%, -50%) scale(1);
  }

  .scrub:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
    border-radius: 6px;
  }

  .times {
    margin-top: 4px;
    display: flex;
    justify-content: space-between;
    font-family: var(--font-mono);
    font-variant-numeric: tabular-nums;
    font-size: 12px;
    color: var(--muted);
  }

  .time-total {
    cursor: pointer;
  }

  .time-total:hover {
    color: var(--fg);
  }

  .controls {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    flex-wrap: wrap;
  }

  .transport {
    display: flex;
    align-items: center;
    gap: 8px;
  }

  .extras {
    display: flex;
    align-items: center;
    gap: 8px;
  }

  button {
    font-family: inherit;
    font-size: 12.5px;
    color: var(--fg);
    background: transparent;
    border: 1px solid transparent;
    border-radius: 8px;
    cursor: pointer;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    gap: 6px;
    padding: 0;
    transition: background 110ms ease, border-color 110ms ease, color 110ms ease, opacity 110ms ease;
  }

  button:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }

  .play-btn {
    width: 44px;
    height: 44px;
    border-radius: 50%;
    background: var(--accent);
    color: var(--accent-fg);
  }

  .play-btn:hover {
    filter: brightness(1.07);
  }

  .play-btn:active {
    transform: scale(0.97);
  }

  .icon-btn {
    height: 34px;
    padding: 0 9px;
    color: var(--muted);
  }

  .icon-btn:hover {
    background: var(--hover);
    color: var(--fg);
  }

  .icon-btn:active {
    background: var(--active);
  }

  .skip-label {
    font-family: var(--font-mono);
    font-size: 11px;
    font-variant-numeric: tabular-nums;
  }

  .speed-btn {
    height: 30px;
    min-width: 46px;
    padding: 0 8px;
    font-family: var(--font-mono);
    font-variant-numeric: tabular-nums;
    font-size: 11.5px;
    color: var(--muted);
    border-color: var(--border);
  }

  .speed-btn:hover {
    background: var(--hover);
    color: var(--fg);
  }

  .volume {
    display: flex;
    align-items: center;
    gap: 4px;
  }

  .vol-slider {
    width: 68px;
    accent-color: var(--accent);
    cursor: pointer;
  }

  .dl-btn {
    height: 30px;
    padding: 0 10px;
    font-size: 12px;
    color: var(--fg);
    border-color: var(--border);
    background: var(--hover);
  }

  .dl-btn:hover {
    background: var(--active);
  }

  .error-box {
    display: none;
    margin-top: 16px;
    padding: 12px 14px;
    border-radius: 9px;
    background: var(--danger-wash);
    border: 1px solid var(--danger);
    color: var(--fg);
    font-size: 13px;
    line-height: 1.4;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
  }

  .error-box.visible {
    display: flex;
  }

  .error-actions {
    display: flex;
    gap: 8px;
    flex-shrink: 0;
  }

  .error-btn {
    height: 28px;
    padding: 0 10px;
    font-size: 12px;
    border-color: var(--border);
    background: var(--card);
    color: var(--fg);
  }

  .error-btn:hover {
    background: var(--hover);
  }

  .hints {
    margin-top: 18px;
    padding-top: 12px;
    border-top: 1px solid var(--border);
    display: flex;
    flex-wrap: wrap;
    gap: 12px;
    font-size: 11px;
    color: var(--muted);
  }

  kbd {
    font-family: var(--font-mono);
    font-size: 10.5px;
    padding: 1px 5px;
    border-radius: 4px;
    background: var(--hover);
    border: 1px solid var(--border);
    color: var(--fg);
    margin-right: 4px;
  }

  .hidden { display: none !important; }
</style>
</head>
<body>
  <main class="player" aria-label="MP3 audio player">
    <div class="head">
      <div class="artwork" aria-hidden="true">
        <svg width="22" height="22" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
          <path d="M9 18V5l12-2v13"/>
          <circle cx="6" cy="18" r="3"/>
          <circle cx="18" cy="16" r="3"/>
        </svg>
      </div>
      <div class="meta">
        <h1 class="title" id="title"></h1>
        <div class="sub">
          <span class="badge">MP3</span>
          <span id="source"></span>
          <span id="size" class="dot hidden"></span>
          <span id="status" class="dot">Loading…</span>
        </div>
      </div>
    </div>

    <div class="timeline">
      <div class="scrub" id="scrub" role="slider" tabindex="0" aria-label="Seek position" aria-valuemin="0" aria-valuemax="100" aria-valuenow="0">
        <div class="scrub-rail">
          <div class="scrub-buffered" id="buffered"></div>
          <div class="scrub-fill" id="fill"></div>
        </div>
        <div class="scrub-thumb" id="thumb"></div>
      </div>
      <div class="times">
        <span id="cur-time">0:00</span>
        <span id="dur-time" class="time-total" title="Click to toggle remaining time">--:--</span>
      </div>
    </div>

    <div class="controls">
      <div class="transport">
        <button class="icon-btn" id="back15" type="button" title="Back 15 seconds (J)">
          <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
            <path d="M3 12a9 9 0 1 0 3-6.7L3 8"/>
            <path d="M3 3v5h5"/>
          </svg>
          <span class="skip-label">15s</span>
        </button>

        <button class="play-btn" id="play" type="button" aria-label="Play" title="Play / Pause (Space)">
          <svg id="icon-play" width="20" height="20" viewBox="0 0 24 24" fill="currentColor">
            <polygon points="7 4 20 12 7 20 7 4"/>
          </svg>
          <svg id="icon-pause" class="hidden" width="20" height="20" viewBox="0 0 24 24" fill="currentColor">
            <rect x="6" y="4" width="4" height="16" rx="1"/>
            <rect x="14" y="4" width="4" height="16" rx="1"/>
          </svg>
        </button>

        <button class="icon-btn" id="fwd15" type="button" title="Forward 15 seconds (L)">
          <span class="skip-label">15s</span>
          <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
            <path d="M21 12a9 9 0 1 1-3-6.7L21 8"/>
            <path d="M21 3v5h-5"/>
          </svg>
        </button>
      </div>

      <div class="extras">
        <button class="speed-btn" id="speed" type="button" title="Playback speed">1×</button>

        <div class="volume">
          <button class="icon-btn" id="mute" type="button" aria-label="Mute" title="Mute / Unmute (M)">
            <svg id="icon-vol" width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
              <polygon points="11 5 6 9 2 9 2 15 6 15 11 19 11 5"/>
              <path d="M15.54 8.46a5 5 0 0 1 0 7.07"/>
              <path d="M19.07 4.93a10 10 0 0 1 0 14.14"/>
            </svg>
            <svg id="icon-muted" class="hidden" width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
              <polygon points="11 5 6 9 2 9 2 15 6 15 11 19 11 5"/>
              <line x1="23" y1="9" x2="17" y2="15"/>
              <line x1="17" y1="9" x2="23" y2="15"/>
            </svg>
          </button>
          <input class="vol-slider" id="vol" type="range" min="0" max="1" step="0.02" value="1" aria-label="Volume">
        </div>

        <button class="dl-btn hidden" id="download" type="button" title="Save MP3 to ~/Downloads">
          <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
            <path d="M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4"/>
            <polyline points="7 10 12 15 17 10"/>
            <line x1="12" y1="15" x2="12" y2="3"/>
          </svg>
          <span id="dl-label">Download</span>
        </button>
      </div>
    </div>

    <div class="error-box" id="error-box" role="alert">
      <span id="error-msg">Could not play this MP3.</span>
      <div class="error-actions">
        <button class="error-btn" id="retry" type="button">Retry</button>
        <button class="error-btn hidden" id="error-dl" type="button">Download</button>
      </div>
    </div>

    <div class="hints" aria-hidden="true">
      <span><kbd>Space</kbd>Play</span>
      <span><kbd>←</kbd><kbd>→</kbd>±5s</span>
      <span><kbd>J</kbd><kbd>L</kbd>±15s</span>
      <span><kbd>M</kbd>Mute</span>
    </div>

    <audio id="audio" preload="metadata"></audio>
  </main>

  <script id="sola-mp3-data" type="application/json">__DATA_JSON__</script>
  <script nonce="__NONCE__">
  (function () {
    'use strict';
    var data = JSON.parse(document.getElementById('sola-mp3-data').textContent);
    var audio = document.getElementById('audio');
    var titleEl = document.getElementById('title');
    var sourceEl = document.getElementById('source');
    var sizeEl = document.getElementById('size');
    var statusEl = document.getElementById('status');
    var scrub = document.getElementById('scrub');
    var bufferedEl = document.getElementById('buffered');
    var fillEl = document.getElementById('fill');
    var thumbEl = document.getElementById('thumb');
    var curEl = document.getElementById('cur-time');
    var durEl = document.getElementById('dur-time');
    var playBtn = document.getElementById('play');
    var iconPlay = document.getElementById('icon-play');
    var iconPause = document.getElementById('icon-pause');
    var back15 = document.getElementById('back15');
    var fwd15 = document.getElementById('fwd15');
    var speedBtn = document.getElementById('speed');
    var muteBtn = document.getElementById('mute');
    var iconVol = document.getElementById('icon-vol');
    var iconMuted = document.getElementById('icon-muted');
    var volSlider = document.getElementById('vol');
    var dlBtn = document.getElementById('download');
    var dlLabel = document.getElementById('dl-label');
    var errorBox = document.getElementById('error-box');
    var errorMsg = document.getElementById('error-msg');
    var retryBtn = document.getElementById('retry');
    var errorDlBtn = document.getElementById('error-dl');

    var speeds = [0.75, 1, 1.25, 1.5, 1.75, 2];
    var speedIdx = 1;
    var showRemaining = false;
    var dragging = false;
    var lastVolume = 1;

    titleEl.textContent = data.title || 'Audio';
    if (data.source) {
      sourceEl.textContent = data.source;
    } else {
      sourceEl.classList.add('hidden');
    }
    if (data.sizeLabel) {
      sizeEl.textContent = data.sizeLabel;
      sizeEl.classList.remove('hidden');
    }
    if (data.downloadable) {
      dlBtn.classList.remove('hidden');
      errorDlBtn.classList.remove('hidden');
    }

    function fmt(sec) {
      if (!isFinite(sec) || sec < 0) return '--:--';
      var s = Math.floor(sec);
      var h = Math.floor(s / 3600);
      var m = Math.floor((s % 3600) / 60);
      var r = s % 60;
      var pad = function (n) { return n < 10 ? '0' + n : '' + n; };
      return h > 0 ? h + ':' + pad(m) + ':' + pad(r) : m + ':' + pad(r);
    }

    function setStatus(label, playing) {
      statusEl.textContent = label;
      statusEl.classList.toggle('status-playing', !!playing);
    }

    function syncPlayIcon() {
      var playing = !audio.paused && !audio.ended;
      iconPlay.classList.toggle('hidden', playing);
      iconPause.classList.toggle('hidden', !playing);
      playBtn.setAttribute('aria-label', playing ? 'Pause' : 'Play');
    }

    function syncVolume() {
      var muted = audio.muted || audio.volume === 0;
      iconVol.classList.toggle('hidden', muted);
      iconMuted.classList.toggle('hidden', !muted);
      volSlider.value = muted ? '0' : String(audio.volume);
    }

    function syncProgress() {
      var dur = audio.duration;
      var cur = audio.currentTime || 0;
      curEl.textContent = fmt(cur);
      if (isFinite(dur) && dur > 0) {
        var pct = Math.max(0, Math.min(100, (cur / dur) * 100));
        fillEl.style.width = pct + '%';
        thumbEl.style.left = pct + '%';
        scrub.setAttribute('aria-valuenow', String(Math.round(pct)));
        durEl.textContent = showRemaining ? '-' + fmt(Math.max(0, dur - cur)) : fmt(dur);
        if (audio.buffered && audio.buffered.length > 0) {
          var end = audio.buffered.end(audio.buffered.length - 1);
          bufferedEl.style.width = Math.max(0, Math.min(100, (end / dur) * 100)) + '%';
        }
      } else {
        durEl.textContent = '--:--';
      }
    }

    function seekToFraction(frac) {
      var dur = audio.duration;
      if (!isFinite(dur) || dur <= 0) return;
      audio.currentTime = Math.max(0, Math.min(dur, frac * dur));
      syncProgress();
    }

    function seekBy(delta) {
      var dur = audio.duration;
      var target = (audio.currentTime || 0) + delta;
      if (isFinite(dur) && dur > 0) {
        target = Math.min(dur, target);
      }
      audio.currentTime = Math.max(0, target);
      syncProgress();
    }

    function togglePlay() {
      errorBox.classList.remove('visible');
      if (audio.paused || audio.ended) {
        if (audio.ended) audio.currentTime = 0;
        var p = audio.play();
        if (p && p.catch) {
          p.catch(function (err) {
            syncPlayIcon();
            if (err && err.name !== 'NotAllowedError') {
              showError('Could not start playback.');
            } else {
              setStatus('Ready', false);
            }
          });
        }
      } else {
        audio.pause();
      }
    }

    function showError(msg) {
      errorMsg.textContent = msg;
      errorBox.classList.add('visible');
      setStatus('Error', false);
      syncPlayIcon();
    }

    function triggerDownload() {
      if (!data.downloadable || !data.downloadToken) return;
      console.log(data.downloadPrefix + data.downloadToken);
      dlLabel.textContent = 'Downloading…';
      setTimeout(function () { dlLabel.textContent = 'Download'; }, 2400);
    }

    playBtn.addEventListener('click', togglePlay);
    back15.addEventListener('click', function () { seekBy(-15); });
    fwd15.addEventListener('click', function () { seekBy(15); });
    durEl.addEventListener('click', function () {
      showRemaining = !showRemaining;
      syncProgress();
    });

    speedBtn.addEventListener('click', function () {
      speedIdx = (speedIdx + 1) % speeds.length;
      audio.playbackRate = speeds[speedIdx];
      speedBtn.textContent = speeds[speedIdx] + '×';
    });

    muteBtn.addEventListener('click', function () {
      if (audio.muted || audio.volume === 0) {
        audio.muted = false;
        audio.volume = lastVolume > 0 ? lastVolume : 1;
      } else {
        lastVolume = audio.volume;
        audio.muted = true;
      }
      syncVolume();
    });

    volSlider.addEventListener('input', function () {
      var v = parseFloat(volSlider.value);
      if (!isFinite(v)) return;
      audio.volume = Math.max(0, Math.min(1, v));
      audio.muted = audio.volume === 0;
      if (audio.volume > 0) lastVolume = audio.volume;
      syncVolume();
    });

    dlBtn.addEventListener('click', triggerDownload);
    errorDlBtn.addEventListener('click', triggerDownload);
    retryBtn.addEventListener('click', function () {
      errorBox.classList.remove('visible');
      setStatus('Loading…', false);
      audio.src = data.audioUrl;
      audio.load();
      togglePlay();
    });

    function pointerFrac(ev) {
      var rect = scrub.getBoundingClientRect();
      if (!rect.width) return 0;
      return Math.max(0, Math.min(1, (ev.clientX - rect.left) / rect.width));
    }

    scrub.addEventListener('pointerdown', function (ev) {
      if (ev.button !== 0) return;
      dragging = true;
      scrub.classList.add('dragging');
      scrub.setPointerCapture(ev.pointerId);
      seekToFraction(pointerFrac(ev));
    });
    scrub.addEventListener('pointermove', function (ev) {
      if (!dragging) return;
      seekToFraction(pointerFrac(ev));
    });
    function endDrag(ev) {
      if (!dragging) return;
      dragging = false;
      scrub.classList.remove('dragging');
      try { scrub.releasePointerCapture(ev.pointerId); } catch (e) {}
    }
    scrub.addEventListener('pointerup', endDrag);
    scrub.addEventListener('pointercancel', endDrag);

    document.addEventListener('keydown', function (ev) {
      if (ev.metaKey || ev.ctrlKey || ev.altKey) return;
      var k = ev.key;
      if (k === ' ' || k === 'k' || k === 'K') {
        ev.preventDefault();
        togglePlay();
      } else if (k === 'ArrowLeft') {
        ev.preventDefault();
        seekBy(-5);
      } else if (k === 'ArrowRight') {
        ev.preventDefault();
        seekBy(5);
      } else if (k === 'j' || k === 'J') {
        ev.preventDefault();
        seekBy(-15);
      } else if (k === 'l' || k === 'L') {
        ev.preventDefault();
        seekBy(15);
      } else if (k === 'ArrowUp') {
        ev.preventDefault();
        audio.muted = false;
        audio.volume = Math.min(1, Math.round((audio.volume + 0.05) * 100) / 100);
        lastVolume = audio.volume;
        syncVolume();
      } else if (k === 'ArrowDown') {
        ev.preventDefault();
        audio.volume = Math.max(0, Math.round((audio.volume - 0.05) * 100) / 100);
        audio.muted = audio.volume === 0;
        if (audio.volume > 0) lastVolume = audio.volume;
        syncVolume();
      } else if (k === 'm' || k === 'M') {
        ev.preventDefault();
        muteBtn.click();
      } else if (k >= '0' && k <= '9') {
        ev.preventDefault();
        seekToFraction((k.charCodeAt(0) - 48) / 10);
      }
    });

    audio.addEventListener('loadedmetadata', function () {
      errorBox.classList.remove('visible');
      syncProgress();
      if (audio.paused) setStatus('Ready', false);
    });
    audio.addEventListener('timeupdate', syncProgress);
    audio.addEventListener('progress', syncProgress);
    audio.addEventListener('durationchange', syncProgress);
    audio.addEventListener('play', function () { syncPlayIcon(); setStatus('Playing', true); });
    audio.addEventListener('playing', function () { syncPlayIcon(); setStatus('Playing', true); });
    audio.addEventListener('waiting', function () { setStatus('Buffering…', false); });
    audio.addEventListener('pause', function () {
      syncPlayIcon();
      if (!audio.ended) setStatus('Paused', false);
    });
    audio.addEventListener('ended', function () { syncPlayIcon(); setStatus('Ended', false); });
    audio.addEventListener('volumechange', syncVolume);
    audio.addEventListener('error', function () {
      showError('Could not stream this MP3. You can retry or download the file.');
    });

    if ('mediaSession' in navigator) {
      try {
        navigator.mediaSession.metadata = new MediaMetadata({
          title: data.title || 'Audio',
          artist: data.source || ''
        });
        navigator.mediaSession.setActionHandler('play', function () { audio.play().catch(function () {}); });
        navigator.mediaSession.setActionHandler('pause', function () { audio.pause(); });
        navigator.mediaSession.setActionHandler('seekbackward', function () { seekBy(-15); });
        navigator.mediaSession.setActionHandler('seekforward', function () { seekBy(15); });
        navigator.mediaSession.setActionHandler('seekto', function (d) {
          if (d && isFinite(d.seekTime)) {
            audio.currentTime = d.seekTime;
            syncProgress();
          }
        });
      } catch (e) {}
    }

    audio.src = data.audioUrl;
    syncPlayIcon();
    syncVolume();
    if (data.autoplay && !document.hidden) {
      var p = audio.play();
      if (p && p.catch) {
        p.catch(function () {
          syncPlayIcon();
          setStatus('Ready', false);
        });
      }
    }
  })();
  </script>
</body>
</html>
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_mp3_mimes_with_parameters() {
        assert!(is_mp3_mime("audio/mpeg"));
        assert!(is_mp3_mime("AUDIO/MPEG; charset=binary"));
        assert!(is_mp3_mime("audio/mp3"));
        assert!(is_mp3_mime("audio/x-mp3"));
        assert!(!is_mp3_mime("audio/ogg"));
        assert!(!is_mp3_mime("video/mp4"));
        assert!(!is_mp3_mime("text/html"));
        assert!(!is_mp3_mime("application/octet-stream"));
    }

    #[test]
    fn detects_mp3_downloads_across_headers_and_urls() {
        // Spreaker / Patreon case: attachment with audio/mpeg or octet-stream.
        assert!(is_mp3_download(
            "audio/mpeg",
            "james_ellis.mp3",
            "https://cdn.spreaker.com/download/52074222/abc",
            "https://api.spreaker.com/v2/episodes/52074222/download.mp3?token=xyz",
        ));
        assert!(is_mp3_download(
            "application/octet-stream",
            "james_ellis.mp3",
            "https://cdn.example.com/file?id=1",
            "https://cdn.example.com/file?id=1",
        ));
        assert!(is_mp3_download(
            "",
            "",
            "https://example.com/tracks/demo.MP3?sig=123#t=10",
            "",
        ));
        // Non-MP3 MIME must NOT trigger even if URL mentions .mp3 (e.g. HTML error page).
        assert!(!is_mp3_download(
            "text/html",
            "episode.mp3",
            "https://example.com/episode.mp3",
            "",
        ));
        assert!(!is_mp3_download(
            "application/pdf",
            "report.pdf",
            "https://example.com/report.pdf",
            "",
        ));
        // Client-generated blob:/data: exports stay normal downloads.
        assert!(!is_mp3_download(
            "audio/mpeg",
            "export.mp3",
            "blob:https://editor.example.com/1234",
            "blob:https://editor.example.com/1234",
        ));
    }

    #[test]
    fn parses_content_disposition_attachment_and_filenames() {
        assert!(is_attachment_disposition(
            "attachment; filename=\"james_ellis.mp3\""
        ));
        assert!(is_attachment_disposition("ATTACHMENT"));
        assert!(!is_attachment_disposition("inline; filename=\"song.mp3\""));
        assert!(!is_attachment_disposition(""));

        assert_eq!(
            filename_from_disposition("attachment; filename=\"james_ellis.mp3\""),
            Some("james_ellis.mp3".into())
        );
        assert_eq!(
            filename_from_disposition(
                "inline; filename=\"fallback.mp3\"; filename*=UTF-8''My%20Track%20%231.mp3"
            ),
            Some("My Track #1.mp3".into())
        );
    }

    #[test]
    fn chooses_best_display_title() {
        assert_eq!(
            display_title(
                "james_ellis.mp3",
                "https://cdn.spreaker.com/abc",
                "https://api.spreaker.com/v2/episodes/52074222/download.mp3?token=x"
            ),
            "james_ellis.mp3"
        );
        assert_eq!(
            display_title(
                "",
                "https://example.com/audio/Episode%2012.mp3?sig=1",
                ""
            ),
            "Episode 12.mp3"
        );
        assert_eq!(
            display_title("download", "https://example.com/ep.mp3", ""),
            "ep.mp3"
        );
    }

    #[test]
    fn parses_local_file_mp3_urls() {
        assert_eq!(
            parse_local_mp3_path("file:///home/Downloads/james%20ellis.mp3"),
            Some(PathBuf::from("/home/Downloads/james ellis.mp3"))
        );
        assert_eq!(
            parse_local_mp3_path("file://localhost/tmp/test.MP3"),
            Some(PathBuf::from("/tmp/test.MP3"))
        );
        assert_eq!(parse_local_mp3_path("file:///home/report.pdf"), None);
        assert_eq!(parse_local_mp3_path("https://example.com/song.mp3"), None);
    }

    #[test]
    fn rendered_html_escapes_untrusted_title_and_url() {
        let spec = Mp3PlayerSpec {
            audio_url: "https://example.com/a.mp3?x=</script><script>alert(1)</script>".into(),
            title: "bad<img src=x onerror=alert(1)>&\"'.mp3".into(),
            total_bytes: Some(12 * 1024 * 1024),
            autoplay: true,
            downloadable: true,
        };
        let rendered = render_player_html(&spec);
        assert!(!rendered.html.contains("<img src=x"));
        assert!(!rendered.html.contains("</script><script>alert(1)"));
        assert!(rendered.html.contains("&lt;img src=x onerror=alert(1)&gt;&amp;&quot;&#39;.mp3"));
        assert!(rendered.html.contains("\\u003c/script\\u003e"));
        assert!(rendered.csp.contains("script-src 'nonce-"));
        assert_eq!(rendered.download_token.len(), 32);
    }

    #[test]
    fn display_source_formats_http_and_file() {
        assert_eq!(
            display_source("https://www.example.com:8443/path/a.mp3"),
            "example.com"
        );
        assert_eq!(display_source("file:///home/a.mp3"), "Local file");
    }
}
