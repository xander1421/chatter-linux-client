//! Group sender key operations.
//!
//! Handles creating, distributing, and processing sender keys for
//! group channel encryption using Signal's Sender Keys protocol.
//! All operations are delegated to the SignalActor for thread-safety.

use super::SignalService;
use crate::domain::ids::{ChannelId, UserId};
use crate::error::ServiceError;
use crate::storage::repositories::SettingsRepository;
use crate::util::time::TimestampNanos;
use chatter_proto::content_v1::{GroupEncrypted, SenderKeyDistribution};
use libsignal_protocol::{DeviceId, ProtocolAddress};

impl SignalService {
    /// Get the current user's protocol address.
    pub(crate) fn get_our_address(&self) -> Result<ProtocolAddress, ServiceError> {
        let user_id = self
            .settings_repo
            .get_string(crate::storage::repositories::settings_repo::keys::CURRENT_USER_ID)
            .map_err(ServiceError::Storage)?
            .ok_or(ServiceError::NotLoggedIn)?;

        let device_id = self
            .settings_repo
            .get::<u32>(crate::storage::repositories::settings_repo::keys::CURRENT_DEVICE_ID)
            .map_err(ServiceError::Storage)?
            .unwrap_or(1);

        let device_id_struct = DeviceId::try_from(device_id)
            .map_err(|_| ServiceError::Validation("Invalid device ID".into()))?;

        Ok(ProtocolAddress::new(user_id, device_id_struct))
    }

    /// Create a sender key distribution message for a channel.
    pub async fn create_sender_key(
        &self,
        channel_id: &ChannelId,
    ) -> Result<SenderKeyDistribution, ServiceError> {
        let our_address = self.get_our_address()?;
        // libsignal returns the EXISTING key's SKDM when we already have one
        // (every SenderKeyRequest reply lands here). Only a genuinely new key
        // restarts the rotation clock — resetting it on every reply meant a
        // peer's requests kept one key alive past its 24h / 2000-message cap.
        let is_new = !self
            .actor
            .has_sender_key(*channel_id, our_address.clone())
            .await?;
        let skdm_bytes = self
            .actor
            .create_sender_key(*channel_id, our_address)
            .await?;

        if is_new {
            if let Err(e) = self
                .key_store
                .init_sender_key_metadata(&channel_id.to_string())
            {
                tracing::warn!(
                    channel_id = %channel_id,
                    error = %e,
                    "Failed to initialize sender key metadata"
                );
            }
        }

        Ok(SenderKeyDistribution {
            channel_id: channel_id.to_string(),
            distribution_message: skdm_bytes,
            timestamp: TimestampNanos::now().as_u64(),
            // Attached per recipient by `MessageService::skdm_plaintext`,
            // with the verified membership stamp: the SKDM is stamped when it
            // goes out, against the state it is distributed under.
            profile_key: None,
            state_revision: 0,
            state_hash: Vec::new(),
        })
    }

    /// Process a received sender key distribution message.
    pub async fn process_sender_key(
        &self,
        sender_id: &UserId,
        sender_device_id: u32,
        skdm: &SenderKeyDistribution,
    ) -> Result<(), ServiceError> {
        // libsignal installs the key under the distribution id INSIDE the
        // SKDM, not under `skdm.channel_id` (which the caller gated
        // membership on). Unbound, a member of A could install a key for B.
        let channel_id = skdm
            .channel_id
            .parse::<ChannelId>()
            .map_err(|_| ServiceError::Validation("Invalid channel ID".into()))?;
        skdm_distribution_bound(&skdm.distribution_message, &channel_id)?;
        let sender_address = ProtocolAddress::new(
            sender_id.to_string(),
            DeviceId::try_from(sender_device_id)
                .map_err(|_| ServiceError::Validation("Invalid ID".into()))?,
        );

        self.actor
            .process_sender_key(sender_address, skdm.distribution_message.clone())
            .await
    }

