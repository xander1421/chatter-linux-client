//! Disappearing messages: live status below the chat header, and independent
//! message lifetime / activation controls on the contact profile.
//!
//! Everything shown comes from core's disappearing service and the
//! client facade (`disappearing_timer`, `set_disappearing_timer`); this module
//! only moves values into `DisappearingGlobal` and the picker's choice back.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use chatter_core::client::ChatterClient;
use chatter_core::domain::disappearing::timer_label;
use chatter_core::domain::ids::UserId;
use chatter_core::state::ActiveConversation;
use chatter_core::ui::disappearing;
use slint::{ComponentHandle, Model, ModelRc, VecModel};

use crate::{DisappearingGlobal, DisappearingOption, MainWindow};

static PROFILE_REQUEST: AtomicU64 = AtomicU64::new(0);

/// Wire the picker callback and keep the header's timer current.
pub fn wire(window: &MainWindow, ui_ctx: &Arc<ChatterClient>) {
    window
        .global::<DisappearingGlobal>()
        .set_options(ModelRc::new(VecModel::from(options())));
    wire_set_dm_window(window, ui_ctx);
    wire_secret_timer(window, ui_ctx);
    wire_refresh(window, ui_ctx);
    wire_expired(window, ui_ctx);
}

fn wire_secret_timer(window: &MainWindow, ui_ctx: &Arc<ChatterClient>) {
    let weak = window.as_weak();
    let ctx = ui_ctx.clone();
    window
        .global::<crate::ModalHostState>()
        .on_secret_timer_set(move |seconds| {
            let Ok(seconds) = u32::try_from(seconds) else {
                return;
            };
            let conv = ctx.active_conversation();
            if !matches!(
                conv,
                ActiveConversation::AnonDm(_) | ActiveConversation::AnonGroup(_)
            ) {
                return;
            }
            let (ctx, weak) = (ctx.clone(), weak.clone());
            tokio::spawn(async move {
                let result = ctx.set_disappearing_timer(conv, seconds).await;
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(w) = weak.upgrade() else { return };
                    refresh_header(&w, &ctx);
                    if let Err(e) = result {
                        tracing::warn!(error = %e, "secret-chat timer change failed");
                        w.set_toast_message(
                            chatter_i18n::tr("Could not announce timer change").into(),
                        );
                        w.set_toast_variant("error".into());
                        w.set_toast_visible(true);
                    }
                });
            });
        });
}

/// Remove expired messages from the pinned bar, pinned-messages modal, and
/// core's active pinned list so expired plaintext never remains visible.
fn prune_expired_pinned_ui(
    w: &MainWindow,
    ui_ctx: &Arc<ChatterClient>,
    expired_ids: &[chatter_core::domain::ids::MessageId],
    gone: &std::collections::HashSet<String>,
) {
    let mut pinned_changed = ui_ctx.prune_deleted_pins();
    if !expired_ids.is_empty() {
        let before = ui_ctx.chat_snapshot().pinned.pinned_message_ids;
        for id in expired_ids {
            if before.contains(id) {
                ui_ctx.remove_pinned_message(id);
                pinned_changed = true;
            }
        }
    }

    let pane = w.global::<crate::ChatPane>();
    if let Some(items) = pane
        .get_pinned_items()
        .as_any()
        .downcast_ref::<VecModel<crate::PinnedItem>>()
    {
        for index in (0..items.row_count()).rev() {
            if items
                .row_data(index)
                .is_some_and(|item| gone.contains(item.message_id.as_str()))
            {
                items.remove(index);
            }
        }
    }

    if pinned_changed {
        if ui_ctx.pinned_total_count() == 0 {
            pane.set_has_pinned_messages(false);
            pane.set_pinned_message_preview("".into());
            pane.set_pinned_thumbnail(slint::Image::default());
            pane.set_pinned_total_count(0);
            pane.set_pinned_current_index(0);
        } else {
            crate::bin_ui::features::message_list::pinned_bar::refresh_pinned_ui(w, ui_ctx);
        }
    }
}

