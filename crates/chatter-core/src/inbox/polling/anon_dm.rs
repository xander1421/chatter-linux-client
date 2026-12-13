//! Anonymous DM mailbox polling.
//!
//! Processes messages from anonymous DM mailboxes and emits InboxEvents.
//! Anonymous DM mailboxes are used for stranger messaging - they're polled
//! separately from the device inbox.
//!
//! Message flow:
//! 1. Request: Sent to device inbox → processed via dm.rs → InboxEvent::AnonDmRequest
//! 2. Accept: Sent to requester's anon mailbox → processed here → InboxEvent::AnonDmAccept
//! 3. Messages: Sent to peer's anon mailbox → processed here → InboxEvent::AnonDmMessage
//!
//! Note: This module handles messages from anonymous DM mailboxes (polled via AnonDmPoller).
//! The initial request/accept flow goes through the device inbox and is handled by dm.rs.

use std::collections::HashMap;
use std::str::FromStr;
use std::sync::Arc;

use tokio::sync::mpsc;

use crate::domain::UserId;
use crate::domain::anon_dm::AnonDmId;
use crate::domain::ids::ChannelId;
use crate::domain::message::ConversationType;
use crate::inbox::ack_policy::{self, AckDecision, MarkerTarget};
use crate::inbox::events::InboxEvent;
use crate::inbox::handlers::DomainEvent;
use crate::mailbox::anon_dm::AnonDmPollResult;
use crate::network::validation::MessageDeduplicator;
use crate::services::pairwise::PairwiseService;
use crate::storage::MessageRepository;
use chatter_proto::content_v1::{self, Content};

/// Decide what to do with an anonymous-DM envelope whose decrypt or decode
/// failed.
///
/// This loop's bug is the mirror image of the other three: it `continue`s
/// without adding the id to the ack batch, so a peer on the old v2 envelope
/// format redelivers something that can never decrypt, forever.
pub(crate) fn anon_dm_failure_decision(
    conversation_id: AnonDmId,
    envelope_ts_ns: u64,
    reason: &str,
    message_repo: &Arc<MessageRepository>,
    domain_tx: Option<&tokio::sync::broadcast::Sender<DomainEvent>>,
) -> AckDecision {
    // Every failure this loop can reach is deterministic in the bytes: the
    // sealed-sender open failed, the sender uuid would not parse, the Content
    // proto would not decode, or an `AnonDmMessage` arrived with no
    // `inner_content`. None of them depend on local state that a later poll
    // could supply, so all of them are permanent — which is why retaining them
    // produced the infinite redelivery.
    ack_policy::decide_after_malformed(
        reason,
        MarkerTarget {
            conversation_id: ChannelId::from(conversation_id),
            conversation_type: ConversationType::AnonDm,
            // Sealed sender failed, so nobody was authenticated. The entry is
            // written anyway; it just cannot name a sender.
            peer_id: None,
            envelope_ts_ns,
        },
        message_repo,
        domain_tx,
    )
}

/// Decide what to do with an anonymous-DM envelope whose sealed-sender
/// decrypt failed. Unlike a decode failure this can depend on local state
/// (a session, our identity, a key not yet stored), so it goes through the
/// bounded failure policy instead of [`anon_dm_failure_decision`].
#[allow(clippy::too_many_arguments)]
pub(crate) fn anon_dm_decrypt_failure_decision(
    error: &crate::error::ServiceError,
    conversation_id: AnonDmId,
    peer_id: Option<UserId>,
    envelope_ts_ns: u64,
    envelope_id: &str,
    budget: &ack_policy::RetryBudget,
    message_repo: &Arc<MessageRepository>,
    domain_tx: Option<&tokio::sync::broadcast::Sender<DomainEvent>>,
) -> AckDecision {
    ack_policy::decide_after_failure_bounded(
        error,
        MarkerTarget {
            conversation_id: ChannelId::from(conversation_id),
            conversation_type: ConversationType::AnonDm,
            peer_id,
            envelope_ts_ns,
        },
        message_repo,
        domain_tx,
        envelope_id,
        budget,
        ack_policy::now_ns(),
    )
}