    /// Encrypt a message for a group channel using sender keys.
    ///
    /// Automatically rotates sender keys based on Signal best practices:
    /// - Rotate after 24 hours
    /// - Rotate after 2000 messages
    ///
    /// Returns an error if message sending is blocked due to a pending
    /// sender key rotation (e.g., during member kick/ban). This prevents
    /// messages from being encrypted with the old key that the removed
    /// member still possesses.
    pub async fn encrypt_for_group(
        &self,
        channel_id: &ChannelId,
        plaintext: &[u8],
    ) -> Result<(GroupEncrypted, Option<SenderKeyDistribution>), ServiceError> {
        // Block if sender key rotation is in progress (member removal).
        // The old key must not be used — the removed member still has it.
        if self.is_channel_send_blocked(channel_id)? {
            return Err(ServiceError::Validation(
                "sender key rotation in progress — message sending blocked until new key is distributed".into(),
            ));
        }

        let our_address = self.get_our_address()?;
        let channel_id_str = channel_id.to_string();

        // Check if rotation was manually requested
        if let Some(mark) = self
            .settings_repo
            .sender_key_rotation(channel_id)
            .map_err(ServiceError::Storage)?
        {
            tracing::info!(channel_id = %channel_id, "Manual sender key rotation requested");
            self.drop_own_sender_key(channel_id).await?;
            // Keep the flag until the old record is gone. If deletion fails,
            // the next attempt must still rotate before encrypting. Clear
            // only the mark read above: one set since then may name a key
            // created before this drop, and stays for the next send.
            self.settings_repo
                .clear_sender_key_rotation(channel_id, &mark)
                .map_err(ServiceError::Storage)?;
        }

        // A failed metadata read cannot establish that the current key is
        // within its age/count limits. A fresh key is safe in that case.
        let (should_rotate, reason) = match self.key_store.should_rotate_sender_key(&channel_id_str)
        {
            Ok(result) => result,
            Err(e) => {
                tracing::warn!(channel_id = %channel_id, error = %e, "Sender key metadata unavailable; rotating key");
                (true, "metadata unavailable")
            }
        };
        if should_rotate {
            tracing::info!(
                channel_id = %channel_id,
                reason = reason,
                "Automatic sender key rotation triggered"
            );
            self.drop_own_sender_key(channel_id).await?;
        }

        // Re-check send block after any rotation await before creating or using a key.
        if self.is_channel_send_blocked(channel_id)? {
            return Err(ServiceError::Validation(
                "sender key rotation in progress — message sending blocked until new key is distributed".into(),
            ));
        }

        // Capture the pre-encryption SKDM and encrypt in one Signal actor turn
        // so the returned distribution always matches the ciphertext's exact
        // chain and iteration.
        let (ciphertext, skdm_bytes) = self
            .actor
            .encrypt_for_group(*channel_id, our_address, plaintext.to_vec())
            .await?;
        let skdm_to_distribute = Some(SenderKeyDistribution {
            channel_id: channel_id.to_string(),
            distribution_message: skdm_bytes,
            timestamp: TimestampNanos::now().as_u64(),
            profile_key: None,
            state_revision: 0,
            state_hash: Vec::new(),
        });

        // Increment message count for rotation tracking. Encryption has already
        // advanced the sender chain, so schedule a new key for the next send
        // instead of retrying this plaintext under the old chain.
        if let Err(e) = self
            .key_store
            .increment_sender_key_message_count(&channel_id_str)
        {
            tracing::warn!(
                channel_id = %channel_id,
                error = %e,
                "Failed to increment sender key message count; rotating on next send"
            );
            if let Err(mark_error) = self.mark_channel_for_rotation(channel_id) {
                // If the flag cannot be persisted, remove the old key now.
                // The caller must retry after this encrypted result is lost.
                self.drop_own_sender_key(channel_id).await?;
                return Err(mark_error);
            }
        }

        let group_encrypted = GroupEncrypted {
            channel_id: channel_id.to_string(),
            ciphertext,
            timestamp: TimestampNanos::now().as_u64(),
        };

        Ok((group_encrypted, skdm_to_distribute))
    }

    /// Decrypt a group message from a sender.
    pub async fn decrypt_from_group(
        &self,
        sender_id: &UserId,
        sender_device_id: u32,
        encrypted: &GroupEncrypted,
    ) -> Result<Vec<u8>, ServiceError> {
        // libsignal picks the key by the distribution id INSIDE the
        // ciphertext; membership was gated on `encrypted.channel_id`. Bind
        // the two, or a member of A decrypts into B with B's key.
        let channel_id = encrypted
            .channel_id
            .parse::<ChannelId>()
            .map_err(|_| ServiceError::Validation("Invalid channel ID".into()))?;
        sender_key_message_bound(&encrypted.ciphertext, &channel_id)?;
        let sender_address = ProtocolAddress::new(
            sender_id.to_string(),
            DeviceId::try_from(sender_device_id)
                .map_err(|_| ServiceError::Validation("Invalid ID".into()))?,
        );

        self.actor
            .decrypt_from_group(sender_address, encrypted.ciphertext.clone())
            .await
    }

