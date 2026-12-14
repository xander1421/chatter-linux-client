//! Core messaging operations for anonymous groups.

use crate::domain::anon_group::{AnonGroupId, AnonGroupMessageId};
use crate::domain::ids::ChannelId;
use crate::services::gateway::builders::{
    build_data_message_content, build_data_message_content_with_quote, build_text_content,
};
use crate::services::gateway::shared;
use crate::util::time::TimestampNanos;
use chatter_proto::content_v1::{self, Content};

use super::{AnonGroupError, AnonGroupService};

/// [`AnonGroupService::post_hold_reason`] while the group timer is unknown.
const TIMER_UNKNOWN: &str = "group timer not yet known";

impl AnonGroupService {
    /// Stamp a post with the group's disappearing timer (every member adopts
    /// it from there, so a lost timer update heals on the next post) and arm
    /// its stored row when the timer is on.
    pub(super) fn apply_group_timer(
        &self,
        group_id: &AnonGroupId,
        inner: &mut Content,
        row: &AnonGroupMessageId,
        sent_at: u64,
    ) -> Result<(), AnonGroupError> {
        use crate::services::disappearing::{SecretChat, secret_chat_state, stamp_timer};
        let timer = secret_chat_state(&self.settings_repo, SecretChat::Group(*group_id));
        if let Some(content_v1::content::Content::DataMessage(data)) = inner.content.as_mut() {
            stamp_timer(data, timer);
        }
        if timer.effective_seconds(sent_at) > 0 {
            let id = row
                .as_str()
                .parse()
                .map_err(|_| AnonGroupError::InvalidData("Invalid group message ID".into()))?;
            crate::storage::repositories::ephemeral_repo::EphemeralRepository::new(
                self.settings_repo.database().clone(),
            )
            .insert_armed(&id, timer.seconds)?;
        }
        Ok(())
    }

