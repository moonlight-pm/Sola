//! Advertised sola-call methods for owner `mail` (`solactl mail …`),
//! request parsers, and JSON formatters. The handler is `ui::App::on_call`;
//! keep this list, it, and `docs/manual/solactl.md` in the same change.

pub mod download;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{Local, TimeZone};
use serde_json::{Value, json};
use sola_bus::topics::{MailRule, mail_addr_key};
use sola_kit::sola_call::{ArgSpec, ArgType, MethodSpec};

use crate::protocol::boxes::CANONICAL;
use crate::protocol::rules::is_smart;
use crate::protocol::sender::Outgoing;
use crate::protocol::types::folder_label;
use crate::protocol::{
    Folder, FolderRef, MailAttachment, MailId, MessageBody, MessageSummary, attachments,
};
use download::{AttachmentTarget, DownloadPlan};

pub const OWNER: &str = "mail";
pub const MAILBOXES: &str = "mailboxes";
pub const LIST: &str = "list";
pub const SEARCH: &str = "search";
pub const READ: &str = "read";
pub const DOWNLOAD: &str = "download";
pub const SEND: &str = "send";

const MAILBOXES_TIMEOUT_MS: u64 = 30_000;
const READ_TIMEOUT_MS: u64 = 60_000;
/// Large downloads and SMTP submits (30 s per step) get room for attachments.
const TRANSFER_TIMEOUT_MS: u64 = 120_000;

const DEFAULT_LIST_LIMIT: u32 = 25;
const DEFAULT_SEARCH_LIMIT: u32 = 50;
const MAX_LIMIT: u32 = 200;
const DEFAULT_SEARCH_BOXES: &[&str] = &["INBOX", "Sent", "Archive", "Drafts"];