    /// Serialized `DecryptionErrorMessage` for a group message we could not
    /// decrypt, addressed to the device that sent it.
    ///
    /// A sender-key DEM carries no ratchet key (libsignal `for_original`
    /// ignores the ciphertext for `SenderKey`), which is how the sender tells
    /// it apart from a 1:1 desync and resends the content instead of archiving
    /// a session. `sent_timestamp_ns` is the timestamp the SENDER stamped into
    /// the `GroupEncrypted` envelope — the value its resend lookup keys on —
    /// never the server receive time; carried as epoch millis like Signal's
    /// sent timestamp.
    pub fn group_decryption_error(
        ciphertext: &[u8],
        sent_timestamp_ns: u64,
        sender_device_id: u32,
    ) -> Result<Vec<u8>, ServiceError> {
        use libsignal_protocol::{CiphertextMessageType, DecryptionErrorMessage, Timestamp};
        DecryptionErrorMessage::for_original(
            ciphertext,
            CiphertextMessageType::SenderKey,
            Timestamp::from_epoch_millis(sent_timestamp_ns / 1_000_000),
            sender_device_id,
        )
        .map(|dem| dem.serialized().to_vec())
        .map_err(|e| ServiceError::Crypto(crate::error::CryptoError::Protocol(e.to_string())))
    }

    /// Check if we have a sender key for a channel.
    pub async fn has_sender_key(&self, channel_id: &ChannelId) -> Result<bool, ServiceError> {
        let our_address = self.get_our_address()?;
        self.actor.has_sender_key(*channel_id, our_address).await
    }

    /// Read-only inspection of our own live sender key for a channel.
    /// Returns `Ok(None)` without creating or persisting any key if absent.
    pub(crate) async fn inspect_own_sender_key(
        &self,
        channel_id: &ChannelId,
    ) -> Result<Option<super::OwnSenderKeyInfo>, ServiceError> {
        let our_address = self.get_our_address()?;
        self.actor
            .inspect_own_sender_key(*channel_id, our_address)
            .await
    }

    /// Rotate our sender key for a channel.
    pub async fn rotate_sender_key(
        &self,
        channel_id: &ChannelId,
    ) -> Result<SenderKeyDistribution, ServiceError> {
        self.drop_own_sender_key(channel_id).await?;
        self.create_sender_key(channel_id).await
    }

    /// Delete OUR sending key for a channel so the next send creates a fresh
    /// one. Only our own record: the keys other members sent us stay, because
    /// their chains did not rotate — deleting them (what a rotation used to do
    /// via `clear_channel_sender_keys`) made every peer's next message land on
    /// "missing sender key", and the SKDM they answer with starts at their
    /// CURRENT iteration, so everything they sent in between was lost for good.
    async fn drop_own_sender_key(&self, channel_id: &ChannelId) -> Result<(), ServiceError> {
        let our_address = self.get_our_address()?;
        self.clear_skdm_retry(channel_id);
        self.actor
            .drop_own_sender_key(*channel_id, our_address)
            .await
    }

    /// Clear all sender keys for a channel — ours and every member's. Only for
    /// leaving the channel; a rotation uses [`Self::rotate_sender_key`].
    pub async fn clear_channel_sender_keys(
        &self,
        channel_id: &ChannelId,
    ) -> Result<(), ServiceError> {
        self.clear_skdm_retry(channel_id);
        self.actor.clear_channel_sender_keys(*channel_id).await
    }

    // =========================================================================
    // Who holds our current sender key (Signal-Desktop `senderKeyInfo.memberDevices`)
    // =========================================================================
    //
    // A sender-key message is decryptable only by a member who processed an
    // SKDM at or before its iteration: libsignal builds the SKDM from the
    // CURRENT chain key (`create_sender_key_distribution_message`), so an SKDM
    // sent after message N can never unlock N. The only way a member reads
    // everything we send is to get the SKDM BEFORE the first message they are
    // meant to read — so we record who has it and top up the rest pre-send.
    //
    // Tracked per DEVICE, for every member and our own other devices alike,
    // as `(user, device, registration id)` — Signal-Desktop compares devices
    // on (serviceId, id, registrationId) (`sendToGroup.preload.ts`
    // `deviceComparator`), so a re-registered device under a reused id counts
    // as new. Stored as comma-separated `user.device.registration_id`; an
    // entry in any other shape is not recognized.

