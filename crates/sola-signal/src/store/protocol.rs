//! The store the Signal protocol reads and writes: sessions, the other
//! side's identity keys, our pre-keys, sender keys. One per identity of ours
//! (ACI, PNI), over the same file.
//!
//! Trust is on first use. A changed key is taken when it arrives on a
//! message (the conversation should say so; nothing does yet) and refused
//! when sending until then.

use anyhow::anyhow;
use async_trait::async_trait;
use libsignal_core::DeviceId;
use libsignal_protocol::{
    CiphertextMessageType, Direction, GenericSignedPreKey, IdentityChange, IdentityKey, IdentityKeyPair,
    IdentityKeyStore, KyberPreKeyId, KyberPreKeyRecord, KyberPreKeyStore, PreKeyId, PreKeyRecord, PreKeyStore,
    ProtocolAddress, PublicKey, SenderKeyRecord, SenderKeyStore, SessionRecord, SessionStore,
    SessionUsabilityRequirements, SignalProtocolError, SignedPreKeyId, SignedPreKeyRecord, SignedPreKeyStore,
};
use rusqlite::{OptionalExtension, params};
use uuid::Uuid;

use super::Store;
use crate::account::{Identity, IdentityKeys};

type Result<T> = std::result::Result<T, SignalProtocolError>;

/// Cheap to clone: libsignal takes the session store and the identity store
/// as two `&mut`, and both are this.
#[derive(Clone)]
pub struct ProtocolStore {
    store: Store,
    identity: Identity,
    keys: IdentityKeys,
}

impl Store {
    pub fn protocol(&self, identity: Identity, keys: IdentityKeys) -> ProtocolStore {
        ProtocolStore { store: self.clone(), identity, keys }
    }
}

impl ProtocolStore {
    fn blob(&self, what: &'static str, sql: &str, args: impl rusqlite::Params) -> Result<Option<Vec<u8>>> {
        self.store.db().query_row(sql, args, |row| row.get(0)).optional().map_err(failed(what))
    }

    fn write(&self, what: &'static str, sql: &str, args: impl rusqlite::Params) -> Result<usize> {
        self.store.db().execute(sql, args).map_err(failed(what))
    }

    pub fn save_pre_key_record(&self, record: &PreKeyRecord) -> anyhow::Result<()> {
        let e = |e| anyhow!("pre-key: {e}");
        self.write(
            "save_pre_key",
            "INSERT OR REPLACE INTO pre_keys (identity, id, record) VALUES (?1, ?2, ?3)",
            params![self.identity.as_str(), u32::from(record.id().map_err(e)?), record.serialize().map_err(e)?],
        )
        .map_err(e)?;
        Ok(())
    }

    pub fn save_kyber_record(&self, record: &KyberPreKeyRecord) -> anyhow::Result<()> {
        super::account::save_kyber(&self.store.db(), self.identity, record, false)
    }