pub fn methods() -> Vec<MethodSpec> {
    vec![
        MethodSpec {
            name: MAILBOXES.into(),
            summary: "List mailboxes (canonical and smart) with counts, connected accounts, \
                      and the message selected in Mail"
                .into(),
            args: vec![arg(
                "refresh",
                false,
                ArgType::Bool,
                Some('r'),
                "Check the server now instead of returning Mail's last counts",
            )],
            timeout_ms: Some(MAILBOXES_TIMEOUT_MS),
        },
        MethodSpec {
            name: LIST.into(),
            summary: "List messages in a mailbox, newest first across connected accounts".into(),
            args: vec![
                arg(
                    "mailbox",
                    false,
                    ArgType::String,
                    Some('m'),
                    "Mailbox name: INBOX, Sent, Drafts, Archive, Junk, Trash, or a smart mailbox \
                     (default: INBOX)",
                ),
                arg(
                    "account",
                    false,
                    ArgType::String,
                    Some('a'),
                    "Only messages from this account email (default: all connected accounts)",
                ),
                arg(
                    "limit",
                    false,
                    ArgType::Int,
                    Some('n'),
                    "Maximum messages to return (default: 25, max: 200)",
                ),
                arg(
                    "unread",
                    false,
                    ArgType::Bool,
                    Some('u'),
                    "Only unread messages",
                ),
                arg(
                    "before",
                    false,
                    ArgType::Int,
                    None,
                    "Only messages older than this UID (requires --account with multiple accounts)",
                ),
            ],
            timeout_ms: Some(READ_TIMEOUT_MS),
        },
        MethodSpec {
            name: SEARCH.into(),
            summary: "Search messages by subject, sender, recipient, or body text".into(),
            args: vec![
                arg("query", true, ArgType::String, Some('q'), "Search text"),
                arg(
                    "mailbox",
                    false,
                    ArgType::String,
                    Some('m'),
                    "Mailbox to search (canonical name, or 'all'; default: INBOX, Sent, Archive, Drafts)",
                ),
                arg(
                    "account",
                    false,
                    ArgType::String,
                    Some('a'),
                    "Only search this account email (default: all connected accounts)",
                ),
                arg(
                    "limit",
                    false,
                    ArgType::Int,
                    Some('n'),
                    "Maximum matches to return (default: 50, max: 200)",
                ),
            ],
            timeout_ms: Some(READ_TIMEOUT_MS),
        },
        MethodSpec {
            name: READ.into(),
            summary: "Read a message's headers, body text, and attachments without changing \
                      Mail's window or marking it read"
                .into(),
            args: vec![
                arg(
                    "id",
                    false,
                    ArgType::String,
                    Some('i'),
                    "Message id (<account>:<mailbox>:<uid>, from list/search; default: selected \
                     message in Mail)",
                ),
                arg(
                    "raw",
                    false,
                    ArgType::Bool,
                    Some('r'),
                    "Include the full raw RFC 5322 message source",
                ),
                arg(
                    "html",
                    false,
                    ArgType::Bool,
                    None,
                    "Include the raw HTML body part when present",
                ),
                arg(
                    "mark-read",
                    false,
                    ArgType::Bool,
                    None,
                    "Mark the message as read (\\Seen) on the server",
                ),
            ],
            timeout_ms: Some(READ_TIMEOUT_MS),
        },
        MethodSpec {
            name: DOWNLOAD.into(),
            summary: "Download one or all attachments from a message to disk".into(),
            args: vec![
                arg(
                    "id",
                    false,
                    ArgType::String,
                    Some('i'),
                    "Message id (<account>:<mailbox>:<uid>, from list/search; default: selected \
                     message in Mail)",
                ),
                arg(
                    "index",
                    false,
                    ArgType::Int,
                    Some('n'),
                    "0-based attachment index from read (omit to download all attachments)",
                ),
                arg(
                    "name",
                    false,
                    ArgType::String,
                    None,
                    "Attachment filename to download (omit to download all attachments)",
                ),
                arg(
                    "out",
                    false,
                    ArgType::Path,
                    Some('o'),
                    "Destination directory, or file path when --index or --name is given \
                     (default: ~/Downloads)",
                ),
                arg(
                    "force",
                    false,
                    ArgType::Bool,
                    Some('f'),
                    "Overwrite existing files instead of refusing or renaming",
                ),
            ],
            timeout_ms: Some(TRANSFER_TIMEOUT_MS),
        },
        MethodSpec {
            name: SEND.into(),
            summary: "Send a message now from one of Mail's addresses, as Send in a message \
                      written in Mail does (the Sent copy is kept); answers once the server took it"
                .into(),
            args: vec![
                arg(
                    "to",
                    true,
                    ArgType::String,
                    Some('t'),
                    "Recipients, comma-separated (`Name <a@b.c>` works)",
                ),
                arg("subject", true, ArgType::String, Some('s'), "Subject"),
                arg("body", false, ArgType::String, Some('b'), "The message, plain text"),
                arg(
                    "body-file",
                    false,
                    ArgType::Path,
                    None,
                    "A file with the message, plain text (in place of --body)",
                ),
                arg("cc", false, ArgType::String, Some('c'), "Cc, comma-separated"),
                arg(
                    "from",
                    false,
                    ArgType::String,
                    Some('f'),
                    "One of Mail's From addresses (default: the one a new message in Mail starts with)",
                ),
                arg("attach", false, ArgType::Path, Some('a'), "A file to attach (repeat for more)"),
            ],
            timeout_ms: Some(TRANSFER_TIMEOUT_MS),
        },
    ]
}

fn arg(name: &str, required: bool, ty: ArgType, short: Option<char>, help: &str) -> ArgSpec {
    ArgSpec {
        name: name.into(),
        long: Some(name.into()),
        short,
        ty,
        required,
        help: help.into(),
    }
}

// ── Message IDs ───────────────────────────────────────────────────────────

/// Canonical wire form of a [`MailId`]: `<account>:<mailbox>:<uid>`.
pub fn format_mail_id(id: &MailId) -> String {
    format!("{}:{}:{}", id.account, id.folder, id.uid)
}

/// Parse `<account>:<mailbox>:<uid>` (or `<mailbox>:<uid>` / `<uid>` when
/// only one connected account exists).
pub fn parse_mail_id(raw: &str, connected_accounts: &[String]) -> Result<MailId, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("message --id is empty (expected <account>:<mailbox>:<uid>)".into());
    }
    let parts: Vec<&str> = trimmed.rsplitn(3, ':').collect();
    match parts.as_slice() {
        [uid_s, folder_s, acct_s] => {
            let uid = parse_uid(uid_s)?;
            let folder = canonical_mailbox(folder_s)?;
            let account = mail_addr_key(acct_s);
            if account.is_empty() {
                return Err(format!("invalid message id {trimmed:?}: empty account"));
            }
            Ok(MailId::new(account, folder, uid))
        }
        [uid_s, folder_s] => {
            let uid = parse_uid(uid_s)?;
            let folder = canonical_mailbox(folder_s)?;
            let account = single_account(connected_accounts, trimmed)?;
            Ok(MailId::new(account, folder, uid))
        }
        [uid_s] => {
            let uid = parse_uid(uid_s)?;
            let account = single_account(connected_accounts, trimmed)?;
            Ok(MailId::new(account, "INBOX", uid))
        }
        _ => unreachable!(),
    }
}