    const HOLDERS_PREFIX: &str = "sender_key_delivered:";

    pub(super) fn sender_key_holders_key(channel_id: &ChannelId) -> String {
        format!("{}{channel_id}", Self::HOLDERS_PREFIX)
    }

    /// Devices that have received an SKDM for our CURRENT sender key.
    pub fn sender_key_holders(
        &self,
        channel_id: &ChannelId,
    ) -> Result<std::collections::HashSet<SenderKeyHolder>, ServiceError> {
        Self::load_sender_key_holders(&self.settings_repo, channel_id)
    }

    fn load_sender_key_holders(
        settings: &SettingsRepository,
        channel_id: &ChannelId,
    ) -> Result<std::collections::HashSet<SenderKeyHolder>, ServiceError> {
        Ok(settings
            .get_string(&Self::sender_key_holders_key(channel_id))
            .map_err(ServiceError::Storage)?
            .map(|v| v.split(',').filter_map(parse_holder).collect())
            .unwrap_or_default())
    }

    /// A deposit can complete after rotation. Queue only the public identity
    /// of the chain, and check it in the same actor command as the write.
    /// Advancing the iteration alone leaves the delivery valid.
    pub async fn mark_sender_key_held_if_current(
        &self,
        channel_id: &ChannelId,
        distribution: &SenderKeyDistribution,
        user_id: &str,
        devices: &[(u32, u32)],
    ) -> Result<bool, ServiceError> {
        if devices.is_empty() || distribution.channel_id != channel_id.to_string() {
            return Ok(false);
        }
        let key = libsignal_protocol::SenderKeyDistributionMessage::try_from(
            distribution.distribution_message.as_slice(),
        )
        .map_err(invalid_distribution)?;
        if key.distribution_id().map_err(invalid_distribution)? != channel_id.0 {
            return Ok(false);
        }
        let our_address = self.get_our_address()?;
        self.actor
            .mark_sender_key_held_if_current(
                *channel_id,
                our_address,
                key.chain_id().map_err(invalid_distribution)?,
                *key.signing_key().map_err(invalid_distribution)?,
                user_id,
                devices,
            )
            .await
    }

    /// Seed the holder set directly in fixtures.
    #[cfg(any(test, feature = "testing"))]
    pub fn mark_sender_key_held(
        &self,
        channel_id: &ChannelId,
        user_id: &str,
        devices: &[(u32, u32)],
    ) -> Result<(), ServiceError> {
        Self::merge_sender_key_holders(&self.settings_repo, channel_id, user_id, devices)
    }

    /// Replace any entry for the same device under an old registration.
    pub(super) fn merge_sender_key_holders(
        settings: &SettingsRepository,
        channel_id: &ChannelId,
        user_id: &str,
        devices: &[(u32, u32)],
    ) -> Result<(), ServiceError> {
        if devices.is_empty() {
            return Ok(());
        }
        let mut holders = Self::load_sender_key_holders(settings, channel_id)?;
        holders.retain(|(u, d, _)| u != user_id || !devices.iter().any(|(device, _)| device == d));
        holders.extend(devices.iter().map(|&(d, r)| (user_id.to_string(), d, r)));
        let joined = holders
            .into_iter()
            .map(|(u, d, r)| format!("{u}.{d}.{r}"))
            .collect::<Vec<_>>()
            .join(",");
        settings
            .set_string(&Self::sender_key_holders_key(channel_id), &joined)
            .map_err(ServiceError::Storage)
    }

