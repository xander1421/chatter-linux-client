//! Anonymous DM request event handler.
//!
//! Subscribes to the typed `AnonDmRequestEvent` stream on [`ChatterClient`]
//! to maintain the "pending requests" list for the FriendsModal. Also keeps
//! a second subscription on the broad client event stream for the handful of
//! anon-DM-specific UI side effects that still need to run in parallel with
//! `domain_handler` (read-receipt dispatch on active anon DMs, plus anon-DM
//! action events that use `unified_actions` helpers).

use slint::ComponentHandle;
use std::sync::Arc;

use slint::{Model, ModelRc, VecModel, Weak};

use crate::bin_ui::features::auth::inbox::unified_actions::{self, EventSource};
use crate::{FriendRequestData, MainWindow};
use chatter_core::client::ChatterClient;
use chatter_core::client::events::AnonDmRequestEvent;

/// Spawn anonymous DM request handler to process incoming request events.
///
/// Two cooperating subscriptions are spawned:
///
/// 1. A typed [`AnonDmRequestEvent`] stream — feeds the "pending requests"
///    list in the FriendsModal (incoming request, outgoing-request accepted,
///    NDSS'21 ECIES init).
/// 2. The broad SDK event stream — delivers anon-DM action events (typing,
///    pins, deletes, receipts, edits) to the shared `unified_actions`
///    helpers, plus the active-conversation read-receipt dispatch triggered
///    by `MessageReceived`.
///
/// Returns handles for both background subscriber tasks so the session task
/// registry can abort both loops on logout or re-login.
pub fn spawn_anon_dm_request_handler(
    weak_window: Weak<MainWindow>,
    ui_ctx: &Arc<ChatterClient>,
) -> [tokio::task::JoinHandle<()>; 2] {
    // ── Typed request stream: adds/updates the pending requests list. ───
    let request_handle = spawn_request_stream(weak_window.clone(), ui_ctx.clone());

    // ── Broad action stream: keeps unified_actions + read receipt behaviour. ─
    let action_handle = spawn_action_stream(weak_window, ui_ctx.clone());

    [request_handle, action_handle]
}

