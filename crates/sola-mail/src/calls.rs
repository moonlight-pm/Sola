//! Advertised sola-call methods for owner `mail` (`solactl mail …`), and
//! a `send` call's message. The handler is `ui::App::on_call`; keep this
//! list, it, and `docs/manual/solactl.md` in the same change.

use std::path::Path;
use std::sync::Arc;

use serde_json::Value;
use sola_bus::topics::mail_addr_key;
use sola_kit::sola_call::{ArgSpec, ArgType, MethodSpec};

use crate::protocol::sender::Outgoing;
use crate::protocol::{MailAttachment, attachments};

pub const OWNER: &str = "mail";
pub const SEND: &str = "send";
/// The SMTP submit (30 s per step) with room for attachments.
const SEND_TIMEOUT_MS: u64 = 120_000;

pub fn methods() -> Vec<MethodSpec> {
    vec![MethodSpec {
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
        timeout_ms: Some(SEND_TIMEOUT_MS),
    }]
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

    fn ids() -> Vec<String> {
        vec![
            "Joshua <josh@example.com>".into(),
            "hello@example.com".into(),
        ]
    }

    #[test]
    fn send_is_advertised_with_its_required_args() {
        let m = methods();
        let send = m.iter().find(|m| m.name == SEND).expect("send");
        let required: Vec<&str> = send
            .args
            .iter()
            .filter(|a| a.required)
            .map(|a| a.name.as_str())
            .collect();
        assert_eq!(required, ["to", "subject"]);
        assert!(send.timeout_ms.is_some_and(|ms| ms > 30_000));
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