    fn clear_skdm_retry(&self, channel_id: &ChannelId) {
        self.skdm_retry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(channel, _), _| channel != channel_id);
    }

    /// `removed` devices of `user_id` are gone from the server (revoked or
    /// unlinked) but may still hold our current sender key. Every channel
    /// where one of them is a holder rotates before its next post, as a
    /// roster removal does.
    pub(crate) fn rotate_after_device_removal(
        &self,
        user_id: &str,
        removed: &[u32],
    ) -> Result<(), ServiceError> {
        if removed.is_empty() {
            return Ok(());
        }
        let prefix = Self::HOLDERS_PREFIX;
        let channels: Vec<String> = {
            let conn = self
                .settings_repo
                .database()
                .read_connection()
                .map_err(ServiceError::Storage)?;
            let mut stmt = conn
                .prepare("SELECT key FROM settings WHERE key LIKE ?1 || '%'")
                .map_err(|e| ServiceError::Storage(e.into()))?;
            let rows = stmt
                .query_map([prefix], |row| row.get::<_, String>(0))
                .map_err(|e| ServiceError::Storage(e.into()))?;
            rows.collect::<Result<_, _>>()
                .map_err(|e| ServiceError::Storage(e.into()))?
        };
        for key in channels {
            let Ok(channel_id) = key[prefix.len()..].parse::<ChannelId>() else {
                continue;
            };
            if self
                .sender_key_holders(&channel_id)?
                .iter()
                .any(|(u, d, _)| u == user_id && removed.contains(d))
            {
                tracing::info!(%channel_id, user_id, ?removed, "Removed device held our sender key: rotation required");
                self.mark_channel_for_rotation(&channel_id)?;
            }
        }
        Ok(())
    }

    /// `current` is every `(user, device, registration id)` a post to the
    /// channel addresses now (0: registration unknown). A holder of our
    /// current key outside it was removed or replaced: device ids are reused
    /// (server `devices.go`), so a relinked device under an old id with a new
    /// registration is a different install and does not count as the holder.
    /// Marks the channel for rotation (Signal-Desktop
    /// `removedFromMemberDevices`). Our own sending device is never a holder.
    pub(crate) fn rotate_if_holders_gone(
        &self,
        channel_id: &ChannelId,
        current: &std::collections::HashSet<(String, u32, u32)>,
    ) -> Result<bool, ServiceError> {
        let ours = self.get_our_address()?;
        let ours = (ours.name().to_owned(), u32::from(ours.device_id()));
        let gone: Vec<SenderKeyHolder> = self
            .sender_key_holders(channel_id)?
            .into_iter()
            .filter(|(user, device, registration)| {
                (user.clone(), *device) != ours
                    && !holder_present(current, user, *device, *registration)
            })
            .collect();
        if gone.is_empty() {
            return Ok(false);
        }
        tracing::info!(%channel_id, ?gone, "Sender-key holder no longer addressed: rotation required");
        self.mark_channel_for_rotation(channel_id)?;
        Ok(true)
    }

    /// Mark a channel as needing sender key rotation.
    pub fn mark_channel_for_rotation(&self, channel_id: &ChannelId) -> Result<(), ServiceError> {
        self.settings_repo
            .mark_sender_key_rotation(channel_id)
            .map_err(ServiceError::Storage)
    }

    /// Check if a channel needs sender key rotation and clear the flag.
    #[cfg(test)]
    pub(crate) fn check_and_clear_rotation_needed(
        &self,
        channel_id: &ChannelId,
    ) -> Result<bool, ServiceError> {
        let Some(mark) = self
            .settings_repo
            .sender_key_rotation(channel_id)
            .map_err(ServiceError::Storage)?
        else {
            return Ok(false);
        };
        self.settings_repo
            .clear_sender_key_rotation(channel_id, &mark)
            .map_err(ServiceError::Storage)?;
        Ok(true)
    }

    pub(crate) fn is_rotation_needed(&self, channel_id: &ChannelId) -> Result<bool, ServiceError> {
        Ok(self
            .settings_repo
            .sender_key_rotation(channel_id)
            .map_err(ServiceError::Storage)?
            .is_some())
    }

    /// Block message sending on a channel during sender key rotation.
    ///
    /// This MUST be set before a member removal (kick/ban) to prevent
    /// messages from being encrypted with the old key during the rotation
    /// window. The kicked/banned member still has the old key, so any
    /// messages encrypted with it would violate forward secrecy.
    pub fn block_channel_send(&self, channel_id: &ChannelId) -> Result<(), ServiceError> {
        let key = format!("sender_key_send_blocked:{}", channel_id);
        self.settings_repo
            .set_string(&key, "1")
            .map_err(ServiceError::Storage)
    }

    /// Unblock message sending on a channel after rotation + SKDM distribution.
    ///
    /// Call this ONLY after the new SKDM has been distributed to all
    /// remaining members, ensuring they can decrypt messages with the new key.
    pub fn unblock_channel_send(&self, channel_id: &ChannelId) -> Result<(), ServiceError> {
        let key = format!("sender_key_send_blocked:{}", channel_id);
        self.settings_repo
            .delete(&key)
            .map_err(ServiceError::Storage)?;
        Ok(())
    }

    /// Check if message sending is blocked on a channel due to pending rotation.
    pub fn is_channel_send_blocked(&self, channel_id: &ChannelId) -> Result<bool, ServiceError> {
        let key = format!("sender_key_send_blocked:{}", channel_id);
        Ok(self
            .settings_repo
            .get_string(&key)
            .map_err(ServiceError::Storage)?
            .map(|v| v == "1")
            .unwrap_or(false))
    }
}

