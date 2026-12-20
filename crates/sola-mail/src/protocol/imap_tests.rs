use std::collections::{HashSet, VecDeque};
use std::io::{self, Read, Write};
use std::sync::{Arc, Mutex};

use super::*;

/// In-memory scripted IMAP transport that parses each client command line
/// (`<tag> <cmd>\r\n`) and feeds the handler's wire response back into its
/// read buffer. This exercises the real `imap` 2.4 + `imap-proto` 0.10
/// parser and `read_response_onto` buffering/desync behavior.
struct ScriptedStream {
    read_buf: VecDeque<u8>,
    write_buf: Vec<u8>,
    handler: Arc<Mutex<Box<dyn FnMut(&str, &str) -> Vec<u8> + Send>>>,
}

impl ScriptedStream {
    fn new(handler: Arc<Mutex<Box<dyn FnMut(&str, &str) -> Vec<u8> + Send>>>) -> Self {
        let mut read_buf = VecDeque::new();
        read_buf.extend(b"* OK Scripted IMAP ready\r\n");
        Self {
            read_buf,
            write_buf: Vec::new(),
            handler,
        }
    }
}

impl Read for ScriptedStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = buf.len().min(self.read_buf.len());
        for slot in &mut buf[..n] {
            *slot = self.read_buf.pop_front().expect("len checked");
        }
        Ok(n)
    }
}

