use super::*;

impl MessageService {
    /// Whether to send a `SenderKeyRequest` for `(channel, sender, device)` now.
    ///
    /// One outstanding request per key, with exponential backoff: a history
    /// sync that parks twenty of one sender's messages used to fire twenty
    /// requests (and twenty prekey fetches, which tripped the server's per-target
    /// fetch limiter), and the sender answered every one. The gate is lifted
    /// when that key's SKDM arrives (`retry_pending_group_decrypts`).
    pub fn should_request_sender_key(
        &self,
        channel_id: ChannelId,
        sender_id: UserId,
        device_id: u32,
    ) -> bool {
        self.is_public_channel(&channel_id)
            && sender_key_request_due(
                &mut self.sender_key_requests.lock(),
                (channel_id, sender_id, device_id),
                std::time::Instant::now(),
            )
    }

    /// Queue a group-encrypted proto whose sender key isn't stored yet.
    ///
    /// Call site: inbox stream decrypt fails with "no sender key" → enqueue
    /// here, then fire a `SenderKeyRequest`. The matching
    /// `SenderKeyReceived` event on the bus should trigger
    /// [`retry_pending_group_decrypts`].
    pub fn defer_pending_group_decrypt(
        &self,
        channel_id: ChannelId,
        sender_id: UserId,
        device_id: u32,
        proto_msg: chatter_proto::chat_v1::Message,
    ) {
        // Bound the buffer so an SKDM that never arrives (kicked sender, lost
        // device, malicious peer) can't leak memory. Each message waits
        // PENDING_GROUP_DECRYPT_TTL for its SKDM, then is handed to
        // `expire_pending_group_decrypt` (which asks the sender to resend it);
        // the whole map is capped at MAX_PENDING entries — oldest-first
        // eviction.
        const MAX_PENDING: usize = 512;
        let now = std::time::Instant::now();
        let message_id = proto_msg.id.clone();

        let mut guard = self.pending_group_decrypts.lock();
        let Some(owner) = self
            .receive_auth
            .get()
            .and_then(|auth| auth.get().current_user_id)
        else {
            return;
        };

        // A history sync can hand us the same message more than once. Park it
        // once: a second copy would decrypt as libsignal's DuplicatedMessage
        // after the first consumed the message key.
        let parked = guard.entry((channel_id, sender_id, device_id)).or_default();
        if parked
            .iter()
            .any(|(_, m, _)| m.id == proto_msg.id && m.content == proto_msg.content)
        {
            return;
        }
        parked.push((now, proto_msg, owner));

        // Enforce the global cap by evicting the globally-oldest parked message
        // until back within budget.
        let mut evicted = Vec::new();
        let mut total: usize = guard.values().map(|v| v.len()).sum();
        while total > MAX_PENDING {
            let oldest_key = guard
                .iter()
                .filter(|(_, v)| !v.is_empty())
                .min_by_key(|(_, v)| v[0].0)
                .map(|(k, _)| *k);
            match oldest_key {
                Some(k) => {
                    if let Some(v) = guard.get_mut(&k) {
                        evicted.push((k, v.remove(0).1));
                        total -= 1;
                    }
                }
                None => break,
            }
        }
        guard.retain(|_, msgs| !msgs.is_empty());
        drop(guard);

        // An evicted message is not lost silently: its sender is asked to
        // resend it, exactly as when its wait runs out. Channel messages are
        // resendable (the sender keeps them 24h), which is where Signal-Desktop
        // sends a DecryptionErrorMessage rather than recording a delivery
        // issue (`handleRetry.ts`: `ContentHint.RESENDABLE`). Rate-limited per
        // sender so one flooding member cannot turn the cap into a DEM storm.
        let now = std::time::Instant::now();
        for ((channel_id, sender_id, device_id), proto_msg) in evicted {
            if !eviction_resend_due(&mut self.eviction_resends.lock(), sender_id, now) {
                tracing::warn!(%channel_id, %sender_id, device_id, message_id = %proto_msg.id,
                    "Parked group message evicted over the cap and the sender's resend budget; dropped");
                continue;
            }
            let svc = self.clone();
            self.spawn_protocol_retry(async move {
                svc.resend_parked(channel_id, sender_id, device_id, proto_msg)
                    .await;
            });
        }

        self.schedule_group_expiry(channel_id, sender_id, device_id, message_id, now);
    }

