//! Message receive/send/fail, channel member, pin/unpin, and unread count handlers.

use std::sync::Arc;

use slint::{ComponentHandle, Model, ModelRc, Weak};

use crate::MainWindow;
use crate::MessageItemData;
use crate::bin_ui::features::sidebar::SavedPreview;
use chatter_core::client::ChatterClient;
use chatter_core::domain::ids::{ChannelId, UserId};
use chatter_core::domain::message::Message;

/// Handle an incoming message (DM, channel, or anonymous).
///
/// Core builds the row and decides everything about it
/// (`ChatterClient::incoming_message_row` / `incoming_message`); this decodes
/// the row's images, starts the downloads core picked and applies the result
/// to the Slint models.
pub(super) async fn handle_message_received(
    window: &Weak<MainWindow>,
    ui_ctx: &Arc<ChatterClient>,
    message: Message,
) {
    let scope = ui_ctx.session_scope();
    let generation = crate::bin_ui::decode_cache::thumbnail_generation();
    let Some((message, row)) = ui_ctx.incoming_message_row(message) else {
        return;
    };
    let mut prepared = crate::bin_ui::converters::prepare_rows(vec![row], true, generation).await;
    // Not only staleness of the result: `incoming_message` marks the
    // conversation read and records the typing end, which must not happen
    // in a session that has since ended.
    if !scope.is_current() {
        return;
    }
    let Some(display_data) = prepared.pop() else {
        return;
    };

    let update = ui_ctx.incoming_message(&message, scope);
    let conversation_id = message.conversation_id;
    let saved = message.conversation_type == chatter_core::domain::ConversationType::SavedMessages;
    let timestamp_str = update
        .preview_at
        .map(chatter_core::ui::format::sidebar_time)
        .unwrap_or_default();

    if !update.downloads.is_empty() {
        let ui_ctx_dl = ui_ctx.clone();
        let weak_dl = window.clone();
        let conv_id = conversation_id.to_string();
        let download_session = ui_ctx_dl.session_guard();
        let download_owner = crate::bin_ui::features::history_owner::HistoryOwner::capture(
            &ui_ctx_dl,
            ui_ctx_dl.active_conversation(),
        );
        let downloadable = update.downloads.clone();
        let own_sent = update.own_sent;
        tokio::spawn(async move {
            super::super::attachment_download::download_attachments(
                &downloadable,
                ui_ctx_dl,
                weak_dl,
                conv_id,
                own_sent,
                download_session,
                download_owner,
            )
            .await;
        });
    }

    let saved = saved.then(|| SavedPreview::read(ui_ctx));
    let ui_ctx_ui = ui_ctx.clone();
    crate::bin_ui::features::history_owner::apply_if_current(window, update, move |w, update| {
        let is_active = update.is_active;
        let current_user_id = update.current_user_id;
        let sidebar_conversation = update.sidebar_conversation;
        let badges = update.badges;
        let mention_count = update.mention_count;
        let preview = update.preview;
        // A thread reply belongs to the thread panel, not the main message list.
        // Route it there (and bump the root bubble's reply pill) instead of
        // inserting it inline, which used to render every reply twice.
        let thread_root = update.thread_root;
        let panel_shows_this_thread = update.panel_shows_thread;
        let replaces_existing = update.replaces_existing;
        let marks_delivered = update.marks_delivered;
        let groups_continuations = update.groups_continuations;

        // A message ends its sender's typing. Keyed by conversation, like the
        // typing state itself: the sender's id matched only for DMs, so in a
        // channel the indicator outlived the message it announced.
        let typing_text = ui_ctx_ui.typing_indicator_text(conversation_id);
        if typing_text.is_empty() {
            super::super::typing::clear_typing_for_peer(
                &w,
                &conversation_id.to_string(),
                is_active,
            );
        } else {
            super::super::typing::set_typing_with_timer(
                &w,
                &conversation_id.to_string(),
                &ui_ctx_ui,
                conversation_id,
                &typing_text,
            );
        }

        if let Some(root_id) = thread_root {
            if is_active {
                let reply = display_data.to_slint_with_user(&current_user_id);
                crate::bin_ui::features::thread::apply_live_thread_reply(
                    &w,
                    &root_id,
                    reply,
                    panel_shows_this_thread,
                );
            }
            crate::bin_ui::features::sidebar::apply_thread_reply_badges(
                &w,
                &ui_ctx_ui,
                sidebar_conversation,
                badges,
                mention_count,
            );
            return;
        }

        if is_active {
            let was_at_bottom = w.global::<crate::ChatPane>().get_is_at_bottom();

            // Build Slint message item
            let mut new_msg = display_data.to_slint_with_user(&current_user_id);

            if marks_delivered {
                new_msg.delivery_status = "delivered".into();
            }

            // Dedup + ordered-insert POLICY lives in core (Signal-style: by
            // timestamp_ns, tiebreak sender_id). Here we only extract the keys
            // and apply the decision to the Slint model.
            let current_model = w.global::<crate::ChatPane>().get_messages();
            let new_ts = new_msg.timestamp_ns.to_string().parse::<u64>().unwrap_or(0);
            let new_sender = new_msg.sender_id.to_string();

            // Fast path: a message strictly newer than the last row appends at
            // the end and cannot be a duplicate (core's dedup needs an *equal*
            // timestamp+sender, ordering is ascending timestamp). The common
            // in-order receive then reads one row instead of re-parsing every
            // row's timestamp — otherwise loading N messages one-by-one is
            // O(N^2). Any tie or out-of-order arrival falls through to the full
            // core policy below.
            let row_count = current_model.row_count();
            let last_ts = row_count
                .checked_sub(1)
                .and_then(|i| current_model.row_data(i))
                .map(|m| m.timestamp_ns.to_string().parse::<u64>().unwrap_or(0));
            let position = match last_ts {
                Some(last) if new_ts > last => {
                    chatter_core::domain::message::InsertPosition::At(row_count)
                }
                _ => {
                    let keys: Vec<(u64, String)> = current_model
                        .iter()
                        .map(|m| {
                            (
                                m.timestamp_ns.to_string().parse::<u64>().unwrap_or(0),
                                m.sender_id.to_string(),
                            )
                        })
                        .collect();
                    let key_refs: Vec<(u64, &str)> =
                        keys.iter().map(|(t, s)| (*t, s.as_str())).collect();
                    chatter_core::domain::message::ordered_insert_position(
                        &key_refs,
                        new_ts,
                        &new_sender,
                    )
                }
            };

            match position {
                chatter_core::domain::message::InsertPosition::Duplicate => {
                    // Saved snapshots and ended calls replace their existing row.
                    // Keep the model, viewport anchor and selection.
                    if replaces_existing {
                        if let Some(row) = current_model.iter().position(|m| {
                            m.message_id == new_msg.message_id
                                && m.sender_id == new_msg.sender_id
                                && m.timestamp_ns == new_msg.timestamp_ns
                        }) {
                            if let Some(previous) = current_model.row_data(row) {
                                new_msg.selected = previous.selected;
                                new_msg.show_date_separator = previous.show_date_separator;
                                new_msg.date_separator_text = previous.date_separator_text;
                                new_msg.is_continuation = previous.is_continuation;
                            }
                            current_model.set_row_data(row, new_msg);
                        }
                    }
                    tracing::info!(
                        existing = current_model.row_count(),
                        "[UI_RECV] duplicate, skipped"
                    );
                }
                chatter_core::domain::message::InsertPosition::At(insert_pos) => {
                    if let Some(vec_model) = current_model
                        .as_any()
                        .downcast_ref::<crate::bin_ui::message_model::MessageModel>(
                    ) {
                        if vec_model.has_newer.get() && insert_pos == vec_model.row_count() {
                            vec_model.note_deferred();
                            if !new_msg.is_own {
                                let pane = w.global::<crate::ChatPane>();
                                pane.set_unread_count(pane.get_unread_count().saturating_add(1));
                            }
                        } else {
                            vec_model.insert(insert_pos, new_msg);
                            if groups_continuations {
                                // Continuation depends only on the previous row, so a
                                // single insert can change only the inserted row and the
                                // one after it — O(1) instead of re-scanning the whole
                                // model on every received channel message.
                                crate::bin_ui::features::chat::recompute_continuation_at(
                                    vec_model, insert_pos,
                                );
                                crate::bin_ui::features::chat::recompute_continuation_at(
                                    vec_model,
                                    insert_pos + 1,
                                );
                            }
                        }
                        tracing::info!(insert_pos, "[UI_RECV] inserted via VecModel.insert");
                    } else {
                        let mut messages: Vec<MessageItemData> = current_model.iter().collect();
                        messages.insert(insert_pos, new_msg);
                        let model = crate::bin_ui::message_model::MessageModel::from(messages);
                        if groups_continuations {
                            crate::bin_ui::features::chat::recompute_channel_continuations(&model);
                        }
                        w.global::<crate::ChatPane>()
                            .set_messages(ModelRc::new(model));
                        tracing::warn!(insert_pos, "[UI_RECV] downcast failed; replaced model");
                    }
                }
            }

            // Inserts and same-count snapshot replacements have now published.
            crate::bin_ui::gif_state::auto_register_gifs_from_messages(
                w.as_weak(),
                ui_ctx_ui.clone(),
            );
            crate::bin_ui::features::static_images::wake();

            if was_at_bottom && !w.global::<crate::ChatPane>().get_history_has_newer() {
                w.global::<crate::ChatPane>().set_is_at_bottom(true);
            }
        }

        if let Some(saved) = saved {
            saved.apply(&w, &ui_ctx_ui);
            return;
        }
        crate::bin_ui::features::sidebar::apply_received_to_sidebar(
            &w,
            &ui_ctx_ui,
            sidebar_conversation,
            &preview,
            &timestamp_str,
            badges,
            mention_count,
        );
    });
}