/// Drop expired bubbles and quote snapshots, then redraw rows from core's
/// stored preview, timestamp, and unread count for every conversation kind.
fn wire_expired(window: &MainWindow, ui_ctx: &Arc<ChatterClient>) {
    let mut expired = ui_ctx.subscribe_expired_messages();
    let weak = window.as_weak();
    let ctx = ui_ctx.clone();
    tokio::spawn(async move {
        use tokio::sync::broadcast::error::RecvError;
        loop {
            let (expired_ids, gone, reply_targets, attachments): (
                Vec<chatter_core::domain::ids::MessageId>,
                std::collections::HashSet<String>,
                std::collections::HashSet<(String, String)>,
                std::collections::HashSet<String>,
            ) = match expired.recv().await {
                Ok(batch) => (
                    batch
                        .messages
                        .iter()
                        .flat_map(|m| {
                            [
                                m.id,
                                chatter_core::domain::ids::MessageId::from_timestamp(m.sent_at),
                            ]
                        })
                        .collect(),
                    batch
                        .messages
                        .iter()
                        .flat_map(|m| {
                            [
                                m.id.to_string(),
                                chatter_core::domain::ids::MessageId::from_timestamp(m.sent_at)
                                    .to_string(),
                            ]
                        })
                        .collect(),
                    batch
                        .messages
                        .iter()
                        .filter_map(|m| {
                            m.sender_id
                                .map(|author| (author.to_string(), m.sent_at.to_string()))
                        })
                        .collect(),
                    batch
                        .removed_attachment_ids
                        .iter()
                        .map(ToString::to_string)
                        .collect(),
                ),
                Err(RecvError::Lagged(_)) => {
                    // We no longer know which attachment ids expired.
                    crate::bin_ui::decode_cache::wipe();
                    crate::bin_ui::features::sidebar::history_changed(&weak, &ctx);
                    let weak_lag = weak.clone();
                    let ctx_lag = ctx.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        let Some(w) = weak_lag.upgrade() else { return };
                        let pane = w.global::<crate::ChatPane>();
                        if let Some(items) = pane
                            .get_pinned_items()
                            .as_any()
                            .downcast_ref::<VecModel<crate::PinnedItem>>()
                        {
                            for index in (0..items.row_count()).rev() {
                                let missing = items.row_data(index).is_some_and(|item| {
                                    item.message_id
                                        .parse::<chatter_core::domain::ids::MessageId>()
                                        .ok()
                                        .is_some_and(|id| {
                                            ctx_lag
                                                .get_message_local(&id)
                                                .is_none_or(|m| m.is_deleted)
                                        })
                                });
                                if missing {
                                    items.remove(index);
                                }
                            }
                        }
                        if ctx_lag.prune_deleted_pins() {
                            if ctx_lag.pinned_total_count() == 0 {
                                pane.set_has_pinned_messages(false);
                                pane.set_pinned_message_preview("".into());
                                pane.set_pinned_thumbnail(slint::Image::default());
                                pane.set_pinned_total_count(0);
                                pane.set_pinned_current_index(0);
                            } else {
                                crate::bin_ui::features::message_list::pinned_bar::refresh_pinned_ui(
                                    &w, &ctx_lag,
                                );
                            }
                        }
                    });
                    continue;
                }
                Err(RecvError::Closed) => break,
            };
            crate::bin_ui::decode_cache::evict_attachments(&attachments);
            crate::bin_ui::features::sidebar::history_changed(&weak, &ctx);
            let weak = weak.clone();
            let ctx_ui = ctx.clone();
            let _ = slint::invoke_from_event_loop(move || {
                let Some(w) = weak.upgrade() else { return };
                super::remove_messages_where(&w, |m| gone.contains(m.message_id.as_str()));
                prune_expired_pinned_ui(&w, &ctx_ui, &expired_ids, &gone);
                if let Some(results) = w
                    .global::<crate::SearchPane>()
                    .get_unified_search_messages()
                    .as_any()
                    .downcast_ref::<VecModel<crate::SearchResult>>()
                {
                    for index in (0..results.row_count()).rev() {
                        if results
                            .row_data(index)
                            .is_some_and(|hit| gone.contains(hit.message_id.as_str()))
                        {
                            results.remove(index);
                        }
                    }
                }
                if reply_targets.contains(&(
                    w.global::<crate::ChatPane>()
                        .get_composer_reply_to_sender()
                        .to_string(),
                    w.global::<crate::ChatPane>()
                        .get_composer_reply_to_timestamp()
                        .to_string(),
                )) {
                    super::send_message::clear_reply(&w);
                }
                let model = w.global::<crate::ChatPane>().get_messages();
                for index in 0..model.row_count() {
                    let Some(mut row) = model.row_data(index) else {
                        continue;
                    };
                    if !gone.contains(row.reply_to_message_id.as_str()) {
                        continue;
                    }
                    row.reply_to_preview = "".into();
                    row.reply_to_not_found = true;
                    row.reply_to_category = "".into();
                    row.reply_to_attachment_id = "".into();
                    row.reply_to_has_thumbnail = false;
                    row.reply_to_thumbnail = slint::Image::default();
                    model.set_row_data(index, row);
                }
            });
        }
    });
}