/// What the loop must do with a decrypted, decoded anon-DM `Content`.
///
/// Extracted from the routing match so the decision is testable without a
/// `PairwiseService`, a mailbox client, or a real sealed-sender envelope.
#[derive(Debug)]
pub(crate) enum AnonDmRoute {
    /// Emit these events, then drain the envelope.
    Deliver(Vec<InboxEvent>),
    /// Nothing to deliver, and nothing a later poll can change: the failure is
    /// a pure function of the bytes. Marker, then drain.
    Malformed(&'static str),
}

/// Route a decoded anon-DM `Content` to the events it produces.
///
/// Pure: takes the decrypted content and the authenticated sender, returns the
/// events the loop should emit. No I/O, so the whole routing table can be
/// tested directly.
pub(crate) fn route_anon_dm_content(
    content: Content,
    sender_id: UserId,
    // The sealed-sender-authenticated device it came from.
    sender_device_id: u32,
    conversation_id: AnonDmId,
) -> AnonDmRoute {
    // Kept for the envelopes that are re-wrapped into a fresh `Content` below.
    let outer_timestamp = content.timestamp;
    let outer_ephemeral_reply_to = content.ephemeral_reply_to;
    let outer_padding = content.padding;
    let conversation_bytes = conversation_id.as_bytes().to_vec();

    let rewrap = |inner: content_v1::content::Content| InboxEvent::AnonDmMessage {
        peer_id: sender_id,
        conversation_id: conversation_bytes.clone(),
        inner_content: Box::new(Content {
            kt_head: None,
            content: Some(inner),
            timestamp: outer_timestamp,
            ephemeral_reply_to: outer_ephemeral_reply_to,
            padding: outer_padding.clone(),
        }),
    };

    match content.content {
        Some(content_v1::content::Content::AnonDmAccept(accept)) => {
            tracing::info!(%conversation_id, "Received secret chat acceptance");

            AnonDmRoute::Deliver(vec![InboxEvent::AnonDmAccept {
                peer_id: sender_id,
                sender_device_id,
                conversation_id: conversation_bytes,
                responder_mailbox_pk: accept.responder_mailbox_pk,
                profile_key: accept.profile_key,
                encrypted_display_name: accept.encrypted_display_name,
                avatar: accept.avatar,
                timestamp: accept.timestamp,
            }])
        }
        Some(content_v1::content::Content::AnonDmMessage(dm_msg)) => {
            tracing::info!(
                conversation_id = %conversation_id,
                has_inner = dm_msg.inner_content.is_some(),
                "Received anonymous DM message from mailbox poll"
            );

            // No inner content is not "wait for more" — the field is simply
            // absent from the bytes, so every redelivery reproduces it. The
            // pre-fix loop returned `was_processed = false` here: no ack, no
            // marker, no dedup entry, which meant a single crafted envelope
            // was re-fetched and re-decrypted on every poll forever. Anon-DM
            // mailboxes take mail from strangers, so that loop was one
            // unauthenticated message away.
            let Some(inner) = dm_msg.inner_content else {
                return AnonDmRoute::Malformed("AnonDmMessage carried no inner_content");
            };

            // Check if the inner content is an anon group management message
            match inner.content.as_ref() {
                Some(content_v1::content::Content::AnonGroupInvite(invite)) => {
                    tracing::info!("Received secret group invite inside a secret chat");
                    AnonDmRoute::Deliver(vec![InboxEvent::AnonGroupInvite {
                        peer_id: sender_id,
                        sender_device_id,
                        group_id: invite.group_id.clone(),
                        group_name: invite.group_name.clone(),
                        inviter_mailbox_pk: invite.inviter_mailbox_pk.clone(),
                        timestamp: invite.timestamp,
                        profile_key: invite.profile_key.clone(),
                        encrypted_display_name: invite.encrypted_display_name.clone(),
                        avatar: invite.avatar.clone(),
                    }])
                }
                Some(content_v1::content::Content::AnonGroupJoinAck(ack)) => {
                    tracing::info!(
                        has_profile = ack.profile_key.is_some(),
                        "Received secret group join ack inside a secret chat"
                    );
                    AnonDmRoute::Deliver(vec![InboxEvent::AnonGroupJoinAck {
                        peer_id: sender_id,
                        sender_device_id,
                        group_id: ack.group_id.clone(),
                        joiner_mailbox_pk: ack.joiner_mailbox_pk.clone(),
                        timestamp: ack.timestamp,
                        profile_key: ack.profile_key.clone(),
                        encrypted_display_name: ack.encrypted_display_name.clone(),
                        avatar: ack.avatar.clone(),
                    }])
                }
                Some(content_v1::content::Content::AnonGroupMemberList(list)) => {
                    tracing::info!("Received anonymous group member list inside anon DM");
                    AnonDmRoute::Deliver(vec![InboxEvent::AnonGroupMemberList {
                        peer_id: sender_id,
                        group_id: list.group_id.clone(),
                        members: list.members.clone(),
                        timestamp: list.timestamp,
                    }])
                }
                _ => {
                    // Default handling for other messages
                    AnonDmRoute::Deliver(vec![InboxEvent::AnonDmMessage {
                        peer_id: sender_id,
                        conversation_id: conversation_bytes,
                        inner_content: inner,
                    }])
                }
            }
        }
        Some(content_v1::content::Content::Receipt(receipt)) => {
            // Handle read/delivery receipts
            tracing::info!(
                conversation_id = %conversation_id,
                receipt_type = receipt.r#type,
                timestamp_count = receipt.timestamps.len(),
                "[ANON_DM_RECEIPT] Received receipt from peer"
            );
            AnonDmRoute::Deliver(vec![rewrap(content_v1::content::Content::Receipt(receipt))])
        }
        Some(content_v1::content::Content::Typing(typing)) => {
            // Handle typing indicators
            tracing::debug!(
                conversation_id = %conversation_id,
                "[ANON_DM] Received typing indicator from peer"
            );
            AnonDmRoute::Deliver(vec![rewrap(content_v1::content::Content::Typing(typing))])
        }
        Some(content_v1::content::Content::AnonDmPresence(presence)) => {
            // Handle presence updates
            tracing::debug!(
                conversation_id = %conversation_id,
                status = ?presence.status,
                "[ANON_DM] Received presence update from peer"
            );
            AnonDmRoute::Deliver(vec![rewrap(content_v1::content::Content::AnonDmPresence(
                presence,
            ))])
        }
        Some(content_v1::content::Content::AnonDmProfileUpdate(profile_update)) => {
            // Handle profile updates
            tracing::info!(
                conversation_id = %conversation_id,
                has_encrypted_display_name = profile_update.encrypted_display_name.is_some(),
                has_avatar = profile_update.avatar.is_some(),
                has_avatar_url = profile_update.avatar_url.is_some(),
                has_bio = profile_update.bio.is_some(),
                "[ANON_DM] Received profile update from peer"
            );
            AnonDmRoute::Deliver(vec![rewrap(
                content_v1::content::Content::AnonDmProfileUpdate(profile_update),
            )])
        }
        other => {
            let content_type = match &other {
                Some(content_v1::content::Content::DataMessage(_)) => "DataMessage",
                Some(content_v1::content::Content::Reaction(_)) => "Reaction",
                Some(content_v1::content::Content::AnonDmRequest(_)) => "AnonDmRequest",
                None => "None",
                _ => "Other",
            };
            tracing::warn!(
                conversation_id = %conversation_id,
                content_type = content_type,
                "[ANON_DM] Unexpected content type in anonymous DM mailbox"
            );
            // Nothing to emit, but nothing a later poll changes either — drain.
            AnonDmRoute::Deliver(Vec::new())
        }
    }
}

/// Whether an envelope from `sender_device_id` must be refused by a chat
/// bound to `bound`. An unbound chat is not yet active (a request binds the
/// sender's device, an acceptance pins ours), so only its acceptance can be
/// processed downstream; that acceptance is what binds it.
pub(crate) fn from_unbound_device(bound: Option<u32>, sender_device_id: u32) -> bool {
    bound.is_some_and(|device| device != sender_device_id)
}

/// Result of processing anonymous DM poll results.
/// Maps conversation_id -> list of processed message IDs for acknowledgment.
pub type ProcessedAnonDmMessages = HashMap<AnonDmId, Vec<String>>;

/// Process anonymous DM poll results and emit events.
///
/// Takes the raw poll results from AnonDmPoller, decrypts each message
/// using the pairwise service, and emits the appropriate InboxEvent.
///
/// Returns a map of conversation_id -> processed message IDs for acknowledgment.
///
/// # Arguments
///
/// * `results` - Poll results from AnonDmPoller
/// * `pairwise_service` - Service for sealed sender decryption
/// * `event_tx` - Channel to send InboxEvents
/// * `deduplicator` - Deduplicator to prevent re-processing messages when ack fails
pub async fn process_anon_dm_results(
    results: Vec<AnonDmPollResult>,
    pairwise_service: &Arc<PairwiseService>,
    event_tx: &mpsc::Sender<InboxEvent>,
    deduplicator: &MessageDeduplicator,
    current_user_id: Option<&UserId>,
    is_blocked: &(dyn Fn(&UserId, &AnonDmId) -> bool + Send + Sync),
    // The peer device the conversation is bound to (v103), if any.
    bound_device: &(dyn Fn(&AnonDmId) -> Option<u32> + Send + Sync),
    // The conversation's peer, so a failure marker can name who it concerns.
    conversation_peer: &(dyn Fn(&AnonDmId) -> Option<UserId> + Send + Sync),
    retry_budget: &ack_policy::RetryBudget,
    message_repo: &Arc<MessageRepository>,
    anon_group_repo: &crate::storage::repositories::AnonGroupRepository,
    domain_tx: Option<&tokio::sync::broadcast::Sender<DomainEvent>>,
    content_handoff: Option<&Arc<crate::inbox::content_handoff::ContentHandoff>>,
) -> ProcessedAnonDmMessages {
    let mut processed: ProcessedAnonDmMessages = HashMap::new();
    crate::inbox::reaction_handoff::replay(message_repo, domain_tx);

    for result in results {
        let conversation_id = result.conversation_id;

        for msg in result.messages {
            let message_id = msg.message_id.clone();

            // Check if we've already processed this message ID.
            // This prevents "old counter" errors when acknowledgment fails
            // and the server re-delivers the same message.
            // Read-only: marking here would mean a message we chose to retain
            // is skipped on its redelivery and never retried.
            if deduplicator.is_duplicate(&message_id) {
                tracing::debug!(
                    conversation_id = %conversation_id,
                    message_id = %message_id,
                    "Anon DM message already processed, skipping decryption"
                );
                // Still add to processed list so we acknowledge it again
                processed
                    .entry(conversation_id)
                    .or_default()
                    .push(message_id);
                continue;
            }

            let key = match message_repo.reaction_receive_key(
                "anon_dm",
                conversation_id.into(),
                &message_id,
                msg.server_timestamp,
            ) {
                Ok(key) => key,
                Err(_) => {
                    tracing::warn!("Anonymous receive binding unavailable; envelope retained");
                    continue;
                }
            };
            // Decrypt using pairwise service (sealed sender)
            let (sender_uuid, sender_device_id, plaintext) = match pairwise_service
                .decrypt_reaction_durable(&msg.encrypted_envelope, &key)
                .await
            {
                Ok(received) => {
                    retry_budget.forget(&message_id);
                    if let Some(artifact) = received.artifact {
                        if artifact.kind.is_content() {
                            let Some(handoff) = content_handoff else {
                                tracing::warn!(
                                    "Anonymous DM data handoff unavailable; envelope retained"
                                );
                                continue;
                            };
                            if let Err(error) = handoff.apply(message_repo, &artifact).await {
                                tracing::warn!(envelope_id = %artifact.key.envelope_id, %error, "Anonymous DM post awaits replay");
                            }
                            deduplicator.mark_processed(&message_id);
                            processed
                                .entry(conversation_id)
                                .or_default()
                                .push(message_id);
                            continue;
                        }
                        if crate::inbox::reaction_handoff::apply(message_repo, &artifact, domain_tx)
                            .is_ok()
                        {
                            deduplicator.mark_processed(&message_id);
                            processed
                                .entry(conversation_id)
                                .or_default()
                                .push(message_id);
                        } else {
                            tracing::warn!(
                                "Anonymous reaction application failed; envelope retained"
                            );
                        }
                        continue;
                    }
                    (
                        received.address.name().to_string(),
                        u32::from(received.address.device_id()),
                        received.content,
                    )
                }
                Err(crate::error::ServiceError::Crypto(
                    crate::error::CryptoError::DuplicateMessage { .. },
                )) => {
                    deduplicator.mark_processed(&message_id);
                    processed
                        .entry(conversation_id)
                        .or_default()
                        .push(message_id);
                    continue;
                }
                Err(crate::error::ServiceError::Storage(_))
                | Err(crate::error::ServiceError::Crypto(crate::error::CryptoError::Storage(_))) => {
                    tracing::warn!("Atomic anonymous receive storage failed; envelope retained");
                    continue;
                }
                Err(e) => {
                    tracing::warn!(
                        conversation_id = %conversation_id,
                        message_id = %msg.message_id,
                        error = %e,
                        "Failed to decrypt anonymous DM message"
                    );
                    // Transient causes (no session or identity yet, a missing
                    // key) are retained within the retry budget; a permanent
                    // one, such as a changed identity, writes its marker
                    // against the conversation's peer, then drains.
                    if anon_dm_decrypt_failure_decision(
                        &e,
                        conversation_id,
                        conversation_peer(&conversation_id),
                        msg.server_timestamp,
                        &message_id,
                        retry_budget,
                        message_repo,
                        domain_tx,
                    )
                    .should_ack()
                    {
                        deduplicator.mark_processed(&message_id);
                        processed
                            .entry(conversation_id)
                            .or_default()
                            .push(message_id);
                    }
                    continue;
                }
            };

            // Parse sender ID
            let sender_id = match UserId::from_str(&sender_uuid) {
                Ok(id) => id,
                Err(e) => {
                    tracing::warn!(
                        error = %e,
                        "Invalid sender UUID in anonymous DM"
                    );
                    if anon_dm_failure_decision(
                        conversation_id,
                        msg.server_timestamp,
                        &format!("unparseable sender id: {e}"),
                        message_repo,
                        domain_tx,
                    )
                    .should_ack()
                    {
                        deduplicator.mark_processed(&message_id);
                        processed
                            .entry(conversation_id)
                            .or_default()
                            .push(message_id);
                    }
                    continue;
                }
            };

            // Skip messages from ourselves — already displayed optimistically at send time.
            // The server may echo our own message back to our mailbox; processing it would
            // create a duplicate bubble in the UI.
            if current_user_id.is_some_and(|uid| *uid == sender_id) {
                tracing::debug!(
                    conversation_id = %conversation_id,
                    message_id = %message_id,
                    "Skipping own message echoed back from anon DM mailbox poll"
                );
                deduplicator.mark_processed(&message_id);
                processed
                    .entry(conversation_id)
                    .or_default()
                    .push(message_id);
                continue;
            }

            // Drop all content from blocked users/conversations — messages,
            // calls, typing, presence, profile updates. Acknowledge to prevent
            // re-delivery but don't process.
            if is_blocked(&sender_id, &conversation_id) {
                tracing::debug!(
                    conversation_id = %conversation_id,
                    "Dropping message from blocked sender/conversation"
                );
                deduplicator.mark_processed(&message_id);
                processed
                    .entry(conversation_id)
                    .or_default()
                    .push(message_id);
                continue;
            }

            // A secret chat is bound to one peer device: anything another
            // device sends into it is refused, on every message, not only at
            // acceptance. Deterministic in the envelope, so drain it.
            if from_unbound_device(bound_device(&conversation_id), sender_device_id) {
                tracing::warn!(
                    conversation_id = %conversation_id,
                    "[ANON_DM] Dropping message from a device this chat is not bound to"
                );
                deduplicator.mark_processed(&message_id);
                processed
                    .entry(conversation_id)
                    .or_default()
                    .push(message_id);
                continue;
            }

            tracing::debug!(
                conversation_id = %conversation_id,
                "[ANON_DM] Decrypted message, parsing Content proto"
            );

            // Decode Content proto
            let content: Content =
                match chatter_proto::protovalidate::decode_inbound(plaintext.as_slice(), "anon_dm")
                {
                    Ok(c) => c,
                    Err(e) => {
                        tracing::warn!(
                            error = %e,
                            conversation_id = %conversation_id,
                            "Failed to decode Content proto in anonymous DM"
                        );
                        // Deterministic in the bytes — this is the v2/v3 format
                        // change, and retaining it is the infinite redelivery.
                        if anon_dm_failure_decision(
                            conversation_id,
                            msg.server_timestamp,
                            &format!("Content proto would not decode: {e}"),
                            message_repo,
                            domain_tx,
                        )
                        .should_ack()
                        {
                            deduplicator.mark_processed(&message_id);
                            processed
                                .entry(conversation_id)
                                .or_default()
                                .push(message_id);
                        }
                        continue;
                    }
                };

            // Route based on content type. The routing table itself is
            // `route_anon_dm_content`, so every outcome is one value the ack
            // policy can be applied to instead of a bare bool.
            let decision = match route_anon_dm_content(
                content,
                sender_id,
                sender_device_id,
                conversation_id,
            ) {
                AnonDmRoute::Deliver(events) => {
                    // The mailbox is acknowledged immediately after this function returns.
                    // Retain invitations here, before handing them to the asynchronous processor.
                    let mut persisted = true;
                    for event in &events {
                        if let InboxEvent::AnonGroupInvite {
                            peer_id,
                            sender_device_id,
                            group_id,
                            group_name,
                            inviter_mailbox_pk,
                            timestamp,
                            profile_key,
                            encrypted_display_name,
                            ..
                        } = event
                        {
                            if let (Some(group_id), Ok(mailbox_pk)) = (
                                crate::domain::anon_group::AnonGroupId::try_from_slice(group_id),
                                <[u8; 32]>::try_from(inviter_mailbox_pk.as_slice()),
                            ) {
                                let key = profile_key
                                    .as_ref()
                                    .and_then(|key| <[u8; 32]>::try_from(key.as_slice()).ok());
                                let name = key
                                    .as_ref()
                                    .zip(encrypted_display_name.as_ref())
                                    .and_then(|(key, encrypted)| {
                                        crate::crypto::profile_crypto::decrypt_display_name(
                                            key, encrypted,
                                        )
                                        .ok()
                                    });
                                let invite = crate::storage::repositories::anon_group_repo::PendingAnonGroupInvite {
                                    group_id, invite_epoch: *timestamp, group_name: group_name.clone(), inviter_id: *peer_id,
                                    inviter_device_id: *sender_device_id, inviter_mailbox_pk: mailbox_pk,
                                    profile_key: key, inviter_display_name: name, inviter_avatar: None,
                                };
                                if let Err(error) = anon_group_repo.save_pending_invite(&invite) {
                                    tracing::error!(%error, "Failed to retain group invite before mailbox acknowledgment");
                                    persisted = false;
                                    break;
                                }
                            }
                        }
                    }
                    if !persisted {
                        continue;
                    }
                    for event in events {
                        if event_tx.send(event).await.is_err() {
                            return processed;
                        }
                    }
                    AckDecision::Ack
                }
                AnonDmRoute::Malformed(reason) => anon_dm_failure_decision(
                    conversation_id,
                    msg.server_timestamp,
                    reason,
                    message_repo,
                    domain_tx,
                ),
            };

            // Track processed message for acknowledgment
            if decision.should_ack() {
                deduplicator.mark_processed(&message_id);
                processed
                    .entry(conversation_id)
                    .or_default()
                    .push(message_id);
            }
        }
    }

    processed
}

#[cfg(test)]
mod bound_device_tests {
    use super::from_unbound_device;

    #[test]
    fn bound_secret_chat_refuses_every_other_device() {
        assert!(
            from_unbound_device(Some(2), 3),
            "another device of the peer is refused"
        );
        assert!(
            !from_unbound_device(Some(2), 2),
            "the bound device is accepted"
        );
        // Unbound chats are not yet active; their acceptance binds them.
        assert!(!from_unbound_device(None, 3));
    }
}