/// This device stored an outgoing message (any send origin): move its chat
/// row to the top with core's preview and time. The unread badge is not
/// touched — an own message is never unread.
pub(super) fn handle_message_sent(
    window: &Weak<MainWindow>,
    ui_ctx: &Arc<ChatterClient>,
    conversation: chatter_core::state::ActiveConversation,
    preview: String,
    at: chrono::DateTime<chrono::Utc>,
) {
    let saved = matches!(
        conversation,
        chatter_core::state::ActiveConversation::Channel(_)
    ) && ui_ctx.conversation(conversation).storage_kind().ok()
        == Some(chatter_core::domain::ConversationType::SavedMessages);
    let saved = saved.then(|| SavedPreview::read(ui_ctx));
    let timestamp = chatter_core::ui::format::sidebar_time(at);
    let weak = window.clone();
    let ui_ctx = ui_ctx.clone();
    let _ = slint::invoke_from_event_loop(move || {
        let Some(w) = weak.upgrade() else { return };
        if ui_ctx.opening_unread_dismissed_for(conversation) {
            w.global::<crate::ChatPane>().set_unread_index(-1);
            w.global::<crate::ChatPane>().set_unread_count(0);
        }
        if let Some(saved) = saved {
            saved.apply(&w, &ui_ctx);
            return;
        }
        crate::bin_ui::features::sidebar::update_sidebar_preview(
            &w,
            &ui_ctx,
            conversation,
            &preview,
            &timestamp,
        );
    });
}