    /// Why a post from this device must wait, if it must: the owner has not
    /// yet admitted our join, or we have not yet learned the group's timer
    /// (a post stamped without it would never expire on any device).
    fn post_hold_reason(
        &self,
        group_id: &AnonGroupId,
        me: &crate::domain::UserId,
    ) -> Result<Option<&'static str>, AnonGroupError> {
        use crate::services::disappearing::{SecretChat, secret_chat_timer_known};
        if self.anon_group_repo.awaiting_join_roster(group_id, me)? {
            return Ok(Some("owner roster has not admitted local join"));
        }
        if !secret_chat_timer_known(&self.settings_repo, SecretChat::Group(*group_id)) {
            return Ok(Some(TIMER_UNKNOWN));
        }
        Ok(None)
    }

    /// An incoming message may have taught us the group's timer: release the
    /// posts that waited for it now, not on the next periodic pass.
    pub(crate) async fn release_held_if_timer_learned(
        &self,
        group_id: &AnonGroupId,
        timer_was_known: bool,
    ) -> Result<(), AnonGroupError> {
        use crate::services::disappearing::{SecretChat, secret_chat_timer_known};
        if timer_was_known
            || !secret_chat_timer_known(&self.settings_repo, SecretChat::Group(*group_id))
        {
            return Ok(());
        }
        self.retry_held_posts_for_group(group_id).await
    }

    /// Whether this device knows the group's disappearing timer.
    pub(crate) fn group_timer_known(&self, group_id: &AnonGroupId) -> bool {
        use crate::services::disappearing::{SecretChat, secret_chat_timer_known};
        secret_chat_timer_known(&self.settings_repo, SecretChat::Group(*group_id))
    }

    fn retain_group_row(
        &self,
        group_id: &AnonGroupId,
        owner: &crate::domain::UserId,
        inner: &Content,
        id: &AnonGroupMessageId,
    ) -> Result<(), AnonGroupError> {
        // This freshly inserted row has no remote submission yet. Make its
        // optimistic status truthful before any decorrelation wait or queue.
        self.message_service
            .database
            .connection()?
            .execute(
                "UPDATE messages SET delivery_status='sending',failure_reason=NULL WHERE id=?1",
                rusqlite::params![id.as_str()],
            )
            .map_err(crate::error::StorageError::from)?;
        let key = super::send_ledger::key(&owner.to_string(), &group_id.to_string(), inner);
        super::send_ledger::register(&self.message_service.database, &key, id.as_str())?;
        crate::services::gateway::submission::bind_original_row(id.as_str().to_owned())?;
        Ok(())
    }

    fn record_group_delivery(
        &self,
        group_id: &AnonGroupId,
        content: &Content,
        recipient: &crate::domain::UserId,
        status: &str,
    ) -> Result<(), AnonGroupError> {
        let Some(content_v1::content::Content::AnonGroupMessage(message)) =
            content.content.as_ref()
        else {
            return Ok(());
        };
        let Some(inner) = message.inner_content.as_deref() else {
            return Ok(());
        };
        let owner = self.current_user_id()?;
        let key = super::send_ledger::key(&owner.to_string(), &group_id.to_string(), inner);
        if let Some(id) = super::send_ledger::record(
            &self.message_service.database,
            &key,
            &recipient.to_string(),
            status,
        )? {
            self.message_service
                .finish_retry_row(&id, "sent", None)
                .map_err(|e| AnonGroupError::MessageError(e.to_string()))?;
        }
        Ok(())
    }

    /// Send a text message to all members of an anonymous group.
    ///
    /// This is a convenience wrapper around `send_message` that creates a
    /// DataMessage Content with the given text.
    ///
    /// Returns the stored message ID.
    pub async fn send_text(
        &self,
        group_id: &AnonGroupId,
        text: &str,
    ) -> Result<(AnonGroupMessageId, u64), AnonGroupError> {
        let current_user = self.current_user_id()?;

        // Create timestamp once - used for both local storage and sending
        let sent_at = TimestampNanos::now().as_u64();

        // Create DataMessage content
        let mut inner_content = build_text_content(text, sent_at);

        // Store message locally first with the same timestamp we'll send
        let message_id = self.store_text_message(group_id, &current_user, text, sent_at)?;
        self.apply_group_timer(group_id, &mut inner_content, &message_id, sent_at)?;

        self.retain_group_row(group_id, &current_user, &inner_content, &message_id)?;
        // Send to all members
        // Persist unconfirmed before any deposit; an error or cancellation is
        // not evidence that all recipients received nothing.
        match self.send_message(group_id, inner_content).await {
            Ok(()) => {}
            Err(AnonGroupError::DeliveryUnconfirmed) => return Ok((message_id, sent_at)),
            Err(error) => return Err(error),
        }

        // Mark as "sent" for delivery status indicator
        let id = message_id
            .as_str()
            .parse()
            .map_err(|_| AnonGroupError::InvalidData("Invalid original message ID".into()))?;
        self.message_service
            .finish_retry_row(&id, "sent", None)
            .map_err(|e| AnonGroupError::MessageError(e.to_string()))?;

        Ok((message_id, sent_at))
    }

    /// Send a text message with attachments to an anonymous group.
    ///
    /// Similar to `send_text` but also includes attachment pointers.
    /// Attachments should already be uploaded to CDN before calling this.
    ///
    /// Returns the stored message ID.
    pub async fn send_with_attachments(
        &self,
        group_id: &AnonGroupId,
        text: &str,
        attachments: Vec<chatter_proto::content_v1::AttachmentPointer>,
    ) -> Result<(AnonGroupMessageId, u64), AnonGroupError> {
        let current_user = self.current_user_id()?;

        // Extract attachment IDs from pointers before moving them
        let attachment_ids = shared::extract_attachment_ids(&attachments);

        // Create timestamp once - used for both local storage and sending
        let sent_at = TimestampNanos::now().as_u64();

        // Create DataMessage content with attachments
        let mut inner_content = build_data_message_content(text, attachments, sent_at);

        // Store message locally first with the same timestamp we'll send
        let message_id = self.store_message_with_attachments(
            group_id,
            &current_user,
            text,
            &attachment_ids,
            sent_at,
            None,
        )?;

        self.apply_group_timer(group_id, &mut inner_content, &message_id, sent_at)?;
        self.retain_group_row(group_id, &current_user, &inner_content, &message_id)?;
        // NDSS '21 decorrelation: delay anonymous mailbox send after CDN upload
        // so the server can't correlate the authenticated upload with this write.
        // Message is already visible in UI (optimistic insert above).
        if !attachment_ids.is_empty() {
            crate::mailbox::timing::TimingObfuscation::with_defaults()
                .delay_for_attachment_decorrelation()
                .await;
        }

        // Send to all members
        // Persist unconfirmed before any deposit; an error or cancellation is
        // not evidence that all recipients received nothing.
        match self.send_message(group_id, inner_content).await {
            Ok(()) => {}
            Err(AnonGroupError::DeliveryUnconfirmed) => return Ok((message_id, sent_at)),
            Err(error) => return Err(error),
        }

        // Mark as "sent" for delivery status indicator
        let id = message_id
            .as_str()
            .parse()
            .map_err(|_| AnonGroupError::InvalidData("Invalid original message ID".into()))?;
        self.message_service
            .finish_retry_row(&id, "sent", None)
            .map_err(|e| AnonGroupError::MessageError(e.to_string()))?;

        Ok((message_id, sent_at))
    }

    /// Send a reply to a message in the group.
    ///
    /// Constructs a Quote proto from the original message and sends it
    /// as part of the DataMessage. Also stores locally with quote metadata.
    pub async fn send_reply(
        &self,
        group_id: &AnonGroupId,
        text: &str,
        attachments: Vec<chatter_proto::content_v1::AttachmentPointer>,
        reply_to_sender: &crate::domain::UserId,
        reply_to_timestamp: u64,
    ) -> Result<(AnonGroupMessageId, u64), AnonGroupError> {
        let current_user = self.current_user_id()?;

        // Look up the original message to build preview text + thumbnail.
        // Falls back to "📷 Photo" / "🎬 Video" / etc. for media-only replies
        // so the receiver sees a non-empty reply bubble on reload.
        let channel_id: ChannelId = (*group_id).into();
        let quoted_msg = self
            .message_service
            .message_repo
            .get_by_conversation_timestamp(&channel_id, reply_to_timestamp)?;
        let (preview_text, quote_attachments) = quoted_msg
            .as_ref()
            .map(|msg| {
                let attachments: Vec<_> = msg
                    .attachments
                    .iter()
                    .filter_map(|id| self.attachment_repo.get(id).ok().flatten())
                    .collect();
                let preview = shared::message_reply_preview(msg, &attachments);
                let qa = shared::build_quoted_attachments(&attachments);
                (preview, qa)
            })
            .unwrap_or_default();

        let quote = shared::build_quote_with_attachments(
            &reply_to_sender.to_string(),
            reply_to_timestamp,
            &preview_text,
            quote_attachments.clone(),
        );
        // Capture thumbnail+mime for local storage so the sender's own bubble
        // renders the preview image without a round-trip through the network.
        let (quote_thumb, quote_mime) = quote_attachments
            .first()
            .map(|qa| {
                let thumb = (!qa.thumbnail.is_empty()).then(|| qa.thumbnail.clone());
                let mime = (!qa.content_type.is_empty()).then(|| qa.content_type.clone());
                (thumb, mime)
            })
            .unwrap_or((None, None));

        // Extract attachment IDs
        let attachment_ids = shared::extract_attachment_ids(&attachments);

        let sent_at = TimestampNanos::now().as_u64();

        let mut inner_content =
            build_data_message_content_with_quote(text, attachments, Some(quote), sent_at);

        // Resolve author display name for storage
        let author_display_name = self
            .get_member_display_name(group_id, reply_to_sender)
            .ok()
            .flatten()
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| reply_to_sender.to_string());

        // Store locally with quote metadata in content_json
        let content_json = shared::build_reply_content_json(
            text,
            &reply_to_sender.to_string(),
            &author_display_name,
            reply_to_timestamp,
            &preview_text,
        );

        let quote_ctx = Some(crate::inbox::handlers::base_anon::QuoteContext {
            reply_to: Some(crate::domain::ids::MessageId::from_timestamp(
                reply_to_timestamp,
            )),
            reply_to_author_id: Some(*reply_to_sender),
            reply_to_text: (!preview_text.is_empty()).then(|| preview_text.clone()),
            reply_to_thumbnail: quote_thumb,
            reply_to_thumbnail_mime: quote_mime,
        });

        let message_id = self.store_message_with_content_json(
            group_id,
            &current_user,
            shared::CONTENT_TYPE_MIXED,
            &content_json,
            &attachment_ids,
            sent_at,
            quote_ctx,
        )?;

        self.apply_group_timer(group_id, &mut inner_content, &message_id, sent_at)?;
        self.retain_group_row(group_id, &current_user, &inner_content, &message_id)?;
        // NDSS '21 decorrelation: delay anonymous mailbox send after CDN upload
        if !attachment_ids.is_empty() {
            crate::mailbox::timing::TimingObfuscation::with_defaults()
                .delay_for_attachment_decorrelation()
                .await;
        }

        // Persist unconfirmed before any deposit; an error or cancellation is
        // not evidence that all recipients received nothing.
        match self.send_message(group_id, inner_content).await {
            Ok(()) => {}
            Err(AnonGroupError::DeliveryUnconfirmed) => return Ok((message_id, sent_at)),
            Err(error) => return Err(error),
        }

        // Mark as "sent" for delivery status indicator
        let id = message_id
            .as_str()
            .parse()
            .map_err(|_| AnonGroupError::InvalidData("Invalid original message ID".into()))?;
        self.message_service
            .finish_retry_row(&id, "sent", None)
            .map_err(|e| AnonGroupError::MessageError(e.to_string()))?;

        Ok((message_id, sent_at))
    }

    /// Send a message to all members of an anonymous group.
    ///
    /// The message is wrapped in AnonGroupMessage and sent to each member's
    /// anonymous mailbox via pairwise sealed sender.
    ///
    /// # Errors
    ///
    /// - `GroupBlocked` if the group is blocked
    /// - `RateLimitExceeded` if too many messages sent recently
    pub async fn send_message(
        &self,
        group_id: &AnonGroupId,
        inner_content: Content,
    ) -> Result<(), AnonGroupError> {
        self.send_message_impl(group_id, inner_content, false).await
    }

    async fn send_message_impl(
        &self,
        group_id: &AnonGroupId,
        inner_content: Content,
        releasing_held: bool,
    ) -> Result<(), AnonGroupError> {
        use chatter_proto::content_v1::AnonGroupMessage;
        use prost::Message as ProstMessage;

        let current_user = self.current_user_id()?;

        // Check if group is blocked (cannot send to blocked groups)
        self.check_group_not_blocked(group_id)?;

        // Check rate limit before sending
        if !releasing_held {
            self.check_rate_limit(group_id)?;
        }

        // Verify group exists and we're a member
        let _group = self
            .anon_group_repo
            .get_group(group_id)?
            .ok_or(AnonGroupError::GroupNotFound(*group_id))?;

        let ledger_key = super::send_ledger::key(
            &current_user.to_string(),
            &group_id.to_string(),
            &inner_content,
        );
        let is_post = matches!(
            inner_content.content.as_ref(),
            Some(content_v1::content::Content::DataMessage(_))
        );
        if is_post && !releasing_held {
            if let Some(reason) = self.post_hold_reason(group_id, &current_user)? {
                if let Some(message_id) = super::send_ledger::hold(
                    &self.message_service.database,
                    &ledger_key,
                    &group_id.to_string(),
                    &inner_content,
                )? {
                    tracing::info!(%message_id, reason, "group post held");
                    if reason == TIMER_UNKNOWN {
                        let id = message_id.parse().map_err(|_| {
                            AnonGroupError::InvalidData("Invalid held group message ID".into())
                        })?;
                        self.message_service
                            .finish_retry_row(
                                &id,
                                "sending",
                                Some(crate::services::message::core::WAITING_FOR_GROUP_SETTINGS),
                            )
                            .map_err(|e| AnonGroupError::MessageError(e.to_string()))?;
                    }
                }
                return Err(AnonGroupError::DeliveryUnconfirmed);
            }
        }

        let original_sent_at = if is_post && inner_content.timestamp != 0 {
            inner_content.timestamp
        } else {
            TimestampNanos::now().as_u64()
        };
        // A held post predates the confirming owner roster. Compare roster
        // admissions in the owner's clock domain, while the inner post keeps
        // its original timestamp for identity and display ordering.
        let owner_admission_cutoff = if releasing_held {
            Some(
                self.anon_group_repo
                    .local_join_owner_admission(group_id)?
                    .ok_or_else(|| {
                        AnonGroupError::InvalidData(
                            "Held group post has no owner admission cutoff".into(),
                        )
                    })?,
            )
        } else {
            None
        };
        let sent_at = original_sent_at;
        if releasing_held
            && self
                .anon_group_repo
                .get_member(group_id, &current_user)?
                .is_none()
        {
            return Err(AnonGroupError::MemberNotFound(current_user));
        }
        if is_post
            && !releasing_held
            && !self
                .anon_group_repo
                .member_at(group_id, &current_user, sent_at)?
        {
            return Err(AnonGroupError::MemberNotFound(current_user));
        }

        // Get confirmed members (those with mailbox keys)
        let mut members = self.anon_group_repo.get_members_with_mailbox(group_id)?;
        // Get pending members (mailbox_pk not yet confirmed). Messages for
        // these members are enqueued and drained when their JoinAck lands.
        let mut pending_members = self.anon_group_repo.get_members_without_mailbox(group_id)?;
        if is_post {
            let mut eligible = std::collections::HashSet::new();
            for member in members.iter().chain(pending_members.iter()) {
                if self.anon_group_repo.member_at(
                    group_id,
                    &member.user_id,
                    owner_admission_cutoff.unwrap_or(sent_at),
                )? {
                    eligible.insert(member.user_id);
                }
            }
            members.retain(|member| eligible.contains(&member.user_id));
            pending_members.retain(|member| eligible.contains(&member.user_id));
        }
        // Only members with a confirmed mailbox participate in the original
        // post's completion status. Invitees still get a durable queued copy,
        // but their later JoinAck must not keep today's bubble unconfirmed.
        let recipients: Vec<String> = members
            .iter()
            .map(|m| m.user_id)
            .filter(|id| *id != current_user)
            .map(|id| id.to_string())
            .collect();
        if releasing_held {
            tracing::info!(
                original_sent_at,
                admission_cutoff = owner_admission_cutoff.unwrap_or(sent_at),
                recipient_count = recipients.len(),
                "held group post recipient snapshot selected"
            );
            if recipients.is_empty() {
                return Err(AnonGroupError::DeliveryUnconfirmed);
            }
        }
        if super::send_ledger::initialize(&self.message_service.database, &ledger_key, &recipients)?
            == Some(false)
        {
            crate::services::gateway::submission::mark_existing_submission();
            return Err(AnonGroupError::DeliveryUnconfirmed);
        }

        // Wrap the content in AnonGroupMessage
        let group_message = AnonGroupMessage {
            group_id: group_id.to_vec(),
            inner_content: Some(Box::new(inner_content)),
        };

        let content = Content {
            kt_head: None,
            content: Some(content_v1::content::Content::AnonGroupMessage(Box::new(
                group_message,
            ))),
            ephemeral_reply_to: None,
            timestamp: sent_at,
            padding: Self::generate_padding(160),
        };

        // A user's post is parked per member when that member's send fails,
        // and retried by `retry_parked_sends`: a first post spends one
        // pre-fetched token per member without a session, so a post to more
        // new members than the batch holds fails for the overflow until the
        // next refill. Call signaling is not parked — a late ring is worse
        // than none.
        let parkable = undelivered_post(&content).is_some();
        let mut sent_count = 0;
        let mut parked_count = 0;
        let mut unconfirmed = false;
        let mut verifying_key = false;
        // Fan out to each member's anonymous mailbox
        for member in &members {
            if member.user_id == current_user {
                continue; // Don't send to ourselves
            }

            // Member has confirmed mailbox (from get_members_with_mailbox)
            let mailbox_pk = member
                .mailbox_pk
                .expect("get_members_with_mailbox guarantees mailbox_pk");

            // Send to member's anonymous group mailbox (not DM)
            match self
                .send_to_anon_mailbox(
                    &member.user_id,
                    member.device_id,
                    &mailbox_pk,
                    content.clone(),
                )
                .await
            {
                Ok(()) => {
                    sent_count += 1;
                    self.record_group_delivery(group_id, &content, &member.user_id, "confirmed")?;
                }
                Err(AnonGroupError::DeliveryUnconfirmed) => {
                    unconfirmed = true;
                    self.record_group_delivery(group_id, &content, &member.user_id, "unknown")?;
                }
                Err(e) if parkable && e.identity_rejected() => {
                    self.record_group_delivery(group_id, &content, &member.user_id, "failed")?;
                }
                Err(e) if parkable => {
                    verifying_key |= e.verifying_key();
                    // An expired originating session must not park old content.
                    crate::services::gateway::submission::mark_submission_started()?;
                    tracing::info!("Send to member failed ({}); parked for retry", e);
                    super::send_ledger::enqueue(
                        &self.message_service.database,
                        &self.anon_group_repo,
                        &ledger_key,
                        group_id,
                        &member.user_id,
                        &content.encode_to_vec(),
                    )?;
                    parked_count += 1;
                }
                Err(e) => {
                    self.record_group_delivery(group_id, &content, &member.user_id, "failed")?;
                    return Err(e);
                }
            }
        }

        // Queue the same Content for members whose mailbox is still unknown.
        // Each poster owns this queue; the owner's later roster also drains it.
        let mut queued_count = 0usize;
        if !pending_members.is_empty() {
            let content_blob = content.encode_to_vec();
            for member in &pending_members {
                if member.user_id == current_user {
                    continue;
                }
                crate::services::gateway::submission::mark_submission_started()?;
                super::send_ledger::enqueue(
                    &self.message_service.database,
                    &self.anon_group_repo,
                    &ledger_key,
                    group_id,
                    &member.user_id,
                    &content_blob,
                )?;
                queued_count += 1;
                tracing::info!(
                    sent_at,
                    "Queued group content for invited member on poster device"
                );
            }
        }

        tracing::debug!(
            "Sent message to group ({} members, {} parked, {} queued for pending joiners)",
            sent_count,
            parked_count,
            queued_count
        );
        if verifying_key && sent_count == 0 && !unconfirmed {
            self.message_service
                .database
                .connection()?
                .execute(
                    "UPDATE messages SET failure_reason=?2 WHERE delivery_status='sending'
                 AND id=(SELECT json_extract(value,'$.message_id') FROM settings WHERE key=?1)",
                    rusqlite::params![ledger_key, crate::services::message::core::VERIFYING_KEY],
                )
                .map_err(crate::error::StorageError::Database)?;
        }
        if unconfirmed || parked_count > 0 {
            return Err(AnonGroupError::DeliveryUnconfirmed);
        }
        Ok(())
    }

    /// Drain any pending outbound anon group messages for a member whose
    /// mailbox_pk just became available (e.g. after their JoinAck arrives).
    ///
    /// Each row is re-decoded into a `Content` proto and delivered via
    /// `send_to_anon_mailbox`. Rows are deleted on success, left in place on
    /// failure for retry on the next JoinAck or `retry_parked_sends`. A row
    /// user's post that fails `MAX_PARKED_ATTEMPTS` times is given up and
    /// reported in the chat as `SystemMessage::Undelivered`. Owner rosters
    /// remain queued until confirmed or replaced by a newer roster. A
    /// failure because the token batch is empty is not the member's fault
    /// and does not count.
    pub(crate) async fn drain_pending_messages(
        &self,
        group_id: &AnonGroupId,
        recipient_user_id: &crate::domain::UserId,
        recipient_mailbox_pk: &[u8; 32],
    ) -> Result<(), AnonGroupError> {
        use prost::Message as ProstMessage;

        let pending = self
            .anon_group_repo
            .get_pending_messages_for_member(group_id, recipient_user_id)?;

        if pending.is_empty() {
            return Ok(());
        }

        tracing::info!(
            count = pending.len(),
            "Draining pending anon group messages after mailbox learned"
        );

        for (row_id, blob, attempts) in pending {
            let content = match Content::decode(blob.as_slice()) {
                Ok(c) => c,
                Err(e) => {
                    tracing::error!(
                        row_id,
                        error = %e,
                        "Pending anon group message blob failed to decode; dropping"
                    );
                    // Undecodable row is poison — remove it to avoid re-trying forever.
                    let _ = self.anon_group_repo.delete_pending_message(row_id);
                    tracing::info!(
                        row_id,
                        outcome = "invalid payload dropped",
                        "Pending anon group delivery resolved"
                    );
                    continue;
                }
            };

            let device = self
                .anon_group_repo
                .get_member(group_id, recipient_user_id)?
                .and_then(|m| m.device_id);
            match self
                .send_to_anon_mailbox(
                    recipient_user_id,
                    device,
                    recipient_mailbox_pk,
                    content.clone(),
                )
                .await
            {
                Ok(()) => {
                    // Persist the exact recipient receipt before deleting the
                    // queue row. A deletion failure cannot trigger re-encryption.
                    self.record_group_delivery(group_id, &content, recipient_user_id, "confirmed")?;
                    self.anon_group_repo.delete_pending_message(row_id)?;
                    tracing::info!(
                        row_id,
                        outcome = "confirmed",
                        "Pending anon group delivery resolved"
                    );
                }
                Err(AnonGroupError::DeliveryUnconfirmed) => {
                    // Keep the row and exact encrypted submission. Do not
                    // increment a failure ceiling or claim it was undelivered.
                    tracing::info!(
                        row_id,
                        outcome = "unconfirmed",
                        "Pending anon group delivery retained"
                    );
                    break;
                }
                Err(error) if error.identity_rejected() => {
                    self.record_group_delivery(group_id, &content, recipient_user_id, "failed")?;
                    self.anon_group_repo.delete_pending_message(row_id)?;
                }
                Err(error) if error.verifying_key() || error.awaiting_identity_acceptance() => {
                    break;
                }
                Err(e) => {
                    // Stop draining on first failure so messages stay in order.
                    if self.token_manager.available_token_count().unwrap_or(0) == 0 {
                        tracing::info!(
                            row_id,
                            "Pending anon group message waits for the token refill"
                        );
                        break;
                    }
                    if matches!(
                        content.content.as_ref(),
                        Some(content_v1::content::Content::AnonGroupMemberList(_))
                    ) {
                        // A missed roster can hold a joiner's posts forever.
                        // Keep its durable row until a deposit is confirmed or
                        // a newer roster replaces it.
                        tracing::warn!(row_id, error = %e,
                            "Owner roster remains queued for retry");
                        tracing::info!(
                            row_id,
                            outcome = "roster retry",
                            "Pending anon group delivery retained"
                        );
                        break;
                    }
                    if attempts + 1 < MAX_PARKED_ATTEMPTS {
                        tracing::info!(row_id,
                            outcome = "retry", reason = %e, "Pending anon group delivery retained");
                        tracing::warn!(
                            row_id,
                            error = %e,
                            "Failed to drain pending anon group message; leaving for retry"
                        );
                        let _ = self
                            .anon_group_repo
                            .increment_pending_message_attempts(row_id);
                        break;
                    }
                    tracing::warn!(
                        row_id,
                        error = %e,
                        "Giving up on pending anon group message"
                    );
                    self.record_group_delivery(group_id, &content, recipient_user_id, "failed")?;
                    self.anon_group_repo.delete_pending_message(row_id)?;
                    tracing::info!(row_id,
                        outcome = "failed", reason = %e, "Pending anon group delivery resolved");
                    // A timer update is no post the user wrote: the next post
                    // states the timer again, so nothing is reported.
                    if let Some(undelivered) =
                        undelivered_post(&content).filter(|_| !is_queued_timer_update(&content))
                    {
                        self.store_system_message(
                            group_id,
                            Some(*recipient_user_id),
                            undelivered,
                            TimestampNanos::now().as_u64(),
                        )?;
                    }
                    break;
                }
            }
        }

        Ok(())
    }

    /// A non-owner learns a joiner's mailbox through the owner roster, not
    /// through the JoinAck sent to the owner. Drain this poster's own rows.
    pub(crate) async fn drain_pending_after_roster(
        &self,
        group_id: &AnonGroupId,
    ) -> Result<(), AnonGroupError> {
        for member in self.anon_group_repo.get_members_with_mailbox(group_id)? {
            let Some(key) = member.mailbox_pk else {
                continue;
            };
            if !self
                .anon_group_repo
                .get_pending_messages_for_member(group_id, &member.user_id)?
                .is_empty()
            {
                tracing::info!("Owner roster supplied mailbox for queued group posts");
                self.drain_pending_messages(group_id, &member.user_id, &key)
                    .await?;
            }
        }
        Ok(())
    }

    /// Retry every parked send to a member whose mailbox is known.
    ///
    /// Driven by its own jittered loop (`CoreServices::spawn_token_refill`),
    /// not by the refill itself, so the anonymous sends that spend the new
    /// tokens are not adjacent in time to the authenticated request that
    /// fetched them (NDSS'21 §VI-F). Stops early when the batch is empty.
    pub async fn retry_parked_sends(&self) -> Result<(), AnonGroupError> {
        crate::storage::repositories::message_modifier_repo::MessageModifierRepository::new(
            self.message_service.database.clone(),
        )
        .prune_expired(TimestampNanos::now().as_u64())?;
        let current = self.current_user_id()?;
        for group in self.anon_group_repo.list_active_groups()? {
            // Before the first authoritative roster, the inviter is deliberately
            // stored as Member. Reannounce only this incomplete bootstrap, using
            // the existing mailbox and authenticated JoinAck protocol.
            if !group.is_blocked() && group.owner_id != current {
                let own = self.anon_group_repo.get_member(&group.id, &current)?;
                let owner = self
                    .anon_group_repo
                    .get_member(&group.id, &group.owner_id)?;
                let mailbox = self.anon_group_repo.get_mailbox(&group.id)?;
                if let (Some(own), Some(owner), Some(mailbox)) = (own, owner, mailbox) {
                    if owner.role == crate::domain::anon_group::AnonGroupRole::Member
                        && own.mailbox_pk == Some(mailbox.public_key)
                        && !mailbox.is_expired()
                        && self.token_manager.available_token_count().unwrap_or(0) > 0
                    {
                        if let Some(owner_key) = owner.mailbox_pk {
                            if self
                                .anon_group_repo
                                .claim_bootstrap_reannouncement(&group.id, &current)?
                            {
                                if let Err(error) = self
                                    .send_join_ack(
                                        &group.owner_id,
                                        group.id,
                                        &owner_key,
                                        &mailbox.public_key,
                                    )
                                    .await
                                {
                                    tracing::warn!(%error, "Bootstrap reannouncement failed; bounded retry retained");
                                }
                            }
                        }
                    }
                }
            }
            self.retry_held_posts_for_group(&group.id).await?;
            for member in self.anon_group_repo.get_members_with_mailbox(&group.id)? {
                if self.token_manager.available_token_count().unwrap_or(0) == 0 {
                    // Keep visiting other groups: their held posts may already
                    // have pairwise sessions and need no fresh token.
                    break;
                }
                let mailbox_pk = member
                    .mailbox_pk
                    .expect("get_members_with_mailbox guarantees mailbox_pk");
                self.drain_pending_messages(&group.id, &member.user_id, &mailbox_pk)
                    .await?;
            }
        }
        Ok(())
    }

    /// Retry a joiner's retained posts immediately after an owner roster, as
    /// well as from the periodic/startup retry loop.
    pub async fn retry_held_posts_for_group(
        &self,
        group_id: &AnonGroupId,
    ) -> Result<(), AnonGroupError> {
        let posts =
            super::send_ledger::held_posts(&self.message_service.database, &group_id.to_string())?;
        if posts.is_empty() {
            tracing::info!(
                reason = "no uninitialized held ledger rows",
                "held group post scan complete"
            );
            return Ok(());
        }
        let current = self.current_user_id()?;
        let group = self
            .anon_group_repo
            .get_group(group_id)?
            .ok_or(AnonGroupError::GroupNotFound(*group_id))?;
        let reason = if group.is_blocked() {
            Some("group blocked")
        } else {
            self.post_hold_reason(group_id, &current)?
        };
        if let Some(reason) = reason {
            for (id, _) in posts {
                tracing::info!(message_id = %id, reason, "held post still waiting");
            }
            return Ok(());
        }
        for (id, mut content) in posts {
            // Composed before the timer was known: stamp and arm it now, so
            // every member expires it (the ledger key ignores the stamp).
            let row = AnonGroupMessageId::from_string(id.clone());
            let sent_at = content.timestamp;
            self.apply_group_timer(group_id, &mut content, &row, sent_at)?;
            let message_id: crate::domain::ids::MessageId = id
                .parse()
                .map_err(|_| AnonGroupError::InvalidData("Invalid held group message ID".into()))?;
            self.message_service
                .finish_retry_row(&message_id, "sending", None)
                .map_err(|e| AnonGroupError::MessageError(e.to_string()))?;
            match self.send_message_impl(group_id, content, true).await {
                Ok(()) => {
                    let message_id = id.parse().map_err(|_| {
                        AnonGroupError::InvalidData("Invalid held group message ID".into())
                    })?;
                    self.message_service
                        .finish_retry_row(&message_id, "sent", None)
                        .map_err(|e| AnonGroupError::MessageError(e.to_string()))?;
                    tracing::info!(message_id = %id, reason = "all original recipients confirmed", "held group post released");
                }
                Err(AnonGroupError::DeliveryUnconfirmed) => {
                    tracing::info!(message_id = %id, reason = "recipient delivery pending or unconfirmed", "held post still waiting");
                }
                Err(error) => {
                    tracing::info!(message_id = %id, reason = %error, "held post still waiting");
                    break;
                }
            }
        }
        Ok(())
    }

    /// Reaction-only outcome policy: at least one confirmed remote delivery is
    /// success, including partial fanout. Never resend or re-toggle automatically.
    pub(super) async fn send_reaction_content(
        &self,
        group_id: &AnonGroupId,
        inner_content: Content,
    ) -> Result<(), AnonGroupError> {
        dispatch_reaction_content(
            group_id,
            inner_content,
            || {
                let current = self.current_user_id()?;
                self.check_group_not_blocked(group_id)?;
                let members = self.anon_group_repo.get_members_with_mailbox(group_id)?;
                Ok(members
                    .into_iter()
                    .filter(|m| m.user_id != current)
                    .filter_map(|m| m.mailbox_pk.map(|key| (m.user_id, m.device_id, key)))
                    .collect())
            },
            |(peer, device, key), content| async move {
                self.send_to_anon_mailbox(&peer, device, &key, content)
                    .await
            },
        )
        .await
    }

    /// Acknowledge an applied post to its author through their anonymous mailbox.
    pub async fn send_delivery_receipt(
        &self,
        group_id: &AnonGroupId,
        author: &crate::domain::UserId,
        sent_at: u64,
    ) -> Result<(), AnonGroupError> {
        let Some(member) = self.anon_group_repo.get_member(group_id, author)? else {
            return Ok(());
        };
        let Some(mailbox_pk) = member.mailbox_pk else {
            return Ok(());
        };
        let inner = crate::services::gateway::build_delivery_receipt_content_with_channel(
            vec![sent_at],
            Some(&ChannelId::from(*group_id).to_string()),
        );
        let content = Content {
            content: Some(content_v1::content::Content::AnonGroupMessage(Box::new(
                content_v1::AnonGroupMessage {
                    group_id: group_id.to_vec(),
                    inner_content: Some(Box::new(inner)),
                },
            ))),
            timestamp: TimestampNanos::now().as_u64(),
            padding: Self::generate_padding(160),
            ..Default::default()
        };
        self.send_to_anon_mailbox(author, member.device_id, &mailbox_pk, content)
            .await
    }

    /// Send an ephemeral message (reaction, typing, receipt) to all group members.
    ///
    /// Unlike `send_message`, this skips rate limiting since ephemeral messages
    /// are lightweight and shouldn't count against the message rate limit.
    pub async fn send_ephemeral_message(
        &self,
        group_id: &AnonGroupId,
        inner_content: Content,
    ) -> Result<(), AnonGroupError> {
        use chatter_proto::content_v1::AnonGroupMessage;

        let current_user = self.current_user_id()?;

        // Check if group is blocked (cannot send to blocked groups)
        self.check_group_not_blocked(group_id)?;

        // Verify group exists and we're a member
        let _group = self
            .anon_group_repo
            .get_group(group_id)?
            .ok_or(AnonGroupError::GroupNotFound(*group_id))?;

        // Get confirmed members (those with mailbox keys)
        let members = self.anon_group_repo.get_members_with_mailbox(group_id)?;

        // Wrap the content in AnonGroupMessage
        let group_message = AnonGroupMessage {
            group_id: group_id.to_vec(),
            inner_content: Some(Box::new(inner_content)),
        };

        let content = Content {
            kt_head: None,
            content: Some(content_v1::content::Content::AnonGroupMessage(Box::new(
                group_message,
            ))),
            ephemeral_reply_to: None,
            timestamp: TimestampNanos::now().as_u64(),
            padding: Self::generate_padding(160),
        };

        let mut sent_count = 0;
        for member in &members {
            if member.user_id == current_user {
                continue;
            }

            let mailbox_pk = member
                .mailbox_pk
                .expect("get_members_with_mailbox guarantees mailbox_pk");

            if let Err(e) = self
                .send_to_anon_mailbox(
                    &member.user_id,
                    member.device_id,
                    &mailbox_pk,
                    content.clone(),
                )
                .await
            {
                tracing::warn!("Failed to send ephemeral to member: {}", e);
            } else {
                sent_count += 1;
            }
        }

        tracing::debug!("Sent ephemeral message to group ({} members)", sent_count);
        Ok(())
    }
}

