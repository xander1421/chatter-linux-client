//! Decrypted primary device-inbox content kept until its envelope is
//! acknowledged (H14).
//!
//! Decrypting a sealed envelope takes its Double Ratchet step. Without a copy,
//! an envelope the inbox keeps on the server after a later failure can only
//! decrypt as a duplicate when it comes back. `KeyStore::commit_device_receive`
//! writes a row here in the same transaction as that ratchet step, so the step
//! and the copy are durable together or not at all.
//!
//! A row is bound to:
//! - the server GUID;
//! - the account and device that decrypted it;
//! - the server timestamp;
//! - the SHA-256 of the envelope bytes.
//!
//! It is only ever handed back, or deleted on acknowledgement, for exactly
//! that binding.
//!
//! What a row holds is the visible part of an ordinary message and nothing
//! else ([`DevicePending::for_content`]). It lives in the same SQLCipher
//! database as the history row it becomes.

use prost::Message as _;
use rusqlite::{Connection, OptionalExtension, params};
use zeroize::Zeroizing;

use crate::domain::ids::{ChannelId, UserId};
use crate::domain::message::ConversationType;
use crate::error::StorageError;
use crate::storage::Database;
use crate::storage::SettingsRepository;
use crate::storage::receive_artifact::{MAX_RECEIVE_CONTENT, envelope_digest, require_binding};
use crate::storage::repositories::settings_repo::keys;
use crate::storage::repositories::{ChannelRepository, UnifiedMessageRepository, UserRepository};

/// At this many live rows, content that would be kept is refused before
/// anything commits: the envelope stays on the server and its ratchet step is
/// not taken ([`StorageError::ReceiveJournalFull`]).
pub(crate) const MAX_PENDING: i64 = 1024;

/// Server device-queue rows expire after 46 days (`defaultMessageTTL`,
/// `internal/services/message/repository/postgres/device_queue.go`). A row
/// older than this can never be redelivered: it is never handed back, and it
/// is deleted.
pub(crate) const EXPIRY_MS: i64 = 47 * 24 * 60 * 60 * 1000;

/// Expired rows deleted per call, so cleanup never holds the writer lock for
/// long. Every device receive, replay lookup and retire runs one batch.
const PURGE_BATCH: i64 = 64;

/// One device-inbox envelope as the signed-in account and device received it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DeviceReceiveKey {
    pub(crate) local_account: String,
    pub(crate) local_device: u32,
    pub(crate) message_guid: String,
    pub(crate) server_timestamp_ns: u64,
    /// SHA-256 of the envelope bytes, hashed once per delivery and never
    /// under the writer lock.
    pub(crate) envelope_digest: Vec<u8>,
}

impl DeviceReceiveKey {
    /// This delivery for whoever is signed in; `None` when nobody is.
    pub(crate) fn for_delivery(
        settings: &SettingsRepository,
        message_guid: &str,
        server_timestamp_ns: u64,
        envelope: &[u8],
    ) -> Result<Option<Self>, StorageError> {
        let account = settings.get_string(keys::CURRENT_USER_ID)?;
        let device = settings.get::<u32>(keys::CURRENT_DEVICE_ID)?;
        Ok(account
            .zip(device)
            .map(|(local_account, local_device)| Self {
                local_account,
                local_device,
                message_guid: message_guid.to_owned(),
                server_timestamp_ns,
                envelope_digest: envelope_digest(envelope),
            }))
    }

    /// Whether this key's account and device are still the signed-in ones.
    pub(crate) fn is_signed_in(&self, settings: &SettingsRepository) -> Result<bool, StorageError> {
        Ok(settings.get_string(keys::CURRENT_USER_ID)?.as_deref()
            == Some(self.local_account.as_str())
            && settings.get::<u32>(keys::CURRENT_DEVICE_ID)? == Some(self.local_device))
    }

    pub(crate) fn validate(&self) -> Result<(), StorageError> {
        if uuid::Uuid::parse_str(&self.local_account).is_err()
            || !(1..=127).contains(&self.local_device)
            || self.message_guid.is_empty()
            || self.message_guid.len() > 256
            || self.server_timestamp_ns == 0
            || self.server_timestamp_ns > i64::MAX as u64
            || self.envelope_digest.len() != 32
        {
            return Err(StorageError::InvalidData(
                "invalid device receive binding".into(),
            ));
        }
        Ok(())
    }
}

/// Outcome of [`keep`] inside the receive transaction.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct KeepOutcome {
    /// A row was inserted into `device_receive_pending` and should be retired on ACK.
    pub(crate) kept: bool,
    /// A DM sender's 32-byte profile key updated `peer_profile_keys` in the same tx.
    pub(crate) profile_key_changed: bool,
}

/// Decrypted content to keep with its ratchet step.
pub(crate) struct DevicePending {
    sender: UserId,
    sender_device: u32,
    message_type: u8,
    content: Zeroizing<Vec<u8>>,
    conversation: ChannelId,
    is_dm: bool,
    sent_at: u64,
    /// DM sender profile key applied atomically with the ratchet commit, never
    /// persisted in `device_receive_pending` so a late replay cannot overwrite
    /// a newer rotated key.
    profile_key: Option<Zeroizing<[u8; 32]>>,
}