    /// The devices of the account `name` that a message can be encrypted
    /// for now, each with the registration id its session was made with.
    /// Any active session whose remote identity key no longer matches the
    /// stored identity for `name` is archived and skipped so sending never
    /// stalls on a retired device session.
    pub fn open_sessions(&self, name: &str) -> Result<Vec<(DeviceId, u32)>> {
        let mut db = self.store.db();
        let known: Option<Vec<u8>> = db
            .query_row("SELECT key FROM identities WHERE address = ?1", [name], |row| row.get(0))
            .optional()
            .map_err(failed("open_sessions"))?;
        let rows: Vec<(u8, Vec<u8>)> = {
            let mut query = db
                .prepare("SELECT device, record FROM sessions WHERE identity = ?1 AND address = ?2 ORDER BY device")
                .map_err(failed("open_sessions"))?;
            query
                .query_map(params![self.identity.as_str(), name], |row| Ok((row.get(0)?, row.get(1)?)))
                .and_then(Iterator::collect)
                .map_err(failed("open_sessions"))?
        };
        let usable = SessionUsabilityRequirements::NotStale
            | SessionUsabilityRequirements::EstablishedWithPqxdh
            | SessionUsabilityRequirements::Spqr;
        let mut open = Vec::new();
        let mut stale = Vec::new();
        for (device, bytes) in rows {
            let mut record = SessionRecord::deserialize(&bytes)?;
            if let Some(expected) = known.as_deref()
                && session_identity_mismatches(&record, expected)?
            {
                record.archive_current_state()?;
                stale.push((device, record.serialize()?));
                continue;
            }
            if let Ok(device) = DeviceId::new(device)
                && record.has_usable_sender_chain(std::time::SystemTime::now(), usable)?
            {
                open.push((device, record.remote_registration_id()?));
            }
        }
        if !stale.is_empty() {
            let tx = db.transaction().map_err(failed("open_sessions"))?;
            for (device, bytes) in &stale {
                tx.execute(
                    "UPDATE sessions SET record = ?4 WHERE identity = ?1 AND address = ?2 AND device = ?3",
                    params![self.identity.as_str(), name, device, bytes],
                )
                .map_err(failed("open_sessions"))?;
            }
            tx.commit().map_err(failed("open_sessions"))?;
            tracing::warn!(
                address = name,
                archived = stale.len(),
                "archived stale sessions whose identity key no longer matched"
            );
        }
        Ok(open)
    }

    /// Put the session with `address` away: nothing more is encrypted with
    /// it, and what was sent under it can still be read.
    pub async fn archive_session(&mut self, address: &ProtocolAddress) -> Result<()> {
        if let Some(mut record) = self.load_session(address).await? {
            record.archive_current_state()?;
            self.store_session(address, &record).await?;
        }
        Ok(())
    }
}

/// True when `record`'s active session was established under a different
/// remote identity key than `expected` (the serialized `IdentityKey`).
fn session_identity_mismatches(record: &SessionRecord, expected: &[u8]) -> Result<bool> {
    match record.remote_identity_key_bytes() {
        Ok(Some(remote)) => Ok(remote.as_slice() != expected),
        Ok(None) | Err(SignalProtocolError::SessionNotFound(_)) => Ok(false),
        Err(e) => Err(e),
    }
}

/// Archive every active session for `address` (across both our ACI and PNI
/// stores) whose remote identity key no longer matches `expected`.
fn archive_mismatched_sessions(tx: &rusqlite::Transaction<'_>, address: &str, expected: &[u8]) -> Result<usize> {
    let rows: Vec<(String, u8, Vec<u8>)> = {
        let mut query = tx
            .prepare("SELECT identity, device, record FROM sessions WHERE address = ?1")
            .map_err(failed("archive_mismatched_sessions"))?;
        query
            .query_map([address], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .and_then(Iterator::collect)
            .map_err(failed("archive_mismatched_sessions"))?
    };
    let mut archived = 0;
    for (identity, device, bytes) in rows {
        let mut record = SessionRecord::deserialize(&bytes)?;
        if session_identity_mismatches(&record, expected)? {
            record.archive_current_state()?;
            tx.execute(
                "UPDATE sessions SET record = ?4 WHERE identity = ?1 AND address = ?2 AND device = ?3",
                params![identity, address, device, record.serialize()?],
            )
            .map_err(failed("archive_mismatched_sessions"))?;
            archived += 1;
        }
    }
    Ok(archived)
}

/// A database failure, as the error libsignal passes through.
fn failed(what: &'static str) -> impl Fn(rusqlite::Error) -> SignalProtocolError {
    #[derive(Debug)]
    struct StoreError(String);
    impl std::fmt::Display for StoreError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(&self.0)
        }
    }
    impl std::error::Error for StoreError {}
    move |e| SignalProtocolError::ApplicationCallbackError(what, Box::new(StoreError(e.to_string())))
}

#[async_trait(?Send)]
impl IdentityKeyStore for ProtocolStore {
    async fn get_identity_key_pair(&self) -> Result<IdentityKeyPair> {
        Ok(self.keys.key_pair)
    }

    async fn get_local_registration_id(&self) -> Result<u32> {
        Ok(self.keys.registration_id)
    }

