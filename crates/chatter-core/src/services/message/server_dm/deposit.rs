use super::*;
use crate::domain::verified_state::StateHash;

#[derive(Clone, Copy, PartialEq, Eq)]
enum AccessPolicy {
    FetchIfNeeded,
    AnonymousGroup,
}

fn sender_key_group_snapshot(
    content: Option<&chatter_proto::content_v1::Content>,
    group_id: Option<&[u8]>,
    policy: AccessPolicy,
) -> Result<Option<(ChannelId, StateHash)>, MessageError> {
    match content.and_then(|c| c.content.as_ref()) {
        Some(chatter_proto::content_v1::content::Content::SenderKey(key)) => {
            let snapshot = key
                .channel_id
                .parse::<ChannelId>()
                .ok()
                .zip(StateHash::try_from(key.state_hash.as_slice()).ok())
                .filter(|(channel, _)| Some(channel.as_bytes().as_slice()) == group_id);
            snapshot
                .map(Some)
                .ok_or(MessageError::ChannelSendEpochChanged)
        }
        _ if policy == AccessPolicy::AnonymousGroup => Err(MessageError::ChannelSendEpochChanged),
        _ => Ok(None),
    }
}

impl MessageService {
    /// Encrypt `plaintext` for every device of `recipient_id` and deposit
    /// all the ciphertexts in ONE `SendSealedMessage` (`SealedDelivery::
    /// AllDevices`), UAK-authorized: the server queues every device's copy or
    /// none. To our own user this device is left out; when it is our only
    /// device the server answers the empty send with nothing to deliver and
    /// the outcome is `delivered: 0` with no error.
    ///
    /// Returns how many devices were delivered to, and how many of those were
    /// delivered in the DEGRADED identified-sender mode — see [`DepositOutcome`].
    ///
    /// Shared by 1:1 DMs and by channel-member traffic (SKDMs, sender-key
    /// requests, control fanout — see `group.rs` / `core.rs`): both go to
    /// recipients who already know who we are, so they spend no anonymous
    /// mailbox token (OPEN-ITEMS §120).
    ///
    /// Signal's device-list reconciliation (Signal-Desktop
    /// `OutgoingMessage.doSendMessage`, 409 / 410): the request names the
    /// whole device set with registration ids, the server answers a set that
    /// is not the recipient's registered devices with the difference and
    /// queues nothing, and we then fix our sessions
    /// (`SignalService::reconcile_devices`) and send again, once, under the
    /// same message GUID. A second mismatch is a failed send. A device we
    /// cannot open a session with fails the send to this recipient, as in
    /// Signal-Desktop (`registerError` for the service id) — a typed error,
    /// never a silent partial delivery.
    pub(in crate::services::message) async fn deposit_sealed_to_all_devices(
        &self,
        auth_client: &mut AuthClient,
        message_client: &mut MessageClient,
        recipient_id: &str,
        plaintext: &[u8],
        group_id: Option<&[u8]>,
    ) -> DepositOutcome {
        self.deposit_sealed_to_all_devices_with_policy(
            auth_client,
            message_client,
            recipient_id,
            plaintext,
            group_id,
            AccessPolicy::FetchIfNeeded,
        )
        .await
    }

    pub(in crate::services::message) async fn deposit_private_channel_key(
        &self,
        auth_client: &mut AuthClient,
        message_client: &mut MessageClient,
        recipient_id: &str,
        plaintext: &[u8],
        channel_id: &ChannelId,
    ) -> DepositOutcome {
        self.deposit_sealed_to_all_devices_with_policy(
            auth_client,
            message_client,
            recipient_id,
            plaintext,
            Some(channel_id.as_bytes()),
            AccessPolicy::AnonymousGroup,
        )
        .await
    }