/// The picker's choices, in core's order (Off, 30 seconds … 4 weeks).
pub fn options() -> Vec<DisappearingOption> {
    disappearing::TIMER_PRESETS
        .iter()
        .map(|&seconds| DisappearingOption {
            seconds: seconds as i32,
            label: timer_label(seconds).into(),
        })
        .collect()
}

/// Fill the DM-settings row for the contact screen of `peer_id`. Friends
/// only — core announces a timer over the friend DM and has none with anyone
/// else. Storage work runs away from the UI thread.
pub fn show_for_profile(
    w: &MainWindow,
    ui_ctx: &Arc<ChatterClient>,
    peer_id: &UserId,
    is_friend: bool,
) {
    w.global::<DisappearingGlobal>().set_dm_can_set(false);
    load_for_profile(w, ui_ctx, peer_id, is_friend);
}

/// `show_for_profile` without hiding the row first: a refresh of the open
/// profile must not rebuild the open timer sheet (it would scroll to the top).
fn load_for_profile(
    w: &MainWindow,
    ui_ctx: &Arc<ChatterClient>,
    peer_id: &UserId,
    is_friend: bool,
) {
    let request = PROFILE_REQUEST
        .fetch_add(1, Ordering::AcqRel)
        .wrapping_add(1);
    let peer = *peer_id;
    let ctx = ui_ctx.clone();
    let weak = w.as_weak();
    tokio::spawn(async move {
        let Ok((can_set, state)) = tokio::task::spawn_blocking(move || {
            let dm = ActiveConversation::ServerDm { peer_id: peer };
            let can_set = is_friend && ctx.can_set_disappearing_timer(dm.clone());
            (can_set, ctx.disappearing_state(dm))
        })
        .await
        else {
            return;
        };
        let _ = weak.upgrade_in_event_loop(move |w| {
            if PROFILE_REQUEST.load(Ordering::Acquire) != request
                || w.global::<crate::ModalHostState>()
                    .get_profile_user_id()
                    .to_string()
                    != peer.to_string()
            {
                return;
            }
            let seconds = if can_set {
                state.effective_seconds(chatter_core::util::time::TimestampNanos::now().as_u64())
            } else {
                0
            };
            let g = w.global::<DisappearingGlobal>();
            g.set_dm_can_set(can_set);
            g.set_dm_seconds(seconds as i32);
            g.set_dm_label(timer_label(seconds).into());
            g.set_dm_activation_label(
                timer_label(if state.activation_seconds == 0 {
                    disappearing::DEFAULT_ACTIVATION_SECONDS
                } else {
                    state.activation_seconds
                })
                .into(),
            );
        });
    });
}

/// Hide the DM-settings row (the contact screen is showing ourselves).
pub fn hide_for_profile(w: &MainWindow) {
    PROFILE_REQUEST.fetch_add(1, Ordering::AcqRel);
    w.global::<DisappearingGlobal>().set_dm_can_set(false);
}

/// The open conversation's timer onto the header.
pub(crate) fn refresh_header(w: &MainWindow, ui_ctx: &Arc<ChatterClient>) {
    let conv = ui_ctx.active_conversation();
    let ctx = ui_ctx.clone();
    let weak = w.as_weak();
    tokio::spawn(async move {
        let read_ctx = ctx.clone();
        let read_conv = conv.clone();
        let Ok(state) =
            tokio::task::spawn_blocking(move || read_ctx.disappearing_state(read_conv)).await
        else {
            return;
        };
        let _ = weak.upgrade_in_event_loop(move |w| {
            if ctx.active_conversation() == conv {
                apply_header_state(&w, state);
            }
        });
    });
}

fn apply_header_state(w: &MainWindow, state: disappearing::DmTimer) {
    let now = chatter_core::util::time::TimestampNanos::now().as_u64();
    let seconds = state.effective_seconds(now);
    let g = w.global::<DisappearingGlobal>();
    g.set_header_label(disappearing::timer_short_label(seconds).into());
    g.set_active_label(timer_label(seconds).into());
    g.set_status_label(state.status_label(now).into());
}

/// Re-read everything that shows a timer: the header, and the contact screen
/// when it is showing `peer` (a change can arrive from the friend while it is
/// open).
fn refresh_all(w: &MainWindow, ui_ctx: &Arc<ChatterClient>) {
    refresh_header(w, ui_ctx);
    if let Ok(peer) = w
        .global::<crate::ModalHostState>()
        .get_profile_user_id()
        .parse::<UserId>()
    {
        if w.global::<DisappearingGlobal>().get_dm_can_set() {
            load_for_profile(w, ui_ctx, &peer, true);
        }
    }
}