    // A same-account login restores the original deadlines, including overdue requests.
    pub(crate) fn resume_protocol_retries(&self, owner: UserId) {
        let mut pending = self.pending_group_decrypts.lock();
        {
            let mut retries = self.protocol_retries.lock();
            if retries.is_some() {
                return;
            }
            *retries = Some(tokio::task::JoinSet::new());
        }
        pending.retain(|_, messages| {
            messages.retain(|(_, _, user)| *user == owner);
            !messages.is_empty()
        });
        for (&(channel, sender, device), messages) in pending.iter() {
            for (at, msg, _) in messages {
                self.schedule_group_expiry(channel, sender, device, msg.id.clone(), *at);
            }
        }
    }

    fn schedule_group_expiry(
        &self,
        channel_id: ChannelId,
        sender_id: UserId,
        device_id: u32,
        message_id: String,
        at: std::time::Instant,
    ) {
        let svc = self.clone();
        self.spawn_protocol_retry(async move {
            tokio::time::sleep_until((at + PENDING_GROUP_DECRYPT_TTL).into()).await;
            svc.expire_pending_group_decrypt(channel_id, sender_id, device_id, &message_id)
                .await;
        });
    }

    /// A parked message whose SKDM did not arrive within
    /// [`PENDING_GROUP_DECRYPT_TTL`]: stop waiting and ask its sender to resend
    /// it pairwise, as for a message the SKDM could not open. Dropping it here
    /// silently lost it for good when the SKDM came late. A no-op when the
    /// SKDM already drained it (`retry_pending_group_decrypts`).
    pub(crate) async fn expire_pending_group_decrypt(
        &self,
        channel_id: ChannelId,
        sender_id: UserId,
        device_id: u32,
        message_id: &str,
    ) {
        let expired = {
            let mut guard = self.pending_group_decrypts.lock();
            let key = (channel_id, sender_id, device_id);
            let Some(parked) = guard.get_mut(&key) else {
                return;
            };
            let (expired, kept): (Vec<_>, Vec<_>) = std::mem::take(parked)
                .into_iter()
                .partition(|(_, m, _)| m.id == message_id);
            *parked = kept;
            if parked.is_empty() {
                guard.remove(&key);
            }
            expired
        };
        let Some((_, proto_msg, _)) = expired.into_iter().next() else {
            return;
        };
        tracing::info!(%channel_id, %sender_id, device_id, %message_id,
            "Sender key never arrived for a parked message; requesting a resend");
        self.resend_parked(channel_id, sender_id, device_id, proto_msg)
            .await;
    }