    async fn deposit_sealed_to_all_devices_with_policy(
        &self,
        auth_client: &mut AuthClient,
        message_client: &mut MessageClient,
        recipient_id: &str,
        plaintext: &[u8],
        group_id: Option<&[u8]>,
        policy: AccessPolicy,
    ) -> DepositOutcome {
        let content = chatter_proto::content_v1::Content::decode(plaintext).ok();
        let group = match sender_key_group_snapshot(content.as_ref(), group_id, policy) {
            Ok(group) => group,
            Err(error) => {
                return DepositOutcome {
                    error: Some(error),
                    ..Default::default()
                };
            }
        };
        let client_request_id = super::super::dm_outbox::request_id()
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let mismatch = match self
            .deposit_sealed_to_session_devices(
                auth_client,
                message_client,
                recipient_id,
                plaintext,
                content.as_ref(),
                group_id,
                group,
                &client_request_id,
                policy,
            )
            .await
        {
            Ok(outcome) => return outcome,
            Err(mismatch) => mismatch,
        };
        tracing::info!(
            recipient = recipient_id,
            %mismatch,
            "Sealed send: recipient's devices changed — reconciling sessions and retrying once"
        );
        let crate::error::NetworkError::MismatchedDevices {
            missing,
            extra,
            stale,
        } = &mismatch
        else {
            return DepositOutcome {
                error: Some(MessageError::Network(mismatch)),
                ..Default::default()
            };
        };
        // Check eligibility before spending repair budget or fetching prekeys.
        if let Some((channel, hash)) = group
            && let Err(error) = self.check_group_target(&channel, &hash, recipient_id)
        {
            return DepositOutcome {
                error: Some(error),
                ..Default::default()
            };
        }
        let reconciled = match policy {
            AccessPolicy::FetchIfNeeded => {
                self.signal_service
                    .reconcile_devices(auth_client, recipient_id, missing, extra, stale)
                    .await
            }
            AccessPolicy::AnonymousGroup => {
                match super::super::group_send::charge_private_repairs(
                    missing.len() + extra.len() + stale.len(),
                ) {
                    Ok(()) => {
                        self.reconcile_private_post_devices(
                            recipient_id,
                            &chatter_proto::chat_v1::MismatchedDevices {
                                missing_devices: missing.clone(),
                                extra_devices: extra.clone(),
                                stale_devices: stale.clone(),
                            },
                        )
                        .await
                    }
                    Err(error) => Err(error.into()),
                }
            }
        };
        if let Err(e) = reconciled {
            let rate_limited = matches!(
                e,
                crate::error::service_error::ServiceError::Network(
                    crate::error::NetworkError::RateLimited
                )
            );
            tracing::warn!(
                recipient = recipient_id,
                error = %e,
                rate_limited,
                "Sealed send: could not reconcile the recipient's devices"
            );
            return DepositOutcome {
                error: Some(MessageError::from_signal_send(e, "device reconciliation")),
                ..Default::default()
            };
        }
        match self
            .deposit_sealed_to_session_devices(
                auth_client,
                message_client,
                recipient_id,
                plaintext,
                content.as_ref(),
                group_id,
                group,
                &client_request_id,
                policy,
            )
            .await
        {
            Ok(outcome) => outcome,
            Err(mismatch) => {
                tracing::warn!(
                    recipient = recipient_id,
                    %mismatch,
                    "Sealed send: devices still mismatched after reconciling — not sent"
                );
                DepositOutcome {
                    error: Some(MessageError::Network(mismatch)),
                    ..Default::default()
                }
            }
        }
    }

