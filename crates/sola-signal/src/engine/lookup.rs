//! Looking up someone new on Signal: by E.164 phone number through Signal's
//! attested CDSI directory enclave, or by Signal username (`name.01`) through
//! the unauthenticated username-hash endpoint.

use std::str::FromStr;

use anyhow::{Context, Result, anyhow, bail};
use libsignal_core::E164;
use libsignal_net::auth::Auth;
use libsignal_net_chat::api::usernames::UnauthenticatedChatApi as _;
use libsignal_net_chat::api::{RequestError, Unauth};
use serde::Deserialize;
use usernames::Username;

use super::Shared;
use crate::net::{self, Net};
use crate::store::chats::Id;

/// What can be looked up on Signal's servers.
#[derive(Debug, PartialEq)]
pub enum Target {
    /// A normalized E.164 phone number (`+15551234567`).
    Phone(E164, String),
    /// A Signal username (`alice.01`).
    Username(Username),
}

impl Target {
    pub fn label(&self) -> String {
        match self {
            Target::Phone(_, number) => number.clone(),
            Target::Username(username) => username.to_string(),
        }
    }
}

/// Recognize an E.164 phone number (`+` followed by 7–15 digits, allowing
/// spaces, dashes, dots, or parentheses) or a Signal username (`name.01`,
/// with an optional leading `@`). Plain contact names return `None`.
pub fn parse_target(input: &str) -> Option<Target> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix('+') {
        if !rest.chars().all(|c| c.is_ascii_digit() || matches!(c, ' ' | '-' | '.' | '(' | ')')) {
            return None;
        }
        let digits: String = rest.chars().filter(|c| c.is_ascii_digit()).collect();
        if !(7..=15).contains(&digits.len()) || digits.starts_with('0') {
            return None;
        }
        let e164 = E164::from_str(&digits).ok()?;
        return Some(Target::Phone(e164, format!("+{digits}")));
    }
    let candidate = trimmed.strip_prefix('@').unwrap_or(trimmed);
    Username::new(candidate).ok().map(Target::Username)
}

#[derive(Deserialize)]
struct DirectoryAuth {
    username: String,
    password: String,
}

/// Look up a phone number or Signal username and keep the person in the store.
/// Returns `Ok(None)` when Signal reports no account matches.
pub async fn find(shared: &Shared, net: &Net, input: &str) -> Result<Option<Id>> {
    let Some(target) = parse_target(input) else {
        bail!("enter a phone number starting with + or a Signal username (name.01)");
    };
    match target {
        Target::Phone(e164, normalized) => {
            if let Some(existing) = shared.store.find_recipient_by_number(&normalized)? {
                return Ok(Some(existing.id));
            }
            let wire = shared.wire.borrow().clone().context("Signal is offline; connect to look up someone new")?;
            let response = net::request(&wire.chat, http::Method::GET, "/v2/directory/auth", None, None).await?;
            let auth: DirectoryAuth = serde_json::from_slice(response.body.as_deref().unwrap_or_default())
                .context("directory credentials")?;
            let auth = Auth { username: auth.username, password: auth.password };
            let Some((aci, pni)) = net.cdsi_lookup(&auth, e164).await? else {
                return Ok(None);
            };
            shared.store.recipient_for_lookup(Some(&normalized), aci, pni)
        }
        Target::Username(username) => {
            let wire = shared.wire.borrow().clone().context("Signal is offline; connect to look up a username")?;
            let hash = username.hash();
            let looked = tokio::time::timeout(net::REQUEST_TIMEOUT, Unauth(&wire.unauth).look_up_username_hash(&hash))
                .await
                .map_err(|_| anyhow!("username lookup timed out"))?;
            let aci = match looked {
                Ok(aci) => aci,
                Err(RequestError::RetryLater(retry)) => {
                    bail!("Signal rate-limited username lookups; try again in {}s", retry.retry_after_seconds)
                }
                Err(err) => bail!("username lookup: {err}"),
            };
            let Some(aci) = aci else {
                return Ok(None);
            };
            let id = shared.store.recipient_for(aci)?;
            shared.store.set_profile_name_if_none(id, &username.to_string())?;
            Ok(Some(id))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_phone_numbers_and_usernames() {
        assert_eq!(
            parse_target("+1 (555) 123-4567"),
            Some(Target::Phone(E164::from_str("15551234567").unwrap(), "+15551234567".into())),
        );
        assert_eq!(
            parse_target("  +44 20.7946.0958  "),
            Some(Target::Phone(E164::from_str("442079460958").unwrap(), "+442079460958".into())),
        );
        // Too short, too long, leading zero, or stray letters are not E.164.
        assert_eq!(parse_target("+12345"), None);
        assert_eq!(parse_target("+1234567890123456"), None);
        assert_eq!(parse_target("+0123456789"), None);
        assert_eq!(parse_target("+1555abc1234"), None);
        // Bare digits without `+` are not looked up as phone numbers.
        assert_eq!(parse_target("15551234567"), None);

        // Signal usernames (with or without leading `@`).
        assert_eq!(
            parse_target("alice_smith.01").map(|t| t.label()),
            Some("alice_smith.01".into()),
        );
        assert_eq!(
            parse_target("@Bob.42").map(|t| t.label()),
            Some("Bob.42".into()),
        );

        // Plain names or invalid usernames do not trigger a server lookup.
        assert_eq!(parse_target("Alice"), None);
        assert_eq!(parse_target("Ada Lovelace"), None);
        assert_eq!(parse_target("alice.0"), None);
        assert_eq!(parse_target("1alice.01"), None);
        assert_eq!(parse_target(".01"), None);
        assert_eq!(parse_target(""), None);
    }
}