fn wire_set_dm_window(window: &MainWindow, ui_ctx: &Arc<ChatterClient>) {
    let weak = window.as_weak();
    let ctx = ui_ctx.clone();
    window.global::<DisappearingGlobal>().on_set_dm_window(move |peer, seconds, minutes| {
        let Ok(peer_id) = peer.parse::<UserId>() else { return };
        let Ok(seconds) = u32::try_from(seconds) else { return };
        let Some(activation_seconds) = (if seconds == 0 { Some(0) } else { disappearing::activation_minutes(&minutes) }) else {
            if let Some(w) = weak.upgrade() {
                w.set_toast_message(
                    chatter_i18n::tr("Enter a whole number of minutes from 1 to 525600.").into(),
                );
                w.set_toast_variant("error".into());
                w.set_toast_visible(true);
            }
            return;
        };
        let (ctx, weak) = (ctx.clone(), weak.clone());
        tokio::spawn(async move {
            let result = ctx.set_disappearing_window(ActiveConversation::ServerDm { peer_id }, seconds, activation_seconds).await;
            let _ = slint::invoke_from_event_loop(move || {
                let Some(w) = weak.upgrade() else { return };
                refresh_all(&w, &ctx);
                if let Err(e) = result {
                    tracing::warn!(%peer_id, error = %e, "disappearing: activation change not announced");
                    w.set_toast_message(
                        chatter_i18n::tr(
                            "Timer changed here. Your friend receives it with your next message.",
                        )
                        .into(),
                    );
                    w.set_toast_variant("error".into());
                    w.set_toast_visible(true);
                }
            });
        });
    });
}