fn parse_uid(s: &str) -> Result<u32, String> {
    s.trim()
        .parse::<u32>()
        .ok()
        .filter(|u| *u > 0)
        .ok_or_else(|| format!("invalid message UID {s:?} (expected positive integer)"))
}

fn single_account(connected: &[String], raw: &str) -> Result<String, String> {
    match connected {
        [only] => Ok(only.clone()),
        [] => Err("no account is connected yet".into()),
        many => Err(format!(
            "message id {raw:?} needs an account (<account>:<mailbox>:<uid>); connected accounts: {}",
            many.join(", ")
        )),
    }
}

fn canonical_mailbox(name: &str) -> Result<String, String> {
    let trimmed = name.trim();
    CANONICAL
        .iter()
        .copied()
        .find(|c| c.eq_ignore_ascii_case(trimmed))
        .map(str::to_string)
        .ok_or_else(|| {
            format!(
                "unknown mailbox {trimmed:?} (expected one of: {})",
                CANONICAL.join(", ")
            )
        })
}

// ── Parsed call requests ──────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct ListRequest {
    pub folder: FolderRef,
    pub account: Option<String>,
    pub limit: u32,
    pub unread: bool,
    pub before: Option<u32>,
}

#[derive(Debug, Clone)]
pub struct SearchRequest {
    pub query: String,
    pub folders: Vec<String>,
    pub account: Option<String>,
    pub limit: u32,
}

#[derive(Debug, Clone)]
pub struct ReadRequest {
    pub id: MailId,
    pub include_raw: bool,
    pub include_html: bool,
    pub mark_read: bool,
}

#[derive(Debug, Clone)]
pub struct DownloadRequest {
    pub id: MailId,
    pub plan: DownloadPlan,
}

pub fn mailboxes_refresh(params: &Value) -> Result<bool, String> {
    opt_bool(params, "refresh")
}

pub fn list_request(
    params: &Value,
    rules: &[MailRule],
    connected_accounts: &[String],
) -> Result<ListRequest, String> {
    let folder = match opt_str(params, "mailbox") {
        None => FolderRef::inbox(),
        Some(name) => resolve_list_folder(name, rules)?,
    };
    let account = resolve_account_filter(opt_str(params, "account"), connected_accounts)?;
    let limit = opt_limit(params, DEFAULT_LIST_LIMIT)?;
    let unread = opt_bool(params, "unread")?;
    let before = match params.get("before") {
        None | Some(Value::Null) => None,
        Some(v) => Some(parse_positive_u32(v, "--before")?),
    };
    if before.is_some() && account.is_none() && connected_accounts.len() > 1 {
        return Err(format!(
            "--before needs --account when more than one account is connected: {}",
            connected_accounts.join(", ")
        ));
    }
    Ok(ListRequest {
        folder,
        account,
        limit,
        unread,
        before,
    })
}

pub fn search_request(
    params: &Value,
    connected_accounts: &[String],
) -> Result<SearchRequest, String> {
    let query = opt_str(params, "query")
        .ok_or("--query is required")?
        .to_string();
    let folders = match opt_str(params, "mailbox") {
        None => DEFAULT_SEARCH_BOXES.iter().map(|s| (*s).to_string()).collect(),
        Some(m) if m.eq_ignore_ascii_case("all") => {
            CANONICAL.iter().map(|s| (*s).to_string()).collect()
        }
        Some(m) => vec![canonical_mailbox(m)?],
    };
    let account = resolve_account_filter(opt_str(params, "account"), connected_accounts)?;
    let limit = opt_limit(params, DEFAULT_SEARCH_LIMIT)?;
    Ok(SearchRequest {
        query,
        folders,
        account,
        limit,
    })
}