    /// One attempt of [`Self::deposit_sealed_to_all_devices`]. `Err` is the
    /// server's `NetworkError::MismatchedDevices`: nothing was queued.
    #[allow(clippy::too_many_arguments)]
    async fn deposit_sealed_to_session_devices(
        &self,
        auth_client: &mut AuthClient,
        message_client: &mut MessageClient,
        recipient_id: &str,
        plaintext: &[u8],
        content: Option<&chatter_proto::content_v1::Content>,
        group_id: Option<&[u8]>,
        group: Option<(ChannelId, StateHash)>,
        client_request_id: &str,
        policy: AccessPolicy,
    ) -> Result<DepositOutcome, crate::error::NetworkError> {
        // Validate eligibility before fetching prekeys or advancing ratchets.
        if let Some((channel, hash)) = group
            && let Err(error) = self.check_group_target(&channel, &hash, recipient_id)
        {
            return Ok(DepositOutcome {
                error: Some(error),
                ..Default::default()
            });
        }
        // Ordinary self-sync uses the account path. Private sender-key
        // fanout applies the same anonymous policy to the whole roster.
        let is_self = self
            .current_user_id()
            .is_ok_and(|me| me.to_string() == recipient_id);
        let has_profile_key = recipient_id
            .parse::<UserId>()
            .ok()
            .and_then(|peer| {
                let me = self.settings_repo.current_user_id().ok()?;
                self.user_repo
                    .get_friend_profile_key(&me, &peer)
                    .ok()
                    .flatten()
            })
            .is_some();

        let encrypted = match policy {
            AccessPolicy::FetchIfNeeded => {
                self.signal_service
                    .encrypt_message_all_devices_bounded_with_access_policy(
                        auth_client,
                        recipient_id,
                        plaintext,
                        !is_self && !has_profile_key,
                        group_id,
                    )
                    .await
            }
            AccessPolicy::AnonymousGroup => self
                .signal_service
                .encrypt_group_distribution(recipient_id, plaintext, group_id)
                .await
                .map(|sealed| (sealed, false)),
        };
        let (sealed, unrestricted) = match encrypted {
            Ok(c) => c,
            Err(e) => {
                let rate_limited = matches!(
                    e,
                    crate::error::service_error::ServiceError::Network(
                        crate::error::NetworkError::RateLimited
                    )
                );
                tracing::warn!(
                    recipient = recipient_id,
                    error = %e,
                    rate_limited,
                    "Sealed DM: failed to encrypt for recipient's devices"
                );
                return Ok(DepositOutcome {
                    error: Some(MessageError::from_signal_send(e, "device encryption")),
                    ..Default::default()
                });
            }
        };
        let sealed_only = content.is_some_and(super::is_sealed_only_content);
        if let (Ok(peer), Some(content)) = (recipient_id.parse::<UserId>(), content) {
            self.snapshot_dm_content_targets(
                peer,
                content,
                &sealed.keys().copied().collect::<Vec<_>>(),
            )
            .map_err(|error| {
                crate::error::NetworkError::ServerError(format!("persist receipt targets: {error}"))
            })?;
        }
        // Each device under the registration id of the session that
        // encrypted to it — never 0, which the server reads as stale.
        let registration_ids: std::collections::HashMap<u32, u32> = sealed
            .iter()
            .map(|(&device_id, s)| (device_id, s.registration_id))
            .collect();
        let timestamp = crate::util::time::TimestampNanos::now_anonymized().as_u64();
        let server_key_id = self.signal_service.get_server_key_id();
        let mut messages: Vec<SealedDeviceMessage> = sealed
            .into_iter()
            .map(|(device_id, s)| SealedDeviceMessage {
                device_id,
                registration_id: s.registration_id,
                sealed_message: Some(SealedSenderMessage {
                    sealed_body: s.ciphertext,
                    server_key_id,
                    timestamp,
                }),
            })
            .collect();
        messages.sort_by_key(|m| m.device_id);

        let recipient_uak = if is_self || policy == AccessPolicy::AnonymousGroup {
            None
        } else {
            self.sealed_access_key(recipient_id, unrestricted)
        };

        // DEGRADATION, not a normal path: we hold no profile key for this
        // recipient and they do not accept sealed sender from anyone. We can
        // still deliver — but only over Basic auth, which makes the server
        // stamp our user id into `device_messages.source_user_id` and defeats
        // sealed sender entirely. Logged loudly and per-recipient on purpose:
        // a silent fallback here would report "sealed DM sent" while shipping
        // the exact opposite.
        let identified = policy == AccessPolicy::FetchIfNeeded
            && recipient_uak.is_none()
            && !is_self
            && !sealed_only
            && !self.shield_mode.load(std::sync::atomic::Ordering::Acquire);
        if identified {
            tracing::warn!(
                recipient = recipient_id,
                reason = "no profile key held for the recipient to derive their UAK",
                "SEALED SENDER DEGRADED: falling back to identified (Basic auth) \
                 delivery — the server WILL record us as the sender of this message"
            );
        }

        let sent = match policy {
            AccessPolicy::FetchIfNeeded => {
                self.send_sealed_batch(
                    message_client,
                    recipient_id,
                    messages,
                    SealedDelivery::AllDevices,
                    recipient_uak.as_ref(),
                    sealed_only,
                    client_request_id,
                    group,
                )
                .await
            }
            AccessPolicy::AnonymousGroup => {
                let Some((channel, hash)) = group else {
                    return Ok(DepositOutcome {
                        error: Some(MessageError::ChannelSendEpochChanged),
                        ..Default::default()
                    });
                };
                // Recheck after encrypting immediately before the RPC.
                if let Err(error) = self.check_group_target(&channel, &hash, recipient_id) {
                    return Ok(DepositOutcome {
                        error: Some(error),
                        ..Default::default()
                    });
                }
                self.send_private_distribution(recipient_id, messages, client_request_id)
                    .await
                    .map_err(MessageError::Network)
            }
        };
        let response = match sent {
            Ok(r) => r,
            Err(MessageError::Network(
                e @ crate::error::NetworkError::MismatchedDevices { .. },
            )) => {
                return Err(e);
            }
            Err(error) => {
                tracing::warn!(recipient = recipient_id, %error, "Sealed send: deposit failed, no device reached");
                return Ok(DepositOutcome {
                    error: Some(error),
                    ..Default::default()
                });
            }
        };
        let mut outcome = DepositOutcome::delivered(&response);
        if identified {
            outcome.degraded = outcome.delivered;
        }
        outcome.registration_ids = registration_ids;
        Ok(outcome)
    }

