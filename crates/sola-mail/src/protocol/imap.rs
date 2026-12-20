//! One authenticated IMAP session.
//!
//! Every operation reconnects and retries once on a dropped connection,
//! and invalidates the session on any error that can leave unread bytes
//! on the wire (`imap::Error::Parse`, IO/EOF, or an `imap` panic) so one
//! unparseable server response can never desync subsequent commands.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

use imap::types::{Fetch, Flag, ZeroCopy};
use sola_bus::topics::MailRule;
use tracing::{debug, warn};

use super::account::Account;
use super::boxes::ListedMailbox;
use super::dest_uid::{DEST_UID_SCAN, MailIdent, parse_copyuid_dest, quote_mailbox};
use super::imap_err::{
    is_connection_error, is_parse_or_panic, is_stream_error, parse_error_snippet, run_caught,
    user_facing_error,
};
use super::parse::{
    BODY_ITEMS, BODY_ITEMS_NO_FLAGS, SUMMARY_ITEMS, SUMMARY_ITEMS_MINIMAL,
    SUMMARY_ITEMS_NO_BODYSTRUCTURE, parse_body, parse_summary,
};
use super::rules::{imap_search, is_smart};
use super::types::{Folder, MailId, MessageBody, MessageSummary};

pub use super::imap_err::install_panic_filter;

pub type TlsStream = rustls_connector::TlsStream<TcpStream>;
type ImapSession = imap::Session<TlsStream>;

/// Bounded so a hung server can't wedge a worker thread.
const IO_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Search results per mailbox.
pub const SEARCH_CAP: usize = 200;
/// Largest sequence window one page pass fetches.
const MAX_WINDOW: u32 = 500;

/// Open a TLS stream to the account's IMAP host with bounded connect and
/// I/O timeouts.
pub fn open_tls(account: &Account) -> anyhow::Result<TlsStream> {
    let addr = format!("{}:{}", account.imap_host, account.imap_port);
    let tcp = connect_tcp(&addr)?;
    tcp.set_read_timeout(Some(IO_TIMEOUT))?;
    tcp.set_write_timeout(Some(IO_TIMEOUT))?;
    let connector = rustls_connector::RustlsConnector::new_with_native_certs()
        .map_err(|e| anyhow::anyhow!("TLS setup failed: {e}"))?;
    connector
        .connect(&account.imap_host, tcp)
        .map_err(|e| anyhow::anyhow!("TLS handshake with {} failed: {e}", account.imap_host))
}

fn connect_tcp(addr: &str) -> anyhow::Result<TcpStream> {
    let addrs = addr
        .to_socket_addrs()
        .map_err(|e| anyhow::anyhow!("can't resolve {addr}: {e}"))?;
    let mut last = None;
    for sa in addrs {
        match TcpStream::connect_timeout(&sa, CONNECT_TIMEOUT) {
            Ok(s) => return Ok(s),
            Err(e) => last = Some(e),
        }
    }
    Err(match last {
        Some(e) => anyhow::anyhow!("can't reach {addr}: {e}"),
        None => anyhow::anyhow!("can't resolve {addr}: no addresses"),
    })
}

/// Server extensions this session can lean on.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Caps {
    pub(crate) uidplus: bool,
}

/// Snapshot of a selected mailbox's state returned by `SELECT`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MailboxStamp {
    exists: u32,
    uid_validity: Option<u32>,
    uid_next: Option<u32>,
}

/// One page of a mailbox, newest first by UID.
pub struct Rows {
    pub rows: Vec<MessageSummary>,
    pub total: u32,
}

/// Per-rule smart mailbox counts plus how much INBOX they hide.
pub struct SmartCounts {
    pub folders: Vec<Folder>,
    pub inbox_total_deduction: u32,
    pub inbox_unread_deduction: u32,
}

/// Opens a fresh authenticated `imap::Session` (TLS in production,
/// scripted streams in tests).
pub trait Connector<T: Read + Write> {
    fn connect(&mut self, account: &Account) -> anyhow::Result<(imap::Session<T>, Caps)>;
}

pub struct TlsConnect;

impl Connector<TlsStream> for TlsConnect {
    fn connect(&mut self, account: &Account) -> anyhow::Result<(ImapSession, Caps)> {
        new_session(account)
    }
}

pub struct ImapClient<T: Read + Write = TlsStream, C = TlsConnect> {
    session: Option<imap::Session<T>>,
    connector: C,
    account: Account,
    caps: Caps,
    selected: Option<(String, MailboxStamp)>,
    /// Mailboxes whose `BODYSTRUCTURE` failed to parse for the current
    /// [`MailboxStamp`]; skips `BODYSTRUCTURE` on repeated polls until
    /// the mailbox changes instead of reconnecting every 45 s.
    bodystructure_fallback: HashMap<String, MailboxStamp>,
}

impl ImapClient<TlsStream, TlsConnect> {
    /// Connect over TLS and log in.
    pub fn connect(account: &Account) -> anyhow::Result<Self> {
        Self::connect_with(account, TlsConnect)
    }
}