pub fn read_request(
    params: &Value,
    selected: Option<&MailId>,
    connected_accounts: &[String],
) -> Result<ReadRequest, String> {
    let id = resolve_message_id(params, selected, connected_accounts)?;
    Ok(ReadRequest {
        id,
        include_raw: opt_bool(params, "raw")?,
        include_html: opt_bool(params, "html")?,
        mark_read: opt_bool(params, "mark-read")?,
    })
}

pub fn download_request(
    params: &Value,
    selected: Option<&MailId>,
    connected_accounts: &[String],
) -> Result<DownloadRequest, String> {
    let id = resolve_message_id(params, selected, connected_accounts)?;
    let index = match params.get("index") {
        None | Some(Value::Null) => None,
        Some(v) => Some(parse_nonneg_usize(v, "--index")?),
    };
    let name = opt_str(params, "name").map(str::to_string);
    let target = match (index, name) {
        (Some(_), Some(_)) => return Err("give --index or --name, not both".into()),
        (Some(i), None) => AttachmentTarget::Index(i),
        (None, Some(n)) => AttachmentTarget::Name(n),
        (None, None) => AttachmentTarget::All,
    };
    let raw_out = opt_str(params, "out");
    let out_is_dir_hint = raw_out.is_some_and(|s| s.ends_with('/'));
    let out = raw_out.map(PathBuf::from);
    let force = opt_bool(params, "force")?;
    Ok(DownloadRequest {
        id,
        plan: DownloadPlan {
            target,
            out,
            out_is_dir_hint,
            force,
        },
    })
}

fn resolve_message_id(
    params: &Value,
    selected: Option<&MailId>,
    connected_accounts: &[String],
) -> Result<MailId, String> {
    match opt_str(params, "id") {
        Some(raw) => parse_mail_id(raw, connected_accounts),
        None => selected.cloned().ok_or_else(|| {
            "no message is selected in Mail; pass --id <account>:<mailbox>:<uid>".into()
        }),
    }
}

fn resolve_list_folder(name: &str, rules: &[MailRule]) -> Result<FolderRef, String> {
    if let Some(canon) = CANONICAL.iter().copied().find(|c| c.eq_ignore_ascii_case(name)) {
        return Ok(FolderRef::Mailbox(canon.to_string()));
    }
    if let Some(rule) = rules
        .iter()
        .find(|r| is_smart(r) && r.name.eq_ignore_ascii_case(name))
    {
        return Ok(FolderRef::Smart(rule.name.clone()));
    }
    let mut valid: Vec<String> = CANONICAL.iter().map(|c| (*c).to_string()).collect();
    for r in rules.iter().filter(|r| is_smart(r)) {
        if !valid.iter().any(|v| v.eq_ignore_ascii_case(&r.name)) {
            valid.push(r.name.clone());
        }
    }
    Err(format!(
        "unknown mailbox {name:?} (available: {})",
        valid.join(", ")
    ))
}

fn resolve_account_filter(
    asked: Option<&str>,
    connected_accounts: &[String],
) -> Result<Option<String>, String> {
    let Some(asked) = asked else {
        return Ok(None);
    };
    let key = mail_addr_key(asked);
    if connected_accounts.iter().any(|a| a == &key) {
        return Ok(Some(key));
    }
    if connected_accounts.is_empty() {
        Err("no account is connected yet".into())
    } else {
        Err(format!(
            "account {asked:?} is not connected (connected: {})",
            connected_accounts.join(", ")
        ))
    }
}

fn opt_str<'a>(params: &'a Value, key: &str) -> Option<&'a str> {
    params
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn opt_bool(params: &Value, key: &str) -> Result<bool, String> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(b)) => Ok(*b),
        Some(Value::String(s)) if matches!(s.as_str(), "true" | "1") => Ok(true),
        Some(Value::String(s)) if matches!(s.as_str(), "false" | "0") => Ok(false),
        Some(_) => Err(format!("--{key} must be a boolean")),
    }
}

fn opt_limit(params: &Value, default: u32) -> Result<u32, String> {
    match params.get("limit") {
        None | Some(Value::Null) => Ok(default),
        Some(v) => Ok(parse_positive_u32(v, "--limit")?.min(MAX_LIMIT)),
    }
}