impl Write for ScriptedStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.write_buf.extend_from_slice(buf);
        while let Some(pos) = self.write_buf.windows(2).position(|w| w == b"\r\n") {
            let line = String::from_utf8_lossy(&self.write_buf[..pos]).into_owned();
            self.write_buf.drain(..pos + 2);
            let (tag, rest) = line.split_once(' ').unwrap_or((&line, ""));
            let reply = (self.handler.lock().unwrap())(tag, rest);
            self.read_buf.extend(reply);
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct ScriptedConnector {
    connects: Arc<Mutex<u32>>,
    handler: Arc<Mutex<Box<dyn FnMut(&str, &str) -> Vec<u8> + Send>>>,
}

impl ScriptedConnector {
    fn new(
        connects: Arc<Mutex<u32>>,
        f: impl FnMut(&str, &str) -> Vec<u8> + Send + 'static,
    ) -> Self {
        Self {
            connects,
            handler: Arc::new(Mutex::new(Box::new(f))),
        }
    }
}

impl Connector<ScriptedStream> for ScriptedConnector {
    fn connect(&mut self, account: &Account) -> anyhow::Result<(imap::Session<ScriptedStream>, Caps)> {
        *self.connects.lock().unwrap() += 1;
        let stream = ScriptedStream::new(Arc::clone(&self.handler));
        let mut client = imap::Client::new(stream);
        client.read_greeting()?;
        let mut session = client
            .login(&account.username, &account.password)
            .map_err(|(e, _)| anyhow::anyhow!("login failed: {e}"))?;
        let caps = session.capabilities()?;
        Ok((
            session,
            Caps {
                uidplus: caps.has_str("UIDPLUS"),
            },
        ))
    }
}

fn test_account() -> Account {
    Account {
        email: "joshua@moonlight.pm".into(),
        imap_host: "mail.moonlight.pm".into(),
        imap_port: 993,
        smtp_host: "mail.moonlight.pm".into(),
        smtp_port: 465,
        username: "joshua@moonlight.pm".into(),
        password: "secret".into(),
        aliases: Vec::new(),
        imap_enabled: true,
        smtp_enabled: true,
    }
}

fn hdr_literal(from: &str, to: &str, subject: &str, date: &str) -> String {
    let body = format!("From: {from}\r\nTo: {to}\r\nSubject: {subject}\r\nDate: {date}\r\n\r\n");
    format!("{{{}}}\r\n{body}", body.len())
}

fn select_reply(tag: &str, exists: u32, uidnext: u32) -> Vec<u8> {
    format!(
        "* FLAGS (\\Answered \\Flagged \\Deleted \\Seen \\Draft)\r\n\
         * {exists} EXISTS\r\n\
         * 0 RECENT\r\n\
         * OK [UIDVALIDITY 42] ok\r\n\
         * OK [UIDNEXT {uidnext}] ok\r\n\
         {tag} OK [READ-WRITE] SELECT completed\r\n"
    )
    .into_bytes()
}

fn ok_login_or_cap(tag: &str, cmd: &str) -> Option<Vec<u8>> {
    if cmd.starts_with("LOGIN ") {
        Some(format!("{tag} OK Logged in\r\n").into_bytes())
    } else if cmd == "CAPABILITY" {
        Some(format!("* CAPABILITY IMAP4rev1 UIDPLUS MOVE\r\n{tag} OK CAPABILITY\r\n").into_bytes())
    } else {
        None
    }
}

#[test]
fn bad_bodystructure_falls_back_and_does_not_poison_status_or_open() {
    let connects = Arc::new(Mutex::new(0));
    let exists_state = Arc::new(Mutex::new(2u32));
    let exists_ref = Arc::clone(&exists_state);
    let bs_requests = Arc::new(Mutex::new(0u32));
    let bs_ref = Arc::clone(&bs_requests);

    let connector = ScriptedConnector::new(Arc::clone(&connects), move |tag, cmd| {
        if let Some(r) = ok_login_or_cap(tag, cmd) {
            return r;
        }
        if cmd == "SELECT \"INBOX\"" {
            let exists = *exists_ref.lock().unwrap();
            return select_reply(tag, exists, 1730 + exists);
        }
        if cmd.starts_with("FETCH ") && cmd.contains("BODYSTRUCTURE") {
            *bs_ref.lock().unwrap() += 1;
            let exists = *exists_ref.lock().unwrap();
            let h1 = hdr_literal("Alice <a@x.com>", "j@m.pm", "First", "Mon, 14 Dec 2026 10:00:00 +0000");
            let mut out = format!(
                "* 1 FETCH (UID 1727 FLAGS (\\Seen) INTERNALDATE \"14-Dec-2026 10:00:00 +0000\" \
                 BODYSTRUCTURE (\"APPLICATION\" \"PDF\" (\"NAME\" \"doc.pdf\") NIL NIL \"BASE64\" 1234 NIL (\"attachment\" (\"FILENAME\" \"doc.pdf\")) NIL NIL) \
                 BODY[HEADER.FIELDS (FROM TO CC SUBJECT DATE X-FORWARDED-FOR)] {h1})\r\n"
            );
            if exists >= 2 {
                // NIL body-fld-enc fails imap-proto 0.10.2 on line 0, leaving
                // the 6 header/closing lines + tagged OK unread in the stream
                // (exact pattern seen on mail.moonlight.pm).
                let h2 = hdr_literal("Bob <b@x.com>", "j@m.pm", "Second", "Mon, 14 Dec 2026 19:09:00 +0000");
                out.push_str(&format!(
                    "* 2 FETCH (UID 1729 FLAGS () INTERNALDATE \"14-Dec-2026 19:09:00 +0000\" \
                     BODYSTRUCTURE (\"TEXT\" \"PLAIN\" NIL NIL NIL NIL 10) \
                     BODY[HEADER.FIELDS (FROM TO CC SUBJECT DATE X-FORWARDED-FOR)] {h2})\r\n"
                ));
            }
            out.push_str(&format!("{tag} OK FETCH completed\r\n"));
            return out.into_bytes();
        }
        if cmd.starts_with("FETCH ") {
            let h1 = hdr_literal("Alice <a@x.com>", "j@m.pm", "First", "Mon, 14 Dec 2026 10:00:00 +0000");
            let h2 = hdr_literal("Bob <b@x.com>", "j@m.pm", "Second", "Mon, 14 Dec 2026 19:09:00 +0000");
            return format!(
                "* 1 FETCH (UID 1727 FLAGS (\\Seen) INTERNALDATE \"14-Dec-2026 10:00:00 +0000\" \
                 BODY[HEADER.FIELDS (FROM TO CC SUBJECT DATE X-FORWARDED-FOR)] {h1})\r\n\
                 * 2 FETCH (UID 1729 FLAGS () INTERNALDATE \"14-Dec-2026 19:09:00 +0000\" \
                 BODY[HEADER.FIELDS (FROM TO CC SUBJECT DATE X-FORWARDED-FOR)] {h2})\r\n\
                 {tag} OK FETCH completed\r\n"
            )
            .into_bytes();
        }
        if cmd == "STATUS \"INBOX\" (MESSAGES UNSEEN)" {
            return format!("* STATUS INBOX (MESSAGES 2 UNSEEN 1)\r\n{tag} OK STATUS\r\n")
                .into_bytes();
        }
        if cmd == "STATUS \"Sent\" (MESSAGES UNSEEN)" {
            return format!("* STATUS Sent (MESSAGES 9 UNSEEN 0)\r\n{tag} OK STATUS\r\n")
                .into_bytes();
        }
        if cmd == "UID FETCH 1729 (UID FLAGS BODY.PEEK[])" {
            let raw = "From: Bob <b@x.com>\r\nTo: j@m.pm\r\nSubject: Second\r\nDate: Mon, 14 Dec 2026 19:09:00 +0000\r\n\r\nHello world\r\n";
            return format!(
                "* 2 FETCH (UID 1729 FLAGS () BODY[] {{{}}}\r\n{raw})\r\n{tag} OK FETCH\r\n",
                raw.len()
            )
            .into_bytes();
        }
        if cmd == "UID STORE 1729 +FLAGS (\\Seen)" {
            return format!("* 2 FETCH (UID 1729 FLAGS (\\Seen))\r\n{tag} OK STORE\r\n")
                .into_bytes();
        }
        panic!("unexpected command: {tag} {cmd}");
    });

    let mut client = ImapClient::connect_with(&test_account(), connector).expect("connect");

    // 1. Page fails BODYSTRUCTURE, reconnects once, falls back, returns both rows.
    let page = client
        .page("INBOX", "INBOX", None, 50, &HashSet::new())
        .expect("page should recover without BODYSTRUCTURE");
    assert_eq!(page.total, 2);
    assert_eq!(page.rows.len(), 2);
    assert_eq!(page.rows[0].id.uid, 1729);
    assert_eq!(page.rows[0].subject, "Second");
    assert_eq!(page.rows[1].id.uid, 1727);
    assert_eq!(*connects.lock().unwrap(), 2);

    // 2. Subsequent STATUS, fetch_body, and set_flag work on the healthy session.
    assert_eq!(client.status("INBOX").expect("status inbox"), (1, 2));
    assert_eq!(client.status("Sent").expect("status sent"), (0, 9));
    let body = client
        .fetch_body("INBOX", &MailId::new("joshua@moonlight.pm", "INBOX", 1729))
        .expect("fetch_body");
    assert_eq!(body.subject, "Second");
    assert!(body.text.contains("Hello world"));
    assert_eq!(
        body.raw_text(),
        "From: Bob <b@x.com>\r\nTo: j@m.pm\r\nSubject: Second\r\nDate: Mon, 14 Dec 2026 19:09:00 +0000\r\n\r\nHello world\r\n"
    );
    client
        .set_flag("INBOX", 1729, "\\Seen", true)
        .expect("set_flag");
    assert_eq!(*connects.lock().unwrap(), 2);

    // 3. Repeated poll on the unchanged mailbox skips BODYSTRUCTURE (no extra reconnect).
    let page2 = client
        .page("INBOX", "INBOX", None, 50, &HashSet::new())
        .expect("second page");
    assert_eq!(page2.rows.len(), 2);
    assert_eq!(*connects.lock().unwrap(), 2);
    assert_eq!(*bs_requests.lock().unwrap(), 1);

    // 4. Once the offending message leaves (EXISTS changes), BODYSTRUCTURE resumes.
    *exists_state.lock().unwrap() = 1;
    let page3 = client
        .page("INBOX", "INBOX", None, 50, &HashSet::new())
        .expect("third page");
    assert_eq!(page3.rows.len(), 1);
    assert!(page3.rows[0].has_attachment);
    assert_eq!(*bs_requests.lock().unwrap(), 2);
}

#[test]
fn single_message_flags_parse_error_bisects_and_recovers_all_messages() {
    let connects = Arc::new(Mutex::new(0));
    let minimal_hits = Arc::new(Mutex::new(0u32));
    let minimal_ref = Arc::clone(&minimal_hits);
    let connector = ScriptedConnector::new(Arc::clone(&connects), move |tag, cmd| {
        if let Some(r) = ok_login_or_cap(tag, cmd) {
            return r;
        }
        if cmd == "SELECT \"INBOX\"" {
            return select_reply(tag, 3, 100);
        }
        if cmd == "STATUS \"INBOX\" (MESSAGES UNSEEN)" {
            return format!("* STATUS INBOX (MESSAGES 3 UNSEEN 0)\r\n{tag} OK STATUS\r\n")
                .into_bytes();
        }
        if let Some(rest) = cmd.strip_prefix("FETCH ") {
            let (range, items) = rest.split_once(' ').unwrap();
            let (s, e): (u32, u32) = range
                .split_once(':')
                .map(|(a, b)| (a.parse().unwrap(), b.parse().unwrap()))
                .unwrap();
            let mut out = String::new();
            for seq in s..=e {
                let uid = 10 + seq;
                let h = hdr_literal("a@x.com", "j@m.pm", &format!("Msg {seq}"), "Mon, 14 Dec 2026 10:00:00 +0000");
                if seq == 2 && items.contains("FLAGS") {
                    // Quoted token in FLAGS is invalid RFC 3501 and fails both
                    // SUMMARY_ITEMS and SUMMARY_ITEMS_NO_BODYSTRUCTURE.
                    out.push_str(&format!(
                        "* 2 FETCH (UID {uid} FLAGS (\\Seen \"bad\") BODY[HEADER.FIELDS (FROM TO CC SUBJECT DATE X-FORWARDED-FOR)] {h})\r\n"
                    ));
                } else if items.contains("FLAGS") {
                    out.push_str(&format!(
                        "* {seq} FETCH (UID {uid} FLAGS (\\Seen) INTERNALDATE \"14-Dec-2026 10:00:00 +0000\" \
                         BODY[HEADER.FIELDS (FROM TO CC SUBJECT DATE X-FORWARDED-FOR)] {h})\r\n"
                    ));
                } else {
                    // SUMMARY_ITEMS_MINIMAL (no FLAGS / INTERNALDATE / BODYSTRUCTURE)
                    *minimal_ref.lock().unwrap() += 1;
                    out.push_str(&format!(
                        "* {seq} FETCH (UID {uid} BODY[HEADER.FIELDS (FROM TO CC SUBJECT DATE X-FORWARDED-FOR)] {h})\r\n"
                    ));
                }
            }
            out.push_str(&format!("{tag} OK FETCH completed\r\n"));
            return out.into_bytes();
        }
        panic!("unexpected command: {tag} {cmd}");
    });

    let mut client = ImapClient::connect_with(&test_account(), connector).expect("connect");
    let page = client
        .page("INBOX", "INBOX", None, 50, &HashSet::new())
        .expect("bisect should recover");
    let uids: Vec<u32> = page.rows.iter().map(|r| r.id.uid).collect();
    assert_eq!(uids, vec![13, 12, 11]);
    assert_eq!(*minimal_hits.lock().unwrap(), 1);
    assert_eq!(client.status("INBOX").expect("status after bisect"), (0, 3));
}

#[test]
fn permanently_unparseable_message_is_skipped_without_breaking_mailbox() {
    let connects = Arc::new(Mutex::new(0));
    let connector = ScriptedConnector::new(Arc::clone(&connects), move |tag, cmd| {
        if let Some(r) = ok_login_or_cap(tag, cmd) {
            return r;
        }
        if cmd == "SELECT \"INBOX\"" {
            return select_reply(tag, 3, 100);
        }
        if cmd == "STATUS \"INBOX\" (MESSAGES UNSEEN)" {
            return format!("* STATUS INBOX (MESSAGES 3 UNSEEN 1)\r\n{tag} OK STATUS\r\n")
                .into_bytes();
        }
        if let Some(rest) = cmd.strip_prefix("FETCH ") {
            let (range, _) = rest.split_once(' ').unwrap();
            let (s, e): (u32, u32) = range
                .split_once(':')
                .map(|(a, b)| (a.parse().unwrap(), b.parse().unwrap()))
                .unwrap();
            let mut out = String::new();
            for seq in s..=e {
                if seq == 2 {
                    out.push_str("* 2 FETCH (CORRUPT GARBAGE)\r\nleftover-line\r\n");
                } else {
                    let uid = 20 + seq;
                    let h = hdr_literal("a@x.com", "j@m.pm", &format!("Good {seq}"), "Mon, 14 Dec 2026 10:00:00 +0000");
                    out.push_str(&format!(
                        "* {seq} FETCH (UID {uid} FLAGS () INTERNALDATE \"14-Dec-2026 10:00:00 +0000\" \
                         BODY[HEADER.FIELDS (FROM TO CC SUBJECT DATE X-FORWARDED-FOR)] {h})\r\n"
                    ));
                }
            }
            out.push_str(&format!("{tag} OK FETCH completed\r\n"));
            return out.into_bytes();
        }
        panic!("unexpected command: {tag} {cmd}");
    });

    let mut client = ImapClient::connect_with(&test_account(), connector).expect("connect");
    let page = client
        .page("INBOX", "INBOX", None, 50, &HashSet::new())
        .expect("should skip only broken msg");
    let uids: Vec<u32> = page.rows.iter().map(|r| r.id.uid).collect();
    assert_eq!(uids, vec![23, 21]);
    assert_eq!(client.status("INBOX").expect("status stays clean"), (1, 3));
}

#[test]
fn fetch_body_falls_back_without_flags_and_stays_synced() {
    let connects = Arc::new(Mutex::new(0));
    let no_flags_hits = Arc::new(Mutex::new(0u32));
    let no_flags_ref = Arc::clone(&no_flags_hits);
    let connector = ScriptedConnector::new(Arc::clone(&connects), move |tag, cmd| {
        if let Some(r) = ok_login_or_cap(tag, cmd) {
            return r;
        }
        if cmd == "SELECT \"INBOX\"" {
            return select_reply(tag, 1, 50);
        }
        if cmd == "UID FETCH 42 (UID FLAGS BODY.PEEK[])" {
            // Quoted token inside FLAGS fails imap-proto and leaves body lines unread.
            return format!(
                "* 1 FETCH (UID 42 FLAGS (\\Seen \"broken\") BODY[] {{5}}\r\nhello)\r\n{tag} OK FETCH\r\n"
            )
            .into_bytes();
        }
        if cmd == "UID FETCH 42 (UID BODY.PEEK[])" {
            *no_flags_ref.lock().unwrap() += 1;
            let raw = "From: a@x.com\r\nSubject: Recovered\r\n\r\nBody text\r\n";
            return format!(
                "* 1 FETCH (UID 42 BODY[] {{{}}}\r\n{raw})\r\n{tag} OK FETCH\r\n",
                raw.len()
            )
            .into_bytes();
        }
        if cmd == "STATUS \"INBOX\" (MESSAGES UNSEEN)" {
            return format!("* STATUS INBOX (MESSAGES 1 UNSEEN 0)\r\n{tag} OK STATUS\r\n")
                .into_bytes();
        }
        panic!("unexpected command: {tag} {cmd}");
    });

    let mut client = ImapClient::connect_with(&test_account(), connector).expect("connect");
    let body = client
        .fetch_body("INBOX", &MailId::new("joshua@moonlight.pm", "INBOX", 42))
        .expect("body fallback");
    assert_eq!(body.subject, "Recovered");
    assert!(body.text.contains("Body text"));
    assert_eq!(*no_flags_hits.lock().unwrap(), 1);
    assert_eq!(*connects.lock().unwrap(), 2);
    assert_eq!(client.status("INBOX").expect("status clean"), (0, 1));
}

#[test]
fn search_parse_error_invalidates_session_for_next_folder() {
    let connects = Arc::new(Mutex::new(0));
    let selected = Arc::new(Mutex::new(String::new()));
    let sel_ref = Arc::clone(&selected);

    let connector = ScriptedConnector::new(Arc::clone(&connects), move |tag, cmd| {
        if let Some(r) = ok_login_or_cap(tag, cmd) {
            return r;
        }
        if let Some(folder) = cmd.strip_prefix("SELECT \"") {
            let name = folder.trim_end_matches('"').to_string();
            *sel_ref.lock().unwrap() = name;
            return select_reply(tag, 1, 10);
        }
        if cmd.starts_with("UID SEARCH ") {
            if *sel_ref.lock().unwrap() == "Archive" {
                // Unparseable ESEARCH leaves leftover lines on the wire.
                return format!(
                    "* ESEARCH (TAG \"{tag}\") UID ALL 1:2\r\nleftover\r\n{tag} OK SEARCH\r\n"
                )
                .into_bytes();
            }
            return format!("* SEARCH 7\r\n{tag} OK SEARCH\r\n").into_bytes();
        }
        if cmd.starts_with("UID FETCH 7 ") {
            let h = hdr_literal("d@x.com", "j@m.pm", "Draft Hit", "Mon, 14 Dec 2026 10:00:00 +0000");
            return format!(
                "* 1 FETCH (UID 7 FLAGS (\\Draft) INTERNALDATE \"14-Dec-2026 10:00:00 +0000\" \
                 BODY[HEADER.FIELDS (FROM TO CC SUBJECT DATE X-FORWARDED-FOR)] {h})\r\n\
                 {tag} OK FETCH\r\n"
            )
            .into_bytes();
        }
        panic!("unexpected command: {tag} {cmd}");
    });

    let mut client = ImapClient::connect_with(&test_account(), connector).expect("connect");
    let archive = client.search("Archive", "Archive", "foo").expect("archive search");
    assert!(archive.is_empty());
    let drafts = client.search("Drafts", "Drafts", "foo").expect("drafts search");
    assert_eq!(drafts.len(), 1);
    assert_eq!(drafts[0].subject, "Draft Hit");
}

#[test]
fn persisting_parse_error_invalidates_session_for_subsequent_commands() {
    let connects = Arc::new(Mutex::new(0));
    let connector = ScriptedConnector::new(Arc::clone(&connects), move |tag, cmd| {
        if let Some(r) = ok_login_or_cap(tag, cmd) {
            return r;
        }
        if cmd == "STATUS \"Broken\" (MESSAGES UNSEEN)" {
            return format!("* GARBAGE LINE\r\nleftover\r\n{tag} OK STATUS\r\n").into_bytes();
        }
        if cmd == "STATUS \"INBOX\" (MESSAGES UNSEEN)" {
            return format!("* STATUS INBOX (MESSAGES 5 UNSEEN 2)\r\n{tag} OK STATUS\r\n")
                .into_bytes();
        }
        panic!("unexpected command: {tag} {cmd}");
    });

    let mut client = ImapClient::connect_with(&test_account(), connector).expect("connect");
    let err = client.status("Broken").unwrap_err();
    assert_eq!(err.to_string(), "unreadable IMAP response from server");
    // Session must have been invalidated after the failed retry, so the next
    // STATUS starts clean instead of reading `leftover`.
    assert_eq!(client.status("INBOX").expect("next status clean"), (2, 5));
}

#[test]
fn move_message_succeeds_even_when_envelope_peek_fails_to_parse() {
    let connects = Arc::new(Mutex::new(0));
    let connector = ScriptedConnector::new(Arc::clone(&connects), move |tag, cmd| {
        if let Some(r) = ok_login_or_cap(tag, cmd) {
            return r;
        }
        if cmd == "SELECT \"INBOX\"" {
            return select_reply(tag, 1, 20);
        }
        if cmd == "UID FETCH 10 (UID ENVELOPE)" {
            // Empty address list `()` breaks imap-proto 0.10.2's opt_addresses.
            return format!(
                "* 1 FETCH (UID 10 ENVELOPE (NIL \"Subj\" () () () () () () NIL NIL))\r\n\
                 leftover\r\n\
                 {tag} OK FETCH\r\n"
            )
            .into_bytes();
        }
        if cmd == "UID MOVE 10 \"Trash\"" {
            return format!(
                "* OK [COPYUID 99 10 501] Moved\r\n* 1 EXPUNGE\r\n{tag} OK MOVE\r\n"
            )
            .into_bytes();
        }
        panic!("unexpected command: {tag} {cmd}");
    });

    let mut client = ImapClient::connect_with(&test_account(), connector).expect("connect");
    let dest_uid = client
        .move_message("INBOX", 10, "Trash")
        .expect("move should succeed despite broken envelope");
    assert_eq!(dest_uid, Some(501));
}

#[test]
fn unread_page_uses_search_and_falls_back_on_search_parse_error() {
    // 1. Normal UID SEARCH UNDELETED UNSEEN path.
    let connects = Arc::new(Mutex::new(0));
    let connector = ScriptedConnector::new(Arc::clone(&connects), move |tag, cmd| {
        if let Some(r) = ok_login_or_cap(tag, cmd) {
            return r;
        }
        if cmd == "SELECT \"INBOX\"" {
            return select_reply(tag, 3, 20);
        }
        if cmd == "UID SEARCH UNDELETED UNSEEN" {
            return format!("* SEARCH 10 14 18\r\n{tag} OK SEARCH\r\n").into_bytes();
        }
        if cmd.starts_with("UID FETCH 14,10 ") {
            let h1 = hdr_literal("A <a@x.com>", "j@m.pm", "Older unread", "Mon, 14 Dec 2026 10:00:00 +0000");
            let h2 = hdr_literal("B <b@x.com>", "j@m.pm", "Mid unread", "Mon, 14 Dec 2026 11:00:00 +0000");
            return format!(
                "* 1 FETCH (UID 10 FLAGS () INTERNALDATE \"14-Dec-2026 10:00:00 +0000\" \
                 BODY[HEADER.FIELDS (FROM TO CC SUBJECT DATE X-FORWARDED-FOR)] {h1})\r\n\
                 * 2 FETCH (UID 14 FLAGS () INTERNALDATE \"14-Dec-2026 11:00:00 +0000\" \
                 BODY[HEADER.FIELDS (FROM TO CC SUBJECT DATE X-FORWARDED-FOR)] {h2})\r\n\
                 {tag} OK FETCH\r\n"
            )
            .into_bytes();
        }
        panic!("unexpected command: {tag} {cmd}");
    });

    let mut client = ImapClient::connect_with(&test_account(), connector).expect("connect");
    let excluded: HashSet<u32> = [18].into_iter().collect();
    let page = client
        .unread_page("INBOX", "INBOX", None, 10, &excluded)
        .expect("unread page");
    assert_eq!(page.total, 2);
    assert_eq!(page.rows.len(), 2);
    assert_eq!(page.rows[0].id.uid, 14);
    assert_eq!(page.rows[1].id.uid, 10);

    // 2. Fallback when SEARCH reply fails to parse: reconnects and scans sequence range.
    let connects2 = Arc::new(Mutex::new(0));
    let connector2 = ScriptedConnector::new(Arc::clone(&connects2), move |tag, cmd| {
        if let Some(r) = ok_login_or_cap(tag, cmd) {
            return r;
        }
        if cmd == "SELECT \"INBOX\"" {
            return select_reply(tag, 2, 20);
        }
        if cmd == "UID SEARCH UNDELETED UNSEEN" {
            return format!("* ESEARCH (TAG \"{tag}\") UID\r\n{tag} OK SEARCH\r\n").into_bytes();
        }
        if cmd.starts_with("FETCH 1:2 ") {
            let h1 = hdr_literal("A <a@x.com>", "j@m.pm", "Read one", "Mon, 14 Dec 2026 10:00:00 +0000");
            let h2 = hdr_literal("B <b@x.com>", "j@m.pm", "Unread one", "Mon, 14 Dec 2026 11:00:00 +0000");
            return format!(
                "* 1 FETCH (UID 10 FLAGS (\\Seen) INTERNALDATE \"14-Dec-2026 10:00:00 +0000\" \
                 BODY[HEADER.FIELDS (FROM TO CC SUBJECT DATE X-FORWARDED-FOR)] {h1})\r\n\
                 * 2 FETCH (UID 14 FLAGS () INTERNALDATE \"14-Dec-2026 11:00:00 +0000\" \
                 BODY[HEADER.FIELDS (FROM TO CC SUBJECT DATE X-FORWARDED-FOR)] {h2})\r\n\
                 {tag} OK FETCH\r\n"
            )
            .into_bytes();
        }
        panic!("unexpected command: {tag} {cmd}");
    });

    let mut client2 = ImapClient::connect_with(&test_account(), connector2).expect("connect2");
    let page2 = client2
        .unread_page("INBOX", "INBOX", None, 10, &HashSet::new())
        .expect("unread fallback page");
    assert_eq!(page2.rows.len(), 1);
    assert_eq!(page2.rows[0].id.uid, 14);
    assert_eq!(page2.rows[0].subject, "Unread one");
}