/// Handle DM bootstrap completed event.
///
/// Core emits it once the messages queued behind the key exchange were sent,
/// and when the sealed DM outbox confirms a replay, so this only ends the
/// bootstrap placeholder and flips the queued bubbles ("sending") to "sent".
pub(super) fn handle_dm_bootstrap_completed(
    window: &Weak<MainWindow>,
    ui_ctx: &Arc<ChatterClient>,
    peer_id: UserId,
    sent_timestamps: Vec<u64>,
) {
    let is_active = ui_ctx.active_conversation().matches_dm_peer(&peer_id);
    crate::run_ui!(window, |w| {
        end_bootstrap_placeholder(&w);
        if is_active {
            set_own_status_at(&w, &sent_timestamps, "sent");
        }
        tracing::debug!(peer_id = %peer_id, "DM bootstrap complete - composer enabled");
    });
}

/// Clear the Shield bootstrap placeholder. Background settlements (the
/// bootstrap flush, the sealed DM outbox) arrive whatever conversation is
/// open, so any other placeholder (reply, attachments, read-only) is left.
fn end_bootstrap_placeholder(w: &MainWindow) {
    use crate::bin_ui::features::chat::send_message::BOOTSTRAP_PLACEHOLDER;
    if w.global::<crate::ChatPane>()
        .get_composer_placeholder()
        .as_str()
        == BOOTSTRAP_PLACEHOLDER
    {
        w.global::<crate::ChatPane>()
            .set_composer_placeholder(chatter_i18n::tr("Type a message...").into());
    }
}

