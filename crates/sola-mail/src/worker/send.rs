//! SMTP submit on its own thread (a slow server never stalls reading),
//! then the Sent copy and the replaced draft.

use std::sync::mpsc::Sender;

use super::cmds::{MailEvent, Op, SendBy};
use super::write::WriteCmd;
use crate::bridge;
use crate::protocol::sender::{self, Outgoing};
use crate::protocol::{Account, MailId};

pub struct SendPlan {
    pub smtp: Account,
    /// Write session that keeps the Sent copy (`None`: the SMTP server
    /// files it itself, or no account has a Sent box).
    pub sent: Option<Sender<WriteCmd>>,
    /// Draft to delete once the message is out.
    pub replaced: Option<(Sender<WriteCmd>, MailId)>,
    pub by: SendBy,
}

pub fn spawn(plan: SendPlan, msg: Outgoing) {
    let by = plan.by.clone();
    let started = std::thread::Builder::new()
        .name("sola-mail-send".into())
        .spawn(move || match sender::send_mail(&plan.smtp, &msg) {
            Ok(out) => {
                if let Some(w) = &plan.sent {
                    let _ = w.send(WriteCmd::Append {
                        folder: "Sent".into(),
                        raw: out.raw,
                        draft: false,
                        replaces: None,
                    });
                }
                if let Some((w, id)) = plan.replaced {
                    let _ = w.send(WriteCmd::Delete(id));
                }
                match plan.by {
                    SendBy::Compose => bridge::emit(MailEvent::Sent),
                    SendBy::Call(reply) => {
                        tracing::info!(
                            from = msg.from.as_str(),
                            to = msg.to.as_str(),
                            "sent for a call"
                        );
                        reply.ok(serde_json::json!({
                            "sent": true,
                            "from": msg.from,
                            "to": msg.to,
                            "cc": msg.cc,
                            "subject": msg.subject,
                            "message_id": out.message_id,
                        }));
                    }
                }
            }
            Err(e) => {
                tracing::warn!(
                    from = msg.from.as_str(),
                    smtp = plan.smtp.smtp_host.as_str(),
                    "send failed: {e}"
                );
                match plan.by {
                    SendBy::Compose => bridge::emit(MailEvent::Failed {
                        op: Op::Send,
                        message: e.to_string(),
                    }),
                    SendBy::Call(reply) => reply.err(e.to_string()),
                }
            }
        });
    if let Err(e) = started {
        refused(by, &format!("couldn't start sending: {e}"));
    }
}

/// A send that never reached the server.
pub fn refused(by: SendBy, message: &str) {
    match by {
        SendBy::Compose => super::fail(Op::Send, message),
        SendBy::Call(reply) => {
            tracing::warn!("send for a call refused: {message}");
            reply.err(message);
        }
    }
}