impl<T: Read + Write, C: Connector<T>> ImapClient<T, C> {
    pub(crate) fn connect_with(account: &Account, mut connector: C) -> anyhow::Result<Self> {
        let (session, caps) = connector.connect(account)?;
        debug!(host = account.imap_host.as_str(), "IMAP connected");
        Ok(Self {
            session: Some(session),
            connector,
            account: account.clone(),
            caps,
            selected: None,
            bodystructure_fallback: HashMap::new(),
        })
    }

    pub fn noop(&mut self) -> anyhow::Result<()> {
        self.with_reconnect(|s| Ok(s.session_mut()?.noop()?))
    }

    /// CREATE a mailbox (Gmail: a user label).
    pub fn create_mailbox(&mut self, name: &str) -> anyhow::Result<()> {
        self.with_reconnect(|s| Ok(s.session_mut()?.create(name)?))
    }

    /// LIST names + attributes. Used to map canonical boxes.
    pub fn list_mailbox_names(&mut self) -> anyhow::Result<Vec<ListedMailbox>> {
        use imap::types::NameAttribute;
        self.with_reconnect(|s| {
            let mailboxes = s.session_mut()?.list(None, Some("*"))?;
            Ok(mailboxes
                .iter()
                .map(|mb| ListedMailbox {
                    name: mb.name().to_string(),
                    attrs: mb
                        .attributes()
                        .iter()
                        .map(|a| match a {
                            NameAttribute::NoSelect => "\\Noselect".to_string(),
                            NameAttribute::NoInferiors => "\\Noinferiors".to_string(),
                            NameAttribute::Marked => "\\Marked".to_string(),
                            NameAttribute::Unmarked => "\\Unmarked".to_string(),
                            NameAttribute::Custom(c) => c.to_string(),
                        })
                        .collect(),
                })
                .collect())
        })
    }

    /// `(unread, total)` via STATUS (no SELECT).
    pub fn status(&mut self, name: &str) -> anyhow::Result<(u32, u32)> {
        use imap::types::{StatusAttribute, UnsolicitedResponse};
        self.with_reconnect(|s| {
            let session = s.session_mut()?;
            // The imap crate routes STATUS to the unsolicited channel.
            session.status(name, "(MESSAGES UNSEEN)")?;
            let (mut unread, mut total) = (0, 0);
            while let Ok(resp) = session.unsolicited_responses.try_recv() {
                if let UnsolicitedResponse::Status {
                    mailbox,
                    attributes,
                } = resp
                {
                    if mailbox != name {
                        continue;
                    }
                    for attr in attributes {
                        match attr {
                            StatusAttribute::Messages(n) => total = n,
                            StatusAttribute::Unseen(n) => unread = n,
                            _ => {}
                        }
                    }
                }
            }
            Ok((unread, total))
        })
    }

    /// `limit` rows of `remote` older than UID `before` (newest when
    /// `None`), skipping `exclude`. Walks sequence windows down from the
    /// top — `SELECT` + `FETCH`, not `UID SEARCH`: this server's SEARCH
    /// replies (`ESEARCH` / empty-mailbox forms) make the imap crate fail
    /// to parse and then panic on the next tag.
    pub fn page(
        &mut self,
        remote: &str,
        canonical: &str,
        before: Option<u32>,
        limit: u32,
        exclude: &HashSet<u32>,
    ) -> anyhow::Result<Rows> {
        let id = self.account.id();
        let stamp = self.with_reconnect(|s| s.select_folder(remote))?;
        let total = stamp.exists.saturating_sub(exclude.len() as u32);
        let mut end = match before {
            None => stamp.exists,
            Some(uid) => self.with_reconnect(|s| {
                s.ensure_selected(remote)?;
                s.seq_before(uid, stamp.exists)
            })?,
        };
        let mut rows: Vec<MessageSummary> = Vec::new();
        let mut window = limit;
        while end > 0 && rows.len() < limit as usize && limit > 0 {
            let start = end.saturating_sub(window.saturating_sub(1)).max(1);
            let fetched =
                self.fetch_summary_range(remote, canonical, stamp, start, end, &id, exclude)?;
            rows.extend(fetched);
            end = start - 1;
            window = (window * 2).min(MAX_WINDOW);
        }
        rows.sort_unstable_by_key(|m| std::cmp::Reverse(m.id.uid));
        rows.truncate(limit as usize);
        Ok(Rows { rows, total })
    }