    async fn save_identity(&mut self, address: &ProtocolAddress, identity: &IdentityKey) -> Result<IdentityChange> {
        let serialized = identity.serialize();
        let mut db = self.store.db();
        let tx = db.transaction().map_err(failed("save_identity"))?;
        let known: Option<Vec<u8>> = tx
            .query_row("SELECT key FROM identities WHERE address = ?1", [address.name()], |row| row.get(0))
            .optional()
            .map_err(failed("save_identity"))?;
        if known.as_deref() == Some(serialized.as_ref()) {
            return Ok(IdentityChange::NewOrUnchanged);
        }
        tx.execute(
            "INSERT OR REPLACE INTO identities (address, key) VALUES (?1, ?2)",
            params![address.name(), serialized.as_ref()],
        )
        .map_err(failed("save_identity"))?;
        let archived = if known.is_some() {
            archive_mismatched_sessions(&tx, address.name(), serialized.as_ref())?
        } else {
            0
        };
        tx.commit().map_err(failed("save_identity"))?;
        if known.is_some() {
            tracing::warn!(address = address.name(), archived, "identity key changed");
        }
        Ok(IdentityChange::from_changed(known.is_some()))
    }

    async fn is_trusted_identity(
        &self,
        address: &ProtocolAddress,
        identity: &IdentityKey,
        direction: Direction,
    ) -> Result<bool> {
        Ok(match (self.get_identity(address).await?, direction) {
            (None, _) | (Some(_), Direction::Receiving) => true,
            (Some(known), Direction::Sending) => &known == identity,
        })
    }

    async fn get_identity(&self, address: &ProtocolAddress) -> Result<Option<IdentityKey>> {
        self.blob("get_identity", "SELECT key FROM identities WHERE address = ?1", [address.name()])?
            .map(|key| IdentityKey::decode(&key))
            .transpose()
    }
}

#[async_trait(?Send)]
impl SessionStore for ProtocolStore {
    async fn load_session(&self, address: &ProtocolAddress) -> Result<Option<SessionRecord>> {
        self.blob(
            "load_session",
            "SELECT record FROM sessions WHERE identity = ?1 AND address = ?2 AND device = ?3",
            params![self.identity.as_str(), address.name(), u8::from(address.device_id())],
        )?
        .map(|record| SessionRecord::deserialize(&record))
        .transpose()
    }

    async fn store_session(&mut self, address: &ProtocolAddress, record: &SessionRecord) -> Result<()> {
        self.write(
            "store_session",
            "INSERT OR REPLACE INTO sessions (identity, address, device, record) VALUES (?1, ?2, ?3, ?4)",
            params![self.identity.as_str(), address.name(), u8::from(address.device_id()), record.serialize()?],
        )?;
        Ok(())
    }
}

#[async_trait(?Send)]
impl PreKeyStore for ProtocolStore {
    async fn get_pre_key(&self, id: PreKeyId) -> Result<PreKeyRecord> {
        let record = self
            .blob(
                "get_pre_key",
                "SELECT record FROM pre_keys WHERE identity = ?1 AND id = ?2",
                params![self.identity.as_str(), u32::from(id)],
            )?
            .ok_or(SignalProtocolError::InvalidPreKeyId)?;
        PreKeyRecord::deserialize(&record)
    }

    async fn save_pre_key(&mut self, id: PreKeyId, record: &PreKeyRecord) -> Result<()> {
        self.write(
            "save_pre_key",
            "INSERT OR REPLACE INTO pre_keys (identity, id, record) VALUES (?1, ?2, ?3)",
            params![self.identity.as_str(), u32::from(id), record.serialize()?],
        )?;
        Ok(())
    }

    async fn remove_pre_key(&mut self, id: PreKeyId) -> Result<()> {
        self.write(
            "remove_pre_key",
            "DELETE FROM pre_keys WHERE identity = ?1 AND id = ?2",
            params![self.identity.as_str(), u32::from(id)],
        )?;
        Ok(())
    }
}