    /// The `Unidentified-Access-Key` to seal a deposit to `recipient_id` with,
    /// as Signal's `UnidentifiedAccessUtil` picks it: derived from the profile
    /// key they shared with us; else, when they accept sealed sender from
    /// anyone, random bytes the server does not check; else `None` (deliver
    /// identified). The server never serves a UAK — holding the profile key is
    /// what authorizes a sealed sender.
    pub(in crate::services::message) fn sealed_access_key(
        &self,
        recipient_id: &str,
        unrestricted: bool,
    ) -> Option<[u8; 16]> {
        let profile_key = recipient_id.parse::<UserId>().ok().and_then(|peer| {
            let me = self.settings_repo.current_user_id().ok()?;
            self.user_repo
                .get_friend_profile_key(&me, &peer)
                .ok()
                .flatten()
        });
        pick_sealed_access_key(profile_key.as_ref(), unrestricted)
    }

    /// Deposit ciphertexts the caller encrypted for devices it chose itself
    /// (a resend to a message's original devices, a NullMessage after a
    /// reset, own-device sync in Shield) in ONE `SendSealedMessage`
    /// (`SealedDelivery::NamedDevices`): UAK-authorized on the anonymous
    /// channel with `uak`, identified on `message_client` without one (never
    /// in Shield, never after the server rejects the UAK — see
    /// [`Self::send_sealed_batch`]). The server checks only that each named device
    /// is registered; one that is not (retired by Log Out / unlink) gets its
    /// session archived and the rest are sent again, once.
    pub(in crate::services::message) async fn deposit_sealed_ciphertexts(
        &self,
        message_client: &mut MessageClient,
        recipient_id: &str,
        ciphertexts: std::collections::HashMap<u32, Vec<u8>>,
        uak: Option<&[u8; 16]>,
        sealed_only: bool,
    ) -> DepositOutcome {
        let timestamp = crate::util::time::TimestampNanos::now_anonymized().as_u64();
        let server_key_id = self.signal_service.get_server_key_id();
        let mut messages: Vec<SealedDeviceMessage> = ciphertexts
            .into_iter()
            .map(|(device_id, sealed_body)| SealedDeviceMessage {
                device_id,
                registration_id: 0,
                sealed_message: Some(SealedSenderMessage {
                    sealed_body,
                    server_key_id,
                    timestamp,
                }),
            })
            .collect();
        messages.sort_by_key(|m| m.device_id);
        let client_request_id = super::super::dm_outbox::request_id()
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

        // Only a deposit without a UAK goes identified; a rejected one fails.
        let identified = uak.is_none()
            && !sealed_only
            && !self
                .current_user_id()
                .is_ok_and(|me| me.to_string() == recipient_id)
            && !self.shield_mode.load(std::sync::atomic::Ordering::Acquire);
        let mut error = None;
        for _attempt in 0..2 {
            if messages.is_empty() {
                break;
            }
            match self
                .send_sealed_batch(
                    message_client,
                    recipient_id,
                    messages.clone(),
                    SealedDelivery::NamedDevices,
                    uak,
                    sealed_only,
                    &client_request_id,
                    None,
                )
                .await
            {
                Ok(response) => {
                    let mut outcome = DepositOutcome::delivered(&response);
                    if identified {
                        outcome.degraded = outcome.delivered;
                    }
                    outcome.error = error;
                    return outcome;
                }
                // The server no longer knows these devices (retired by Log
                // Out / unlink). Signal's 410 handling: archive the session
                // so we stop encrypting to it, and send to the rest.
                Err(MessageError::Network(e)) if e.is_unknown_destination_device() => {
                    let crate::error::NetworkError::MismatchedDevices { extra, .. } = &e else {
                        unreachable!()
                    };
                    for &device_id in extra {
                        tracing::info!(
                            recipient = recipient_id,
                            device_id,
                            "Sealed send: device retired on server — archiving its session"
                        );
                        if let Err(e) = self
                            .signal_service
                            .actor
                            .archive_session_for_resend(recipient_id.to_string(), device_id, None)
                            .await
                        {
                            tracing::warn!(
                                recipient = recipient_id,
                                device_id,
                                error = %e,
                                "Failed to archive session for retired device"
                            );
                        }
                    }
                    messages.retain(|m| !extra.contains(&m.device_id));
                    record_deposit_error(&mut error, MessageError::Network(e));
                }
                Err(e) => {
                    tracing::warn!(
                        recipient = recipient_id,
                        error = %e,
                        "Sealed send: deposit to the named devices failed"
                    );
                    record_deposit_error(&mut error, e);
                    break;
                }
            }
        }
        DepositOutcome {
            error,
            ..Default::default()
        }
    }