fn parse_positive_u32(v: &Value, flag: &str) -> Result<u32, String> {
    let n = v
        .as_i64()
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
        .ok_or_else(|| format!("{flag} must be a positive integer"))?;
    if n <= 0 || n > u32::MAX as i64 {
        return Err(format!("{flag} must be a positive integer"));
    }
    Ok(n as u32)
}

fn parse_nonneg_usize(v: &Value, flag: &str) -> Result<usize, String> {
    let n = v
        .as_i64()
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
        .ok_or_else(|| format!("{flag} must be a non-negative integer"))?;
    if n < 0 {
        return Err(format!("{flag} must be a non-negative integer"));
    }
    usize::try_from(n).map_err(|_| format!("{flag} is out of range"))
}

// ── JSON formatters ───────────────────────────────────────────────────────

pub fn date_iso(ts: i64) -> Option<String> {
    if ts == 0 {
        return None;
    }
    Local.timestamp_opt(ts, 0).single().map(|dt| dt.to_rfc3339())
}

pub fn format_summary(m: &MessageSummary) -> Value {
    json!({
        "id": format_mail_id(&m.id),
        "account": m.id.account,
        "mailbox": m.id.folder,
        "uid": m.id.uid,
        "from": m.from,
        "to": m.to,
        "subject": m.subject,
        "date": m.date,
        "date_iso": date_iso(m.date),
        "seen": m.seen,
        "flagged": m.flagged,
        "forwarded_for": m.forwarded_for,
        "has_attachment": m.has_attachment,
    })
}

pub fn format_body(body: &MessageBody, include_raw: bool, include_html: bool) -> Value {
    let atts: Vec<Value> = body
        .attachments
        .iter()
        .enumerate()
        .map(|(index, a)| {
            json!({
                "index": index,
                "filename": a.filename,
                "mime": a.mime,
                "size": a.size,
                "human_size": attachments::human_size(a.size),
            })
        })
        .collect();
    let mut obj = serde_json::Map::new();
    obj.insert("id".into(), json!(format_mail_id(&body.id)));
    obj.insert("account".into(), json!(body.id.account));
    obj.insert("mailbox".into(), json!(body.id.folder));
    obj.insert("uid".into(), json!(body.id.uid));
    obj.insert("from".into(), json!(body.from));
    obj.insert("reply_to".into(), json!(body.reply_to));
    obj.insert("to".into(), json!(body.to));
    obj.insert("cc".into(), json!(body.cc));
    obj.insert("subject".into(), json!(body.subject));
    obj.insert("date".into(), json!(body.date));
    obj.insert("date_iso".into(), json!(date_iso(body.date)));
    obj.insert("message_id".into(), json!(body.message_id));
    obj.insert("in_reply_to".into(), json!(body.in_reply_to));
    obj.insert("references".into(), json!(body.references));
    obj.insert("body".into(), json!(body.display_text()));
    obj.insert("attachments".into(), Value::Array(atts));
    if include_html {
        let html = mail_parser::MessageParser::default()
            .parse(body.raw.as_ref())
            .and_then(|m| m.body_html(0).map(|s| s.into_owned()));
        obj.insert("html".into(), json!(html));
    }
    if include_raw {
        obj.insert("raw".into(), json!(body.raw_text()));
    }
    Value::Object(obj)
}

pub fn format_mailboxes(
    accounts: Value,
    folders: &[Folder],
    smart: &[Folder],
    selected: Option<&MailId>,
) -> Value {
    let mailboxes: Vec<Value> = folders
        .iter()
        .map(|f| {
            json!({
                "name": f.name,
                "label": folder_label(&f.name),
                "unread": f.unread,
                "total": f.total,
            })
        })
        .collect();
    let smart: Vec<Value> = smart
        .iter()
        .map(|f| {
            json!({
                "name": f.name,
                "unread": f.unread,
                "total": f.total,
            })
        })
        .collect();
    json!({
        "accounts": accounts,
        "mailboxes": mailboxes,
        "smart": smart,
        "selected": selected.map(format_mail_id),
    })
}

// ── Send ──────────────────────────────────────────────────────────────────

