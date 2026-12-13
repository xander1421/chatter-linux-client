//! Join channel modal callbacks.
//!
//! Uses ChannelService for all channel operations - no direct network calls.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use tokio::time::{Duration, sleep};

use chatter_core::client::ChatterClient;
use chatter_core::domain::channel::ChannelType;

use crate::bin_ui::converters::avatar_bytes_to_image;
use crate::{MainWindow, MembershipGlobal, SearchResultChannel};

pub fn wire_join_channel(window: &MainWindow, ui_ctx: &Arc<ChatterClient>) {
    let search_counter = Arc::new(AtomicU64::new(0));
    let ui_ctx = ui_ctx.clone();

    // Search channels callback (with debounce)
    let weak_window = window.as_weak();
    let ui_ctx_search = ui_ctx.clone();
    let search_counter_clone = search_counter.clone();

    window
        .global::<crate::ModalHostState>()
        .on_search_channels(move |query: SharedString| {
            let weak = weak_window.clone();
            let ui_ctx = ui_ctx_search.clone();
            let query = query.to_string();
            let counter = search_counter_clone.clone();

            // Increment counter for this search
            let search_id = counter.fetch_add(1, Ordering::SeqCst) + 1;

            // Select a direct join target without running a public search.
            let is_link = ChatterClient::is_channel_join_link(&query);
            let is_id = ChatterClient::is_channel_join_id(&query);
            if let Some(w) = weak.upgrade() {
                w.global::<MembershipGlobal>()
                    .set_join_input_is_link(is_link);
                w.global::<MembershipGlobal>().set_join_input_is_id(is_id);
                w.global::<crate::ModalHostState>()
                    .set_join_channel_selected_id("".into());
                if is_link || is_id {
                    w.global::<crate::ModalHostState>()
                        .set_join_channel_results(ModelRc::new(VecModel::from(Vec::<
                            SearchResultChannel,
                        >::new(
                        ))));
                    w.global::<crate::ModalHostState>()
                        .set_join_channel_searching(false);
                    w.global::<crate::ModalHostState>()
                        .set_join_channel_error("".into());
                    w.global::<crate::ModalHostState>()
                        .set_join_channel_selected_id(query.trim().into());
                    return;
                }
            }

            tokio::spawn(async move {
                // Debounce: wait 300ms before searching
                sleep(Duration::from_millis(300)).await;

                // Check if a newer search was triggered
                if counter.load(Ordering::SeqCst) != search_id {
                    return;
                }

                // Empty query - clear results
                if query.trim().is_empty() {
                    let _ = slint::invoke_from_event_loop(move || {
                        if counter.load(Ordering::SeqCst) != search_id {
                            return;
                        }
                        if let Some(w) = weak.upgrade() {
                            w.global::<crate::ModalHostState>()
                                .set_join_channel_results(ModelRc::new(VecModel::from(Vec::<
                                    SearchResultChannel,
                                >::new(
                                ))));
                            w.global::<crate::ModalHostState>()
                                .set_join_channel_searching(false);
                            w.global::<crate::ModalHostState>()
                                .set_join_channel_error("".into());
                        }
                    });
                    return;
                }

                // Set searching state
                let weak_loading = weak.clone();
                let loading_counter = counter.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if loading_counter.load(Ordering::SeqCst) != search_id {
                        return;
                    }
                    if let Some(w) = weak_loading.upgrade() {
                        w.global::<crate::ModalHostState>()
                            .set_join_channel_searching(true);
                        w.global::<crate::ModalHostState>()
                            .set_join_channel_error("".into());
                    }
                });

                // Check again after setting loading state
                if counter.load(Ordering::SeqCst) != search_id {
                    return;
                }

                // Perform search using ChannelService
                match ui_ctx
                    .search_channels_filtered(
                        &query,
                        20,
                        0,
                        vec![ChannelType::Public], // Only public channels
                    )
                    .await
                {
                    Ok(channels) => {
                        // Check if still the latest search
                        if counter.load(Ordering::SeqCst) != search_id {
                            return;
                        }

                        // Ship raw data (Send) to the UI thread — slint::Image is !Send,
                        // so build SearchResultChannel inside the event-loop closure.
                        let raw: Vec<(String, String, String, Option<Vec<u8>>, bool)> = channels
                            .into_iter()
                            .map(|ch| {
                                let joined = ui_ctx.is_channel_member(&ch.id);
                                (
                                    ch.id.to_string(),
                                    ch.name,
                                    ch.description.unwrap_or_default(),
                                    ch.icon,
                                    joined,
                                )
                            })
                            .collect();

                        let _ = slint::invoke_from_event_loop(move || {
                            if counter.load(Ordering::SeqCst) != search_id {
                                return;
                            }
                            if let Some(w) = weak.upgrade() {
                                let results: Vec<SearchResultChannel> = raw
                                    .into_iter()
                                    .map(|(id, name, description, icon_bytes, joined)| {
                                        let icon_img =
                                            icon_bytes.as_deref().and_then(avatar_bytes_to_image);
                                        SearchResultChannel {
                                            id: id.into(),
                                            name: name.into(),
                                            description: description.into(),
                                            member_count: 0,
                                            joined,
                                            has_icon: icon_img.is_some(),
                                            icon: icon_img.unwrap_or_default(),
                                        }
                                    })
                                    .collect();
                                w.global::<crate::ModalHostState>()
                                    .set_join_channel_results(ModelRc::new(VecModel::from(
                                        results,
                                    )));
                                w.global::<crate::ModalHostState>()
                                    .set_join_channel_searching(false);
                            }
                        });
                    }
                    Err(e) => {
                        if counter.load(Ordering::SeqCst) != search_id {
                            return;
                        }

                        tracing::error!("Search failed: {}", e);
                        let error_msg = chatter_i18n::trf("Search failed: {}", &[&e]);

                        let _ = slint::invoke_from_event_loop(move || {
                            if counter.load(Ordering::SeqCst) != search_id {
                                return;
                            }
                            if let Some(w) = weak.upgrade() {
                                w.global::<crate::ModalHostState>()
                                    .set_join_channel_searching(false);
                                w.global::<crate::ModalHostState>()
                                    .set_join_channel_error(error_msg.into());
                            }
                        });
                    }
                }
            });
        });

    // Join channel callback
    let weak_window = window.as_weak();
    let ui_ctx = ui_ctx.clone();
    let chat_state = ui_ctx.clone();

    window.global::<crate::ModalHostState>().on_join_channel(
        move |channel_id_str: SharedString, password: SharedString| {
            let weak = weak_window.clone();
            let ui_ctx = ui_ctx.clone();
            let chat_state = chat_state.clone();
            let channel_id_str = channel_id_str.to_string();
            let password = password.to_string();
            let Some(fence) = weak
                .upgrade()
                .and_then(|w| super::create_channel::RequestFence::capture(&w, &ui_ctx))
            else {
                return;
            };
            tokio::spawn(async move {
                // Set joining state
                let weak_loading = weak.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(w) = weak_loading.upgrade() {
                        w.global::<crate::ModalHostState>()
                            .set_join_channel_joining(true);
                        w.global::<crate::ModalHostState>()
                            .set_join_channel_error("".into());
                    }
                });

                // A channel id or a join link; core tells them apart and sets up
                // group encryption either way.
                // Already a member: open it, as Telegram does, instead of a
                // second join round trip.
                let existing = channel_id_str
                    .parse::<chatter_core::domain::ids::ChannelId>()
                    .ok()
                    .filter(|id| ui_ctx.is_channel_member(id))
                    .and_then(|id| ui_ctx.get_channel_local(&id));
                let joined = match existing {
                    Some(channel) => Ok(channel),
                    None => {
                        ui_ctx
                            .join_channel_from_input(&channel_id_str, Some(&password))
                            .await
                    }
                };
                match joined {
                    Ok(channel) => {
                        let channel_id = channel.id;
                        let channel_id_str: SharedString = channel_id.to_string().into();
                        let channel_name = channel.name.clone();

                        // The joined channel's row comes from core, like every row.
                        crate::bin_ui::features::sidebar::rebuild_chat_list(&weak, &ui_ctx);
                        let weak_modal = weak.clone();
                        let channel_id_for_ui = channel_id_str.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(w) = weak_modal.upgrade() {
                                if !fence.session_current(&ui_ctx) {
                                    return;
                                }
                                w.global::<crate::ModalHostState>()
                                    .set_join_channel_joining(false);
                                // Membership is kept either way; only the screen
                                // that asked may be closed or replaced.
                                if !fence.owns_ui(&w, &ui_ctx) {
                                    super::create_channel::notify_background_success(
                                        &w,
                                        chatter_i18n::trf("Joined \"{}\".", &[&channel_name]),
                                    );
                                    return;
                                }
                                chat_state.prepare_channel_selection(channel_id);
                                // Close modal and clear form
                                w.global::<crate::ModalHostState>()
                                    .set_join_channel_search_query("".into());
                                w.global::<crate::ModalHostState>()
                                    .set_join_channel_selected_id("".into());
                                w.global::<MembershipGlobal>().set_join_input_is_link(false);
                                w.global::<MembershipGlobal>().set_join_input_is_id(false);
                                w.global::<crate::ModalHostState>()
                                    .set_join_channel_results(ModelRc::new(VecModel::from(Vec::<
                                        SearchResultChannel,
                                    >::new(
                                    ))));
                                crate::bin_ui::features::back::close(&w, "create-channel");

                                // Set loading state for channel switch
                                w.global::<crate::ChatPane>().set_loading_messages(true);
                                w.global::<crate::SidebarPane>()
                                    .invoke_channel_selected(channel_id_for_ui);
                            }
                        });

                        // Load the joined channel properly (loads messages, sets header)
                        // channel_selected owns this history load.

                        tracing::info!("Joined channel: {}", channel_id);
                    }
                    Err(e) => {
                        use chatter_core::client::ChannelError;
                        use chatter_core::error::NetworkError;
                        let error_msg = if matches!(
                            e,
                            ChannelError::ChannelNotFound(_)
                                | ChannelError::Network(NetworkError::NotFound(_))
                        ) {
                            chatter_i18n::tr("Channel not found or is private")
                        } else {
                            e.user_message()
                        };
                        tracing::error!("Failed to join channel: {}", e);

                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(w) = weak.upgrade() {
                                if !fence.session_current(&ui_ctx) {
                                    return;
                                }
                                w.global::<crate::ModalHostState>()
                                    .set_join_channel_joining(false);
                                w.global::<crate::ModalHostState>()
                                    .set_join_channel_error(error_msg.into());
                            }
                        });
                    }
                }
            });
        },
    );
}