    /// Unread (`\Unseen`) rows of `remote` older than UID `before` (newest
    /// when `None`), skipping `exclude`. Uses `UID SEARCH UNDELETED UNSEEN`
    /// and falls back to scanning newest sequence windows if the server's
    /// SEARCH reply fails to parse.
    pub fn unread_page(
        &mut self,
        remote: &str,
        canonical: &str,
        before: Option<u32>,
        limit: u32,
        exclude: &HashSet<u32>,
    ) -> anyhow::Result<Rows> {
        let id = self.account.id();
        if let Ok(uids) = self.uid_search_checked(remote, "UNDELETED UNSEEN", "unread") {
            let mut uids: Vec<u32> = uids
                .into_iter()
                .filter(|u| !exclude.contains(u))
                .collect();
            uids.sort_unstable_by(|a, b| b.cmp(a));
            let total = uids.len() as u32;
            let page: Vec<u32> = uids
                .into_iter()
                .filter(|u| before.is_none_or(|b| *u < b))
                .take(limit as usize)
                .collect();
            let rows = self.fetch_summary_uids(remote, canonical, &page, &id)?;
            return Ok(Rows { rows, total });
        }

        // Fallback when SEARCH cannot be parsed: scan newest sequence windows.
        let stamp = self.with_reconnect(|s| s.select_folder(remote))?;
        let mut end = match before {
            None => stamp.exists,
            Some(uid) => self.with_reconnect(|s| {
                s.ensure_selected(remote)?;
                s.seq_before(uid, stamp.exists)
            })?,
        };
        let mut rows: Vec<MessageSummary> = Vec::new();
        let mut scanned = 0u32;
        let mut window = limit.max(50);
        const MAX_FALLBACK_SCAN: u32 = 500;
        while end > 0 && rows.len() < limit as usize && scanned < MAX_FALLBACK_SCAN && limit > 0 {
            let take = window.min(MAX_FALLBACK_SCAN - scanned);
            let start = end.saturating_sub(take.saturating_sub(1)).max(1);
            let fetched =
                self.fetch_summary_range(remote, canonical, stamp, start, end, &id, exclude)?;
            scanned += end - start + 1;
            rows.extend(fetched.into_iter().filter(|m| !m.seen));
            end = start - 1;
            window = (window * 2).min(MAX_WINDOW);
        }
        rows.sort_unstable_by_key(|m| std::cmp::Reverse(m.id.uid));
        rows.truncate(limit as usize);
        let total = rows.len() as u32;
        Ok(Rows { rows, total })
    }

    /// INBOX UIDs matched by any smart mailbox rule.
    pub fn smart_uids(&mut self, rules: &[MailRule]) -> anyhow::Result<HashSet<u32>> {
        let mut union = HashSet::new();
        for rule in rules.iter().filter(|r| is_smart(r)) {
            let query = imap_search(&rule.conditions);
            if query.is_empty() {
                continue;
            }
            union.extend(self.uid_search_best_effort("INBOX", &query, &rule.name));
        }
        Ok(union)
    }

    /// One smart mailbox (INBOX rows matching `rule`), older than `before`.
    pub fn smart_page(
        &mut self,
        rule: &MailRule,
        before: Option<u32>,
        limit: u32,
    ) -> anyhow::Result<Rows> {
        let query = imap_search(&rule.conditions);
        if query.is_empty() {
            return Ok(Rows {
                rows: Vec::new(),
                total: 0,
            });
        }
        let mut uids: Vec<u32> = self
            .with_reconnect(|s| {
                s.ensure_selected("INBOX")?;
                Ok(s.session_mut()?.uid_search(&query)?)
            })?
            .into_iter()
            .collect();
        uids.sort_unstable_by(|a, b| b.cmp(a));
        let total = uids.len() as u32;
        let page: Vec<u32> = uids
            .into_iter()
            .filter(|u| before.is_none_or(|b| *u < b))
            .take(limit as usize)
            .collect();
        let id = self.account.id();
        let rows = self.fetch_summary_uids("INBOX", "INBOX", &page, &id)?;
        Ok(Rows { rows, total })
    }

    /// Unread rows of one smart mailbox (INBOX rows matching `rule`), older
    /// than `before`.
    pub fn smart_unread_page(
        &mut self,
        rule: &MailRule,
        before: Option<u32>,
        limit: u32,
    ) -> anyhow::Result<Rows> {
        let query = imap_search(&rule.conditions);
        if query.is_empty() {
            return Ok(Rows {
                rows: Vec::new(),
                total: 0,
            });
        }
        let mut uids: Vec<u32> = self
            .uid_search_best_effort("INBOX", &format!("UNDELETED UNSEEN {query}"), &rule.name)
            .into_iter()
            .collect();
        uids.sort_unstable_by(|a, b| b.cmp(a));
        let total = uids.len() as u32;
        let page: Vec<u32> = uids
            .into_iter()
            .filter(|u| before.is_none_or(|b| *u < b))
            .take(limit as usize)
            .collect();
        let id = self.account.id();
        let rows = self.fetch_summary_uids("INBOX", "INBOX", &page, &id)?;
        Ok(Rows { rows, total })
    }

    /// Per-rule counts and the INBOX deduction they imply.
    pub fn smart_counts(&mut self, rules: &[MailRule]) -> anyhow::Result<SmartCounts> {
        let smart: Vec<&MailRule> = rules.iter().filter(|r| is_smart(r)).collect();
        let mut out = SmartCounts {
            folders: Vec::new(),
            inbox_total_deduction: 0,
            inbox_unread_deduction: 0,
        };
        if smart.is_empty() {
            return Ok(out);
        }
        let mut all: HashSet<u32> = HashSet::new();
        let mut unseen_all: HashSet<u32> = HashSet::new();
        for rule in &smart {
            let query = imap_search(&rule.conditions);
            let (uids, unseen) = if query.is_empty() {
                (HashSet::new(), HashSet::new())
            } else {
                let uids = self.uid_search_best_effort("INBOX", &query, &rule.name);
                let unseen = self.uid_search_best_effort(
                    "INBOX",
                    &format!("UNSEEN {query}"),
                    &rule.name,
                );
                (uids, unseen)
            };
            out.folders.push(Folder {
                name: rule.name.clone(),
                total: uids.len() as u32,
                unread: unseen.len() as u32,
            });
            all.extend(uids);
            unseen_all.extend(unseen);
        }
        out.inbox_total_deduction = all.len() as u32;
        out.inbox_unread_deduction = unseen_all.len() as u32;
        Ok(out)
    }

