//! Domain event handler for UI updates.
//!
//! This is the single entry point for all UI updates from incoming events.
//! Protocol concerns (receipts, convergence, sender keys) are handled by
//! core's `InboxEventProcessor` before events reach here.
//!
//! ```text
//! Polling → InboxEventProcessor (core) → DomainEvent → domain_handler (this module)
//! ```

use slint::ComponentHandle;
mod anon;
#[cfg(feature = "call-ui")]
#[cfg(feature = "call-ui")]
mod calls;
mod helpers;
pub(crate) use helpers::{recompute_total_unread, update_unread_count};
mod messaging;
pub(crate) use messaging::set_own_status_at;
mod sessions;
mod social;

use std::sync::Arc;

use slint::Weak;

use crate::MainWindow;
use chatter_core::client::ChatterClient;
use chatter_core::events::DomainEvent;

/// Handle a domain event for UI updates only.
///
/// This function should contain NO protocol logic - only UI updates.
/// Protocol concerns are handled by `InboxEventProcessor` before events reach here.
pub async fn handle_domain_event(
    event: DomainEvent,
    window: &Weak<MainWindow>,
    ui_ctx: &Arc<ChatterClient>,
) {
    match event {
        // Update discovery has its own subscriber and does not alter chat state.
        DomainEvent::UpdateCheckRequested => {}
        // =========================================================================
        // DM Bootstrap Completed
        // =========================================================================
        DomainEvent::DmBootstrapCompleted {
            peer_id,
            sent_timestamps,
        } => {
            messaging::handle_dm_bootstrap_completed(window, ui_ctx, peer_id, sent_timestamps);
        }

        // =========================================================================
        // Friend Request Updates
        // =========================================================================
        DomainEvent::FriendRequestsUpdated { received, sent } => {
            social::handle_friend_requests_updated(window, ui_ctx, received, sent).await;
        }

        // =========================================================================
        // Friend Accepted
        // =========================================================================
        DomainEvent::FriendAccepted { friend_id } => {
            social::handle_friend_accepted(window, ui_ctx, friend_id);
            // Friend just became mutual → Friends-tab list grows.
            crate::bin_ui::features::auth::initial_data::refresh_friends_list(
                window.clone(),
                ui_ctx.clone(),
            );
        }

        // =========================================================================
        // Call Key Offer (Incoming Call)
        // =========================================================================
        #[cfg(feature = "call-ui")]
        DomainEvent::CallKeyOfferReceived {
            call_id,
            peer_id,
            ephemeral_public_key,
            pq_encapsulation_key: _,
            call_type,
            is_identity_verified,
            identity_warning,
            caller_name,
            timestamp,
        } => {
            calls::handle_call_key_offer(
                window,
                ui_ctx,
                call_id,
                peer_id,
                ephemeral_public_key,
                call_type,
                is_identity_verified,
                identity_warning,
                caller_name,
                timestamp,
            );
        }
        #[cfg(not(feature = "call-ui"))]
        DomainEvent::CallKeyOfferReceived { .. } => {
            tracing::debug!("Ignoring CallKeyOfferReceived (desktop-media disabled)");
        }

        // =========================================================================
        // Call Key Answer + Group Call Key
        // Handled by calls/event_handlers.rs (wire_call_key_answer_handler)
        // which delegates to key_exchange for ECDH and call_service for group keys.
        // =========================================================================
        DomainEvent::CallKeyAnswerReceived { .. } | DomainEvent::GroupCallSignalReceived { .. } => {
        }

        // =========================================================================
        // Call Hangup
        // =========================================================================
        #[cfg(feature = "call-ui")]
        DomainEvent::CallHangupReceived {
            call_id,
            peer_id,
            reason,
        } => {
            calls::handle_call_hangup(window, call_id, peer_id, reason);
        }
        #[cfg(not(feature = "call-ui"))]
        DomainEvent::CallHangupReceived { .. } => {
            tracing::debug!("Ignoring CallHangupReceived (desktop-media disabled)");
        }

        // =========================================================================
        // Typing Indicators (pass-through / no-op)
        // =========================================================================
        DomainEvent::TypingStarted {
            user_id,
            channel_id,
            timestamp,
        } => {
            super::unified_actions::handle_typing(
                window,
                ui_ctx,
                super::unified_actions::EventSource::Channel(channel_id),
                user_id,
                timestamp,
                true,
            );
        }

        DomainEvent::TypingStopped {
            user_id,
            channel_id,
            timestamp,
        } => {
            super::unified_actions::handle_typing(
                window,
                ui_ctx,
                super::unified_actions::EventSource::Channel(channel_id),
                user_id,
                timestamp,
                false,
            );
        }

        // =========================================================================
        // Message Events (handled by EventHandlers state store)
        // =========================================================================
        DomainEvent::MessageReceived { ref message } => {
            // Profile-key changes already emit ProfileKeyReceived in core;
            // UserProfileUpdated refreshes the committed profile separately.
            // A normal message only patches its own sidebar row.
            messaging::handle_message_received(window, ui_ctx, message.clone()).await;
        }

        DomainEvent::MessageDeliveryChanged {
            message_id, status, ..
        } => {
            messaging::handle_persisted_delivery_status(
                window,
                ui_ctx,
                message_id.to_string(),
                status,
            );
        }

        // Receipt events: update checkmarks (✓✓) in the Slint message model.
        // Only for the open secret chat or private group they belong to.
        DomainEvent::MessagesDelivered {
            recipient_id,
            message_timestamps,
            ..
        } => {
            // The event names no conversation; its sender must be in this one.
            let from_open_chat = match ui_ctx.active_conversation() {
                chatter_core::state::ActiveConversation::AnonDm(id) => ui_ctx
                    .get_anon_dm_conversation(&id)
                    .is_some_and(|dm| dm.peer_id == recipient_id),
                chatter_core::state::ActiveConversation::AnonGroup(id) => {
                    ui_ctx.get_anon_group_member(&id, &recipient_id).is_some()
                }
                _ => false,
            };
            if from_open_chat {
                messaging::handle_delivery_status_update(window, message_timestamps, "delivered");
            }
        }

        DomainEvent::MessagesRead {
            message_timestamps,
            channel_id,
            ..
        } => {
            if receipt_is_for_open_chat(&ui_ctx.active_conversation(), channel_id) {
                messaging::handle_delivery_status_update(window, message_timestamps, "read");
            }
        }

        // Reaction UI updates: update emoji summary on the message bubble + sidebar
        // Uses Signal-style (sender_id, sent_at_ns) composite key for matching.
        DomainEvent::ReactionAdded {
            scope,
            sender_id,
            sent_at_ns,
            ..
        } => {
            messaging::handle_reaction_update(window, ui_ctx, &scope, &sender_id, sent_at_ns);
        }
        DomainEvent::ReactionRemoved {
            scope,
            sender_id,
            sent_at_ns,
            ..
        } => {
            messaging::handle_reaction_update(window, ui_ctx, &scope, &sender_id, sent_at_ns);
        }

        DomainEvent::ReactionSnapshotChanged {
            scope,
            sender_id,
            sent_at_ns,
        } => {
            messaging::handle_reaction_update(window, ui_ctx, &scope, &sender_id, sent_at_ns);
        }
        // Edit UI update: replace message content in-place
        DomainEvent::MessageEdited {
            message_id,
            new_content,
            channel_id,
            conversation_type,
            author_id,
            target_sent_timestamp,
        } => {
            use chatter_core::domain::message::MessageContent;
            let new_text = match &new_content {
                MessageContent::Text(t) => t.clone(),
                MessageContent::Mixed(m) => m.text.clone().unwrap_or_default(),
                MessageContent::AI(ai) => ai.text.clone(),
                _ => String::new(),
            };
            messaging::handle_message_edit(
                window,
                ui_ctx,
                channel_id,
                conversation_type,
                &message_id.to_string(),
                author_id,
                target_sent_timestamp,
                &new_text,
            );
        }

        // Delete for everyone: remove the (author, timestamp) bubble from the
        // open view. A DM delete may name no channel; the DM is the author's.
        DomainEvent::MessageDeleted {
            author_id,
            channel_id,
            target_sent_timestamp,
            ..
        } => {
            messaging::handle_message_delete(
                window,
                ui_ctx,
                channel_id.unwrap_or_else(|| author_id.into()),
                messaging::DeleteTarget::AuthorTimestamp {
                    author: author_id,
                    sent_at: target_sent_timestamp,
                },
            );
        }

        // A delete-for-me made on a sibling device. Core's state store drops
        // it from storage; the open chat has to drop the bubble too.
        DomainEvent::DeleteForMeSync {
            conversation_id,
            target_message_id,
            ..
        } => {
            messaging::handle_message_delete(
                window,
                ui_ctx,
                conversation_id,
                messaging::DeleteTarget::Id(target_message_id),
            );
        }

        // Read here: everything in these conversations is read. Also the
        // foreground catch-up (`set_app_visible`), which has no UI caller to
        // clear the badge, so without this the row kept a stale count until
        // the next rebuild.
        DomainEvent::ConversationsRead {
            conversation_ids,
            from_other_device: false,
        } => {
            let ui_ctx = ui_ctx.clone();
            crate::run_ui!(window, |w| {
                for id in &conversation_ids {
                    helpers::update_unread_count(&w, &ui_ctx, &id.to_string(), 0);
                    crate::bin_ui::features::sidebar::refresh_section_member(
                        &w,
                        &ui_ctx,
                        &id.to_string(),
                    );
                }
            });
        }
        // Read on another of our devices: core marked the messages read;
        // rows and badges are rebuilt from storage (a sync can read only some).
        DomainEvent::ConversationsRead {
            conversation_ids,
            from_other_device: true,
        } => {
            crate::bin_ui::features::sidebar::rebuild_chat_list(window, ui_ctx);
            let ui_ctx = ui_ctx.clone();
            crate::run_ui!(window, |w| {
                for id in &conversation_ids {
                    crate::bin_ui::features::sidebar::refresh_section_member(
                        &w,
                        &ui_ctx,
                        &id.to_string(),
                    );
                }
                helpers::recompute_total_unread(&w, &ui_ctx);
            });
        }

        // No Slint model update needed
        DomainEvent::ViewedReceipt { .. } => {}

        DomainEvent::MessagePinned {
            message_id,
            pinner_id,
            channel_id,
            conversation_type,
            target_sent_timestamp,
        } => {
            helpers::handle_pin_ui_update(
                window,
                ui_ctx,
                channel_id,
                conversation_type,
                message_id,
                pinner_id,
                target_sent_timestamp,
                false,
            );
        }

        DomainEvent::MessageUnpinned {
            message_id,
            unpinner_id,
            channel_id,
            conversation_type,
            target_sent_timestamp,
        } => {
            helpers::handle_pin_ui_update(
                window,
                ui_ctx,
                channel_id,
                conversation_type,
                message_id,
                unpinner_id,
                target_sent_timestamp,
                true,
            );
        }

        // =========================================================================
        // Protocol Events (handled by InboxEventProcessor, no UI action needed)
        // =========================================================================
        DomainEvent::KeyExchangeReceived { .. }
        | DomainEvent::SenderKeyReceived { .. }
        | DomainEvent::GroupMailboxReceived { .. } => {
            // Protocol events - no direct UI action
        }

        // Attachment ready: fetch its preview and, for small images, the full blob.
        // When the receiver gets a message with attachments, the attachment metadata
        // may not be available yet during MessageReceived handling. AttachmentReady
        // fires after the attachment pointer is processed and stored.
        DomainEvent::AttachmentReady {
            attachment,
            channel_id,
            ..
        } => {
            let downloadable = if attachment.needs_download() {
                vec![attachment]
            } else {
                vec![]
            };
            if !downloadable.is_empty() {
                let ui_ctx_dl = ui_ctx.clone();
                let weak = window.clone();
                let conv_id = channel_id.to_string();
                let download_session = ui_ctx_dl.session_guard();
                let download_owner = crate::bin_ui::features::history_owner::HistoryOwner::capture(
                    &ui_ctx_dl,
                    ui_ctx_dl.active_conversation(),
                );
                tokio::spawn(async move {
                    super::attachment_download::download_attachments(
                        &downloadable,
                        ui_ctx_dl,
                        weak,
                        conv_id,
                        false,
                        download_session,
                        download_owner,
                    )
                    .await;
                });
            }
        }

        // Per-file outgoing upload progress: update just the matching tile on
        // the in-flight bubble so a multi-file send streams (queued → uploading
        // → sent) instead of landing as one block.
        DomainEvent::AttachmentUploadProgress {
            attachment_id,
            state,
        } => {
            let weak = window.clone();
            let id = attachment_id.to_string();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(w) = weak.upgrade() {
                    crate::bin_ui::features::chat_actions::update_attachment_upload_state(
                        &w, &id, state,
                    );
                }
            });
        }

        // =========================================================================
        // Anonymous Group Events
        // =========================================================================
        DomainEvent::AnonGroupInviteReceived {
            group_id,
            group_name,
            inviter_id,
            ..
        } => {
            anon::handle_group_invite_received(window, ui_ctx, group_id, group_name, inviter_id);
        }

        DomainEvent::AnonGroupJoined { group_id } => {
            anon::handle_group_joined(window, ui_ctx, group_id);
        }

        DomainEvent::AnonGroupMemberJoined {
            group_id, user_id, ..
        } => {
            anon::handle_group_member_joined(window, ui_ctx, group_id, user_id);
        }

        DomainEvent::AnonGroupMemberLeft { group_id, user_id } => {
            anon::handle_group_member_left(window, ui_ctx, group_id, user_id);
        }

        DomainEvent::AnonGroupMemberKicked {
            group_id,
            user_id,
            kicked_by,
        } => {
            anon::handle_group_member_kicked(window, ui_ctx, group_id, user_id, kicked_by);
        }

        DomainEvent::AnonGroupBootstrapComplete { group_id } => {
            anon::handle_group_bootstrap_complete(group_id);
        }

        DomainEvent::AnonGroupMemberListReceived {
            group_id,
            ref members,
        } => {
            anon::handle_group_member_list_received(window, ui_ctx, group_id, members.len());
        }

        DomainEvent::AnonGroupUpdated {
            group_id,
            updated_by,
            ..
        } => {
            anon::handle_group_updated(window, ui_ctx, group_id, updated_by);
        }

        // =========================================================================
        // Anonymous DM Events
        // =========================================================================
        DomainEvent::AnonDmRequestReceived { .. } => {
            anon::handle_dm_request_received(window, ui_ctx);
        }

        DomainEvent::AnonDmRequestAccepted {
            conversation_id,
            peer_id,
            ..
        } => {
            anon::handle_dm_request_accepted(window, ui_ctx, conversation_id, peer_id);
            crate::bin_ui::features::chat::open::dm::refresh_open_anon_dm(
                window,
                ui_ctx,
                conversation_id,
            );
            // Accepted → anon peer becomes a Friends-tab contact.
            crate::bin_ui::features::auth::initial_data::refresh_friends_list(
                window.clone(),
                ui_ctx.clone(),
            );
        }

        // The peer ended the secret chat; core deleted it.
        DomainEvent::AnonDmEnded { conversation_id } => {
            crate::bin_ui::features::sidebar::conversation_removed(
                window,
                ui_ctx,
                chatter_core::state::ActiveConversation::AnonDm(conversation_id),
            );
        }

        // The peer declined our request; core marked it Declined.
        // The list row too, or it keeps "(pending) Waiting for response".
        DomainEvent::AnonDmDeclined { conversation_id } => {
            crate::bin_ui::features::chat::open::dm::refresh_open_anon_dm(
                window,
                ui_ctx,
                conversation_id,
            );
            anon::refresh_chat_list(window, ui_ctx);
        }

        DomainEvent::AnonDmInitReceived { .. } => {
            anon::refresh_chat_list(window, ui_ctx);
        }

        // =========================================================================
        // Message Send Events
        // =========================================================================
        DomainEvent::MessageSendFailed {
            channel_id,
            error,
            message_timestamps,
        } => {
            messaging::handle_message_send_failed(window, channel_id, error, message_timestamps);
        }

        DomainEvent::MessageSent {
            conversation,
            preview,
            at,
        } => {
            messaging::handle_message_sent(window, ui_ctx, conversation, preview, at);
        }

        // =========================================================================
        // Channel Member Events
        // =========================================================================
        DomainEvent::ChannelMemberJoined {
            channel_id,
            user_id,
            display_name: _,
            message,
        } => {
            messaging::handle_message_received(window, ui_ctx, message).await;
            messaging::update_active_channel_member_count(window, ui_ctx, channel_id);
            // We rejoined a channel that is open as read-only: give the
            // composer back, as a leave took it away.
            if ui_ctx.session_current_user_id() == Some(user_id) {
                crate::bin_ui::features::chat::refresh_send_notice(window, ui_ctx, channel_id);
            }
        }

        DomainEvent::ChannelMemberLeft {
            channel_id,
            user_id,
            display_name: _,
            message,
        } => {
            // We left, or were kicked or banned: core dropped our membership,
            // so the composer gives way to the notice and the sidebar row is
            // rebuilt from core (its preview, and no "Leave channel" in its menu).
            let we_left = ui_ctx.session_current_user_id() == Some(user_id);
            messaging::handle_message_received(window, ui_ctx, message).await;
            messaging::update_active_channel_member_count(window, ui_ctx, channel_id);
            if we_left {
                crate::bin_ui::features::chat::refresh_send_notice(window, ui_ctx, channel_id);
                crate::bin_ui::features::sidebar::rebuild_chat_list(window, ui_ctx);
                crate::bin_ui::features::sidebar::sections::refresh_sections_ui(window, ui_ctx);
            }
        }

        // Core persisted this event. Reload the same metadata/sidebar paths
        // used by Save, including icon and description, with UI-time guards.
        DomainEvent::ChannelUpdated { channel_id, .. } => {
            let session_revision = ui_ctx.auth_snapshot().session_revision;
            let opened = ui_ctx.active_conversation();
            let metadata = ui_ctx
                .get_channel_local(&channel_id)
                .as_ref()
                .map(crate::bin_ui::features::chat::open::channel::ChannelMetadata::from_channel);
            let rows = ui_ctx.sidebar_rows();
            let saved = crate::bin_ui::features::sidebar::SavedPreview::read(ui_ctx);
            let weak = window.clone();
            let ctx = ui_ctx.clone();
            let _ = slint::invoke_from_event_loop(move || {
                let Some(w) = weak.upgrade() else { return };
                if !ctx.composer_session_is_current(session_revision) {
                    return;
                }
                saved.apply(&w, &ctx);
                crate::bin_ui::features::sidebar::apply_chat_list(&w, &ctx, rows);
                if opened == chatter_core::state::ActiveConversation::Channel(channel_id)
                    && ctx.active_conversation() == opened
                {
                    if let Some(metadata) = metadata {
                        metadata.apply(&w);
                    }
                }
            });
        }

        // A member's role or moderator mute changed (server `MemberUpdated`).
        // Core persisted it to the membership repo; refresh the member view and,
        // in case it was our own mute, the composer notice.
        DomainEvent::ChannelMemberUpdated {
            channel_id,
            user_id: _,
            role: _,
        } => {
            messaging::update_active_channel_member_count(window, ui_ctx, channel_id);
            crate::bin_ui::features::chat::show_send_notice(window, ui_ctx, channel_id);
        }

        // =========================================================================
        // User Presence Updates
        // =========================================================================
        DomainEvent::UserPresenceChanged {
            user_id, presence, ..
        } => {
            social::handle_presence_changed(window, ui_ctx, user_id, presence);
        }

        // =========================================================================
        // Anonymous DM Profile Updates
        // =========================================================================
        DomainEvent::AnonDmProfileUpdated {
            conversation_id,
            display_name,
            avatar,
            avatar_url,
            ..
        } => {
            crate::bin_ui::features::chat::open::dm::refresh_open_anon_dm(
                window,
                ui_ctx,
                conversation_id,
            );
            social::handle_anon_dm_profile_updated(
                window,
                ui_ctx,
                conversation_id,
                display_name,
                avatar,
                avatar_url,
            );
            // Name/avatar changed — refresh Friends-tab row too.
            crate::bin_ui::features::auth::initial_data::refresh_friends_list(
                window.clone(),
                ui_ctx.clone(),
            );
        }

        // A note-to-self sent from a sibling device. Core stored it; show it
        // like any received message (inserted only if Saved Messages is open).
        DomainEvent::MessageSnapshotChanged { message } => {
            messaging::handle_message_received(window, ui_ctx, message).await;
        }

        // Catch-up announces newly inserted messages individually; this cycle
        // summary also reconciles sidebar rows, friends and block-list changes.
        // Rebuild rows from storage as every DM receive does (`refresh_chat_list`).
        DomainEvent::SyncComplete {
            messages_synced,
            blocks_changed,
            ..
        } => {
            // Friends were painted from storage at startup. This cycle is
            // the reconcile: membership and live presence, or the same
            // stored rows if the server is still down. A block change also
            // rebuilds the Blocked tab (that list is already local).
            crate::bin_ui::features::auth::initial_data::refresh_friends_list(
                window.clone(),
                ui_ctx.clone(),
            );
            if blocks_changed {
                crate::bin_ui::features::modals::friends::refresh_blocked_users(
                    window.clone(),
                    ui_ctx,
                );
            }
            if messages_synced > 0 || blocks_changed {
                crate::bin_ui::features::sidebar::rebuild_chat_list(window, ui_ctx);
                let ui_ctx = ui_ctx.clone();
                crate::run_ui!(window, |w| {
                    crate::bin_ui::features::sidebar::refresh_section_badges(&w, &ui_ctx);
                    helpers::recompute_total_unread(&w, &ui_ctx);
                });
            }
        }

        // Multi-device lifecycle: a sibling device just joined this account.
        // Log it (OS toast already fired from core via NotificationService)
        // and refresh the sessions/devices modal if it's currently open so
        // the new entry appears without manual re-fetch.
        DomainEvent::DeviceLinked {
            device_name,
            approved_by_self,
            ..
        } => {
            sessions::handle_device_linked(window, ui_ctx, device_name, approved_by_self);
        }
        // Events with no UI render — core handles the work, UI doesn't
        // surface anything to the user.
        DomainEvent::PushWakeup { .. } => {}
        // A call ended mid-session: repaint the Calls badge, and the list if
        // it is loaded, now rather than at the next restart or Calls open.
        DomainEvent::CallHistoryChanged => {
            let missed = ui_ctx.missed_call_count().await as i32;
            let ui_ctx = ui_ctx.clone();
            crate::run_ui!(window, |w| {
                w.global::<crate::CallView>().set_missed_call_count(missed);
                #[cfg(feature = "call-ui")]
                crate::bin_ui::features::calls::history::refresh_in_place(&w, &ui_ctx);
            });
        }
        DomainEvent::DmSessionHealed { .. } | DomainEvent::PeerKeyVerificationUpdated { .. } => {}
        DomainEvent::KeyTransparencyHistoryUnverified => {
            crate::run_ui!(window, |w| {
                w.set_toast_message(
                    chatter_i18n::tr("Could not verify the Key Transparency log history.").into(),
                );
                w.set_toast_variant("error".into());
                w.set_toast_visible(true);
            });
        }
        DomainEvent::PeerDevicesChanged { .. } => {}
        // A peer's identity key changed while we were running. If their
        // conversation is the one on screen, raise the prompt now rather than
        // at the next open — the user is likely mid-typing into a DM that has
        // just stopped being able to send.
        DomainEvent::PeerIdentityChanged { peer_user_id, .. } => {
            let ui_ctx = ui_ctx.clone();
            let _ = window.upgrade_in_event_loop(move |w| {
                if crate::bin_ui::features::chat::identity_change::active_peer(&ui_ctx)
                    == Some(peer_user_id)
                {
                    crate::bin_ui::features::chat::identity_change::refresh(
                        &w,
                        &ui_ctx,
                        &peer_user_id,
                    );
                }
            });
        }
        DomainEvent::OwnIdentityChanged { user_id } => {
            let ui_ctx = ui_ctx.clone();
            let _ = window.upgrade_in_event_loop(move |w| {
                if ui_ctx.auth_snapshot().current_user_id == Some(user_id) {
                    crate::bin_ui::features::chat::identity_change::refresh_own(&w, &ui_ctx);
                }
            });
        }
        // Server-managed profile updated. Core already upserted user_repo.
        // Refresh display_name + status across sidebar / header / profile
        // modal in real time, then refresh friends-list (Friends tab).
        DomainEvent::UserProfileUpdated {
            user_id,
            display_name,
            status_message,
            avatar_bytes,
            ..
        } => {
            // Our own profile, edited here or on a linked device: core adopts
            // the name into the session; the handler repaints own surfaces.
            let own = ui_ctx.adopt_own_profile_update(&user_id, &display_name);
            social::handle_user_profile_updated(
                window,
                ui_ctx,
                own,
                user_id,
                status_message,
                avatar_bytes,
            );
            crate::bin_ui::features::auth::initial_data::refresh_friends_list_local(
                window.clone(),
                ui_ctx.clone(),
            );
            // Rebuild directly from the committed profile. A ListFriends
            // response can lag this live event and overwrite its new name.
            crate::bin_ui::features::sidebar::sections::refresh_sections_ui(window, ui_ctx);
            crate::bin_ui::features::sidebar::rebuild_chat_list(window, ui_ctx);
        }
        // =========================================================================
        // Channel Lifecycle (INFRA-29)
        // =========================================================================
        // Core has already written the authoritative local state for each of
        // these; the UI's job is to stop showing what is no longer true.
        DomainEvent::ChannelCreated { .. } | DomainEvent::ChannelArchivedChanged { .. } => {
            crate::bin_ui::features::auth::load_initial_data(window.clone(), ui_ctx).await;
        }

        DomainEvent::ChannelModerationAction {
            channel_id,
            action,
            reason,
            is_self,
            ..
        } => {
            if is_self {
                // An open chat stays open: it is read-only now, its composer
                // replaced by the notice (ChannelMemberLeft refreshes both).
                let removed = matches!(action.as_str(), "KICK" | "BAN");
                let text = ChatterClient::channel_event_notice(
                    chatter_core::client::channels::ChannelEventNotice::Moderation {
                        action: action.as_str(),
                        reason: reason.as_deref(),
                    },
                );
                let variant = if matches!(action.as_str(), "UNMUTE" | "UNBAN") {
                    "success"
                } else {
                    "error"
                };
                let weak = window.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(w) = weak.upgrade() {
                        w.set_toast_message(text.into());
                        w.set_toast_variant(variant.into());
                        w.set_toast_visible(true);
                    }
                });
                if removed {
                    crate::bin_ui::features::auth::load_initial_data(window.clone(), ui_ctx).await;
                }
            } else {
                // Someone else was moderated: the roster changed.
                messaging::update_active_channel_member_count(window, ui_ctx, channel_id);
            }
        }

        // A received invite only changes the invites list — on reconnect core
        // re-announces every pending one, and a full reload per invite was N
        // reloads. A response (a join) changes the channel list too.
        DomainEvent::ChannelInviteReceived { .. } => {
            crate::bin_ui::features::modals::load_channel_invites(window.clone(), ui_ctx);
        }
        DomainEvent::ChannelInviteResponded { .. } => {
            crate::bin_ui::features::modals::load_channel_invites(window.clone(), ui_ctx);
            crate::bin_ui::features::auth::load_initial_data(window.clone(), ui_ctx).await;
        }

        // Core decided what the notice says (`MembershipNotice::user_text`).
        DomainEvent::ChannelMembershipNotice { channel_id, notice } => {
            // The banner (and the send block it explains) may have changed.
            crate::bin_ui::features::chat::show_send_notice(window, ui_ctx, channel_id);
            let text = notice.user_text();
            let variant = if notice.is_problem() {
                "error"
            } else {
                "success"
            };
            let weak = window.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(w) = weak.upgrade() {
                    w.set_toast_message(text.into());
                    w.set_toast_variant(variant.into());
                    w.set_toast_visible(true);
                }
            });
        }

        // The saga said no. Core already re-read the channel from the server,
        // so a refresh drops whatever optimistic row this client was showing;
        // the toast is what stops the user waiting for an operation that is
        // never going to land.
        DomainEvent::ChannelOperationFailed { code, message, .. } => {
            let text = ChatterClient::channel_event_notice(
                chatter_core::client::channels::ChannelEventNotice::OperationFailed {
                    code: &code,
                    message: &message,
                },
            );
            let weak = window.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(w) = weak.upgrade() {
                    w.set_toast_message(text.into());
                    w.set_toast_variant("error".into());
                    w.set_toast_visible(true);
                }
            });
            crate::bin_ui::features::auth::load_initial_data(window.clone(), ui_ctx).await;
        }
    }
}