#[async_trait(?Send)]
impl SignedPreKeyStore for ProtocolStore {
    async fn get_signed_pre_key(&self, id: SignedPreKeyId) -> Result<SignedPreKeyRecord> {
        let record = self
            .blob(
                "get_signed_pre_key",
                "SELECT record FROM signed_pre_keys WHERE identity = ?1 AND id = ?2",
                params![self.identity.as_str(), u32::from(id)],
            )?
            .ok_or(SignalProtocolError::InvalidSignedPreKeyId)?;
        SignedPreKeyRecord::deserialize(&record)
    }

    async fn save_signed_pre_key(&mut self, id: SignedPreKeyId, record: &SignedPreKeyRecord) -> Result<()> {
        self.write(
            "save_signed_pre_key",
            "INSERT OR REPLACE INTO signed_pre_keys (identity, id, record) VALUES (?1, ?2, ?3)",
            params![self.identity.as_str(), u32::from(id), record.serialize()?],
        )?;
        Ok(())
    }
}

#[async_trait(?Send)]
impl KyberPreKeyStore for ProtocolStore {
    async fn get_kyber_pre_key(&self, id: KyberPreKeyId) -> Result<KyberPreKeyRecord> {
        let record = self
            .blob(
                "get_kyber_pre_key",
                "SELECT record FROM kyber_pre_keys WHERE identity = ?1 AND id = ?2",
                params![self.identity.as_str(), u32::from(id)],
            )?
            .ok_or(SignalProtocolError::InvalidKyberPreKeyId)?;
        KyberPreKeyRecord::deserialize(&record)
    }

    async fn save_kyber_pre_key(&mut self, id: KyberPreKeyId, record: &KyberPreKeyRecord) -> Result<()> {
        self.write(
            "save_kyber_pre_key",
            "INSERT OR REPLACE INTO kyber_pre_keys (identity, id, record, last_resort) VALUES (?1, ?2, ?3, 0)",
            params![self.identity.as_str(), u32::from(id), record.serialize()?],
        )?;
        Ok(())
    }

    /// A one-time key is used once and goes. The last-resort key stays, so a
    /// message that repeats a base key against it is a replay.
    async fn mark_kyber_pre_key_used(
        &mut self,
        id: KyberPreKeyId,
        signed_id: SignedPreKeyId,
        base_key: &PublicKey,
    ) -> Result<()> {
        let identity = self.identity.as_str();
        let removed = self.write(
            "mark_kyber_pre_key_used",
            "DELETE FROM kyber_pre_keys WHERE identity = ?1 AND id = ?2 AND last_resort = 0",
            params![identity, u32::from(id)],
        )?;
        if removed > 0 {
            return Ok(());
        }
        let fresh = self.write(
            "mark_kyber_pre_key_used",
            "INSERT OR IGNORE INTO kyber_base_keys (identity, kyber_id, signed_id, base_key) VALUES (?1, ?2, ?3, ?4)",
            params![identity, u32::from(id), u32::from(signed_id), base_key.serialize().to_vec()],
        )?;
        if fresh == 0 {
            return Err(SignalProtocolError::InvalidMessage(CiphertextMessageType::PreKey, "reused base key".into()));
        }
        Ok(())
    }
}

#[async_trait(?Send)]
impl SenderKeyStore for ProtocolStore {
    async fn store_sender_key(
        &mut self,
        sender: &ProtocolAddress,
        distribution_id: Uuid,
        record: &SenderKeyRecord,
    ) -> Result<()> {
        self.write(
            "store_sender_key",
            "INSERT OR REPLACE INTO sender_keys (address, device, distribution_id, record) VALUES (?1, ?2, ?3, ?4)",
            params![sender.name(), u8::from(sender.device_id()), distribution_id.to_string(), record.serialize()?],
        )?;
        Ok(())
    }