    /// Subject / From / To / body text matches in one mailbox, newest
    /// first, capped at [`SEARCH_CAP`].
    pub fn search(
        &mut self,
        remote: &str,
        canonical: &str,
        query: &str,
    ) -> anyhow::Result<Vec<MessageSummary>> {
        let safe = query.replace('\\', "\\\\").replace('"', "\\\"");
        // TEXT covers headers and body (RFC 3501).
        let criteria = format!(
            "UNDELETED OR OR OR (SUBJECT \"{safe}\") (FROM \"{safe}\") (TO \"{safe}\") (TEXT \"{safe}\")"
        );
        let mut uids: Vec<u32> = self
            .uid_search_best_effort(remote, &criteria, "search")
            .into_iter()
            .collect();
        uids.sort_unstable_by(|a, b| b.cmp(a));
        uids.truncate(SEARCH_CAP);
        let id = self.account.id();
        self.fetch_summary_uids(remote, canonical, &uids, &id)
    }

    /// The full message for `id`, which lives in `remote`.
    pub fn fetch_body(&mut self, remote: &str, id: &MailId) -> anyhow::Result<MessageBody> {
        let fetches = match self.fetch_uid_batch(remote, &[id.uid], BODY_ITEMS) {
            Ok(f) => f,
            Err(e) if is_parse_or_panic(&e) => {
                warn!(
                    host = self.account.imap_host.as_str(),
                    remote,
                    uid = id.uid,
                    wire = parse_error_snippet(&e).as_deref().unwrap_or(""),
                    "IMAP body FETCH failed to parse; retrying without FLAGS: {e}"
                );
                self.fetch_uid_batch(remote, &[id.uid], BODY_ITEMS_NO_FLAGS)
                    .map_err(|e2| {
                        if let Some(wire) = parse_error_snippet(&e2) {
                            warn!(
                                host = self.account.imap_host.as_str(),
                                remote,
                                uid = id.uid,
                                wire = wire.as_str(),
                                "IMAP body FETCH without FLAGS failed to parse: {e2}"
                            );
                        }
                        user_facing_error(e2)
                    })?
            }
            Err(e) => return Err(user_facing_error(e)),
        };
        let fetch = fetches
            .iter()
            .next()
            .ok_or_else(|| anyhow::anyhow!("the message is no longer on the server"))?;
        parse_body(fetch, id.clone())
    }

    /// Add or clear one system flag (`\Seen`, `\Flagged`).
    pub fn set_flag(&mut self, remote: &str, uid: u32, flag: &str, on: bool) -> anyhow::Result<()> {
        let op = if on { "+FLAGS" } else { "-FLAGS" };
        self.with_reconnect(|s| {
            s.ensure_selected(remote)?;
            s.session_mut()?
                .uid_store(uid.to_string(), format!("{op} ({flag})"))?;
            Ok(())
        })
    }

    /// Move a message to another mailbox. Returns its UID in `dest`.
    ///
    /// IMAP UIDs are per-mailbox. Undo must use this destination UID, never
    /// the source UID against the dest folder (Trash often already has a
    /// different message with that number).
    ///
    /// Prefers `UID MOVE` (COPYUID). Falls back to COPY + `\Deleted` +
    /// `UID EXPUNGE` (plain EXPUNGE only without UIDPLUS — it would purge
    /// every `\Deleted` message in the folder). If COPYUID is missing,
    /// scans recent dest envelopes for the Message-ID peeked before.
    pub fn move_message(
        &mut self,
        remote: &str,
        uid: u32,
        dest: &str,
    ) -> anyhow::Result<Option<u32>> {
        // Best-effort: an unparseable ENVELOPE must not block moving/deleting.
        let ident = self.peek_identity_best_effort(remote, uid);
        let dest_q = quote_mailbox(dest);
        let response = self.with_reconnect(|s| {
            s.ensure_selected(remote)?;
            let cmd = format!("UID MOVE {uid} {dest_q}");
            match s.session_mut()?.run_command_and_read_response(cmd) {
                Ok(r) => Ok(r),
                Err(e @ (imap::Error::Bad(_) | imap::Error::No(_))) => {
                    debug!("UID MOVE unavailable ({e}); COPY + expunge");
                    let r = s
                        .session_mut()?
                        .run_command_and_read_response(format!("UID COPY {uid} {dest_q}"))?;
                    s.expunge_uid(uid)?;
                    Ok(r)
                }
                Err(e) => Err(e.into()),
            }
        })?;
        let mut dest_uid = parse_copyuid_dest(&response);
        if dest_uid.is_none()
            && let Some(ident) = ident.as_ref()
        {
            dest_uid = self.find_copied_uid_best_effort(dest, ident);
        }
        if dest_uid.is_none() {
            warn!(
                uid,
                dest, "move succeeded but destination UID was not identified"
            );
        }
        Ok(dest_uid)
    }

