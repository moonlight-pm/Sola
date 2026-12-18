//! IMAP error classification, panic capture, and wire-snippet extraction.
//!
//! `imap` 2.4 stops reading a command's response as soon as `imap-proto`
//! rejects a line, leaving the rest of that command's untagged lines and
//! its tagged `aN OK` unread in the stream. Reusing that session makes
//! every subsequent command fail with `ParseError::Invalid` ("Unable to
//! parse status response") until one hits the stale tagged line and
//! panics on tag mismatch. Any error in [`is_stream_error`] must
//! invalidate the session immediately.

use std::cell::Cell;
use std::panic::AssertUnwindSafe;
use std::sync::Once;

/// Maximum bytes of an unparseable IMAP wire line logged for diagnosis.
const MAX_WIRE_SNIPPET: usize = 240;

thread_local! {
    static QUIET_PANIC: Cell<bool> = const { Cell::new(false) };
}

/// Chain a panic hook that stays silent while an IMAP operation runs
/// under `catch_unwind` (the panic becomes an error and is logged as
/// one). Install once, after logging init, so every other panic still
/// reaches the log hook. Swapping the global hook per call raced across
/// session threads and could leave panics silenced for good.
pub fn install_panic_filter() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if !QUIET_PANIC.with(Cell::get) {
                prev(info);
            }
        }));
    });
}

/// Run an IMAP operation, turning any `imap` / `imap-proto` panic into
/// an error so a tag assertion or parser unwrap never kills a worker.
pub fn run_caught<T>(op: impl FnOnce() -> anyhow::Result<T>) -> anyhow::Result<T> {
    QUIET_PANIC.with(|q| q.set(true));
    let result = std::panic::catch_unwind(AssertUnwindSafe(op));
    QUIET_PANIC.with(|q| q.set(false));
    result.unwrap_or_else(|panic| {
        let msg = panic
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| panic.downcast_ref::<&str>().map(|s| (*s).to_string()))
            .unwrap_or_else(|| "session desynced (tag mismatch)".into());
        Err(anyhow::anyhow!("imap panic: {msg}"))
    })
}

pub fn find_imap_error(err: &anyhow::Error) -> Option<&imap::Error> {
    err.chain().find_map(|e| e.downcast_ref::<imap::Error>())
}

pub fn is_parse_error(err: &anyhow::Error) -> bool {
    matches!(find_imap_error(err), Some(imap::Error::Parse(_)))
}

pub fn is_imap_panic(err: &anyhow::Error) -> bool {
    err.to_string().to_lowercase().contains("imap panic")
}

/// Parse failure or caught `imap` / `imap-proto` panic.
pub fn is_parse_or_panic(err: &anyhow::Error) -> bool {
    is_parse_error(err) || is_imap_panic(err)
}

/// Transient transport / connection drop worth one reconnect + retry.
pub fn is_connection_error(err: &anyhow::Error) -> bool {
    if let Some(imap_err) = find_imap_error(err) {
        return matches!(imap_err, imap::Error::ConnectionLost | imap::Error::Io(_));
    }
    let msg = err.to_string().to_lowercase();
    [
        "imap panic",
        "broken pipe",
        "connection reset",
        "connection closed",
        "unexpected eof",
        "timed out",
        "not connected",
        "temporarily unavailable",
        "os error 11",
        "would block",
    ]
    .iter()
    .any(|needle| msg.contains(needle))
}

/// Any error that can leave the TCP/TLS stream closed or mid-response
/// (so the `imap::Session` must be discarded before the next command).
pub fn is_stream_error(err: &anyhow::Error) -> bool {
    is_connection_error(err)
        || is_parse_error(err)
        || matches!(find_imap_error(err), Some(imap::Error::Append))
}

/// Escaped preview of the offending IMAP wire line from a `ParseError`,
/// because `imap::error::ParseError::Invalid`'s `Display` hides its bytes
/// behind `"Unable to parse status response"`.
pub fn parse_error_snippet(err: &anyhow::Error) -> Option<String> {
    let imap::Error::Parse(parse_err) = find_imap_error(err)? else {
        return None;
    };
    match parse_err {
        imap::error::ParseError::Invalid(raw) => {
            let tail = failing_slice(raw);
            Some(first_line_escaped(tail, MAX_WIRE_SNIPPET))
        }
        imap::error::ParseError::Unexpected(s) => {
            Some(first_line_escaped(s.as_bytes(), MAX_WIRE_SNIPPET))
        }
        imap::error::ParseError::DataNotUtf8(bytes, _) => {
            Some(first_line_escaped(bytes, MAX_WIRE_SNIPPET))
        }
        imap::error::ParseError::Authentication(s, _) => {
            Some(first_line_escaped(s.as_bytes(), MAX_WIRE_SNIPPET))
        }
    }
}