    async fn load_sender_key(
        &mut self,
        sender: &ProtocolAddress,
        distribution_id: Uuid,
    ) -> Result<Option<SenderKeyRecord>> {
        self.blob(
            "load_sender_key",
            "SELECT record FROM sender_keys WHERE address = ?1 AND device = ?2 AND distribution_id = ?3",
            params![sender.name(), u8::from(sender.device_id()), distribution_id.to_string()],
        )?
        .map(|record| SenderKeyRecord::deserialize(&record))
        .transpose()
    }
}

#[cfg(test)]
mod tests {
    use std::time::SystemTime;

    use libsignal_core::Aci;
    use libsignal_protocol::{
        InMemSignalProtocolStore, PreKeyBundle, message_decrypt, message_encrypt, process_prekey_bundle,
    };

    use super::*;
    use crate::link::first_pre_keys;

    async fn make_peer(keys: &IdentityKeyPair, id: u8, reg_id: u32) -> (InMemSignalProtocolStore, PreKeyBundle) {
        let mut store = InMemSignalProtocolStore::new(*keys, reg_id).unwrap();
        let (_, signed, kyber) = first_pre_keys(Identity::Aci, keys).unwrap();
        store.save_signed_pre_key(signed.id().unwrap(), &signed).await.unwrap();
        store.save_kyber_pre_key(kyber.id().unwrap(), &kyber).await.unwrap();
        let bundle = PreKeyBundle::new(
            reg_id,
            DeviceId::new(id).unwrap(),
            None,
            signed.id().unwrap(),
            signed.public_key().unwrap(),
            signed.signature().unwrap(),
            kyber.id().unwrap(),
            kyber.public_key().unwrap(),
            kyber.signature().unwrap(),
            *keys.identity_key(),
        )
        .unwrap();
        (store, bundle)
    }