impl DevicePending {
    /// What of this decrypted `Content` is kept, if any.
    ///
    /// Kept: a valid `DataMessage` with a body or attachments, i.e. a message
    /// whose stored copy is ordinary history. A replay of it is idempotent:
    /// receive drops a second copy with the same conversation, sender and
    /// `sent_at`, or one deleted here since (`MessageGateway::store_data_message`).
    ///
    /// Not kept, because none has a retention bound that matches this table's
    /// (deleted on acknowledgement, or after 47 days) or a replay would apply
    /// a side effect twice:
    /// - a disappearing message: its ttl, or a stated timer;
    /// - a timer update, a delete, a profile-key-only handshake;
    /// - a message with no `sent_at`, which receive cannot deduplicate;
    /// - `SenderKey` (SKDM): carries raw symmetric chain-key material whose
    ///   forward-secrecy window is 24h / per-message (storing it in a 47-day
    ///   pending table breaks forward secrecy and cannot be settled by SQL
    ///   dedup on rotation);
    /// - every other kind: key exchanges, call keys, syncs (`SyncSent`),
    ///   anonymous and secret-chat traffic.
    ///
    /// The kept copy drops the profile key and every `Content` field but the
    /// timestamp (the reply key, KT head gossip, padding). For a DM, any
    /// 32-byte `profile_key` is extracted and committed atomically to
    /// `peer_profile_keys` inside the receive transaction so a later write
    /// failure on `messages` does not lose a key rotation, while replays never
    /// downgrade a newer key.
    ///
    /// Those receives still commit their ratchet step atomically, without a
    /// copy.
    pub(crate) fn for_content(
        sender: &str,
        sender_device: u32,
        message_type: u8,
        content: &[u8],
    ) -> Option<Self> {
        use chatter_proto::content_v1::{Content, content::Content as Body};
        if !(1..=127).contains(&sender_device) || !matches!(message_type, 2 | 3) {
            return None;
        }
        let sender: UserId = sender.parse().ok()?;
        let decoded = chatter_proto::protovalidate::decode_validated::<Content>(content).ok()?;
        let Some(Body::DataMessage(mut data)) = decoded.content else {
            return None;
        };
        let visible = !data.body.is_empty() || !data.attachments.is_empty();
        if !visible
            || data.delete.is_some()
            || crate::services::disappearing::is_timer_update(&data)
            || data.ephemeral
            || data.ephemeral_ttl_seconds != 0
            || data.timestamp == 0
            || data.timestamp > i64::MAX as u64
        {
            return None;
        }
        let (conversation, is_dm) = if data.channel_id.is_empty() {
            (ChannelId::from(sender), true)
        } else {
            (data.channel_id.parse().ok()?, false)
        };
        let sent_at = data.timestamp;
        let profile_key = data.profile_key.take().and_then(|mut bytes| {
            let parsed = is_dm
                .then(|| <[u8; 32]>::try_from(bytes.as_slice()).ok())
                .flatten()
                .map(Zeroizing::new);
            zeroize::Zeroize::zeroize(&mut bytes);
            parsed
        });
        let kept = Zeroizing::new(
            Content {
                timestamp: decoded.timestamp,
                content: Some(Body::DataMessage(data)),
                ..Default::default()
            }
            .encode_to_vec(),
        );
        (kept.len() <= MAX_RECEIVE_CONTENT).then_some(Self {
            sender,
            sender_device,
            message_type,
            content: kept,
            conversation,
            is_dm,
            sent_at,
            profile_key,
        })
    }

    fn conversation_type(&self, conn: &Connection) -> ConversationType {
        if self.is_dm {
            ConversationType::ServerDm
        } else {
            ChannelRepository::conversation_type_in(conn, &self.conversation)
        }
    }

    /// Whether the copy is still worth keeping for `owner`, read inside the
    /// receive transaction: not from a sender `owner` blocked, not deleted
    /// here before (tombstone), not stored already in this conversation.
    /// Receive drops each of those, so no copy of them is kept.
    fn wanted(&self, conn: &Connection, owner: &UserId) -> Result<bool, StorageError> {
        let conversation_type = self.conversation_type(conn);
        Ok(!UserRepository::blocked_in(conn, owner, &self.sender)?
            && !UnifiedMessageRepository::dm_receipt_tombstoned_for_owner_in(
                conn,
                owner,
                &self.conversation,
                &self.sender,
                self.sent_at,
            )?
            && !UnifiedMessageRepository::sender_timestamp_held_in(
                conn,
                &conversation_type,
                &self.conversation,
                &self.sender,
                self.sent_at,
            )?)
    }
}

/// Content an earlier delivery of the same envelope kept. Zeroed when dropped.
pub(crate) struct KeptReceive {
    pub(crate) sender: String,
    pub(crate) sender_device: u32,
    pub(crate) message_type: u8,
    pub(crate) content: Zeroizing<Vec<u8>>,
}

/// Delete at most [`PURGE_BATCH`] expired rows for `(local_account, local_device)`,
/// oldest first.
pub(crate) fn purge_expired(
    conn: &Connection,
    local_account: &str,
    local_device: u32,
    now_ms: i64,
) -> Result<usize, StorageError> {
    Ok(conn.execute(
        "DELETE FROM device_receive_pending
         WHERE local_account = ?1
           AND local_device = ?2
           AND message_guid IN (
               SELECT message_guid FROM device_receive_pending
               WHERE local_account = ?1
                 AND local_device = ?2
                 AND created_at < ?3
               ORDER BY created_at
               LIMIT ?4
           )",
        params![
            local_account,
            local_device,
            now_ms.saturating_sub(EXPIRY_MS),
            PURGE_BATCH
        ],
    )?)
}