/// Subscribe to the narrow [`AnonDmRequestEvent`] stream and update the
/// pending requests / sidebar UI.
fn spawn_request_stream(
    weak_window: Weak<MainWindow>,
    ui_ctx: Arc<ChatterClient>,
) -> tokio::task::JoinHandle<()> {
    let mut event_rx = ui_ctx.subscribe_anon_dm_requests();

    tokio::spawn(async move {
        tracing::info!("[ANON_DM_HANDLER] Started listening for anon DM request events");
        loop {
            let event = match event_rx.recv().await {
                Ok(event) => event,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                    tracing::warn!(
                        dropped_count = n,
                        "[ANON_DM_HANDLER] Request receiver lagged; rebuilding from storage"
                    );
                    super::friends::refresh_private_requests(weak_window.clone(), &ui_ctx).await;
                    continue;
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            };
            match event {
                AnonDmRequestEvent::Received {
                    conversation_id,
                    sender_id,
                    sender_mailbox_pk: _,
                    intro_message,
                    profile_key: _,
                    sender_display_name,
                    sender_avatar,
                } => {
                    // Display name is required - reject if missing
                    let sender_name = match sender_display_name {
                        Some(name) if !name.is_empty() => name,
                        _ => {
                            tracing::warn!(
                                conversation_id = %conversation_id,
                                sender_id = %sender_id,
                                "Ignoring anon DM request with missing display name"
                            );
                            continue;
                        }
                    };
                    tracing::info!(
                        conversation_id = %conversation_id,
                        sender_id = %sender_id,
                        sender_name = %sender_name,
                        has_intro = intro_message.is_some(),
                        has_avatar = sender_avatar.is_some(),
                        "Received anonymous DM request - adding to pending list"
                    );

                    // Add to pending requests in UI (no auto-accept)
                    let conv_id_str = conversation_id.to_string();
                    let peer_name = ui_ctx
                        .contact_name(&sender_id)
                        .unwrap_or_else(|| sender_name.clone());
                    let intro = intro_message.unwrap_or_default();
                    let weak = weak_window.clone();
                    let request_client = ui_ctx.clone();

                    // Decode avatar OUTSIDE UI thread - image decoding is expensive
                    // Only raw pixels are Send, so decode to RGBA bytes here
                    // The pointer fetch can finish before this event reaches the UI.
                    // In that case the stored profile already has the avatar.
                    let shared_avatar = sender_avatar.or_else(|| {
                        ui_ctx
                            .get_anon_dm_conversation(&conversation_id)
                            .and_then(|dm| dm.peer_avatar)
                    });
                    let avatar_bytes = ui_ctx.anon_dm_avatar_for_peer(&sender_id, shared_avatar);
                    let avatar_pixels: Option<(Vec<u8>, u32, u32)> =
                        avatar_bytes.as_ref().and_then(|bytes| {
                            if bytes.is_empty() {
                                return None;
                            }
                            chatter_core::media::ImageProcessor::decode_untrusted(bytes)
                                .ok()
                                .map(|img| {
                                    let rgba = img.to_rgba8();
                                    let (w, h) = rgba.dimensions();
                                    (rgba.into_raw(), w, h)
                                })
                        });

                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(w) = weak.upgrade() {
                            // Create slint::Image on UI thread from pre-decoded pixels
                            let (avatar_source, has_avatar) = match avatar_pixels {
                                Some((pixels, width, height)) => (
                                    crate::bin_ui::slint_conversions::rgba_to_slint_image(
                                        &pixels, width, height,
                                    ),
                                    true,
                                ),
                                None => (slint::Image::default(), false),
                            };

                            // Add to private requests list
                            let current_requests = w
                                .global::<crate::ModalHostState>()
                                .get_friends_private_requests();
                            // A resent request carries the same conversation
                            // id: replace its row, never add a second.
                            let incoming = FriendRequestData {
                                user_id: conv_id_str.clone().into(), // conversation_id
                                display_name: peer_name.clone().into(),
                                username: "Private".into(),
                                avatar_source,
                                has_avatar,
                                sent_at: if intro.is_empty() {
                                    chatter_i18n::tr("Just now").into()
                                } else {
                                    intro.into()
                                },
                                note: "".into(),
                            };
                            let requests = request_client.reconcile_anon_dm_request_rows(
                                current_requests.iter(),
                                &conversation_id,
                                |row| row.user_id.as_str(),
                                incoming,
                            );

                            w.global::<crate::ModalHostState>()
                                .set_friends_private_requests(ModelRc::new(VecModel::from(
                                    requests.clone(),
                                )));

                            // Update sidebar badge count
                            w.global::<crate::ModalHostState>()
                                .set_pending_message_requests(requests.len() as i32);

                            tracing::debug!(
                                conversation_id = %conv_id_str,
                                peer_name = %peer_name,
                                request_count = requests.len(),
                                "Added anonymous DM request to pending list and updated sidebar badge"
                            );
                        }
                    });
                }
                AnonDmRequestEvent::Accepted {
                    conversation_id,
                    peer_id,
                    peer_mailbox_pk: _,
                    profile_key: _,
                    peer_display_name,
                    peer_avatar,
                } => {
                    // Our outgoing request was accepted - update sidebar
                    // Display name is required - reject if missing
                    let peer_name = if peer_display_name.is_empty() {
                        tracing::warn!(
                            conversation_id = %conversation_id,
                            peer_id = %peer_id,
                            "Ignoring acceptance with missing display name"
                        );
                        continue;
                    } else {
                        peer_display_name.clone()
                    };
                    tracing::info!(
                        conversation_id = %conversation_id,
                        peer_id = %peer_id,
                        peer_name = %peer_name,
                        has_avatar = peer_avatar.is_some(),
                        "Our anonymous DM request was accepted"
                    );

                    // Core stored the acceptance (name, avatar) before it
                    // emitted this; the row is core's like every row.
                    crate::bin_ui::features::sidebar::rebuild_chat_list(&weak_window, &ui_ctx);

                    // Profile (avatar + display name) is sent back to the
                    // responder by core's inbox processor as soon as the
                    // Double Ratchet is established. No UI-side send needed.
                }
                AnonDmRequestEvent::Init {
                    conversation_id,
                    sender_id,
                    sender_display_name,
                    sender_avatar,
                    peer_mailbox_pk: _,
                    peer_identity_key: _,
                    peer_delivery_token: _,
                    intro_message,
                    server_timestamp: _,
                } => {
                    // NDSS'21 ECIES-encrypted initial contact received.
                    // Sender identity is revealed after decryption per NDSS'21 Section II-A.
                    // Use sender_display_name from the init message
                    // Do NOT use user_service - these are strangers
                    let sender_name = if sender_display_name.is_empty() {
                        chatter_core::ui::friend_display_name_placeholder(&sender_id)
                    } else {
                        sender_display_name.clone()
                    };
                    tracing::info!(
                        conversation_id = %conversation_id,
                        sender_id = %sender_id,
                        sender_name = %sender_name,
                        intro_len = intro_message.len(),
                        has_avatar = sender_avatar.is_some(),
                        avatar_size = sender_avatar.as_ref().map(|v| v.len()).unwrap_or(0),
                        "[ANON_DM_INIT] Received ECIES init message"
                    );

                    // Conversation creation happens in parallel via core EventHandlers.
                    // We don't need to query the DB — the event carries all the data we need.

                    // Add to pending requests in UI
                    let conv_id_str = conversation_id.to_string();
                    let peer_name = ui_ctx
                        .contact_name(&sender_id)
                        .unwrap_or_else(|| sender_name.clone());
                    let intro = if intro_message.is_empty() {
                        chatter_i18n::tr("Private contact request")
                    } else {
                        intro_message.clone()
                    };
                    let weak = weak_window.clone();
                    let request_client = ui_ctx.clone();

                    // Decode avatar BEFORE invoke_from_event_loop to avoid blocking UI thread
                    let avatar_bytes = ui_ctx.anon_dm_avatar_for_peer(&sender_id, sender_avatar);
                    let avatar_pixels: Option<(Vec<u8>, u32, u32)> =
                        avatar_bytes.as_ref().and_then(|bytes| {
                            chatter_core::media::ImageProcessor::decode_untrusted(bytes)
                                .ok()
                                .map(|img| {
                                    let rgba = img.to_rgba8();
                                    let (w, h) = rgba.dimensions();
                                    (rgba.into_raw(), w, h)
                                })
                        });

                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(w) = weak.upgrade() {
                            // Create Slint Image from pre-decoded pixels (fast)
                            let (avatar_source, has_avatar) = match avatar_pixels {
                                Some((pixels, width, height)) => (
                                    crate::bin_ui::slint_conversions::rgba_to_slint_image(
                                        &pixels, width, height,
                                    ),
                                    true,
                                ),
                                None => (slint::Image::default(), false),
                            };

                            // Add to private requests list
                            let current_requests = w
                                .global::<crate::ModalHostState>()
                                .get_friends_private_requests();
                            // A resent request carries the same conversation
                            // id: replace its row, never add a second.
                            let incoming = FriendRequestData {
                                user_id: conv_id_str.clone().into(), // conversation_id
                                display_name: peer_name.clone().into(),
                                username: "Private".into(),
                                avatar_source,
                                has_avatar,
                                sent_at: intro.into(),
                                note: "".into(),
                            };
                            let requests = request_client.reconcile_anon_dm_request_rows(
                                current_requests.iter(),
                                &conversation_id,
                                |row| row.user_id.as_str(),
                                incoming,
                            );

                            w.global::<crate::ModalHostState>()
                                .set_friends_private_requests(ModelRc::new(VecModel::from(
                                    requests.clone(),
                                )));

                            // Update sidebar badge count
                            w.global::<crate::ModalHostState>()
                                .set_pending_message_requests(requests.len() as i32);

                            tracing::info!(
                                conversation_id = %conv_id_str,
                                peer_name = %peer_name,
                                request_count = requests.len(),
                                "Added ECIES init request to pending list and updated sidebar badge"
                            );
                        }
                    });
                }
            }
        }
    })
}