/// Set the status of our own bubbles sent at `timestamps` (`timestamp_ns`) in
/// the open message list. Core has already stored the same status.
pub(crate) fn set_own_status_at(w: &MainWindow, timestamps: &[u64], status: &str) {
    if timestamps.is_empty() {
        return;
    }
    // O(1) membership, and stop once every target row has been found: each
    // timestamp_ns is a unique message identity, so it matches at most one row.
    let targets: std::collections::HashSet<u64> = timestamps.iter().copied().collect();
    let mut remaining = targets.len();
    let pane = w.global::<crate::ChatPane>();
    // The open thread panel keeps its own model; its replies have a status too.
    for messages in [pane.get_messages(), pane.get_thread_replies()] {
        let model = &messages;
        for i in 0..model.row_count() {
            if remaining == 0 {
                return;
            }
            let Some(mut msg) = model.row_data(i) else {
                continue;
            };
            if msg.is_own
                && msg
                    .timestamp_ns
                    .parse::<u64>()
                    .is_ok_and(|ts| targets.contains(&ts))
            {
                msg.delivery_status =
                    chatter_core::ui::advance_delivery_status(msg.delivery_status.as_str(), status)
                        .into();
                model.set_row_data(i, msg);
                remaining -= 1;
            }
        }
    }
}

/// Update delivery status checkmarks (✓ → ✓✓) in the active message list.
///
/// Called for both `MessagesDelivered` and `MessagesRead` DomainEvents.
pub(super) fn handle_delivery_status_update(
    window: &Weak<MainWindow>,
    message_timestamps: Vec<u64>,
    new_status: &'static str,
) {
    let weak = window.clone();
    let _ = slint::invoke_from_event_loop(move || {
        let Some(w) = weak.upgrade() else { return };

        if message_timestamps.is_empty() {
            return;
        }
        let pane = w.global::<crate::ChatPane>();
        // O(1) membership; stop once every target bubble is found — each
        // timestamp_ns is a unique message identity (one row at most).
        let targets: std::collections::HashSet<String> =
            message_timestamps.iter().map(|ts| ts.to_string()).collect();
        let mut remaining = targets.len();

        // The open thread panel keeps its own model; ticks there must move too.
        for messages in [pane.get_messages(), pane.get_thread_replies()] {
            for i in 0..messages.row_count() {
                if remaining == 0 {
                    return;
                }
                if let Some(msg) = messages.row_data(i) {
                    if msg.is_own && targets.contains(msg.timestamp_ns.as_str()) {
                        let mut updated = msg.clone();
                        updated.delivery_status = chatter_core::ui::advance_delivery_status(
                            msg.delivery_status.as_str(),
                            new_status,
                        )
                        .into();
                        messages.set_row_data(i, updated);
                        remaining -= 1;
                    }
                }
            }
        }
    });
}

/// Update a reaction on a message in the active message list.
///
/// Matches by Signal-style (sender_id, sent_at_ns) composite key — the canonical
/// message identifier per Signal Protocol spec.
pub(super) fn handle_reaction_update(
    window: &Weak<MainWindow>,
    ui_ctx: &Arc<ChatterClient>,
    scope: &chatter_core::domain::reaction::ReactionScope,
    sender_id: &UserId,
    sent_at_ns: u64,
) {
    let weak = window.clone();
    let client = ui_ctx.clone();
    let conversation = ui_ctx.active_conversation();
    let author = *sender_id;
    let expected_scope = scope.clone();
    let _ = slint::invoke_from_event_loop(move || {
        let Some(w) = weak.upgrade() else { return };
        crate::bin_ui::features::chat::refresh_scoped_reaction_in_ui(
            &w,
            &client,
            conversation,
            &expected_scope,
            &author,
            sent_at_ns,
        );
    });
}