/// Delete every kept row owned by `(local_account, local_device)` when that
/// device is retired on logout.
pub(crate) fn clear_for_device(
    conn: &Connection,
    local_account: &str,
    local_device: u32,
) -> Result<usize, StorageError> {
    Ok(conn.execute(
        "DELETE FROM device_receive_pending WHERE local_account = ?1 AND local_device = ?2",
        params![local_account, local_device],
    )?)
}

/// The row kept for exactly this delivery, if any.
///
/// Scoped to `(local_account, local_device, message_guid)`: another account or
/// device sharing the sender-chosen GUID is never visible or touched. The
/// signed-in owner's row under that GUID is deleted, never returned, when it
/// has expired or when it is bound to another server timestamp or envelope:
/// the server queues one envelope per GUID for a device, so its own envelope
/// can no longer come back (left by a failed retire). The caller checks that
/// `key` is the signed-in account and device.
pub(crate) fn load(
    conn: &Connection,
    key: &DeviceReceiveKey,
    now_ms: i64,
) -> Result<Option<KeptReceive>, StorageError> {
    purge_expired(conn, &key.local_account, key.local_device, now_ms)?;
    let row = conn
        .query_row(
            "SELECT server_timestamp_ns, digest, created_at,
                    sender, sender_device, message_type, content
             FROM device_receive_pending
             WHERE local_account = ?1 AND local_device = ?2 AND message_guid = ?3",
            params![key.local_account, key.local_device, key.message_guid],
            |r| {
                Ok((
                    (
                        r.get::<_, i64>(0)?,
                        r.get::<_, Vec<u8>>(1)?,
                        r.get::<_, i64>(2)?,
                    ),
                    KeptReceive {
                        sender: r.get(3)?,
                        sender_device: r.get(4)?,
                        message_type: r.get(5)?,
                        content: Zeroizing::new(r.get(6)?),
                    },
                ))
            },
        )
        .optional()?;
    let Some(((server_timestamp_ns, digest, created_at), kept)) = row else {
        return Ok(None);
    };
    let expired = created_at < now_ms.saturating_sub(EXPIRY_MS);
    if expired
        || server_timestamp_ns as u64 != key.server_timestamp_ns
        || digest != key.envelope_digest
    {
        tracing::warn!(
            message_guid = %key.message_guid,
            expired,
            "Dropping a kept device receive its envelope can no longer claim"
        );
        conn.execute(
            "DELETE FROM device_receive_pending
             WHERE local_account = ?1 AND local_device = ?2 AND message_guid = ?3",
            params![key.local_account, key.local_device, key.message_guid],
        )?;
        return Ok(None);
    }
    Ok(Some(kept))
}

/// Prune live rows for `(local_account, local_device)` whose message is already
/// settled (stored in `messages`, tombstoned, or from a blocked sender) so
/// transient `retire` failures self-heal instead of wedging the inbox.
fn prune_settled(
    conn: &Connection,
    local_account: &str,
    local_device: u32,
    now_ms: i64,
) -> Result<usize, StorageError> {
    let owner: UserId = local_account
        .parse()
        .map_err(|_| StorageError::InvalidData("invalid device receive owner".into()))?;
    let cutoff = now_ms.saturating_sub(EXPIRY_MS);
    let mut stale_guids = Vec::new();
    {
        let mut stmt = conn.prepare(
            "SELECT message_guid, sender, sender_device, message_type, content
             FROM device_receive_pending
             WHERE local_account = ?1 AND local_device = ?2 AND created_at >= ?3",
        )?;
        let rows = stmt.query_map(params![local_account, local_device, cutoff], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, u32>(2)?,
                r.get::<_, u8>(3)?,
                Zeroizing::new(r.get::<_, Vec<u8>>(4)?),
            ))
        })?;
        for row in rows {
            let (guid, sender, sender_device, message_type, content) = row?;
            if let Some(pending) =
                DevicePending::for_content(&sender, sender_device, message_type, &content)
                && !pending.wanted(conn, &owner)?
            {
                stale_guids.push(guid);
            }
        }
    }
    let mut pruned = 0;
    let mut del = conn.prepare(
        "DELETE FROM device_receive_pending
         WHERE local_account = ?1 AND local_device = ?2 AND message_guid = ?3",
    )?;
    for guid in &stale_guids {
        pruned += del.execute(params![local_account, local_device, guid])?;
    }
    Ok(pruned)
}

/// Before keeping new content for `(local_account, local_device)`: refuse when
/// live unsettled rows fill that device's quota.
pub(crate) fn admit(
    conn: &Connection,
    local_account: &str,
    local_device: u32,
    now_ms: i64,
) -> Result<(), StorageError> {
    let pending: i64 = conn.query_row(
        "SELECT count(*) FROM device_receive_pending
         WHERE local_account = ?1 AND local_device = ?2 AND created_at >= ?3",
        params![
            local_account,
            local_device,
            now_ms.saturating_sub(EXPIRY_MS)
        ],
        |r| r.get(0),
    )?;
    if pending >= MAX_PENDING {
        let pruned = prune_settled(conn, local_account, local_device, now_ms)?;
        let remaining = pending.saturating_sub(pruned as i64);
        if remaining >= MAX_PENDING {
            tracing::warn!(
                pending = remaining,
                pruned,
                "Device receive journal is full"
            );
            return Err(StorageError::ReceiveJournalFull);
        }
        tracing::info!(
            pruned,
            remaining,
            "Pruned already-settled rows from full device receive journal"
        );
    }
    Ok(())
}