/// A `send` call's message. `identities`: Mail's From addresses, the
/// default first.
pub fn outgoing(params: &Value, identities: &[String]) -> Result<Outgoing, String> {
    let text = |key: &str| params.get(key).and_then(Value::as_str).map(str::trim);
    let to = text("to").filter(|s| !s.is_empty()).ok_or("--to is required")?;
    let body = match (params.get("body").and_then(Value::as_str), text("body-file")) {
        (Some(_), Some(_)) => return Err("give --body or --body-file, not both".into()),
        (Some(b), None) => b.to_string(),
        (None, Some(path)) => std::fs::read_to_string(path)
            .map_err(|e| format!("can't read the body from {path}: {e}"))?,
        (None, None) => return Err("give the message as --body or --body-file".into()),
    };
    Ok(Outgoing {
        from: from(text("from"), identities)?,
        to: to.to_string(),
        cc: text("cc").unwrap_or_default().to_string(),
        subject: text("subject").unwrap_or_default().to_string(),
        body,
        attachments: attach(params.get("attach"))?,
        ..Outgoing::default()
    })
}

/// The From address: one of Mail's, as Settings names it (with its display
/// name) unless the caller wrote a name of their own.
fn from(asked: Option<&str>, identities: &[String]) -> Result<String, String> {
    let Some(first) = identities.first() else {
        return Err("Mail has no address to send from (Settings → Mail)".into());
    };
    let Some(asked) = asked.filter(|s| !s.is_empty()) else {
        return Ok(first.clone());
    };
    let key = mail_addr_key(asked);
    let Some(own) = identities.iter().find(|i| mail_addr_key(i) == key) else {
        return Err(format!(
            "{asked} is not one of Mail's addresses: {}",
            identities.join(", ")
        ));
    };
    Ok(if asked.contains('<') { asked } else { own }.to_string())
}

/// `attach`: one path, or a list of them (a repeated `--attach`).
fn attach(value: Option<&Value>) -> Result<Vec<MailAttachment>, String> {
    let paths: Vec<&str> = match value {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::String(p)) => vec![p.as_str()],
        Some(Value::Array(items)) => items
            .iter()
            .map(|v| v.as_str().ok_or("--attach takes file paths"))
            .collect::<Result<_, _>>()?,
        Some(_) => return Err("--attach takes file paths".into()),
    };
    paths.into_iter().map(|p| read_attachment(Path::new(p))).collect()
}