/// Update a message's content after an edit.
///
/// Only in the conversation on screen, and only the bubble whose Signal-style
/// key (author, sent timestamp) matches — a timestamp alone let one member
/// rewrite another member's bubble by reusing its timestamp.
/// `conversation_type` is the event's storage kind, and it has to belong to
/// the open conversation's storage kind ([`ConversationHandle::storage_kind`])
/// in both directions: an open Saved view takes only `SavedMessages` events,
/// and no other view takes one, so a same-id channel, DM or group row cannot
/// patch a Saved bubble sharing its author and clock, nor the reverse. A
/// `Channel` view also takes `AnonGroup` — an encrypted channel stores its
/// rows under that kind with its real channel id. A Saved body is read back
/// from the stored row inside the queued UI closure (the edit is durable
/// before its event), so a delayed or reordered event cannot show an older
/// body.
#[allow(clippy::too_many_arguments)]
pub(super) fn handle_message_edit(
    window: &Weak<MainWindow>,
    ui_ctx: &Arc<ChatterClient>,
    conversation_id: ChannelId,
    conversation_type: chatter_core::domain::message::ConversationType,
    message_id: &str,
    author_id: UserId,
    target_sent_timestamp: u64,
    new_text: &str,
) {
    use chatter_core::domain::message::ConversationType;
    // The chat-list row previews the edited text too, open or not.
    crate::bin_ui::features::sidebar::history_changed(window, ui_ctx);
    if !ui_ctx.is_showing_conversation(conversation_id) {
        return;
    }
    let conversation = ui_ctx.active_conversation();
    let owner = crate::bin_ui::features::history_owner::HistoryOwner::capture(ui_ctx, conversation);
    let handle = ui_ctx.conversation(conversation);
    let Ok(active_kind) = handle.storage_kind() else {
        return;
    };
    if !super::helpers::accepts_event_kind(active_kind, conversation_type.clone()) {
        return;
    }
    let saved = conversation_type == ConversationType::SavedMessages;
    let mut new_text = new_text.to_string();
    let message_id = message_id.to_string();
    let author = author_id.to_string();
    let members = ui_ctx.mention_members(&conversation_type, &conversation_id);
    let broadcast = matches!(
        conversation_type,
        ConversationType::Channel | ConversationType::AnonGroup
    );

    let ui_ctx = ui_ctx.clone();
    crate::run_history_ui!(window, owner, |w| {
        if saved {
            // The stored row as of publication, not as of the event.
            match handle.get_message_text(&author_id, target_sent_timestamp) {
                Ok(Some(stored)) => new_text = stored,
                _ => return,
            }
        }
        crate::bin_ui::features::thread::apply_thread_edit(
            &w,
            &members,
            broadcast,
            &message_id,
            &author,
            target_sent_timestamp,
            &new_text,
        );
        crate::bin_ui::features::chat::apply_message_edit_in_conversation(
            &w,
            &ui_ctx,
            conversation,
            &message_id,
            &author,
            target_sent_timestamp,
            &new_text,
        );
    });
}

/// Remove a message from the open view: delete for everyone (keyed by author
/// + sent timestamp) or a delete-for-me synced from a sibling device (keyed
/// by the local message id core resolved). Core announces a delete only after
/// it matched a stored row, so this never blanks a bubble storage still holds.
pub(super) fn handle_message_delete(
    window: &Weak<MainWindow>,
    ui_ctx: &Arc<ChatterClient>,
    conversation_id: ChannelId,
    target: DeleteTarget,
) {
    // A deleted last message takes the row's preview with it, open or not.
    crate::bin_ui::features::sidebar::history_changed(window, ui_ctx);
    if !ui_ctx.is_showing_conversation(conversation_id) {
        return;
    }
    let conversation = ui_ctx.active_conversation();
    let owner = crate::bin_ui::features::history_owner::HistoryOwner::capture(ui_ctx, conversation);
    let ui_ctx = ui_ctx.clone();
    crate::run_ui!(window, |w| {
        if !owner.is_current() {
            return;
        }
        crate::bin_ui::features::chat::remove_messages_in_conversation(
            &w,
            &ui_ctx,
            conversation,
            |msg| target.matches(msg),
        );
        // Core hard-deletes the row before announcing it, so which thread a
        // deleted reply belonged to is gone; the open list's roots are
        // re-counted from storage instead.
        crate::bin_ui::features::thread::refresh_root_reply_counts(&w, &ui_ctx);
        if ui_ctx.prune_deleted_pins() {
            crate::bin_ui::features::message_list::pinned_bar::refresh_pinned_ui(&w, &ui_ctx);
        }
    });
}

/// Which bubble a delete names.
pub(super) enum DeleteTarget {
    /// Delete for everyone: the Signal-style (author, sent timestamp) key.
    AuthorTimestamp { author: UserId, sent_at: u64 },
    /// Delete-for-me from a sibling device: the local message id.
    Id(chatter_core::domain::ids::MessageId),
}