    /// A private SKDM always uses the same authentication and device-set
    /// policy, including the posting account's own deposit.
    async fn send_private_distribution(
        &self,
        recipient_id: &str,
        messages: Vec<SealedDeviceMessage>,
        request_id: &str,
    ) -> Result<SendSealedMessageResponse, crate::error::NetworkError> {
        use crate::error::NetworkError;

        crate::state::send_session::check_send_session()
            .map_err(|error| NetworkError::InvalidRequest(error.to_string()))?;
        let channel = super::super::group_send::private_post_channel_id()?;
        let mut client = self.grpc_pool.private_post_client(channel);
        let token = super::super::group_send::claim_private_post_credential(&self.token_manager)?;
        client
            .send_with_anonymous_credential(
                request_id,
                recipient_id,
                messages,
                SealedDelivery::AllDevices,
                0,
                &token.public_key,
                &token.signature,
            )
            .await
    }

    /// One `SendSealedMessage`: with `uak` on the anonymous channel (no
    /// `authorization` header — `message_client` is interceptor-wrapped and
    /// would attach Basic auth next to the UAK, which the server rejects as
    /// multiple auth methods), or identified on `message_client` when there
    /// is no UAK at all and the send may be identified.
    ///
    /// A UAK the server rejects never falls back to Basic auth: that is the
    /// server learning the sender of a message we meant to seal. Our copy of
    /// the recipient's profile key is stale (they rotated it); a newer one
    /// may have arrived since `uak` was derived (a queued envelope stores
    /// the UAK it was sealed with), so the UAK is derived again from the
    /// stored key and the send retried sealed, once. Otherwise the send fails
    /// with [`NetworkError::SealedAccessUnavailable`]: a queued DM waits for
    /// the peer's next message to bring the new key, a receipt is dropped.
    ///
    /// With no UAK, `sealed_only` content (receipts, typing, call hangups,
    /// NullMessages, decryption-error reports, resends) fails the same way
    /// instead of going identified. In Shield a deposit without a UAK is
    /// authorized by a single-use blind mailbox credential instead, so it is
    /// never identified either. Deposits to our own account are identified by
    /// design (own-device sync).
    ///
    /// Friend DMs are sealed even though the server already stores the
    /// friendship: a static friendship graph is not a behavioural delivery
    /// log. Knowing "A and B are friends" is a fact B chose to publish to the
    /// server; knowing "A sent B a message at 14:03, then three more by
    /// 14:05" is a timing-and-frequency record neither of them agreed to.
    /// Signal seals to known contacts for exactly this reason, and so do we.
    ///
    /// [`NetworkError::SealedAccessUnavailable`]: crate::error::NetworkError::SealedAccessUnavailable
    #[allow(clippy::too_many_arguments)]
    pub(in crate::services::message) async fn send_sealed_batch(
        &self,
        message_client: &mut MessageClient,
        recipient_id: &str,
        messages: Vec<SealedDeviceMessage>,
        delivery: SealedDelivery,
        uak: Option<&[u8; 16]>,
        sealed_only: bool,
        client_request_id: &str,
        group: Option<(ChannelId, StateHash)>,
    ) -> Result<SendSealedMessageResponse, MessageError> {
        use crate::error::NetworkError;

        crate::state::send_session::check_send_session()
            .map_err(|error| NetworkError::InvalidRequest(error.to_string()))?;
        // A queued DM stores these exact envelopes before the first byte goes.
        super::super::dm_outbox::retain_request(
            recipient_id,
            &messages,
            delivery,
            uak,
            client_request_id,
        )
        .map_err(|error| NetworkError::ServerError(error.to_string()))?;
        // Shield turned on during a queued DM's attempt: this transport names
        // the recipient, so the stored envelope waits instead.
        let check_delivery = || -> Result<(), MessageError> {
            if let Some((channel, hash)) = &group {
                self.check_group_target(channel, hash, recipient_id)?;
            }
            if super::super::dm_outbox::request_id().is_some()
                && self.shield_mode.load(std::sync::atomic::Ordering::Acquire)
            {
                return Err(NetworkError::Unavailable.into());
            }
            Ok(())
        };
        check_delivery()?;
        let Some(&first) = uak else {
            let is_self = self
                .current_user_id()
                .is_ok_and(|me| me.to_string() == recipient_id);
            if !is_self && self.shield_mode.load(std::sync::atomic::Ordering::Acquire) {
                // Shield: authorize with a single-use blind mailbox credential,
                // as private posts do (`send_private_distribution`), so an
                // SKDM, resend or repair to a member whose profile key we
                // lack still reaches them without naming us.
                let token = self.token_manager.claim_budgeted_credential(
                    super::super::group_send::RESERVED_MAILBOX_CREDENTIALS,
                    |_| Ok(()),
                )?;
                return Ok(self
                    .grpc_pool
                    .anonymous_message_client()
                    .send_with_anonymous_credential(
                        client_request_id,
                        recipient_id,
                        messages,
                        delivery,
                        0,
                        &token.public_key,
                        &token.signature,
                    )
                    .await?);
            }
            if !is_self && sealed_only {
                tracing::info!(
                    recipient = recipient_id,
                    "Sealed send: no UAK for the recipient; identified delivery refused"
                );
                return Err(NetworkError::SealedAccessUnavailable.into());
            }
            return Ok(message_client
                .send_sealed_messages(recipient_id, messages, delivery, client_request_id)
                .await?);
        };
        let mut uak = first;
        loop {
            match self
                .grpc_pool
                .anonymous_message_client()
                .send_sealed_messages_with_uak(
                    recipient_id,
                    messages.clone(),
                    delivery,
                    client_request_id,
                    &uak,
                )
                .await
            {
                Err(e) if e.is_auth_error() => match self.sealed_access_key(recipient_id, false) {
                    Some(fresh) if uak == first && fresh != uak => {
                        tracing::info!(
                            recipient = recipient_id,
                            "Sealed send: UAK rejected; retrying with the newer stored profile key"
                        );
                        uak = fresh;
                        crate::state::send_session::check_send_session()
                            .map_err(|error| NetworkError::InvalidRequest(error.to_string()))?;
                        check_delivery()?;
                    }
                    _ => {
                        tracing::warn!(
                            recipient = recipient_id,
                            "Sealed send: UAK from our stored profile key rejected; \
                                 not delivered (identified fallback refused)"
                        );
                        return Err(NetworkError::SealedAccessUnavailable.into());
                    }
                },
                other => return Ok(other?),
            }
        }
    }
}