/// Subscribe to the broad [`ChatterClient::subscribe_events`] stream and
/// route anon-DM action events through the shared `unified_actions` helpers,
/// plus dispatch a read receipt when a new anon-DM message arrives on the
/// currently-active conversation.
///
/// The match patterns here use fully-qualified paths to avoid importing
/// `DomainEvent` into this UI file.
fn spawn_action_stream(
    weak_window: Weak<MainWindow>,
    ui_ctx: Arc<ChatterClient>,
) -> tokio::task::JoinHandle<()> {
    let chat_state = ui_ctx.clone();
    let mut event_rx = ui_ctx.subscribe_events();

    tokio::spawn(async move {
        loop {
            let event = match event_rx.recv().await {
                Ok(event) => event,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                    tracing::warn!(
                        dropped_count = n,
                        "[ANON_DM_HANDLER] Action receiver lagged, continuing"
                    );
                    continue;
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            };
            match event {
                chatter_core::events::DomainEvent::MessageReceived { ref message }
                    if message.conversation_type
                        == chatter_core::domain::message::ConversationType::AnonDm =>
                {
                    // UI insertion and sidebar updates are handled by domain_handler::anon_dm.
                    // This handler only sends read receipts when the conversation is active.
                    let conversation_id = chatter_core::domain::anon_dm::AnonDmId::from_uuid(
                        *message.conversation_id.as_uuid(),
                    );
                    let receipt_conv_id = conversation_id;
                    let receipt_msg_ts = message.sent_at;
                    let receipt_weak = weak_window.clone();
                    let receipt_client = ui_ctx.clone();
                    let receipt_active_client = ui_ctx.clone();

                    tokio::spawn(async move {
                        let (tx, rx) = tokio::sync::oneshot::channel::<bool>();
                        let _ = slint::invoke_from_event_loop(move || {
                            let is_selected = receipt_weak.upgrade().is_some()
                                && receipt_active_client
                                    .active_conversation()
                                    .matches_anon_dm(&receipt_conv_id);
                            let _ = tx.send(is_selected);
                        });
                        match rx.await {
                            Ok(true) => {
                                let handle = receipt_client.conversation(
                                    chatter_core::state::ActiveConversation::AnonDm(
                                        receipt_conv_id,
                                    ),
                                );
                                if let Err(e) = handle.send_read_receipt(&[receipt_msg_ts]).await {
                                    tracing::warn!(error = %e, "[ANON_DM_RECEIPT] Failed to send read receipt");
                                } else {
                                    tracing::debug!(
                                        "[ANON_DM_RECEIPT] Sent read receipt for ts={}",
                                        receipt_msg_ts
                                    );
                                }
                            }
                            Ok(false) => {
                                tracing::trace!(
                                    "[ANON_DM_RECEIPT] Conversation not selected, skipping read receipt"
                                );
                            }
                            Err(_) => {
                                tracing::trace!("[ANON_DM_RECEIPT] UI check channel closed");
                            }
                        }
                    });
                }
                // =============================================================
                // Anonymous DM Action Events (typing, reactions, pins, etc.)
                // =============================================================
                chatter_core::events::DomainEvent::TypingStarted {
                    channel_id,
                    user_id,
                    timestamp,
                } => {
                    unified_actions::handle_typing(
                        &weak_window,
                        &ui_ctx,
                        EventSource::Channel(channel_id),
                        user_id,
                        timestamp,
                        true,
                    );
                }
                chatter_core::events::DomainEvent::TypingStopped {
                    channel_id,
                    user_id,
                    timestamp,
                } => {
                    unified_actions::handle_typing(
                        &weak_window,
                        &ui_ctx,
                        EventSource::Channel(channel_id),
                        user_id,
                        timestamp,
                        false,
                    );
                }
                // ReactionAdded/ReactionRemoved are handled by domain_handler::handle_reaction_update
                // (which handles all conversation types). Handling them here too caused double-counting.
                chatter_core::events::DomainEvent::ReactionAdded { .. }
                | chatter_core::events::DomainEvent::ReactionRemoved { .. } => {}
                // Anonymous DM pins only: a channel, DM or Saved pin is the
                // domain handler's, and this `Channel` source would otherwise
                // take a Saved pin for the same-id view (an alias).
                chatter_core::events::DomainEvent::MessagePinned {
                    message_id,
                    channel_id,
                    conversation_type: chatter_core::domain::message::ConversationType::AnonDm,
                    ..
                } => {
                    // Use message_id's timestamp for matching
                    let target_sent_timestamp = message_id
                        .as_bytes()
                        .get(..8)
                        .and_then(|b| b.try_into().ok())
                        .map(u64::from_be_bytes)
                        .unwrap_or(0);
                    unified_actions::handle_pin(
                        &weak_window,
                        &chat_state,
                        EventSource::Channel(channel_id),
                        target_sent_timestamp,
                        true, // is_pinned = true
                    );
                }
                chatter_core::events::DomainEvent::MessageUnpinned {
                    message_id,
                    channel_id,
                    conversation_type: chatter_core::domain::message::ConversationType::AnonDm,
                    ..
                } => {
                    let target_sent_timestamp = message_id
                        .as_bytes()
                        .get(..8)
                        .and_then(|b| b.try_into().ok())
                        .map(u64::from_be_bytes)
                        .unwrap_or(0);
                    unified_actions::handle_pin(
                        &weak_window,
                        &chat_state,
                        EventSource::Channel(channel_id),
                        target_sent_timestamp,
                        false, // is_pinned = false (unpin)
                    );
                }
                // Edits and deletes are domain_handler's: it matches the
                // (author, sent timestamp) bubble in the conversation on
                // screen. A timestamp-only copy here let a peer rewrite or
                // blank another sender's bubble by reusing its timestamp.
                chatter_core::events::DomainEvent::MessagesRead {
                    message_timestamps,
                    channel_id,
                    ..
                } => {
                    // Use channel_id from event if present, otherwise fall back
                    // to whatever anon DM is currently active in chat_state.
                    let weak = weak_window.clone();
                    let cs = chat_state.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if weak.upgrade().is_some() {
                            let ch_id = channel_id.or_else(|| match cs.active_conversation() {
                                chatter_core::state::ActiveConversation::AnonDm(id) => {
                                    Some(chatter_core::domain::ids::ChannelId::from(id))
                                }
                                _ => None,
                            });

                            if let Some(channel_id) = ch_id {
                                unified_actions::handle_receipt(
                                    &weak,
                                    &cs,
                                    EventSource::Channel(channel_id),
                                    2, // read
                                    message_timestamps.clone(),
                                );
                            }
                        }
                    });
                }
                chatter_core::events::DomainEvent::MessagesDelivered {
                    message_timestamps, ..
                } => {
                    // For anon DM receipts, check if we're viewing an anon DM
                    let weak = weak_window.clone();
                    let cs = chat_state.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if weak.upgrade().is_some() {
                            if let chatter_core::state::ActiveConversation::AnonDm(id) =
                                cs.active_conversation()
                            {
                                let channel_id = chatter_core::domain::ids::ChannelId::from(id);
                                unified_actions::handle_receipt(
                                    &weak,
                                    &cs,
                                    EventSource::Channel(channel_id),
                                    1, // delivered
                                    message_timestamps.clone(),
                                );
                            }
                        }
                    });
                }
                _ => {
                    // Ignore other events
                }
            }
        }
    })
}