    /// Hand a parked (still sender-key encrypted) message that left the queue
    /// undecrypted to [`Self::request_group_resend`].
    async fn resend_parked(
        &self,
        channel_id: ChannelId,
        sender_id: UserId,
        device_id: u32,
        proto_msg: chatter_proto::chat_v1::Message,
    ) {
        use chatter_proto::chat_v1::message::content::Type;
        use chatter_proto::content_v1::GroupEncrypted;
        use prost::Message as _;

        let Some(Type::Encrypted(enc)) = proto_msg.content.as_ref().and_then(|c| c.r#type.as_ref())
        else {
            return;
        };
        let Ok(group_encrypted) = GroupEncrypted::decode(enc.ciphertext.as_slice()) else {
            return;
        };
        self.request_group_resend(
            channel_id,
            sender_id,
            device_id,
            &proto_msg,
            &group_encrypted.ciphertext,
        )
        .await;
    }

    /// Drain deferred group messages for `(channel, sender, device)` and
    /// re-run decrypt using the now-stored sender key. Successes emit
    /// `DomainEvent::MessageReceived`; permanent failures are dropped.
    pub async fn retry_pending_group_decrypts(
        &self,
        channel_id: ChannelId,
        sender_id: UserId,
        device_id: u32,
    ) {
        use crate::events::DomainEvent;
        use crate::services::message::conversion::proto_to_domain_message_with_sender;
        use chatter_proto::chat_v1;
        use chatter_proto::content_v1::GroupEncrypted;

        let Ok(session) = self.receive_session() else {
            return;
        };
        // An SKDM reply is not proof that it supplied a missing historical key.
        // Keep request backoff until a parked message is durably persisted.

        let pending: Vec<chat_v1::Message> = {
            let mut guard = self.pending_group_decrypts.lock();
            guard
                .remove(&(channel_id, sender_id, device_id))
                .unwrap_or_default()
                .into_iter()
                .map(|(_parked_at, msg, _)| msg)
                .collect()
        };

        let has_pending = !pending.is_empty();
        let messages = self.clone();
        let admitted = session.clone();
        let membership = self
            .database
            .run_blocking(move || {
                admitted.check()?;
                messages.sync_channel_state_if_behind_received(&channel_id, &admitted)?;
                Ok(!has_pending
                    || messages
                        .group_gate()
                        .admits_content(&channel_id, &sender_id))
            })
            .await;
        if session.check().is_err() {
            return;
        }
        if pending.is_empty() {
            return;
        }
        match membership {
            Ok(true) => {}
            Ok(false) => {
                tracing::warn!(%channel_id, %sender_id, "Dropping parked group messages: sender is no longer a verified member");
                return;
            }
            Err(_) => {
                for proto in pending {
                    self.defer_pending_group_decrypt(channel_id, sender_id, device_id, proto);
                }
                return;
            }
        }

        tracing::info!(
            channel_id = %channel_id,
            sender_id = %sender_id,
            device_id,
            count = pending.len(),
            "Retrying deferred group-encrypted messages after SKDM arrival"
        );

        for proto_msg in pending {
            if session.check().is_err() {
                return;
            }
            let messages = self.clone();
            let metadata = super::super::channel_inbound::prepare::preflight_metadata(&proto_msg);
            match self
                .database
                .run_blocking(move || {
                    super::super::channel_inbound::ChannelInbound::drop_blocked_sender(
                        &messages, &metadata, channel_id,
                    )
                })
                .await
            {
                Ok(true) => continue,
                Ok(false) => {}
                Err(error) => {
                    tracing::warn!(%channel_id, %sender_id, %error,
                        "Failed to check blocked deferred channel sender");
                    self.defer_pending_group_decrypt(channel_id, sender_id, device_id, proto_msg);
                    continue;
                }
            }
            let Some(chat_v1::message::content::Type::Encrypted(enc)) =
                proto_msg.content.as_ref().and_then(|c| c.r#type.as_ref())
            else {
                continue;
            };
            use prost::Message as _;
            let group_encrypted = match GroupEncrypted::decode(enc.ciphertext.as_slice()) {
                Ok(ge) => ge,
                Err(e) => {
                    tracing::warn!(error = %e, "Retry: failed to decode GroupEncrypted");
                    continue;
                }
            };
            // Bound to the channel whose membership was checked above;
            // `decrypt_from_group` binds the distribution id to this field.
            if group_encrypted.channel_id.parse::<ChannelId>().ok() != Some(channel_id) {
                tracing::warn!(%channel_id, "Retry: GroupEncrypted names another channel; dropping");
                continue;
            }
            match self
                .signal_service
                .decrypt_from_group(&sender_id, device_id, &group_encrypted)
                .await
            {
                Ok(plaintext) => {
                    // The sender-key plaintext is a `content_v1::Content`
                    // wrapping a `DataMessage` (see message/core.rs send path
                    // and the streaming decrypt in client/channels.rs) — NOT a
                    // `chat_v1::message::Content`. Decoding it as the wire
                    // Content silently yielded r#type=None and dropped every
                    // healed message; mirror the stream path exactly instead.
                    let dm = match chatter_proto::protovalidate::decode_inbound_content(
                        plaintext.as_slice(),
                        "channel_retry",
                    )
                    .ok()
                    .and_then(|c| c.content)
                    {
                        Some(chatter_proto::content_v1::content::Content::DataMessage(dm)) => dm,
                        _ => {
                            tracing::warn!(
                                sender_id = %sender_id,
                                device_id,
                                "Retry: decrypted plaintext is not a valid DataMessage; dropping"
                            );
                            continue;
                        }
                    };
                    if dm.channel_id.parse::<ChannelId>().ok() != Some(channel_id)
                        || dm.timestamp == 0
                        || proto_msg.channel_id.parse::<ChannelId>().ok() != Some(channel_id)
                        || proto_msg.author_id.parse::<UserId>().ok() != Some(sender_id)
                        || proto_msg.author_device_id != device_id
                        || (!dm.message_id.is_empty() && dm.message_id != proto_msg.id)
                        || ((!dm.message_id.is_empty() || !dm.thread_id.is_empty())
                            && dm.thread_id != proto_msg.parent_id)
                    {
                        tracing::warn!("Retry: authenticated channel identity mismatch");
                        continue;
                    }

                    // Rebuild the wire proto with the decrypted text +
                    // attachment ids so `proto_to_domain_message_with_sender`
                    // picks them up (Text or Mixed), exactly as the stream path.
                    let files: Vec<chat_v1::FileMetadata> = dm
                        .attachments
                        .iter()
                        .filter(|p| !p.cdn_key.is_empty())
                        .map(|p| chat_v1::FileMetadata {
                            id: crate::domain::AttachmentId::from_cdn_key(&p.cdn_key).to_string(),
                            name: p.file_name.clone(),
                            mime_type: p.content_type.clone(),
                            size: p.plaintext_size,
                            ..Default::default()
                        })
                        .collect();
                    let new_type = if files.is_empty() {
                        chat_v1::message::content::Type::Text(dm.body.clone())
                    } else {
                        chat_v1::message::content::Type::Mixed(chat_v1::message::MixedContent {
                            text: dm.body.clone(),
                            files,
                            attachments: Vec::new(),
                        })
                    };
                    let mut patched = proto_msg.clone();
                    // Target identity comes from the authenticated DataMessage,
                    // never from the later server transport envelope.
                    patched.timestamp = dm.timestamp;
                    patched.content = Some(chat_v1::message::Content {
                        r#type: Some(new_type),
                    });
                    let messages = self.clone();
                    let write_session = session.clone();
                    let stored = self.database.run_blocking(move || {
                        write_session.check()?;
                        messages.check_group_stamp_received(&channel_id, &dm, &write_session)?;
                    // Persist incoming attachment pointers so the receiver can
                    // download + decrypt (parity with the stream path).
                    if !dm.attachments.is_empty() {
                        let attachment_service =
                            crate::services::attachment::AttachmentService::new_local(
                                messages.attachment_repo.clone(),
                            ).for_conversation(&crate::state::ActiveConversation::Channel(channel_id));
                        if let Err(error) = attachment_service.create_from_pointers_admitted(&dm.attachments, Some(&write_session))
                        {
                            tracing::warn!(%error, "Failed to store attachment records");
                        }
                    }

                        let conv_type = crate::storage::repositories::channel_repo::conversation_type_for_channel(
                            &messages.channel_repo, &channel_id,
                        );
                        let mut message = match proto_to_domain_message_with_sender(&patched, Some(sender_id), conv_type) {
                            Ok(message) => message,
                            Err(error) => {
                                tracing::warn!(%error, "Retry conversion failed");
                                return Ok(None);
                            }
                        };
                        crate::services::gateway::inbound::apply_inbound_quote(&mut message, dm.quote.as_ref(), &messages.message_repo);
                        let disappearing_ttl_secs = (dm.ephemeral
                            && dm.ephemeral_ttl_seconds > 0)
                            .then_some(dm.ephemeral_ttl_seconds);
                        let persisted = super::super::channel_inbound::ChannelInbound::persist_message_admitted(
                            &messages, &mut message, disappearing_ttl_secs, channel_id,
                            super::super::channel_inbound::PresenceHint::KnownPresent, &write_session,
                        );
                        Ok(persisted.map(|persisted| (message, persisted)))
                    }).await;
                    if session.check().is_err() {
                        return;
                    }
                    let Ok(Some((message, persisted))) = stored else {
                        self.defer_pending_group_decrypt(
                            channel_id, sender_id, device_id, proto_msg,
                        );
                        continue;
                    };
                    {
                        let mut gate = self.sender_key_requests.lock();
                        gate.remove(&(channel_id, sender_id, device_id));
                        gate.remove(&(channel_id, sender_id, 0));
                    }
                    if persisted == super::super::channel_inbound::Persisted::New {
                        let _ = self
                            .event_bus
                            .domain_sender()
                            .send(DomainEvent::MessageReceived { message });
                    }
                }
                // libsignal's DuplicatedMessage: the message's iteration is
                // below the chain we hold. The SKDM we got starts at the
                // sender's CURRENT iteration (libsignal
                // `create_sender_key_distribution_message`), so a message they
                // sent before distributing to us has no key on this device and
                // never will: only the sender can give us the content again.
                // Any other failure after the SKDM is equally terminal here.
                Err(e) => {
                    tracing::info!(
                        sender_id = %sender_id,
                        device_id,
                        message_id = %proto_msg.id,
                        error = %e,
                        "Parked message still undecryptable after SKDM; requesting a resend"
                    );
                    self.request_group_resend(
                        channel_id,
                        sender_id,
                        device_id,
                        &proto_msg,
                        &group_encrypted.ciphertext,
                    )
                    .await;
                }
            }
        }
    }

    /// Send a sender key request to a channel member.
    ///
    /// Fanned to every device the target has, not just the primary. Sender
    /// keys are per (user, device); whichever device currently holds the
    /// sending sender key responds with its own SKDM. Without this fanout, a
    /// request would land only in device 1's inbox and dormant multi-device
    /// users whose device 1 is offline would never reply.
    pub async fn send_sender_key_request(
        &self,
        channel_id: &ChannelId,
        target_user_id: &UserId,
    ) -> Result<(), MessageError> {
        use chatter_proto::content_v1::{self, SenderKeyRequest, content};
        use prost::Message;

        // A private post may arrive before its distribution. Leave it for
        // inbox redelivery; an author-directed control would name its sender.
        if !self.is_public_channel(channel_id) {
            return Ok(());
        }
        let mut auth_client = self.auth_client();

        // Build the SenderKeyRequest proto
        let timestamp = TimestampNanos::now().as_u64();
        let request = SenderKeyRequest {
            channel_id: channel_id.to_string(),
            target_user_id: target_user_id.to_string(),
            timestamp,
        };

        // Wrap in Content proto
        let mut content = content_v1::Content {
            kt_head: None,
            content: Some(content::Content::SenderKeyRequest(request.clone())),
            ephemeral_reply_to: None,
            timestamp,
            padding: vec![],
        };
        Self::pad_content_to_bucket(&mut content);

        let plaintext = content.encode_to_vec();
        let target_id_str = target_user_id.to_string();

        // Sealed per device, UAK-authorized (pairwise sender keys are per
        // (user, device); we need a distinct envelope for each).
        let mut message_client = self.message_client();
        let outcome = self
            .deposit_sealed_to_all_devices(
                &mut auth_client,
                &mut message_client,
                &target_id_str,
                &plaintext,
                Some(channel_id.as_bytes()),
            )
            .await;

        if outcome.delivered == 0 {
            return Err(MessageError::EncryptionFailed(
                "SenderKeyRequest failed to reach any target device".into(),
            ));
        }

        tracing::info!(
            channel_id = %channel_id,
            target_user_id = %target_user_id,
            "Sent sender key request via sealed sender (multi-device fanout)"
        );

        Ok(())
    }
}
