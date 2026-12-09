//! Groups: their name and members are kept by Signal's group server,
//! encrypted under the group's key, which only members hold. We prove
//! membership with a credential that does not say which member we are.

use std::collections::HashSet;

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use libsignal_core::{Aci, ServiceId};
use prost::Message;
use rand::Rng;
use serde::Deserialize;
use zkgroup::ServerPublicParams;
use zkgroup::auth::AuthCredentialWithPniResponse;
use zkgroup::groups::{GroupMasterKey, GroupSecretParams, ProfileKeyCiphertext, UuidCiphertext};
use zkgroup::profiles::ExpiringProfileKeyCredential;

use super::{Shared, profile};
use crate::http;
use crate::net;
use crate::proto::groups::{
    AccessControl, Group, GroupAttributeBlob, GroupResponse, Member, MemberPendingProfileKey, access_control,
    group_attribute_blob, member,
};
use crate::store::chats::Id;

const SERVER: &str = "https://storage.signal.org";
const DAY: u64 = 86_400;

/// The public half of the keys Signal's server signs credentials with
/// (Signal-Desktop `config/production.json`, `serverPublicParams`).
fn server_params() -> Result<ServerPublicParams> {
    let bytes = BASE64.decode(include_str!("server_public_params.b64").trim())?;
    zkgroup::deserialize(&bytes).map_err(|_| anyhow!("Signal's server parameters do not parse"))
}

fn randomness() -> [u8; 32] {
    let mut bytes = [0u8; 32];
    rand::rng().fill(&mut bytes);
    bytes
}

/// A group as its members see it.
pub struct State {
    pub revision: u32,
    pub title: String,
    /// Seconds a message lives; 0 is forever.
    pub timer: u32,
    pub members: Vec<(Aci, Option<[u8; 32]>)>,
    /// Invited members whose profile key is not yet in the group state.
    pub pending_members: Vec<ServiceId>,
}