/// One device holding our current sender key: `(user, device, registration id)`.
pub type SenderKeyHolder = (String, u32, u32);

/// A holder recorded without a registration id (0) is matched by device;
/// any other by device and registration id.
fn holder_present(
    current: &std::collections::HashSet<(String, u32, u32)>,
    user: &str,
    device: u32,
    registration: u32,
) -> bool {
    if registration == 0 {
        current.iter().any(|(u, d, _)| u == user && *d == device)
    } else {
        current.contains(&(user.to_owned(), device, registration))
    }
}

fn parse_holder(entry: &str) -> Option<SenderKeyHolder> {
    let mut parts = entry.rsplitn(3, '.');
    let registration_id = parts.next()?.parse().ok()?;
    let device = parts.next()?.parse().ok()?;
    let user = parts.next().filter(|u| !u.is_empty())?;
    Some((user.to_string(), device, registration_id))
}

/// A channel's sender-key distribution id is its UUID
/// (`actor/runtime.rs` CreateSenderKey / EncryptForGroup).
fn distribution_mismatch(found: uuid::Uuid, channel_id: &ChannelId) -> Result<(), ServiceError> {
    if found == channel_id.0 {
        Ok(())
    } else {
        Err(ServiceError::Validation(
            "sender-key distribution id does not match its channel".into(),
        ))
    }
}

/// Refuse a `SenderKeyMessage` whose embedded distribution id is not `channel_id`.
pub(crate) fn sender_key_message_bound(
    ciphertext: &[u8],
    channel_id: &ChannelId,
) -> Result<(), ServiceError> {
    let message = libsignal_protocol::SenderKeyMessage::try_from(ciphertext)
        .map_err(|e| ServiceError::Validation(format!("malformed sender-key message: {e}")))?;
    distribution_mismatch(message.distribution_id(), channel_id)
}

fn invalid_distribution(error: libsignal_protocol::SignalProtocolError) -> ServiceError {
    ServiceError::Validation(format!("malformed sender-key distribution: {error}"))
}

/// Refuse an SKDM whose embedded distribution id is not `channel_id`.
pub(crate) fn skdm_distribution_bound(
    skdm_bytes: &[u8],
    channel_id: &ChannelId,
) -> Result<(), ServiceError> {
    let skdm = libsignal_protocol::SenderKeyDistributionMessage::try_from(skdm_bytes)
        .map_err(invalid_distribution)?;
    let found = skdm.distribution_id().map_err(invalid_distribution)?;
    distribution_mismatch(found, channel_id)
}

#[cfg(test)]
mod distribution_binding_tests {
    use super::*;
    use libsignal_protocol::{
        InMemSenderKeyStore, create_sender_key_distribution_message, group_encrypt,
    };

    async fn skdm_and_message(distribution: uuid::Uuid) -> (Vec<u8>, Vec<u8>) {
        let mut rng = rand::rng();
        let mut store = InMemSenderKeyStore::new();
        let sender = ProtocolAddress::new("alice".into(), DeviceId::try_from(1u32).unwrap());
        let skdm =
            create_sender_key_distribution_message(&sender, distribution, &mut store, &mut rng)
                .await
                .unwrap();
        let message = group_encrypt(&mut store, &sender, distribution, b"hi", &mut rng)
            .await
            .unwrap();
        (skdm.serialized().to_vec(), message.serialized().to_vec())
    }

    /// A member of channel A encrypting under A's distribution and labelling
    /// the envelope B is refused before libsignal selects any key.
    #[tokio::test]
    async fn mismatched_distribution_id_is_refused() {
        let a = ChannelId::new();
        let b = ChannelId::new();
        let (skdm, message) = skdm_and_message(a.0).await;

        assert!(sender_key_message_bound(&message, &a).is_ok());
        assert!(skdm_distribution_bound(&skdm, &a).is_ok());
        assert!(matches!(
            sender_key_message_bound(&message, &b),
            Err(ServiceError::Validation(_))
        ));
        assert!(matches!(
            skdm_distribution_bound(&skdm, &b),
            Err(ServiceError::Validation(_))
        ));
        assert!(sender_key_message_bound(b"garbage", &a).is_err());
    }
}