    /// Permanently remove one message (a replaced draft). Without UIDPLUS
    /// the message stays flagged `\Deleted` (hidden from lists) rather
    /// than expunging other clients' deletes.
    pub fn delete_message(&mut self, remote: &str, uid: u32) -> anyhow::Result<()> {
        self.with_reconnect(|s| {
            s.ensure_selected(remote)?;
            if s.caps.uidplus {
                s.expunge_uid(uid)
            } else {
                s.session_mut()?
                    .uid_store(uid.to_string(), "+FLAGS (\\Deleted)")?;
                Ok(())
            }
        })
    }

    /// Permanently delete everything in a folder (flag `\Deleted` + EXPUNGE).
    /// Refuses the folders that must never be emptied.
    pub fn empty_folder(&mut self, remote: &str) -> anyhow::Result<()> {
        const PROTECTED: &[&str] = &["INBOX", "Sent", "Archive", "Drafts"];
        if PROTECTED.iter().any(|f| f.eq_ignore_ascii_case(remote)) {
            anyhow::bail!("refusing to empty {remote}");
        }
        let result = self.with_reconnect(|s| {
            // Batch so a large Trash does not sit on one STORE/EXPUNGE
            // past the socket timeout (that surfaces as EAGAIN / os error 11).
            const BATCH: u32 = 200;
            loop {
                let mailbox = s.session_mut()?.select(remote)?;
                if mailbox.exists == 0 {
                    break;
                }
                let end = mailbox.exists.min(BATCH);
                let session = s.session_mut()?;
                session.store(format!("1:{end}"), "+FLAGS (\\Deleted)")?;
                session.expunge()?;
                while session.unsolicited_responses.try_recv().is_ok() {}
            }
            s.selected = None;
            Ok(())
        });
        // Fresh session so the next list/select starts at tag a1.
        if result.is_ok()
            && let Err(e) = self.reconnect()
        {
            warn!(remote, "IMAP reconnect after empty failed: {e}");
        }
        result
    }