impl DeleteTarget {
    fn matches(&self, msg: &MessageItemData) -> bool {
        match self {
            Self::AuthorTimestamp { author, sent_at } => {
                msg.sender_id.as_str() == author.to_string()
                    && msg.timestamp_ns.as_str() == sent_at.to_string()
            }
            Self::Id(id) => msg.message_id.as_str() == id.to_string(),
        }
    }
}

/// Handle message send failed event — show error toast in the UI.
pub(super) fn handle_message_send_failed(
    window: &Weak<MainWindow>,
    channel_id: ChannelId,
    error: String,
    message_timestamps: Vec<u64>,
) {
    tracing::error!(
        channel_id = %channel_id,
        error = %error,
        "Message send failed"
    );

    let weak = window.clone();
    let _ = slint::invoke_from_event_loop(move || {
        let Some(w) = weak.upgrade() else { return };
        // A post-bootstrap flush failure ends its placeholder too.
        end_bootstrap_placeholder(&w);
        // The bubble says it too: "not sent", never the ticks of a delivery.
        // Only our own bubbles at these timestamps, so another open chat is
        // untouched.
        set_own_status_at(&w, &message_timestamps, "failed");
        w.set_toast_message(chatter_i18n::tr("Failed to send message. Please try again.").into());
        w.set_toast_variant("error".into());
        w.set_toast_visible(true);
    });
}

// Channel member joined/left system messages are handled via
// handle_message_received() — the DomainEvent carries the Message directly.

/// Update the header member count if the given channel is currently active.
///
/// Called after ChannelMemberJoined/Left events. The local membership repo
/// is already updated by the time this runs, so we query it for the count.
pub(super) fn update_active_channel_member_count(
    window: &Weak<MainWindow>,
    ui_ctx: &Arc<ChatterClient>,
    channel_id: ChannelId,
) {
    crate::bin_ui::features::modals::refresh_members_if_open(
        window.clone(),
        ui_ctx.clone(),
        channel_id,
    );

    let is_active = ui_ctx
        .chat_snapshot()
        .active_channel_id
        .map(|id| id == channel_id)
        .unwrap_or(false);

    if !is_active {
        return;
    }

    let member_count = ui_ctx.list_channel_members_local(&channel_id).len() as i32;

    let weak = window.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(w) = weak.upgrade() {
            w.global::<crate::ChatPane>().set_member_count(member_count);
        }
    });
}

/// Render only the persisted aggregate, keyed by message ID (not timestamp).
pub(super) fn handle_persisted_delivery_status(
    window: &Weak<MainWindow>,
    client: &Arc<ChatterClient>,
    message_id: String,
    status: String,
) {
    let details = message_id
        .parse()
        .ok()
        .and_then(|id| client.message_receipt_info(id).ok());
    let stored = message_id
        .parse()
        .ok()
        .and_then(|id| client.get_message_local(&id));
    let status = stored
        .as_ref()
        .map(|message| {
            chatter_core::ui::display_delivery_status(
                &message.delivery_status,
                message.failure_reason.as_deref(),
            )
            .to_owned()
        })
        .unwrap_or(status);
    let can_retry = stored
        .as_ref()
        .is_some_and(|message| message.can_retry_send());
    let failure_reason = stored
        .and_then(|message| message.failure_reason)
        .unwrap_or_default();
    let weak = window.clone();
    let _ = slint::invoke_from_event_loop(move || {
        let Some(w) = weak.upgrade() else { return };
        let info = w.global::<crate::MessageInfo>();
        if w.get_active_modal().as_str() == "message-info"
            && info.get_message_id().as_str() == message_id
        {
            if let Some(details) = details {
                info.set_details(details.into());
            }
        }
        let pane = w.global::<crate::ChatPane>();
        // The open thread panel keeps its own model; ticks there must move too.
        for messages in [pane.get_messages(), pane.get_thread_replies()] {
            let model = &messages;
            for i in 0..model.row_count() {
                let Some(mut message) = model.row_data(i) else {
                    continue;
                };
                if message.message_id.as_str() == message_id {
                    message.delivery_status = chatter_core::ui::advance_delivery_status(
                        message.delivery_status.as_str(),
                        &status,
                    )
                    .into();
                    message.failure_reason = failure_reason.clone().into();
                    message.can_retry = can_retry;
                    model.set_row_data(i, message);
                    // message_id is unique across both models; done.
                    return;
                }
            }
        }
    });
}