// If any destination failed transiently, a retry can still make progress.
pub(in crate::services::message) fn record_deposit_error(
    current: &mut Option<MessageError>,
    error: MessageError,
) {
    if current.is_none() || error.permanent_send_failure_reason().is_none() {
        *current = Some(error);
    }
}

/// See [`MessageService::sealed_access_key`].
pub(super) fn pick_sealed_access_key(
    profile_key: Option<&[u8; 32]>,
    unrestricted: bool,
) -> Option<[u8; 16]> {
    match profile_key {
        Some(pk) => Some(crate::crypto::derive_uak(pk)),
        None if unrestricted => {
            let mut key = [0u8; 16];
            rand::RngCore::fill_bytes(&mut rand::rngs::OsRng.unwrap_err(), &mut key);
            Some(key)
        }
        None => None,
    }
}

/// Result of depositing one sealed DM to a recipient's devices.
///
/// `degraded` is tracked separately from `delivered` so a caller can never read
/// "it worked" without also being able to see that the sender was exposed to the
/// server on some of those deliveries.
#[derive(Debug, Default)]
pub(in crate::services::message) struct DepositOutcome {
    /// Devices the message actually reached.
    pub(in crate::services::message) delivered: usize,
    /// Preserve the typed failure when no device received the message.
    pub(in crate::services::message) error: Option<MessageError>,
    /// Of those, how many were sent identified (Basic auth) because no UAK was
    /// available — i.e. sealed sender did NOT engage and the server recorded us.
    pub(in crate::services::message) degraded: usize,
    /// `(device, server timestamp in epoch nanos)` of each deposit: the
    /// timestamp that device's inbox hands it the envelope under.
    pub(in crate::services::message) deposits: Vec<(u32, u64)>,
    /// Registration id of the session each device was encrypted with, for
    /// a deposit that named its device set
    /// ([`MessageService::deposit_sealed_to_all_devices`]); empty otherwise.
    pub(in crate::services::message) registration_ids: std::collections::HashMap<u32, u32>,
}

impl DepositOutcome {
    /// The devices a successful `SendSealedMessage` queued for, each under
    /// the response's server timestamp.
    pub(super) fn delivered(response: &SendSealedMessageResponse) -> Self {
        DepositOutcome {
            delivered: response.delivered_to_devices.len(),
            deposits: response
                .delivered_to_devices
                .iter()
                .map(|&device_id| (device_id, response.server_timestamp))
                .collect(),
            ..Default::default()
        }
    }
}