/// Keep `pending` under `key` inside the caller's receive transaction, unless
/// it is no longer wanted ([`DevicePending::wanted`]). For a kept DM carrying
/// a 32-byte profile key, applies it to `peer_profile_keys` in the same
/// transaction. Refused with [`StorageError::ReceiveJournalFull`] when full.
pub(crate) fn keep(
    conn: &Connection,
    key: &DeviceReceiveKey,
    pending: &DevicePending,
    now_ms: i64,
) -> Result<KeepOutcome, StorageError> {
    let owner: UserId = key
        .local_account
        .parse()
        .map_err(|_| StorageError::InvalidData("invalid device receive owner".into()))?;
    if !pending.wanted(conn, &owner)? {
        return Ok(KeepOutcome::default());
    }
    admit(conn, &key.local_account, key.local_device, now_ms)?;
    conn.execute(
        "INSERT INTO device_receive_pending
         (message_guid, local_account, local_device, server_timestamp_ns, digest,
          sender, sender_device, message_type, content, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            key.message_guid,
            key.local_account,
            key.local_device,
            key.server_timestamp_ns as i64,
            key.envelope_digest,
            pending.sender.to_string(),
            pending.sender_device,
            pending.message_type,
            pending.content.as_slice(),
            now_ms
        ],
    )?;
    let profile_key_changed = match &pending.profile_key {
        Some(profile_key) if owner != pending.sender => {
            UserRepository::set_friend_profile_key_in(conn, &owner, &pending.sender, profile_key)?
        }
        _ => false,
    };
    Ok(KeepOutcome {
        kept: true,
        profile_key_changed,
    })
}