/// Replace `imap` 2.4's misleading `"Unable to parse status response"`
/// display text with an accurate user-facing error when a parse failure
/// escapes after retries / fallbacks.
pub fn user_facing_error(err: anyhow::Error) -> anyhow::Error {
    if matches!(
        find_imap_error(&err),
        Some(imap::Error::Parse(imap::error::ParseError::Invalid(_)))
    ) {
        anyhow::anyhow!("unreadable IMAP response from server")
    } else {
        err
    }
}

/// Advance past any leading valid responses in `raw` (`read_response_onto`
/// accumulates earlier valid lines before failing on the bad one, while
/// `parse.rs` hands back the slice starting at the bad line).
fn failing_slice(mut raw: &[u8]) -> &[u8] {
    while !raw.is_empty() {
        let next = run_caught(|| match imap_proto::parse_response(raw) {
            Ok((rest, _)) if rest.len() < raw.len() => Ok(Some(rest)),
            _ => Ok(None),
        });
        match next {
            Ok(Some(rest)) => raw = rest,
            _ => break,
        }
    }
    raw
}

fn first_line_escaped(bytes: &[u8], max_bytes: usize) -> String {
    let line_end = bytes
        .iter()
        .position(|&b| b == b'\r' || b == b'\n')
        .unwrap_or(bytes.len());
    let slice = if line_end == 0 {
        &bytes[..bytes.len().min(max_bytes)]
    } else {
        &bytes[..line_end.min(max_bytes)]
    };
    let truncated = slice.len() < line_end || (line_end == 0 && bytes.len() > max_bytes);
    let mut out = String::with_capacity(slice.len());
    for &b in slice {
        if (0x20..=0x7e).contains(&b) {
            out.push(b as char);
        } else {
            for ch in std::ascii::escape_default(b) {
                out.push(ch as char);
            }
        }
    }
    if truncated {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_error_is_stream_error_and_extracts_failing_line() {
        let raw = b"* 1 FETCH (UID 10 FLAGS (\\Seen))\r\n\
                    * 2 FETCH (UID 11 BODYSTRUCTURE (\"TEXT\" \"PLAIN\" NIL NIL NIL NIL 10))\r\n";
        let err: anyhow::Error =
            imap::Error::Parse(imap::error::ParseError::Invalid(raw.to_vec())).into();

        assert!(is_parse_error(&err));
        assert!(is_parse_or_panic(&err));
        assert!(is_stream_error(&err));
        assert_eq!(
            parse_error_snippet(&err).as_deref(),
            Some(r#"* 2 FETCH (UID 11 BODYSTRUCTURE ("TEXT" "PLAIN" NIL NIL NIL NIL 10))"#)
        );
        assert_eq!(
            user_facing_error(err).to_string(),
            "unreadable IMAP response from server"
        );
    }

    #[test]
    fn snippet_escapes_non_utf8_and_caps_length() {
        let mut raw = b"* 9 FETCH (BODYSTRUCTURE (\"TEXT\" \"PLAIN\" (\"NAME\" \"caf\xe9".to_vec();
        raw.extend(std::iter::repeat_n(b'a', 300));
        raw.extend_from_slice(b"\")))\r\n");
        let err: anyhow::Error = imap::Error::Parse(imap::error::ParseError::Invalid(raw)).into();
        let snippet = parse_error_snippet(&err).expect("snippet");
        assert!(snippet.contains("\\xe9"));
        assert!(snippet.ends_with('…'));
        assert!(!snippet.contains('\n'));
    }

    #[test]
    fn bad_and_no_do_not_poison_stream() {
        let bad: anyhow::Error = imap::Error::Bad("syntax".into()).into();
        let no: anyhow::Error = imap::Error::No("missing".into()).into();
        assert!(!is_stream_error(&bad));
        assert!(!is_stream_error(&no));
        assert!(is_stream_error(&anyhow::Error::from(
            imap::Error::ConnectionLost
        )));
    }
}