    async fn make_our_bundle(store: &mut ProtocolStore, id: u8) -> PreKeyBundle {
        let keys = store.get_identity_key_pair().await.unwrap();
        let reg_id = store.get_local_registration_id().await.unwrap();
        let (_, signed, kyber) = first_pre_keys(Identity::Aci, &keys).unwrap();
        store.save_signed_pre_key(signed.id().unwrap(), &signed).await.unwrap();
        store.save_kyber_record(&kyber).unwrap();
        PreKeyBundle::new(
            reg_id,
            DeviceId::new(id).unwrap(),
            None,
            signed.id().unwrap(),
            signed.public_key().unwrap(),
            signed.signature().unwrap(),
            kyber.id().unwrap(),
            kyber.public_key().unwrap(),
            kyber.signature().unwrap(),
            *keys.identity_key(),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn identity_change_archives_sibling_sessions_and_preserves_delayed_decrypt() {
        let dir = std::env::temp_dir().join(format!("sola-signal-test-{}", Uuid::new_v4()));
        let store = Store::open(&dir.join("signal.db")).unwrap();
        let us = Aci::from(Uuid::from_u128(0xb0b));
        let us_keys = IdentityKeys { key_pair: IdentityKeyPair::generate(&mut rand::rng()), registration_id: 7 };
        let mut proto = store.protocol(Identity::Aci, us_keys);
        let our_addr = ProtocolAddress::new(us.service_id_string(), DeviceId::new(5).unwrap());
        let our_bundle = make_our_bundle(&mut proto, 5).await;

        let alice = Aci::from(Uuid::from_u128(0xa11ce)).service_id_string();
        let alice_d1 = ProtocolAddress::new(alice.clone(), DeviceId::new(1).unwrap());
        let alice_d3 = ProtocolAddress::new(alice.clone(), DeviceId::new(3).unwrap());
        let old_keys = IdentityKeyPair::generate(&mut rand::rng());
        let (mut old_d1, old_b1) = make_peer(&old_keys, 1, 11).await;
        let (mut old_d3, old_b3) = make_peer(&old_keys, 3, 33).await;

        // Establish sessions with Alice's old devices 1 and 3 and exchange messages on .3
        // so old_d3 has an established Whisper session that can send a delayed message.
        for (addr, bundle) in [(&alice_d1, &old_b1), (&alice_d3, &old_b3)] {
            process_prekey_bundle(
                addr,
                &our_addr,
                &mut proto.clone(),
                &mut proto.clone(),
                bundle,
                SystemTime::now(),
                &mut rand::rng(),
            )
            .await
            .unwrap();
        }
        assert_eq!(proto.open_sessions(&alice).unwrap(), [(DeviceId::new(1).unwrap(), 11), (DeviceId::new(3).unwrap(), 33)]);

        let hello_old_3 = message_encrypt(
            b"hi old 3",
            &alice_d3,
            &our_addr,
            &mut proto.clone(),
            &mut proto.clone(),
            SystemTime::now(),
            &mut rand::rng(),
        )
        .await
        .unwrap();
        let plain = message_decrypt(
            &hello_old_3,
            &our_addr,
            &alice_d3,
            &mut old_d3.session_store,
            &mut old_d3.identity_store,
            &mut old_d3.pre_key_store,
            &old_d3.signed_pre_key_store,
            &mut old_d3.kyber_pre_key_store,
            &mut rand::rng(),
        )
        .await
        .unwrap();
        assert_eq!(plain, b"hi old 3");
        // Prepare a delayed Whisper message from old .3 before Alice's identity rotates.
        let delayed_from_old_3 = message_encrypt(
            b"delayed from old 3",
            &our_addr,
            &alice_d3,
            &mut old_d3.session_store,
            &mut old_d3.identity_store,
            SystemTime::now(),
            &mut rand::rng(),
        )
        .await
        .unwrap();
        let _ = &mut old_d1;

        // Alice reinstalls with a brand-new identity key and messages us from device 1.
        let new_keys = IdentityKeyPair::generate(&mut rand::rng());
        let (mut new_d1, _) = make_peer(&new_keys, 1, 101).await;
        process_prekey_bundle(
            &our_addr,
            &alice_d1,
            &mut new_d1.session_store,
            &mut new_d1.identity_store,
            &our_bundle,
            SystemTime::now(),
            &mut rand::rng(),
        )
        .await
        .unwrap();
        let from_new_d1 = message_encrypt(
            b"new phone who dis",
            &our_addr,
            &alice_d1,
            &mut new_d1.session_store,
            &mut new_d1.identity_store,
            SystemTime::now(),
            &mut rand::rng(),
        )
        .await
        .unwrap();

        let decrypted = message_decrypt(
            &from_new_d1,
            &alice_d1,
            &our_addr,
            &mut proto.clone(),
            &mut proto.clone(),
            &mut proto.clone(),
            &proto,
            &mut proto.clone(),
            &mut rand::rng(),
        )
        .await
        .unwrap();
        assert_eq!(decrypted, b"new phone who dis");

        // Old sibling session (.3) must have been archived, leaving only new .1 open.
        assert_eq!(proto.open_sessions(&alice).unwrap(), [(DeviceId::new(1).unwrap(), 101)]);
        assert!(proto.load_session(&alice_d3).await.unwrap().unwrap().archived_session_count() >= 1);

        // Encrypting a reply to every open session succeeds (no UntrustedIdentity on .3).
        let reply = message_encrypt(
            b"welcome back",
            &alice_d1,
            &our_addr,
            &mut proto.clone(),
            &mut proto.clone(),
            SystemTime::now(),
            &mut rand::rng(),
        )
        .await
        .unwrap();
        let reply_plain = message_decrypt(
            &reply,
            &our_addr,
            &alice_d1,
            &mut new_d1.session_store,
            &mut new_d1.identity_store,
            &mut new_d1.pre_key_store,
            &new_d1.signed_pre_key_store,
            &mut new_d1.kyber_pre_key_store,
            &mut rand::rng(),
        )
        .await
        .unwrap();
        assert_eq!(reply_plain, b"welcome back");

        // Delayed message from old .3 still decrypts via its archived state and does not roll back identity.
        let delayed_plain = message_decrypt(
            &delayed_from_old_3,
            &alice_d3,
            &our_addr,
            &mut proto.clone(),
            &mut proto.clone(),
            &mut proto.clone(),
            &proto,
            &mut proto.clone(),
            &mut rand::rng(),
        )
        .await
        .unwrap();
        assert_eq!(delayed_plain, b"delayed from old 3");
        assert_eq!(proto.get_identity(&alice_d1).await.unwrap(), Some(*new_keys.identity_key()));

        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn open_sessions_heals_preexisting_mismatched_sessions() {
        let dir = std::env::temp_dir().join(format!("sola-signal-test-{}", Uuid::new_v4()));
        let store = Store::open(&dir.join("signal.db")).unwrap();
        let us = Aci::from(Uuid::from_u128(0xb0b));
        let us_keys = IdentityKeys { key_pair: IdentityKeyPair::generate(&mut rand::rng()), registration_id: 7 };
        let proto = store.protocol(Identity::Aci, us_keys);
        let our_addr = ProtocolAddress::new(us.service_id_string(), DeviceId::new(5).unwrap());

        let alice = Aci::from(Uuid::from_u128(0xa11ce)).service_id_string();
        let alice_d1 = ProtocolAddress::new(alice.clone(), DeviceId::new(1).unwrap());
        let alice_d3 = ProtocolAddress::new(alice.clone(), DeviceId::new(3).unwrap());
        let alice_d6 = ProtocolAddress::new(alice.clone(), DeviceId::new(6).unwrap());
        let old_keys = IdentityKeyPair::generate(&mut rand::rng());
        let (_, old_b1) = make_peer(&old_keys, 1, 11).await;
        let (_, old_b3) = make_peer(&old_keys, 3, 33).await;
        let (_, old_b6) = make_peer(&old_keys, 6, 66).await;

        for (addr, bundle) in [(&alice_d1, &old_b1), (&alice_d3, &old_b3), (&alice_d6, &old_b6)] {
            process_prekey_bundle(
                addr,
                &our_addr,
                &mut proto.clone(),
                &mut proto.clone(),
                bundle,
                SystemTime::now(),
                &mut rand::rng(),
            )
            .await
            .unwrap();
        }

        // Simulate a pre-fix database where identities[alice] moved to new_keys and .1 rotated,
        // while .3 and .6 were left unarchived with old_keys.
        let new_keys = IdentityKeyPair::generate(&mut rand::rng());
        let (_, new_b1) = make_peer(&new_keys, 1, 101).await;
        store
            .db()
            .execute(
                "INSERT OR REPLACE INTO identities (address, key) VALUES (?1, ?2)",
                params![alice, new_keys.identity_key().serialize().as_ref()],
            )
            .unwrap();
        process_prekey_bundle(
            &alice_d1,
            &our_addr,
            &mut proto.clone(),
            &mut proto.clone(),
            &new_b1,
            SystemTime::now(),
            &mut rand::rng(),
        )
        .await
        .unwrap();

        // open_sessions heals .3 and .6 in place and returns only .1.
        assert_eq!(proto.open_sessions(&alice).unwrap(), [(DeviceId::new(1).unwrap(), 101)]);
        assert!(proto.load_session(&alice_d3).await.unwrap().unwrap().archived_session_count() >= 1);
        assert!(proto.load_session(&alice_d6).await.unwrap().unwrap().archived_session_count() >= 1);

        // Encrypting for every open session now succeeds.
        message_encrypt(
            b"healed",
            &alice_d1,
            &our_addr,
            &mut proto.clone(),
            &mut proto.clone(),
            SystemTime::now(),
            &mut rand::rng(),
        )
        .await
        .unwrap();

        // When all remaining sessions are mismatched, open_sessions archives them and returns empty
        // so Sender::send fetches fresh pre-keys from the server.
        let newer_keys = IdentityKeyPair::generate(&mut rand::rng());
        store
            .db()
            .execute(
                "INSERT OR REPLACE INTO identities (address, key) VALUES (?1, ?2)",
                params![alice, newer_keys.identity_key().serialize().as_ref()],
            )
            .unwrap();
        assert!(proto.open_sessions(&alice).unwrap().is_empty());

        let _ = std::fs::remove_dir_all(dir);
    }
}