#[derive(Deserialize)]
struct Credentials {
    credentials: Vec<Credential>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Credential {
    credential: String,
    redemption_time: u64,
}

/// Today's credential from the chat server, kept for the day.
async fn credential(shared: &Shared) -> Result<(u64, Vec<u8>)> {
    let today = crate::store::now() / 1000 / DAY * DAY;
    if let Some((day, credential)) = shared.group_credential.borrow().clone()
        && day == today
    {
        return Ok((day, credential));
    }
    let wire = shared.wire.borrow().clone().context("not connected")?;
    let path = format!(
        "/v1/certificate/auth/group?redemptionStartSeconds={today}&redemptionEndSeconds={}&v101=true&zkcCredential=true",
        today + DAY
    );
    let response = net::request(&wire.chat, ::http::Method::GET, &path, None, None).await?;
    let answer: Credentials =
        serde_json::from_slice(response.body.as_deref().unwrap_or_default()).context("group credentials")?;
    let credential = answer
        .credentials
        .iter()
        .find(|credential| credential.redemption_time == today)
        .context("no group credential for today")?;
    let credential = (today, BASE64.decode(&credential.credential)?);
    *shared.group_credential.borrow_mut() = Some(credential.clone());
    Ok(credential)
}

/// The name and password the group server takes for one group.
async fn authorization(shared: &Shared, secret: &GroupSecretParams) -> Result<(String, String)> {
    let account = shared.account.borrow().clone().context("not linked")?;
    let (pni, _) = account.pni.context("an account with no phone-number identity cannot access groups yet")?;
    let (day, credential) = credential(shared).await?;
    let params = server_params()?;
    let credential = AuthCredentialWithPniResponse::new(&credential)
        .map_err(|_| anyhow!("the group credential does not parse"))?
        .receive(&params, account.aci, pni, zkgroup::Timestamp::from_epoch_seconds(day))
        .map_err(|_| anyhow!("the group credential is not Signal's"))?;
    let presentation = credential.present(&params, secret, randomness());
    let hex = |bytes: &[u8]| bytes.iter().map(|byte| format!("{byte:02x}")).collect::<String>();
    Ok(http::basic(&hex(&zkgroup::serialize(&secret.get_public_params())), &hex(&zkgroup::serialize(&presentation))))
}

/// Fetch a group's state and decrypt it.
pub async fn fetch(shared: &Shared, master_key: &[u8]) -> Result<State> {
    let master_key: [u8; 32] = master_key.try_into().ok().context("a group key that is not 32 bytes")?;
    let secret = GroupSecretParams::derive_from_master_key(GroupMasterKey::new(master_key));
    let headers = vec![authorization(shared, &secret).await?, ("Content-Type".into(), "application/x-protobuf".into())];
    let body = http::send("GET", format!("{SERVER}/v2/groups/"), headers, None).await?.ok("group")?;
    let group = GroupResponse::decode(body.as_slice()).context("group")?.group.context("an answer with no group in it")?;
    decrypt(&secret, &group)
}

/// Create a new v2 group on Signal's group server. Returns its master key,
/// public identifier, and decrypted initial state.
pub async fn create(shared: &Shared, title: &str, members: &[Id]) -> Result<([u8; 32], [u8; 32], State)> {
    let title = title.trim();
    if title.is_empty() {
        bail!("enter a name for the group");
    }
    let account = shared.account.borrow().clone().context("not linked")?;
    let wire = shared.wire.borrow().clone().context("Signal is offline; connect to create a group")?;
    let me = shared.me.get();
    let mut seen = HashSet::new();
    seen.insert(me);
    let mut invited = Vec::new();
    for &id in members {
        if seen.insert(id) {
            invited.push(shared.store.recipient(id)?);
        }
    }
    if invited.is_empty() {
        bail!("choose at least one member for the group");
    }

    let params = server_params()?;
    let self_credential = profile::credential(&wire, &params, account.aci, &account.profile_key)
        .await
        .context("fetching your profile credential")?
        .context("Signal has no profile credential for your account; check your profile on your phone")?;

    let mut active_credentials = Vec::new();
    let mut pending_members = Vec::new();
    for recipient in invited {
        let Some(service_id) = recipient.service_id() else {
            bail!("{} has no Signal address", recipient.name());
        };
        if let (Some(aci), Some(key)) = (recipient.aci, recipient.profile_key.as_deref()) {
            match profile::credential(&wire, &params, aci, key).await {
                Ok(Some(credential)) => {
                    active_credentials.push(credential);
                    continue;
                }
                Ok(None) => {}
                Err(err) => {
                    tracing::warn!(recipient = recipient.id, "adding as invited member without profile credential: {err:#}");
                }
            }
        }
        pending_members.push(service_id);
    }

    let master_key = randomness();
    let secret = GroupSecretParams::derive_from_master_key(GroupMasterKey::new(master_key));
    let identifier = secret.get_group_identifier();
    let proto = build_new_group(
        &params,
        &secret,
        account.aci,
        self_credential,
        title,
        active_credentials,
        &pending_members,
        crate::store::now(),
    );
    let headers = vec![authorization(shared, &secret).await?, ("Content-Type".into(), "application/x-protobuf".into())];
    let body = http::send("PUT", format!("{SERVER}/v2/groups/"), headers, Some(proto.encode_to_vec()))
        .await?
        .ok("create group")?;
    let group = GroupResponse::decode(body.as_slice())
        .context("create group response")?
        .group
        .context("an answer with no group in it")?;
    let state = decrypt(&secret, &group)?;
    Ok((master_key, identifier, state))
}

/// Build the initial `Group` protobuf for `PUT /v2/groups/`.
#[allow(clippy::too_many_arguments)]
pub fn build_new_group(
    params: &ServerPublicParams,
    secret: &GroupSecretParams,
    self_aci: Aci,
    self_credential: ExpiringProfileKeyCredential,
    title: &str,
    active_credentials: Vec<ExpiringProfileKeyCredential>,
    pending_members: &[ServiceId],
    timestamp: u64,
) -> Group {
    let title_blob = GroupAttributeBlob { content: Some(group_attribute_blob::Content::Title(title.to_owned())) };
    let encrypted_title = secret.encrypt_blob_with_padding(randomness(), &title_blob.encode_to_vec(), 0);

    let mut members = Vec::with_capacity(1 + active_credentials.len());
    let self_presentation = params.create_expiring_profile_key_credential_presentation(randomness(), *secret, self_credential);
    members.push(Member {
        role: member::Role::Administrator as i32,
        presentation: zkgroup::serialize(&self_presentation),
        ..Default::default()
    });
    for credential in active_credentials {
        let presentation = params.create_expiring_profile_key_credential_presentation(randomness(), *secret, credential);
        members.push(Member {
            role: member::Role::Default as i32,
            presentation: zkgroup::serialize(&presentation),
            ..Default::default()
        });
    }

    let added_by_user_id = zkgroup::serialize(&secret.encrypt_service_id(self_aci.into()));
    let members_pending_profile_key = pending_members
        .iter()
        .map(|service_id| MemberPendingProfileKey {
            member: Some(Member {
                user_id: zkgroup::serialize(&secret.encrypt_service_id(*service_id)),
                role: member::Role::Default as i32,
                ..Default::default()
            }),
            added_by_user_id: added_by_user_id.clone(),
            timestamp,
        })
        .collect();

    Group {
        public_key: zkgroup::serialize(&secret.get_public_params()),
        title: encrypted_title,
        version: 0,
        access_control: Some(AccessControl {
            attributes: access_control::AccessRequired::Member as i32,
            members: access_control::AccessRequired::Member as i32,
            add_from_invite_link: access_control::AccessRequired::Unsatisfiable as i32,
            member_label: access_control::AccessRequired::Member as i32,
        }),
        members,
        members_pending_profile_key,
        ..Default::default()
    }
}

fn blob(secret: &GroupSecretParams, sealed: &[u8]) -> Result<Option<group_attribute_blob::Content>> {
    if sealed.is_empty() {
        return Ok(None);
    }
    let plain = secret.decrypt_blob_with_padding(sealed).map_err(|_| anyhow!("a group field that does not decrypt"))?;
    Ok(GroupAttributeBlob::decode(plain.as_slice()).context("group field")?.content)
}

pub fn decrypt(secret: &GroupSecretParams, group: &Group) -> Result<State> {
    let title = match blob(secret, &group.title)? {
        Some(group_attribute_blob::Content::Title(title)) => title.trim().to_owned(),
        _ => String::new(),
    };
    let timer = match blob(secret, &group.disappearing_messages_timer)? {
        Some(group_attribute_blob::Content::DisappearingMessagesDuration(seconds)) => seconds,
        _ => 0,
    };
    let mut members = Vec::new();
    for member in &group.members {
        let id: UuidCiphertext = zkgroup::deserialize(&member.user_id).map_err(|_| anyhow!("a member id that does not parse"))?;
        let ServiceId::Aci(aci) = secret.decrypt_service_id(id).map_err(|_| anyhow!("a member id that does not decrypt"))?
        else {
            bail!("a member that is a phone-number identity");
        };
        // The key lets us read their name; a member without one is still a member.
        let key = zkgroup::deserialize::<ProfileKeyCiphertext>(&member.profile_key)
            .ok()
            .and_then(|key| secret.decrypt_profile_key(key, aci).ok())
            .map(|key| key.get_bytes());
        members.push((aci, key));
    }
    let mut pending_members = Vec::new();
    for pending in &group.members_pending_profile_key {
        let Some(member) = &pending.member else { continue };
        let id: UuidCiphertext =
            zkgroup::deserialize(&member.user_id).map_err(|_| anyhow!("a pending member id that does not parse"))?;
        let service_id = secret.decrypt_service_id(id).map_err(|_| anyhow!("a pending member id that does not decrypt"))?;
        pending_members.push(service_id);
    }
    Ok(State { revision: group.version, title, timer, members, pending_members })
}

#[cfg(test)]
mod tests {
    use libsignal_core::Pni;
    use zkgroup::ServerSecretParams;
    use zkgroup::profiles::{ExpiringProfileKeyCredentialPresentationV2, ProfileKey};