    /// Append a raw message with `flags`.
    pub fn append(
        &mut self,
        remote: &str,
        message: &[u8],
        flags: &[Flag<'_>],
    ) -> anyhow::Result<()> {
        self.with_reconnect(|s| {
            Ok(s.session_mut()?
                .append_with_flags(remote, message, flags)?)
        })
    }

    // ── Resilient summary fetching ────────────────────────────────────

    #[allow(clippy::too_many_arguments)]
    fn fetch_summary_range(
        &mut self,
        remote: &str,
        canonical: &str,
        stamp: MailboxStamp,
        start: u32,
        end: u32,
        account_id: &str,
        exclude: &HashSet<u32>,
    ) -> anyhow::Result<Vec<MessageSummary>> {
        let skip_bs = self.bodystructure_fallback.get(remote) == Some(&stamp);
        if !skip_bs {
            match self.fetch_seq_batch(remote, start, end, SUMMARY_ITEMS) {
                Ok(Some(fetches)) => {
                    self.bodystructure_fallback.remove(remote);
                    return Ok(collect_summaries(&fetches, account_id, canonical, exclude));
                }
                Ok(None) => return Ok(Vec::new()),
                Err(e) if is_parse_or_panic(&e) => {
                    warn!(
                        host = self.account.imap_host.as_str(),
                        remote,
                        range = format!("{start}:{end}"),
                        wire = parse_error_snippet(&e).as_deref().unwrap_or(""),
                        "IMAP summary FETCH failed to parse; retrying without BODYSTRUCTURE: {e}"
                    );
                    self.bodystructure_fallback.insert(remote.to_string(), stamp);
                }
                Err(e) => return Err(user_facing_error(e)),
            }
        }
        self.fetch_seq_resilient(remote, canonical, start, end, account_id, exclude)
    }

    fn fetch_seq_resilient(
        &mut self,
        remote: &str,
        canonical: &str,
        start: u32,
        end: u32,
        account_id: &str,
        exclude: &HashSet<u32>,
    ) -> anyhow::Result<Vec<MessageSummary>> {
        match self.fetch_seq_batch(remote, start, end, SUMMARY_ITEMS_NO_BODYSTRUCTURE) {
            Ok(Some(fetches)) => Ok(collect_summaries(&fetches, account_id, canonical, exclude)),
            Ok(None) => Ok(Vec::new()),
            Err(e) if is_parse_or_panic(&e) => {
                if start < end {
                    let mid = start + (end - start) / 2;
                    let mut rows = self.fetch_seq_resilient(
                        remote, canonical, start, mid, account_id, exclude,
                    )?;
                    rows.extend(self.fetch_seq_resilient(
                        remote,
                        canonical,
                        mid + 1,
                        end,
                        account_id,
                        exclude,
                    )?);
                    return Ok(rows);
                }
                warn!(
                    host = self.account.imap_host.as_str(),
                    remote,
                    seq = start,
                    wire = parse_error_snippet(&e).as_deref().unwrap_or(""),
                    "IMAP summary FETCH without BODYSTRUCTURE failed; retrying minimal: {e}"
                );
                match self.fetch_seq_batch(remote, start, end, SUMMARY_ITEMS_MINIMAL) {
                    Ok(Some(fetches)) => {
                        Ok(collect_summaries(&fetches, account_id, canonical, exclude))
                    }
                    Ok(None) => Ok(Vec::new()),
                    Err(e2) if is_parse_or_panic(&e2) => {
                        warn!(
                            host = self.account.imap_host.as_str(),
                            remote,
                            seq = start,
                            wire = parse_error_snippet(&e2).as_deref().unwrap_or(""),
                            "skipping unparseable IMAP message: {e2}"
                        );
                        Ok(Vec::new())
                    }
                    Err(e2) => Err(user_facing_error(e2)),
                }
            }
            Err(e) => Err(user_facing_error(e)),
        }
    }

    fn fetch_summary_uids(
        &mut self,
        remote: &str,
        canonical: &str,
        uids: &[u32],
        account_id: &str,
    ) -> anyhow::Result<Vec<MessageSummary>> {
        if uids.is_empty() {
            return Ok(Vec::new());
        }
        let empty = HashSet::new();
        let mut rows = match self.fetch_uid_batch(remote, uids, SUMMARY_ITEMS) {
            Ok(fetches) => collect_summaries(&fetches, account_id, canonical, &empty),
            Err(e) if is_parse_or_panic(&e) => {
                warn!(
                    host = self.account.imap_host.as_str(),
                    remote,
                    count = uids.len(),
                    wire = parse_error_snippet(&e).as_deref().unwrap_or(""),
                    "IMAP UID FETCH failed to parse; retrying without BODYSTRUCTURE: {e}"
                );
                self.fetch_uid_resilient(remote, canonical, uids, account_id)?
            }
            Err(e) => return Err(user_facing_error(e)),
        };
        rows.sort_unstable_by_key(|m| std::cmp::Reverse(m.id.uid));
        Ok(rows)
    }

    fn fetch_uid_resilient(
        &mut self,
        remote: &str,
        canonical: &str,
        uids: &[u32],
        account_id: &str,
    ) -> anyhow::Result<Vec<MessageSummary>> {
        if uids.is_empty() {
            return Ok(Vec::new());
        }
        let empty = HashSet::new();
        match self.fetch_uid_batch(remote, uids, SUMMARY_ITEMS_NO_BODYSTRUCTURE) {
            Ok(fetches) => Ok(collect_summaries(&fetches, account_id, canonical, &empty)),
            Err(e) if is_parse_or_panic(&e) => {
                if uids.len() > 1 {
                    let mid = uids.len() / 2;
                    let mut rows =
                        self.fetch_uid_resilient(remote, canonical, &uids[..mid], account_id)?;
                    rows.extend(self.fetch_uid_resilient(
                        remote,
                        canonical,
                        &uids[mid..],
                        account_id,
                    )?);
                    return Ok(rows);
                }
                let uid = uids[0];
                warn!(
                    host = self.account.imap_host.as_str(),
                    remote,
                    uid,
                    wire = parse_error_snippet(&e).as_deref().unwrap_or(""),
                    "IMAP UID FETCH without BODYSTRUCTURE failed; retrying minimal: {e}"
                );
                match self.fetch_uid_batch(remote, uids, SUMMARY_ITEMS_MINIMAL) {
                    Ok(fetches) => Ok(collect_summaries(&fetches, account_id, canonical, &empty)),
                    Err(e2) if is_parse_or_panic(&e2) => {
                        warn!(
                            host = self.account.imap_host.as_str(),
                            remote,
                            uid,
                            wire = parse_error_snippet(&e2).as_deref().unwrap_or(""),
                            "skipping unparseable IMAP message: {e2}"
                        );
                        Ok(Vec::new())
                    }
                    Err(e2) => Err(user_facing_error(e2)),
                }
            }
            Err(e) => Err(user_facing_error(e)),
        }
    }

    /// Run one sequence-range `FETCH`. Parse errors / panics invalidate
    /// immediately without retrying the same query (the caller applies
    /// its fallback); transport drops reconnect and retry once.
    fn fetch_seq_batch(
        &mut self,
        remote: &str,
        start: u32,
        end: u32,
        items: &str,
    ) -> anyhow::Result<Option<ZeroCopy<Vec<Fetch>>>> {
        self.run_fetch(|s| {
            let exists = s.ensure_selected(remote)?.exists;
            if exists == 0 || start > exists {
                return Ok(None);
            }
            let clamped = end.min(exists);
            let fetches = s.session_mut()?.fetch(format!("{start}:{clamped}"), items)?;
            Ok(Some(fetches))
        })
    }

    fn fetch_uid_batch(
        &mut self,
        remote: &str,
        uids: &[u32],
        items: &str,
    ) -> anyhow::Result<ZeroCopy<Vec<Fetch>>> {
        let set = uids
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(",");
        self.run_fetch(|s| {
            s.ensure_selected(remote)?;
            Ok(s.session_mut()?.uid_fetch(&set, items)?)
        })
    }

    fn run_fetch<R>(
        &mut self,
        mut op: impl FnMut(&mut Self) -> anyhow::Result<R>,
    ) -> anyhow::Result<R> {
        if self.session.is_none() {
            self.reconnect()?;
        }
        match run_caught(|| op(self)) {
            Ok(v) => Ok(v),
            Err(e) if is_parse_or_panic(&e) => {
                self.invalidate();
                Err(e)
            }
            Err(e) if is_connection_error(&e) => {
                self.invalidate();
                warn!(
                    host = self.account.imap_host.as_str(),
                    "IMAP error, reconnecting once: {e}"
                );
                self.reconnect()?;
                let second = run_caught(|| op(self));
                if let Err(ref e2) = second
                    && is_stream_error(e2)
                {
                    self.invalidate();
                }
                second
            }
            Err(e) => Err(e),
        }
    }

    // ── Helpers ───────────────────────────────────────────────────────

    /// Best-effort `UID SEARCH` that always invalidates a poisoned stream
    /// so a server's unparseable search reply never breaks later commands.
    fn uid_search_best_effort(&mut self, remote: &str, query: &str, label: &str) -> HashSet<u32> {
        self.uid_search_checked(remote, query, label)
            .unwrap_or_default()
    }

    /// `UID SEARCH` that invalidates a poisoned stream on any stream/parse
    /// error and logs it, returning `Err(())` so callers can choose whether
    /// to treat it as empty or fall back.
    fn uid_search_checked(
        &mut self,
        remote: &str,
        query: &str,
        label: &str,
    ) -> Result<HashSet<u32>, ()> {
        if self.session.is_none()
            && let Err(e) = self.reconnect()
        {
            warn!(
                host = self.account.imap_host.as_str(),
                remote,
                label,
                "IMAP reconnect before SEARCH failed: {e}"
            );
            return Err(());
        }
        let result = run_caught(|| {
            self.ensure_selected(remote)?;
            Ok(self.session_mut()?.uid_search(query)?)
        });
        match result {
            Ok(uids) => Ok(uids),
            Err(e) => {
                if is_stream_error(&e) {
                    self.invalidate();
                }
                if let Some(wire) = parse_error_snippet(&e) {
                    warn!(
                        host = self.account.imap_host.as_str(),
                        remote,
                        label,
                        wire = wire.as_str(),
                        "IMAP SEARCH failed: {e}"
                    );
                } else {
                    warn!(
                        host = self.account.imap_host.as_str(),
                        remote,
                        label,
                        "IMAP SEARCH failed: {e}"
                    );
                }
                Err(())
            }
        }
    }

    /// Highest sequence number whose UID is below `uid` (the selected
    /// mailbox). `UID FETCH n:*` returns the last message even when `n`
    /// is above every UID, so filter on the UIDs that came back.
    fn seq_before(&mut self, uid: u32, exists: u32) -> anyhow::Result<u32> {
        let fetches = self.session_mut()?.uid_fetch(format!("{uid}:*"), "(UID)")?;
        let first = fetches
            .iter()
            .filter(|f| f.uid.is_some_and(|u| u >= uid))
            .map(|f| f.message)
            .min();
        Ok(first.map_or(exists, |seq| seq.saturating_sub(1)))
    }

    fn expunge_uid(&mut self, uid: u32) -> anyhow::Result<()> {
        let uidplus = self.caps.uidplus;
        let session = self.session_mut()?;
        session.uid_store(uid.to_string(), "+FLAGS (\\Deleted)")?;
        if uidplus {
            session.uid_expunge(uid.to_string())?;
        } else {
            warn!(uid, "server lacks UIDPLUS; plain EXPUNGE");
            session.expunge()?;
        }
        Ok(())
    }

    fn peek_identity_best_effort(&mut self, remote: &str, uid: u32) -> Option<MailIdent> {
        if self.session.is_none() && self.reconnect().is_err() {
            return None;
        }
        let result = run_caught(|| {
            self.ensure_selected(remote)?;
            let fetches = self
                .session_mut()?
                .uid_fetch(uid.to_string(), "(UID ENVELOPE)")?;
            let fetch = fetches
                .iter()
                .next()
                .ok_or_else(|| anyhow::anyhow!("message UID {uid} not found"))?;
            MailIdent::from_fetch(fetch).ok_or_else(|| anyhow::anyhow!("no envelope for UID {uid}"))
        });
        match result {
            Ok(ident) => Some(ident),
            Err(e) => {
                if is_stream_error(&e) {
                    self.invalidate();
                }
                debug!(
                    host = self.account.imap_host.as_str(),
                    remote,
                    uid,
                    "skipping pre-move ENVELOPE peek: {e}"
                );
                None
            }
        }
    }

    fn find_copied_uid_best_effort(&mut self, dest: &str, ident: &MailIdent) -> Option<u32> {
        if self.session.is_none() && self.reconnect().is_err() {
            return None;
        }
        let result = run_caught(|| {
            let exists = self.select_folder(dest)?.exists;
            if exists == 0 {
                return Ok(None);
            }
            let start = exists.saturating_sub(DEST_UID_SCAN - 1).max(1);
            let fetches = self
                .session_mut()?
                .fetch(format!("{start}:{exists}"), "(UID ENVELOPE)")?;
            Ok(fetches
                .iter()
                .filter(|f| MailIdent::from_fetch(f).is_some_and(|other| ident.matches(&other)))
                .filter_map(|f| f.uid)
                .max())
        });
        match result {
            Ok(uid) => uid,
            Err(e) => {
                if is_stream_error(&e) {
                    self.invalidate();
                }
                debug!(
                    host = self.account.imap_host.as_str(),
                    dest, "post-move destination UID scan failed: {e}"
                );
                None
            }
        }
    }

    fn ensure_selected(&mut self, folder: &str) -> anyhow::Result<MailboxStamp> {
        if self.session.is_some()
            && let Some((name, stamp)) = &self.selected
            && name == folder
        {
            return Ok(*stamp);
        }
        self.select_folder(folder)
    }

    /// Always `SELECT` so `EXISTS` is current. Returns the mailbox stamp.
    fn select_folder(&mut self, folder: &str) -> anyhow::Result<MailboxStamp> {
        let session = self.session_mut()?;
        let mailbox = session.select(folder)?;
        while session.unsolicited_responses.try_recv().is_ok() {}
        let stamp = MailboxStamp {
            exists: mailbox.exists,
            uid_validity: mailbox.uid_validity,
            uid_next: mailbox.uid_next,
        };
        self.selected = Some((folder.to_string(), stamp));
        Ok(stamp)
    }

    fn invalidate(&mut self) {
        self.session = None;
        self.selected = None;
    }

    fn reconnect(&mut self) -> anyhow::Result<()> {
        self.invalidate();
        debug!(host = self.account.imap_host.as_str(), "IMAP reconnecting");
        let (session, caps) = self.connector.connect(&self.account)?;
        self.session = Some(session);
        self.caps = caps;
        Ok(())
    }

    fn session_mut(&mut self) -> anyhow::Result<&mut imap::Session<T>> {
        if self.session.is_none() {
            self.reconnect()?;
        }
        Ok(self.session.as_mut().expect("session just connected"))
    }

    /// Run an operation, reconnecting and retrying once on stream errors
    /// (transport drops, parse errors, and `imap` tag panics). Any stream
    /// error — including on the retry — invalidates the session so the
    /// next command never reads stale bytes left on the wire.
    fn with_reconnect<R>(
        &mut self,
        mut op: impl FnMut(&mut Self) -> anyhow::Result<R>,
    ) -> anyhow::Result<R> {
        if self.session.is_none() {
            self.reconnect()?;
        }
        match run_caught(|| op(self)) {
            Ok(v) => Ok(v),
            Err(e) if is_stream_error(&e) => {
                self.invalidate();
                if let Some(wire) = parse_error_snippet(&e) {
                    warn!(
                        host = self.account.imap_host.as_str(),
                        wire = wire.as_str(),
                        "IMAP parse error, reconnecting once: {e}"
                    );
                } else {
                    warn!(
                        host = self.account.imap_host.as_str(),
                        "IMAP error, reconnecting once: {e}"
                    );
                }
                self.reconnect()?;
                let second = run_caught(|| op(self));
                if let Err(ref e2) = second
                    && is_stream_error(e2)
                {
                    if let Some(wire) = parse_error_snippet(e2) {
                        warn!(
                            host = self.account.imap_host.as_str(),
                            wire = wire.as_str(),
                            "IMAP parse error persisted after reconnect: {e2}"
                        );
                    }
                    self.invalidate();
                }
                second.map_err(user_facing_error)
            }
            Err(e) => Err(user_facing_error(e)),
        }
    }
}

fn collect_summaries(
    fetches: &ZeroCopy<Vec<Fetch>>,
    account_id: &str,
    canonical: &str,
    exclude: &HashSet<u32>,
) -> Vec<MessageSummary> {
    fetches
        .iter()
        .filter(|f| f.uid.is_some_and(|u| !exclude.contains(&u)))
        .filter_map(|f| parse_summary(f, account_id, canonical))
        .collect()
}

fn new_session(account: &Account) -> anyhow::Result<(ImapSession, Caps)> {
    let tls = open_tls(account)?;
    let mut client = imap::Client::new(tls);
    client
        .read_greeting()
        .map_err(|e| anyhow::anyhow!("greeting failed: {e}"))?;
    let mut session = client
        .login(&account.username, &account.password)
        .map_err(|(e, _)| anyhow::anyhow!("login failed: {e}"))?;
    let caps = match session.capabilities() {
        Ok(c) => Caps {
            uidplus: c.has_str("UIDPLUS"),
        },
        Err(e @ (imap::Error::Bad(_) | imap::Error::No(_))) => {
            warn!(host = account.imap_host.as_str(), "CAPABILITY failed: {e}");
            Caps::default()
        }
        Err(e) => return Err(anyhow::anyhow!("CAPABILITY failed: {e}")),
    };
    Ok((session, caps))
}

#[cfg(test)]
#[path = "imap_tests.rs"]
mod tests;