fn read_attachment(path: &Path) -> Result<MailAttachment, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("can't attach {}: {e}", path.display()))?;
    let filename = attachments::sanitize_filename(
        &path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "attachment".into()),
    );
    Ok(MailAttachment {
        mime: attachments::mime_from_filename(&filename),
        filename,
        size: bytes.len() as u64,
        bytes: Arc::from(bytes),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use sola_bus::topics::MailRuleCondition;

    fn ids() -> Vec<String> {
        vec![
            "Joshua <josh@example.com>".into(),
            "hello@example.com".into(),
        ]
    }

    fn connected() -> Vec<String> {
        vec!["josh@example.com".into(), "work@example.com".into()]
    }

    fn smart_rule(name: &str) -> MailRule {
        MailRule {
            name: name.into(),
            conditions: vec![MailRuleCondition {
                field: "subject".into(),
                match_type: "contains".into(),
                value: "receipt".into(),
            }],
            action: "smart_mailbox".into(),
            dest: None,
        }
    }

    #[test]
    fn advertises_read_download_list_search_mailboxes_and_send() {
        let m = methods();
        let names: Vec<&str> = m.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, [MAILBOXES, LIST, SEARCH, READ, DOWNLOAD, SEND]);

        let send = m.iter().find(|m| m.name == SEND).expect("send");
        let required: Vec<&str> = send
            .args
            .iter()
            .filter(|a| a.required)
            .map(|a| a.name.as_str())
            .collect();
        assert_eq!(required, ["to", "subject"]);
        assert!(send.timeout_ms.is_some_and(|ms| ms > 30_000));

        let search = m.iter().find(|m| m.name == SEARCH).expect("search");
        assert!(search.args.iter().any(|a| a.name == "query" && a.required));

        let dl = m.iter().find(|m| m.name == DOWNLOAD).expect("download");
        let out = dl.args.iter().find(|a| a.name == "out").expect("out");
        assert!(matches!(out.ty, ArgType::Path));
    }

    #[test]
    fn parse_mail_id_handles_full_and_single_account_shorthand() {
        let one = vec!["josh@example.com".into()];
        let two = connected();

        let id = parse_mail_id("Josh@Example.com:sent:99", &two).unwrap();
        assert_eq!(id, MailId::new("josh@example.com", "Sent", 99));
        assert_eq!(format_mail_id(&id), "josh@example.com:Sent:99");

        // Shorthand works with 1 account, refused with 2.
        assert_eq!(
            parse_mail_id("123", &one).unwrap(),
            MailId::new("josh@example.com", "INBOX", 123)
        );
        assert_eq!(
            parse_mail_id("trash:45", &one).unwrap(),
            MailId::new("josh@example.com", "Trash", 45)
        );
        assert!(
            parse_mail_id("123", &two)
                .unwrap_err()
                .contains("connected accounts")
        );
        assert!(parse_mail_id("josh@example.com:Nope:1", &one).is_err());
        assert!(parse_mail_id("josh@example.com:INBOX:0", &one).is_err());
    }

    #[test]
    fn list_request_resolves_canonical_smart_and_paging() {
        let rules = vec![smart_rule("Receipts")];
        let one = vec!["josh@example.com".into()];
        let two = connected();

        let def = list_request(&json!({}), &rules, &two).unwrap();
        assert_eq!(def.folder, FolderRef::inbox());
        assert_eq!(def.limit, DEFAULT_LIST_LIMIT);
        assert!(!def.unread);
        assert!(def.account.is_none());

        let smart = list_request(
            &json!({"mailbox": "receipts", "unread": true, "limit": 999}),
            &rules,
            &one,
        )
        .unwrap();
        assert_eq!(smart.folder, FolderRef::Smart("Receipts".into()));
        assert_eq!(smart.limit, MAX_LIMIT);
        assert!(smart.unread);

        // --before requires --account when multiple accounts are connected.
        assert!(
            list_request(&json!({"before": 500}), &rules, &two)
                .unwrap_err()
                .contains("--account")
        );
        let paged = list_request(
            &json!({"before": 500, "account": "Work@Example.com"}),
            &rules,
            &two,
        )
        .unwrap();
        assert_eq!(paged.before, Some(500));
        assert_eq!(paged.account.as_deref(), Some("work@example.com"));

        assert!(list_request(&json!({"mailbox": "Bogus"}), &rules, &one).is_err());
        assert!(list_request(&json!({"limit": 0}), &rules, &one).is_err());
    }

    #[test]
    fn search_request_defaults_and_all_mailboxes() {
        let one = vec!["josh@example.com".into()];
        let def = search_request(&json!({"query": "invoice"}), &one).unwrap();
        assert_eq!(def.folders, vec!["INBOX", "Sent", "Archive", "Drafts"]);
        assert_eq!(def.limit, DEFAULT_SEARCH_LIMIT);

        let all = search_request(&json!({"query": "x", "mailbox": "all"}), &one).unwrap();
        assert_eq!(all.folders.len(), CANONICAL.len());

        let trash = search_request(&json!({"query": "x", "mailbox": "trash"}), &one).unwrap();
        assert_eq!(trash.folders, vec!["Trash"]);

        assert!(search_request(&json!({}), &one).is_err());
    }

    #[test]
    fn read_and_download_default_to_selected_and_validate_args() {
        let one = vec!["josh@example.com".into()];
        let sel = MailId::new("josh@example.com", "INBOX", 77);

        let r = read_request(&json!({"raw": true, "mark-read": true}), Some(&sel), &one).unwrap();
        assert_eq!(r.id, sel);
        assert!(r.include_raw);
        assert!(r.mark_read);
        assert!(read_request(&json!({}), None, &one).unwrap_err().contains("no message is selected"));

        let d_all = download_request(&json!({"out": "/tmp/out/"}), Some(&sel), &one).unwrap();
        assert_eq!(d_all.plan.target, AttachmentTarget::All);
        assert!(d_all.plan.out_is_dir_hint);

        let d_idx = download_request(&json!({"index": 0, "force": true}), Some(&sel), &one).unwrap();
        assert_eq!(d_idx.plan.target, AttachmentTarget::Index(0));
        assert!(d_idx.plan.force);

        assert!(
            download_request(&json!({"index": 0, "name": "a.pdf"}), Some(&sel), &one)
                .unwrap_err()
                .contains("not both")
        );
        assert!(
            download_request(&json!({"index": -1}), Some(&sel), &one)
                .unwrap_err()
                .contains("non-negative")
        );
    }

    #[test]
    fn format_body_includes_optional_html_and_raw() {
        let raw = b"From: a@x.com\r\nTo: b@x.com\r\nSubject: Hi\r\nMIME-Version: 1.0\r\nContent-Type: text/html\r\n\r\n<p>Hello</p>\r\n";
        let body = MessageBody {
            id: MailId::new("b@x.com", "INBOX", 5),
            from: "a@x.com".into(),
            reply_to: Vec::new(),
            to: vec!["b@x.com".into()],
            cc: Vec::new(),
            subject: "Hi".into(),
            date: 1_700_000_000,
            text: String::new(),
            raw: Arc::from(&raw[..]),
            message_id: Some("<m@x.com>".into()),
            in_reply_to: None,
            references: Vec::new(),
            attachments: vec![MailAttachment {
                filename: "doc.pdf".into(),
                mime: "application/pdf".into(),
                size: 2048,
                bytes: Arc::from(&b"12"[..]),
            }],
            blocks: Vec::new(),
            images: Vec::new(),
            remote_images: Vec::new(),
        };

        let plain = format_body(&body, false, false);
        assert_eq!(plain["id"], "b@x.com:INBOX:5");
        assert!(plain.get("raw").is_none());
        assert!(plain.get("html").is_none());
        assert_eq!(plain["attachments"][0]["filename"], "doc.pdf");
        assert_eq!(plain["attachments"][0]["human_size"], "2 KB");

        let full = format_body(&body, true, true);
        assert_eq!(full["html"], "<p>Hello</p>\r\n");
        assert!(full["raw"].as_str().unwrap().starts_with("From: a@x.com\r\n"));
    }

    #[test]
    fn default_from_is_the_first_identity() {
        let p = json!({"to": "a@b.c", "subject": "s", "body": "hi"});
        let out = outgoing(&p, &ids()).unwrap();
        assert_eq!(out.from, "Joshua <josh@example.com>");
        assert_eq!(out.to, "a@b.c");
        assert_eq!(out.body, "hi");
        assert!(out.attachments.is_empty());
    }

    #[test]
    fn from_must_be_ours_and_keeps_its_name() {
        let p = |from: &str| json!({"to": "a@b.c", "subject": "s", "body": "", "from": from});
        let from = |asked: &str| outgoing(&p(asked), &ids()).map(|o| o.from);
        assert_eq!(from("JOSH@example.com").unwrap(), "Joshua <josh@example.com>");
        assert_eq!(from("Hi <hello@example.com>").unwrap(), "Hi <hello@example.com>");
        let err = from("stranger@example.com").unwrap_err();
        assert!(err.contains("not one of Mail's addresses"), "{err}");
        assert!(outgoing(&p("a@b.c"), &[]).unwrap_err().contains("no address"));
    }

    #[test]
    fn body_is_required_once() {
        let none = outgoing(&json!({"to": "a@b.c", "subject": "s"}), &ids());
        assert!(none.unwrap_err().contains("--body"));
        let both = json!({"to": "a@b.c", "subject": "s", "body": "x", "body-file": "/x"});
        assert!(outgoing(&both, &ids()).unwrap_err().contains("not both"));
    }

    #[test]
    fn body_file_and_attachments_are_read() {
        let dir = std::env::temp_dir().join(format!("sola-mail-calls-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let body = dir.join("body.txt");
        let pdf = dir.join("invoice.pdf");
        std::fs::write(&body, "from a file\n").unwrap();
        std::fs::write(&pdf, [1u8, 2, 3]).unwrap();
        let one = json!({"to": "a@b.c", "subject": "s", "body-file": body, "attach": pdf});
        let out = outgoing(&one, &ids()).unwrap();
        assert_eq!(out.body, "from a file\n");
        assert_eq!(out.attachments.len(), 1);
        assert_eq!(out.attachments[0].filename, "invoice.pdf");
        assert_eq!(out.attachments[0].mime, "application/pdf");
        let two = json!({"to": "a@b.c", "subject": "s", "body": "", "attach": [pdf, body]});
        assert_eq!(outgoing(&two, &ids()).unwrap().attachments.len(), 2);
        let missing = json!({"to": "a@b.c", "subject": "s", "body": "", "attach": dir.join("no")});
        let err = outgoing(&missing, &ids()).unwrap_err();
        assert!(err.starts_with("can't attach"), "{err}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