/// The envelope is being acknowledged: drop what was kept for exactly this
/// binding, and one batch of expired rows for this account and device. Refused
/// unless `key` is the signed-in account and device; another account's or
/// device's rows are never touched.
pub(crate) fn retire(
    db: &Database,
    key: &DeviceReceiveKey,
    now_ms: i64,
) -> Result<bool, StorageError> {
    key.validate()?;
    let conn = db.connection()?;
    require_binding(&conn, &key.local_account, key.local_device)?;
    purge_expired(&conn, &key.local_account, key.local_device, now_ms)?;
    let deleted = conn.execute(
        "DELETE FROM device_receive_pending
         WHERE local_account = ?1 AND local_device = ?2 AND message_guid = ?3
           AND server_timestamp_ns = ?4 AND digest = ?5",
        params![
            key.local_account,
            key.local_device,
            key.message_guid,
            key.server_timestamp_ns as i64,
            key.envelope_digest
        ],
    )?;
    Ok(deleted > 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chatter_proto::content_v1::{Content, DataMessage, content::Content as Body};
    use std::sync::Arc;

    const NOW: i64 = 1_765_000_000_000;
    const SENT_AT: u64 = 1_765_000_000_000_000_000;

    struct Fixture {
        _dir: tempfile::TempDir,
        db: Arc<Database>,
        settings: SettingsRepository,
        key: DeviceReceiveKey,
        sender: String,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Database::open(&dir.path().join("pending.db"), "fixture").unwrap());
        db.run_migrations().unwrap();
        let settings = SettingsRepository::new(db.clone());
        let account = uuid::Uuid::new_v4().to_string();
        settings.set(keys::CURRENT_USER_ID, &account).unwrap();
        settings.set(keys::CURRENT_DEVICE_ID, &1u32).unwrap();
        let key = DeviceReceiveKey::for_delivery(&settings, "guid-a", 7_000, b"envelope-a")
            .unwrap()
            .unwrap();
        Fixture {
            _dir: dir,
            db,
            settings,
            key,
            sender: uuid::Uuid::new_v4().to_string(),
        }
    }

    fn data(edit: impl FnOnce(&mut Content, &mut DataMessage)) -> Vec<u8> {
        let mut data = DataMessage {
            body: "kept until acknowledged".into(),
            timestamp: SENT_AT,
            ..Default::default()
        };
        let mut content = Content {
            timestamp: SENT_AT,
            ..Default::default()
        };
        edit(&mut content, &mut data);
        content.content = Some(Body::DataMessage(data));
        content.encode_to_vec()
    }

    fn pending(f: &Fixture) -> DevicePending {
        DevicePending::for_content(&f.sender, 2, 3, &data(|_, _| {})).unwrap()
    }

    fn with_envelope(key: &DeviceReceiveKey, guid: &str, envelope: &[u8]) -> DeviceReceiveKey {
        DeviceReceiveKey {
            message_guid: guid.into(),
            envelope_digest: envelope_digest(envelope),
            ..key.clone()
        }
    }

    fn stash(f: &Fixture, key: &DeviceReceiveKey, now_ms: i64) {
        assert!(
            keep(&f.db.connection().unwrap(), key, &pending(f), now_ms)
                .unwrap()
                .kept
        );
    }

    fn store_message(
        db: &Arc<Database>,
        conversation_id: ChannelId,
        conversation_type: ConversationType,
        sender: UserId,
        sent_at: u64,
    ) {
        let msg = crate::domain::message::Message::new_text(
            conversation_id,
            conversation_type,
            Some(sender),
            "stored".into(),
            sent_at,
        );
        assert!(
            UnifiedMessageRepository::new(db.clone())
                .insert_received(&msg)
                .unwrap()
                .is_some()
        );
    }

    fn count(db: &Database) -> i64 {
        db.connection()
            .unwrap()
            .query_row("SELECT count(*) FROM device_receive_pending", [], |r| {
                r.get(0)
            })
            .unwrap()
    }

    fn found(f: &Fixture, key: &DeviceReceiveKey, now_ms: i64) -> Result<bool, StorageError> {
        load(&f.db.connection().unwrap(), key, now_ms).map(|kept| kept.is_some())
    }

    #[test]
    fn kept_content_is_returned_only_for_its_exact_binding() {
        let f = fixture();
        stash(&f, &f.key, NOW);
        let kept = load(&f.db.connection().unwrap(), &f.key, NOW)
            .unwrap()
            .unwrap();
        assert_eq!(
            (kept.sender.as_str(), kept.sender_device, kept.message_type),
            (f.sender.as_str(), 2, 3)
        );

        // Another GUID: nothing kept for it.
        assert!(!found(&f, &with_envelope(&f.key, "guid-b", b"envelope-a"), NOW).unwrap());
        // Another account or device sharing the GUID: sees nothing, and the
        // owner's row is untouched.
        for theirs in [
            DeviceReceiveKey {
                local_device: 2,
                ..f.key.clone()
            },
            DeviceReceiveKey {
                local_account: uuid::Uuid::new_v4().to_string(),
                ..f.key.clone()
            },
        ] {
            assert!(!found(&f, &theirs, NOW).unwrap());
        }
        assert_eq!(count(&f.db), 1);

        // The owner's row under this GUID for other bytes or another server
        // timestamp is never returned. The server queues one envelope per
        // GUID, so the row can no longer be claimed: it is dropped.
        assert!(!found(&f, &with_envelope(&f.key, "guid-a", b"envelope-b"), NOW).unwrap());
        assert_eq!(count(&f.db), 0);
        stash(&f, &f.key, NOW);
        let later = DeviceReceiveKey {
            server_timestamp_ns: 7_001,
            ..f.key.clone()
        };
        assert!(!found(&f, &later, NOW).unwrap());
        assert_eq!(count(&f.db), 0);
    }

    #[test]
    fn different_accounts_and_devices_do_not_collide_on_same_message_guid() {
        let f = fixture();
        let shared_guid = "sender-chosen-guid";
        let key_a_dev1 = with_envelope(&f.key, shared_guid, b"env-a-dev1");
        let key_a_dev2 = DeviceReceiveKey {
            local_device: 2,
            envelope_digest: envelope_digest(b"env-a-dev2"),
            ..key_a_dev1.clone()
        };
        let other_account = uuid::Uuid::new_v4().to_string();
        let key_b_dev1 = DeviceReceiveKey {
            local_account: other_account.clone(),
            local_device: 1,
            envelope_digest: envelope_digest(b"env-b-dev1"),
            ..key_a_dev1.clone()
        };

        let pending_a1 =
            DevicePending::for_content(&f.sender, 2, 3, &data(|_, d| d.body = "for a1".into()))
                .unwrap();
        let pending_a2 =
            DevicePending::for_content(&f.sender, 2, 3, &data(|_, d| d.body = "for a2".into()))
                .unwrap();
        let pending_b1 =
            DevicePending::for_content(&f.sender, 2, 3, &data(|_, d| d.body = "for b1".into()))
                .unwrap();

        {
            let conn = f.db.connection().unwrap();
            assert!(keep(&conn, &key_a_dev1, &pending_a1, NOW).unwrap().kept);
            assert!(keep(&conn, &key_a_dev2, &pending_a2, NOW).unwrap().kept);
            assert!(keep(&conn, &key_b_dev1, &pending_b1, NOW).unwrap().kept);
        }
        assert_eq!(count(&f.db), 3);

        let body_of = |key: &DeviceReceiveKey| {
            let kept = load(&f.db.connection().unwrap(), key, NOW)
                .unwrap()
                .unwrap();
            let decoded =
                chatter_proto::protovalidate::decode_validated::<Content>(&kept.content).unwrap();
            let Some(Body::DataMessage(dm)) = decoded.content else {
                panic!("not DataMessage");
            };
            dm.body
        };
        assert_eq!(body_of(&key_a_dev1), "for a1");
        assert_eq!(body_of(&key_a_dev2), "for a2");
        assert_eq!(body_of(&key_b_dev1), "for b1");

        // Retiring A/dev1 removes only A/dev1; A/dev2 and B/dev1 stay intact.
        assert!(retire(&f.db, &key_a_dev1, NOW).unwrap());
        assert_eq!(count(&f.db), 2);
        assert!(!found(&f, &key_a_dev1, NOW).unwrap());
        assert_eq!(body_of(&key_a_dev2), "for a2");
        assert_eq!(body_of(&key_b_dev1), "for b1");

        // Quota for B/dev1 is isolated from A/dev1 filling its own quota.
        for i in 0..MAX_PENDING {
            let k = with_envelope(&f.key, &format!("fill-a-{i}"), format!("ea-{i}").as_bytes());
            stash(&f, &k, NOW);
        }
        let conn = f.db.connection().unwrap();
        assert!(matches!(
            admit(&conn, &f.key.local_account, f.key.local_device, NOW),
            Err(StorageError::ReceiveJournalFull)
        ));
        assert!(admit(&conn, &other_account, 1, NOW).is_ok());
        assert!(admit(&conn, &f.key.local_account, 2, NOW).is_ok());
    }

    #[test]
    fn an_expired_row_is_never_replayed_and_is_dropped() {
        let f = fixture();
        stash(&f, &f.key, NOW);
        assert!(found(&f, &f.key, NOW + EXPIRY_MS).unwrap());
        assert!(!found(&f, &f.key, NOW + EXPIRY_MS + 1).unwrap());
        assert_eq!(count(&f.db), 0);
    }

    #[test]
    fn only_the_visible_part_of_an_ordinary_message_is_kept() {
        let f = fixture();
        let original = data(|content, data| {
            data.profile_key = Some(vec![9; 32]);
            content.ephemeral_reply_to = Some(vec![7; 32]);
            content.padding = vec![0; 16];
        });
        let kept = DevicePending::for_content(&f.sender, 2, 3, &original).unwrap();
        let decoded =
            chatter_proto::protovalidate::decode_validated::<Content>(&kept.content).unwrap();
        assert_eq!(decoded.timestamp, SENT_AT);
        assert!(decoded.ephemeral_reply_to.is_none());
        assert!(decoded.kt_head.is_none());
        assert!(decoded.padding.is_empty());
        let Some(Body::DataMessage(dm)) = decoded.content else {
            panic!("not a DataMessage")
        };
        assert_eq!(dm.body, "kept until acknowledged");
        assert!(dm.profile_key.is_none(), "a profile key was kept");
        assert_eq!(
            kept.conversation,
            ChannelId::from(f.sender.parse::<UserId>().unwrap())
        );
        assert_eq!(kept.sent_at, SENT_AT);

        // Not kept: no retention bound that matches this table, or a replay
        // that would apply a side effect twice.
        for excluded in [
            data(|_, d| d.body.clear()),
            data(|_, d| {
                d.delete = Some(chatter_proto::content_v1::Delete {
                    target_sent_timestamp: 1,
                    ..Default::default()
                })
            }),
            data(|_, d| d.flags = 2),
            data(|_, d| {
                d.ephemeral = true;
                d.ephemeral_ttl_seconds = 60;
            }),
            data(|_, d| {
                d.ephemeral_ttl_seconds = 60;
                d.expire_timer_version = 2;
            }),
            data(|_, d| d.timestamp = 0),
            Content {
                timestamp: SENT_AT,
                content: Some(Body::NullMessage(Default::default())),
                ..Default::default()
            }
            .encode_to_vec(),
            b"not a protobuf".to_vec(),
        ] {
            assert!(DevicePending::for_content(&f.sender, 2, 3, &excluded).is_none());
        }
        assert!(DevicePending::for_content("not-a-user", 2, 3, &original).is_none());
        assert!(DevicePending::for_content(&f.sender, 0, 3, &original).is_none());
        assert!(DevicePending::for_content(&f.sender, 2, 1, &original).is_none());
    }

    #[test]
    fn content_receive_would_drop_is_not_kept() {
        let f = fixture();
        let owner = &f.key.local_account;
        let sender_id: UserId = f.sender.parse().unwrap();
        let kept = |conn: &Connection| keep(conn, &f.key, &pending(&f), NOW).unwrap().kept;

        // Blocked sender.
        {
            let conn = f.db.connection().unwrap();
            conn.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
            conn.execute(
                "INSERT INTO friendships (user_id, friend_id, status, created_at) VALUES (?1, ?2, 2, 'now')",
                params![owner, f.sender],
            )
            .unwrap();
            assert!(!kept(&conn));
            conn.execute("DELETE FROM friendships", []).unwrap();

            // Deleted here before.
            conn.execute(
                "INSERT INTO dm_receive_tombstones (owner_id, conversation_id, sender_id, sent_at, deleted_at)
                 VALUES (?1, ?2, ?2, ?3, 0)",
                params![owner, f.sender, SENT_AT as i64],
            )
            .unwrap();
            assert!(!kept(&conn));
            conn.execute("DELETE FROM dm_receive_tombstones", [])
                .unwrap();
        }

        // Stored already in this conversation.
        store_message(
            &f.db,
            ChannelId::from(sender_id),
            ConversationType::ServerDm,
            sender_id,
            SENT_AT,
        );
        {
            let conn = f.db.connection().unwrap();
            assert!(!kept(&conn));
            conn.execute("DELETE FROM messages", []).unwrap();
        }
        assert_eq!(count(&f.db), 0);

        assert!(kept(&f.db.connection().unwrap()));
        assert_eq!(count(&f.db), 1);
    }

    #[test]
    fn same_sender_and_timestamp_in_another_conversation_is_still_kept() {
        let f = fixture();
        let sender_id: UserId = f.sender.parse().unwrap();
        let channel_a = ChannelId::new();
        let channel_b = ChannelId::new();

        // Store a message from `sender_id` at `SENT_AT` in channel A and in SavedMessages.
        store_message(
            &f.db,
            channel_a,
            ConversationType::Channel,
            sender_id,
            SENT_AT,
        );
        store_message(
            &f.db,
            ChannelId::from(sender_id),
            ConversationType::SavedMessages,
            sender_id,
            SENT_AT,
        );

        let conn = f.db.connection().unwrap();
        // Same (sender, sent_at) in channel A is already held -> skipped.
        let in_a = DevicePending::for_content(
            &f.sender,
            2,
            3,
            &data(|_, d| d.channel_id = channel_a.to_string()),
        )
        .unwrap();
        assert!(
            !keep(
                &conn,
                &with_envelope(&f.key, "guid-ch-a", b"ea"),
                &in_a,
                NOW
            )
            .unwrap()
            .kept
        );

        // Same (sender, sent_at) in channel B MUST still be kept.
        let in_b = DevicePending::for_content(
            &f.sender,
            2,
            3,
            &data(|_, d| d.channel_id = channel_b.to_string()),
        )
        .unwrap();
        assert!(
            keep(
                &conn,
                &with_envelope(&f.key, "guid-ch-b", b"eb"),
                &in_b,
                NOW
            )
            .unwrap()
            .kept
        );

        // Same (sender, sent_at) in ServerDm MUST still be kept despite SavedMessages & Channel A.
        assert!(
            keep(
                &conn,
                &with_envelope(&f.key, "guid-dm", b"edm"),
                &pending(&f),
                NOW
            )
            .unwrap()
            .kept
        );
    }

    #[test]
    fn dm_profile_key_is_committed_atomically_without_storing_it_in_pending() {
        let f = fixture();
        let owner: UserId = f.key.local_account.parse().unwrap();
        let sender_id: UserId = f.sender.parse().unwrap();
        let users = UserRepository::new(f.db.clone());
        let rotated = [0x42u8; 32];

        // Channel message carrying a profile_key does NOT bypass GroupStateGate.
        let channel = ChannelId::new();
        let channel_msg = DevicePending::for_content(
            &f.sender,
            2,
            3,
            &data(|_, d| {
                d.channel_id = channel.to_string();
                d.profile_key = Some(rotated.to_vec());
            }),
        )
        .unwrap();
        let ch_outcome = keep(
            &f.db.connection().unwrap(),
            &with_envelope(&f.key, "guid-ch", b"ech"),
            &channel_msg,
            NOW,
        )
        .unwrap();
        assert!(ch_outcome.kept);
        assert!(!ch_outcome.profile_key_changed);
        assert_eq!(
            users.get_friend_profile_key(&owner, &sender_id).unwrap(),
            None
        );

        // DM message carrying a profile_key commits it atomically, strips it from pending bytes.
        let dm_msg = DevicePending::for_content(
            &f.sender,
            2,
            3,
            &data(|_, d| d.profile_key = Some(rotated.to_vec())),
        )
        .unwrap();
        let dm_outcome = keep(&f.db.connection().unwrap(), &f.key, &dm_msg, NOW).unwrap();
        assert!(dm_outcome.kept);
        assert!(dm_outcome.profile_key_changed);
        assert_eq!(
            users.get_friend_profile_key(&owner, &sender_id).unwrap(),
            Some(rotated)
        );
        let stored_row = load(&f.db.connection().unwrap(), &f.key, NOW)
            .unwrap()
            .unwrap();
        let decoded =
            chatter_proto::protovalidate::decode_validated::<Content>(&stored_row.content).unwrap();
        let Some(Body::DataMessage(dm)) = decoded.content else {
            panic!("not DataMessage");
        };
        assert!(dm.profile_key.is_none());
    }

    #[test]
    fn retire_drops_only_the_signed_in_owners_exact_row() {
        let f = fixture();
        stash(&f, &f.key, NOW);
        // Other bytes or another timestamp under the same GUID: kept.
        assert!(!retire(&f.db, &with_envelope(&f.key, "guid-a", b"other"), NOW).unwrap());
        let later = DeviceReceiveKey {
            server_timestamp_ns: 7_001,
            ..f.key.clone()
        };
        assert!(!retire(&f.db, &later, NOW).unwrap());
        // Another account signed in: refused, and that row is not touched.
        let other = uuid::Uuid::new_v4().to_string();
        f.settings.set(keys::CURRENT_USER_ID, &other).unwrap();
        let theirs = DeviceReceiveKey::for_delivery(&f.settings, "guid-a", 7_000, b"envelope-a")
            .unwrap()
            .unwrap();
        assert!(!f.key.is_signed_in(&f.settings).unwrap());
        assert!(!retire(&f.db, &theirs, NOW).unwrap());
        assert!(retire(&f.db, &f.key, NOW).is_err());
        // Signed out: no key, and a stale key is refused.
        f.settings.delete(keys::CURRENT_USER_ID).unwrap();
        assert!(
            DeviceReceiveKey::for_delivery(&f.settings, "guid-a", 7_000, b"envelope-a")
                .unwrap()
                .is_none()
        );
        assert!(retire(&f.db, &f.key, NOW).is_err());
        assert_eq!(count(&f.db), 1);
        // The owner, signed in again: dropped.
        f.settings
            .set(keys::CURRENT_USER_ID, &f.key.local_account)
            .unwrap();
        assert!(f.key.is_signed_in(&f.settings).unwrap());
        assert!(retire(&f.db, &f.key, NOW).unwrap());
        assert_eq!(count(&f.db), 0);
    }

    #[test]
    fn a_full_journal_refuses_and_expired_rows_go_in_bounded_batches() {
        let f = fixture();
        for i in 0..MAX_PENDING {
            let key = with_envelope(&f.key, &format!("guid-{i}"), format!("e{i}").as_bytes());
            stash(&f, &key, NOW);
        }
        let conn = f.db.connection().unwrap();
        assert!(matches!(
            admit(
                &conn,
                &f.key.local_account,
                f.key.local_device,
                NOW + EXPIRY_MS
            ),
            Err(StorageError::ReceiveJournalFull)
        ));
        assert!(matches!(
            keep(&conn, &f.key, &pending(&f), NOW),
            Err(StorageError::ReceiveJournalFull)
        ));
        assert_eq!(
            purge_expired(
                &conn,
                &f.key.local_account,
                f.key.local_device,
                NOW + EXPIRY_MS
            )
            .unwrap(),
            0
        );
        // Expired rows no longer count, and are deleted a batch at a time.
        let later = NOW + EXPIRY_MS + 1;
        admit(&conn, &f.key.local_account, f.key.local_device, later).unwrap();
        assert_eq!(
            purge_expired(&conn, &f.key.local_account, f.key.local_device, later).unwrap(),
            PURGE_BATCH as usize
        );
        drop(conn);
        assert_eq!(count(&f.db), MAX_PENDING - PURGE_BATCH);
        let conn = f.db.connection().unwrap();
        while purge_expired(&conn, &f.key.local_account, f.key.local_device, later).unwrap() > 0 {}
        drop(conn);
        assert_eq!(count(&f.db), 0);
    }

    #[test]
    fn full_journal_self_heals_already_stored_and_tombstoned_rows() {
        let f = fixture();
        let sender_id: UserId = f.sender.parse().unwrap();
        let dm_conv = ChannelId::from(sender_id);

        // Fill MAX_PENDING rows as if `retire` transiently failed on every one.
        for i in 0..MAX_PENDING {
            let ts = SENT_AT + i as u64;
            let key = with_envelope(&f.key, &format!("stale-{i}"), format!("e{i}").as_bytes());
            let row_pending = DevicePending::for_content(
                &f.sender,
                2,
                3,
                &data(|c, d| {
                    c.timestamp = ts;
                    d.timestamp = ts;
                }),
            )
            .unwrap();
            assert!(
                keep(&f.db.connection().unwrap(), &key, &row_pending, NOW)
                    .unwrap()
                    .kept
            );
        }
        assert_eq!(count(&f.db), MAX_PENDING);

        // Before any of them settle, the journal is genuinely full.
        let fresh_ts = SENT_AT + MAX_PENDING as u64 + 100;
        let fresh_pending = DevicePending::for_content(
            &f.sender,
            2,
            3,
            &data(|c, d| {
                c.timestamp = fresh_ts;
                d.timestamp = fresh_ts;
            }),
        )
        .unwrap();
        let fresh_key = with_envelope(&f.key, "fresh-guid", b"fresh-envelope");
        assert!(matches!(
            keep(&f.db.connection().unwrap(), &fresh_key, &fresh_pending, NOW),
            Err(StorageError::ReceiveJournalFull)
        ));

        // Now mark 3 of the rows settled: 2 stored in `messages` and 1 tombstoned.
        store_message(
            &f.db,
            dm_conv,
            ConversationType::ServerDm,
            sender_id,
            SENT_AT,
        );
        store_message(
            &f.db,
            dm_conv,
            ConversationType::ServerDm,
            sender_id,
            SENT_AT + 1,
        );
        {
            let conn = f.db.connection().unwrap();
            conn.execute(
                "INSERT INTO dm_receive_tombstones (owner_id, conversation_id, sender_id, sent_at, deleted_at)
                 VALUES (?1, ?2, ?3, ?4, 0)",
                params![f.key.local_account, dm_conv.to_string(), f.sender, (SENT_AT + 2) as i64],
            )
            .unwrap();
        }

        // `keep` self-heals by pruning the 3 settled rows and admits the new envelope!
        assert!(
            keep(&f.db.connection().unwrap(), &fresh_key, &fresh_pending, NOW)
                .unwrap()
                .kept
        );
        assert_eq!(count(&f.db), MAX_PENDING - 3 + 1);
        assert!(found(&f, &fresh_key, NOW).unwrap());
        assert!(!found(&f, &with_envelope(&f.key, "stale-0", b"e0"), NOW).unwrap());
        assert!(!found(&f, &with_envelope(&f.key, "stale-1", b"e1"), NOW).unwrap());
        assert!(!found(&f, &with_envelope(&f.key, "stale-2", b"e2"), NOW).unwrap());
        // Unsettled row remains intact.
        assert!(found(&f, &with_envelope(&f.key, "stale-3", b"e3"), NOW).unwrap());
    }

    #[test]
    fn a_wipe_or_an_unlink_removes_kept_content() {
        let f = fixture();
        stash(&f, &f.key, NOW);
        crate::storage::unlink::wipe_account_data(&f.db).unwrap();
        assert_eq!(count(&f.db), 0);

        let f = fixture();
        stash(&f, &f.key, NOW);
        let owner = UserId::from_uuid(uuid::Uuid::parse_str(&f.key.local_account).unwrap());
        crate::storage::unlink::forget_unlinked_device(&f.db, owner).unwrap();
        assert_eq!(count(&f.db), 0);

        // Logging out a device clears only that device's rows, leaving any
        // other device/account untouched.
        let f = fixture();
        let dev2 = DeviceReceiveKey {
            local_device: 2,
            ..f.key.clone()
        };
        stash(&f, &f.key, NOW);
        stash(&f, &dev2, NOW);
        assert_eq!(count(&f.db), 2);
        assert_eq!(
            clear_for_device(
                &f.db.connection().unwrap(),
                &f.key.local_account,
                f.key.local_device
            )
            .unwrap(),
            1
        );
        assert_eq!(count(&f.db), 1);
        assert!(!found(&f, &f.key, NOW).unwrap());
        assert!(found(&f, &dev2, NOW).unwrap());
    }
}