/// Failed attempts after which a parked send is given up.
const MAX_PARKED_ATTEMPTS: u32 = 5;

/// The `Undelivered` notice for a parked `Content`, if it was a user's post.
fn is_queued_timer_update(content: &Content) -> bool {
    let Some(content_v1::content::Content::AnonGroupMessage(m)) = &content.content else {
        return false;
    };
    matches!(
        m.inner_content.as_deref().and_then(|c| c.content.as_ref()),
        Some(content_v1::content::Content::DataMessage(dm))
            if crate::services::disappearing::is_timer_update(dm)
    )
}

fn undelivered_post(content: &Content) -> Option<crate::domain::message::SystemMessage> {
    let Some(content_v1::content::Content::AnonGroupMessage(m)) = &content.content else {
        return None;
    };
    let Some(content_v1::content::Content::DataMessage(dm)) =
        m.inner_content.as_deref().and_then(|c| c.content.as_ref())
    else {
        return None;
    };
    let preview = if dm.body.is_empty() && !dm.attachments.is_empty() {
        "📎 Attachment".to_string()
    } else {
        crate::domain::message::truncate_preview_text(&dm.body, 40)
    };
    Some(crate::domain::message::SystemMessage::Undelivered {
        sent_at: dm.timestamp,
        preview,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::message::SystemMessage;
    use chatter_proto::content_v1::AnonGroupMessage;

    fn wrap(inner: Content) -> Content {
        Content {
            content: Some(content_v1::content::Content::AnonGroupMessage(Box::new(
                AnonGroupMessage {
                    group_id: vec![0; 16],
                    inner_content: Some(Box::new(inner)),
                },
            ))),
            ..Default::default()
        }
    }

    #[test]
    fn only_a_users_post_is_parked_and_reported() {
        let long = "x".repeat(100);
        match undelivered_post(&wrap(build_text_content(&long, 42))) {
            Some(SystemMessage::Undelivered { sent_at, preview }) => {
                assert_eq!(sent_at, 42);
                assert_eq!(preview.chars().count(), 40);
                assert_eq!(preview, "x".repeat(40));
            }
            other => panic!("expected Undelivered, got {other:?}"),
        }

        let attachment_only = build_data_message_content("", vec![Default::default()], 7);
        assert!(matches!(
            undelivered_post(&wrap(attachment_only)),
            Some(SystemMessage::Undelivered { preview, .. }) if preview == "📎 Attachment"
        ));
    }
}

/// Production reaction fanout adapter, with injected mailbox effects for tests.
/// A partial send retains the same action locally: some peers have observed it.
/// Zero confirmed deliveries fails, including a group with no ready recipients.
async fn dispatch_reaction_content<R, G, S, F>(
    group_id: &AnonGroupId,
    inner_content: Content,
    gate: G,
    mut send: S,
) -> Result<(), AnonGroupError>
where
    G: FnOnce() -> Result<Vec<R>, AnonGroupError>,
    S: FnMut(R, Content) -> F,
    F: std::future::Future<Output = Result<(), AnonGroupError>>,
{
    let recipients = gate()?;
    if recipients.is_empty() {
        return Err(AnonGroupError::MessageError(
            "Reaction group has no ready remote recipients".into(),
        ));
    }
    let content = Content {
        kt_head: None,
        content: Some(content_v1::content::Content::AnonGroupMessage(Box::new(
            content_v1::AnonGroupMessage {
                group_id: group_id.to_vec(),
                inner_content: Some(Box::new(inner_content)),
            },
        ))),
        ephemeral_reply_to: None,
        timestamp: TimestampNanos::now().as_u64(),
        padding: AnonGroupService::generate_padding(160),
    };
    let mut delivered = 0;
    let mut failed = 0;
    let mut first_error = None;
    for recipient in recipients {
        match send(recipient, content.clone()).await {
            Ok(()) => delivered += 1,
            Err(error) => {
                failed += 1;
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
        }
    }
    if delivered == 0 {
        return Err(first_error
            .unwrap_or_else(|| AnonGroupError::MessageError("Reaction delivery failed".into())));
    }
    if failed > 0 {
        tracing::warn!(
            delivered,
            failed,
            "Reaction partially delivered; retaining original action without automatic retry"
        );
    }
    Ok(())
}

#[cfg(test)]
#[path = "../anonymous_reaction_test_fixture.rs"]
mod reaction_test_fixture;

#[cfg(test)]
mod reaction_outcome_tests {
    use super::*;
    use crate::client::conversation::ConversationError;
    use crate::domain::UserId;
    use crate::domain::message::ConversationType;
    use prost::Message as _;
    use reaction_test_fixture::{Fixture, assert_encoded_action};
    use std::cell::RefCell;

    #[tokio::test]
    async fn actual_group_reaction_adapter_gates_total_failure_and_keeps_partial_action() {
        for remove in [false, true] {
            for mode in [
                "blocked",
                "missing",
                "unready",
                "all_failed",
                "partial",
                "delivered",
            ] {
                let fixture = Fixture::new(ConversationType::AnonGroup, remove);
                let group = AnonGroupId::new();
                let recipients = vec![
                    (UserId::new(), [1; 32]),
                    (UserId::new(), [2; 32]),
                    (UserId::new(), [3; 32]),
                ];
                let captured = RefCell::new(Vec::new());
                let inner =
                    crate::services::gateway::builders::build_reaction_content_with_channel_at(
                        "A",
                        remove,
                        &fixture.author.to_string(),
                        100,
                        None,
                        20,
                    );
                let dispatch = dispatch_reaction_content(
                    &group,
                    inner,
                    || match mode {
                        "blocked" => Err(AnonGroupError::GroupBlocked(group)),
                        "missing" => Err(AnonGroupError::GroupNotFound(group)),
                        "unready" => Ok(vec![]),
                        _ => Ok(recipients),
                    },
                    |(_, key), content| {
                        let encoded = content.encode_to_vec();
                        let decoded = Content::decode(encoded.as_slice()).unwrap();
                        let Some(content_v1::content::Content::AnonGroupMessage(wrapped)) =
                            decoded.content
                        else {
                            panic!("group wrapper");
                        };
                        assert_eq!(wrapped.group_id, group.to_vec());
                        assert_encoded_action(
                            wrapped.inner_content.as_deref().unwrap(),
                            remove,
                            20,
                            &fixture.author,
                        );
                        captured.borrow_mut().push(encoded);
                        async move {
                            tokio::task::yield_now().await;
                            if mode == "all_failed" || (mode == "partial" && key != [2; 32]) {
                                Err(AnonGroupError::MessageError(
                                    "injected mailbox failure".into(),
                                ))
                            } else {
                                Ok(())
                            }
                        }
                    },
                );
                fixture
                    .finish(
                        async { dispatch.await.map_err(ConversationError::from) },
                        remove,
                        20,
                        matches!(mode, "partial" | "delivered"),
                    )
                    .await;
                let captured = captured.borrow();
                assert_eq!(
                    captured.len(),
                    if matches!(mode, "all_failed" | "partial" | "delivered") {
                        3
                    } else {
                        0
                    }
                );
                // Same envelope/action for each attempted peer, no repair/re-toggle.
                assert!(captured.windows(2).all(|pair| pair[0] == pair[1]));
            }
        }
    }
}