    use super::*;

    fn issue_credential(
        server: &ServerSecretParams,
        aci: Aci,
        key: [u8; 32],
        now: zkgroup::Timestamp,
        expires: zkgroup::Timestamp,
    ) -> ExpiringProfileKeyCredential {
        let params = server.get_public_params();
        let profile_key = ProfileKey::create(key);
        let context = params.create_profile_key_credential_request_context([1; 32], aci, profile_key);
        let response = server
            .issue_expiring_profile_key_credential([2; 32], &context.get_request(), aci, profile_key.get_commitment(aci), expires)
            .expect("issue credential");
        params.receive_expiring_profile_key_credential(&context, &response, now).expect("receive credential")
    }

    #[test]
    fn new_group_presentations_verify_and_round_trip() {
        let server = ServerSecretParams::generate([9; 32]);
        let params = server.get_public_params();
        let now_sec = 1_700_000_000 / DAY * DAY + 3600;
        let now_ts = zkgroup::Timestamp::from_epoch_seconds(now_sec);
        let expires_ts = zkgroup::Timestamp::from_epoch_seconds((now_sec / DAY + 2) * DAY);

        let self_aci = Aci::from(uuid::Uuid::from_u128(0x1111));
        let bob_aci = Aci::from(uuid::Uuid::from_u128(0x2222));
        let carol_aci = Aci::from(uuid::Uuid::from_u128(0x3333));
        let dave_pni = Pni::from(uuid::Uuid::from_u128(0x4444));
        let self_key = [0x11; 32];
        let bob_key = [0x22; 32];

        let self_cred = issue_credential(&server, self_aci, self_key, now_ts, expires_ts);
        let bob_cred = issue_credential(&server, bob_aci, bob_key, now_ts, expires_ts);
        let secret = GroupSecretParams::derive_from_master_key(GroupMasterKey::new([0x55; 32]));
        let pending = vec![ServiceId::Aci(carol_aci), ServiceId::Pni(dave_pni)];

        let mut built = build_new_group(&params, &secret, self_aci, self_cred, "Design Review", vec![bob_cred], &pending, 12345);
        assert_eq!(built.version, 0);
        assert_eq!(built.members.len(), 2);
        assert_eq!(built.members[0].role, member::Role::Administrator as i32);
        assert_eq!(built.members[1].role, member::Role::Default as i32);
        assert!(built.members.iter().all(|m| m.user_id.is_empty() && m.profile_key.is_empty()));
        assert_eq!(built.members_pending_profile_key.len(), 2);

        // Server verifies every presentation and stores its encrypted user_id + profile_key.
        for member in &mut built.members {
            let presentation: ExpiringProfileKeyCredentialPresentationV2 =
                zkgroup::deserialize(&member.presentation).expect("presentation parses");
            server
                .verify_expiring_profile_key_credential_presentation(secret.get_public_params(), &presentation, now_ts)
                .expect("presentation verifies");
            member.user_id = zkgroup::serialize(&presentation.get_uuid_ciphertext());
            member.profile_key = zkgroup::serialize(&presentation.get_profile_key_ciphertext());
            member.presentation.clear();
        }

        let state = decrypt(&secret, &built).expect("decrypt group");
        assert_eq!(state.revision, 0);
        assert_eq!(state.title, "Design Review");
        assert_eq!(state.timer, 0);
        assert_eq!(state.members, vec![(self_aci, Some(self_key)), (bob_aci, Some(bob_key))]);
        assert_eq!(state.pending_members, pending);
    }
}