/// Refresh on every conversation switch and on every timer change (ours from
/// another device, or the friend's).
fn wire_refresh(window: &MainWindow, ui_ctx: &Arc<ChatterClient>) {
    let key = |d: &chatter_core::state::ChatStateData| d.active_conversation.clone();
    let mut current = key(&ui_ctx.chat_snapshot());
    let mut switches = ui_ctx.subscribe_chat_snapshots();
    let mut changes = ui_ctx.subscribe_disappearing_timer_changes();
    let weak = window.as_weak();
    let ctx = ui_ctx.clone();
    tokio::spawn(async move {
        use tokio::sync::broadcast::error::RecvError;
        let mut expiration_sent = false;
        let initial_conv = ctx.active_conversation();
        let mut state = {
            let ctx = ctx.clone();
            let conv = initial_conv.clone();
            match tokio::task::spawn_blocking(move || ctx.disappearing_state(conv)).await {
                Ok(state) => state,
                Err(_) => return,
            }
        };
        let initial = state;
        let initial_weak = weak.clone();
        let initial_ctx = ctx.clone();
        let _ = initial_weak.upgrade_in_event_loop(move |w| {
            if initial_ctx.active_conversation() == initial_conv {
                apply_header_state(&w, initial);
            }
        });
        let mut state_conv = current;
        loop {
            let ticking = state.enabled_until != 0 && !expiration_sent;
            let changed = tokio::select! {
                _ = async {
                    if !ticking {
                        std::future::pending::<()>().await;
                    } else {
                        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                    }
                } => {
                    let now = chatter_core::util::time::TimestampNanos::now().as_u64();
                    if now >= state.enabled_until { expiration_sent = true; }
                    false
                },
                snap = switches.recv() => match snap {
                    Ok(snap) => {
                        let entering = key(&snap);
                        if entering == current { continue; }
                        current = entering;
                        true
                    }
                    Err(RecvError::Lagged(_)) => true,
                    Err(RecvError::Closed) => break,
                },
                event = changes.recv() => match event {
                    Ok(_) | Err(RecvError::Lagged(_)) => true,
                    Err(RecvError::Closed) => break,
                },
            };
            if changed {
                let ctx_for_read = ctx.clone();
                state_conv = ctx.active_conversation();
                let conv = state_conv;
                expiration_sent = false;
                state = match tokio::task::spawn_blocking(move || {
                    ctx_for_read.disappearing_state(conv)
                })
                .await
                {
                    Ok(state) => state,
                    Err(_) => break,
                };
            }
            let (weak, ctx, state, state_conv) = (weak.clone(), ctx.clone(), state, state_conv);
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(w) = weak.upgrade() {
                    if ctx.active_conversation() != state_conv {
                        return;
                    }
                    apply_header_state(&w, state);
                    if changed {
                        if let Ok(peer) = w
                            .global::<crate::ModalHostState>()
                            .get_profile_user_id()
                            .parse::<UserId>()
                        {
                            if w.global::<DisappearingGlobal>().get_dm_can_set() {
                                load_for_profile(&w, &ctx, &peer, true);
                            }
                        }
                    }
                }
            });
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use chatter_core::domain::ids::MessageId;
    use std::collections::HashSet;

    fn test_client() -> (
        Arc<ChatterClient>,
        Arc<chatter_core::testing::storage::Database>,
        tempfile::TempDir,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let db_path = chatter_core::system::Directories::with_base_dir(dir.path().to_path_buf())
            .unwrap()
            .database_path();
        std::fs::write(
            db_path
                .parent()
                .unwrap()
                .join(chatter_core::system::keyring::NO_KEYRING_MARKER),
            b"",
        )
        .unwrap();
        let client = ChatterClient::builder()
            .server_url("https://localhost:1")
            .data_dir(dir.path().to_str().unwrap())
            .build()
            .unwrap();
        let passphrase = chatter_core::system::keyring::Keyring::new(db_path.clone())
            .get_passphrase()
            .unwrap();
        let db = Arc::new(
            chatter_core::testing::storage::Database::open(&db_path, &passphrase).unwrap(),
        );
        (client, db, dir)
    }

    #[test]
    fn expired_pinned_messages_are_cleared_from_pinned_bar_and_modal() {
        i_slint_backend_testing::init_no_event_loop();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _guard = runtime.enter();
        let (client, db, _dir) = test_client();
        let window = MainWindow::new().unwrap();

        let channel_id = chatter_core::domain::ids::ChannelId::new();
        let expired_id = MessageId::new();
        let surviving_msg = chatter_core::domain::message::Message::new_text(
            channel_id,
            chatter_core::domain::message::ConversationType::Channel,
            Some(UserId::new()),
            "still here".into(),
            1_700_000_000_000_000_000,
        );
        let surviving_id = surviving_msg.id;
        chatter_core::testing::storage::MessageRepository::new(db)
            .insert(&surviving_msg)
            .unwrap();

        // Seed pinned state + pinned bar + pinned modal with two messages.
        client.set_pinned_messages(vec![expired_id, surviving_id]);
        let pane = window.global::<crate::ChatPane>();
        pane.set_has_pinned_messages(true);
        pane.set_pinned_message_preview("secret expiring plaintext".into());
        pane.set_pinned_total_count(2);
        pane.set_pinned_current_index(1);
        pane.set_messages(ModelRc::new(
            crate::bin_ui::message_model::MessageModel::from(vec![crate::MessageItemData {
                message_id: surviving_id.to_string().into(),
                content: "still here".into(),
                ..Default::default()
            }]),
        ));
        pane.set_pinned_items(ModelRc::new(VecModel::from(vec![
            crate::PinnedItem {
                message_id: expired_id.to_string().into(),
                preview: "secret expiring plaintext".into(),
                ..Default::default()
            },
            crate::PinnedItem {
                message_id: surviving_id.to_string().into(),
                preview: "still here".into(),
                ..Default::default()
            },
        ])));

        // Expire the first pinned message: modal drops it, bar switches to surviving pin.
        let gone_first: HashSet<String> = [expired_id.to_string()].into_iter().collect();
        prune_expired_pinned_ui(&window, &client, &[expired_id], &gone_first);

        assert_eq!(client.pinned_total_count(), 1);
        assert_eq!(client.pinned_current_message_id(), Some(surviving_id));
        assert!(pane.get_has_pinned_messages());
        assert_eq!(pane.get_pinned_message_preview().as_str(), "still here");
        assert_eq!(pane.get_pinned_total_count(), 1);
        let items = pane.get_pinned_items();
        assert_eq!(items.row_count(), 1);
        assert_eq!(
            items.row_data(0).unwrap().message_id.as_str(),
            surviving_id.to_string()
        );

        // Expire the last remaining pinned message: pinned bar + modal clear completely.
        let gone_last: HashSet<String> = [surviving_id.to_string()].into_iter().collect();
        prune_expired_pinned_ui(&window, &client, &[surviving_id], &gone_last);

        assert_eq!(client.pinned_total_count(), 0);
        assert!(!pane.get_has_pinned_messages());
        assert_eq!(pane.get_pinned_message_preview().as_str(), "");
        assert_eq!(pane.get_pinned_total_count(), 0);
        assert_eq!(pane.get_pinned_items().row_count(), 0);
    }
}