/// A read receipt moves ticks only in the secret chat or private group it
/// names; other conversations get theirs from `MessageDeliveryChanged`.
fn receipt_is_for_open_chat(
    open: &chatter_core::state::ActiveConversation,
    channel_id: Option<chatter_core::domain::ids::ChannelId>,
) -> bool {
    open.is_anon() && channel_id.is_some_and(|id| open.is_for_channel(id))
}

#[cfg(test)]
mod receipt_scope_tests {
    use super::receipt_is_for_open_chat;
    use chatter_core::domain::anon_dm::AnonDmId;
    use chatter_core::domain::ids::ChannelId;
    use chatter_core::state::ActiveConversation;

    #[test]
    fn a_read_receipt_moves_ticks_only_in_its_own_secret_chat() {
        let (open, other) = (AnonDmId::new(), AnonDmId::new());
        let conversation = ActiveConversation::AnonDm(open);
        assert!(receipt_is_for_open_chat(&conversation, Some(open.into())));
        assert!(!receipt_is_for_open_chat(&conversation, Some(other.into())));
        assert!(!receipt_is_for_open_chat(&conversation, None));
        let channel = ChannelId::new();
        assert!(!receipt_is_for_open_chat(
            &ActiveConversation::Channel(channel),
            Some(channel)
        ));
    }
}
