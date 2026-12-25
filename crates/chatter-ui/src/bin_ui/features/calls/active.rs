//! Active call controls.
//!
//! Handles mute, video toggle, screen share, and call end.

use std::sync::Arc;

use slint::ComponentHandle;

use crate::{CallParticipantData, MainWindow};
#[cfg(not(any(target_os = "android", target_os = "ios")))]
use chatter_core::calls::ScreenCapture;
use chatter_core::client::ChatterClient;
use slint::{Model, ModelRc, SharedString, VecModel};

use super::timers::{stop_call_timer, stop_video_frame_timer};

/// Toggle the local participant's `is_screen_sharing` flag in the active-call
/// model so their own tile picks up the screen-share badge. Remote peers'
/// flags are driven by `LiveKitRoomEvent::TrackSubscribed` in `room_events.rs`;
/// the local user never receives that event for their own publish, so we
/// flip it here.
pub(super) fn set_local_participant_screen_sharing(
    window: &MainWindow,
    local_user_id: &str,
    sharing: bool,
) {
    // The local screen gets its OWN tile (mirroring the remote path in
    // room_events) — NOT flipping the "You" camera tile. Sharing the camera's
    // tile made screen + camera fight over one slot and render in one frame.
    // The screen frames are teed under `screen_share_frame_id`, so the tile
    // keyed the same way picks them up via the by-user_id texture lookup.
    let screen_id = chatter_core::calls::screen_share_frame_id(local_user_id, true);
    let mut data = window.global::<crate::CallView>().get_active_call_data();
    let mut participants: Vec<CallParticipantData> = data.participants.iter().collect();
    // Always drop any existing local screen tile first (idempotent).
    participants.retain(|p| p.user_id.as_str() != screen_id);
    if sharing {
        let slot = chatter_core::calls::tiles::local_screen_slot(participants.len());
        participants.insert(
            slot,
            CallParticipantData {
                user_id: screen_id.into(),
                display_name: chatter_core::calls::tiles::LOCAL_SCREEN_TILE_NAME.into(),
                initials: "".into(),
                avatar_source: slint::Image::default(),
                is_muted: false,
                is_video_enabled: true,
                is_screen_sharing: true,
                is_speaking: false,
                is_audio_muted_locally: false,
                is_video_paused_locally: false,
            },
        );
    }
    // A screen share is an extra tile, not another person in the count badge.
    data.participants = ModelRc::new(VecModel::from(participants));
    window
        .global::<crate::CallView>()
        .set_active_call_data(data);
}

/// Mutate the participant entry matching `target_user_id` via `f`, leaving
/// every other entry untouched, and push the updated model back onto the
/// window. Returns the (post-mutation) participant if found.
fn update_participant<F>(
    window: &MainWindow,
    target_user_id: &str,
    mut f: F,
) -> Option<CallParticipantData>
where
    F: FnMut(&mut CallParticipantData),
{
    let mut data = window.global::<crate::CallView>().get_active_call_data();
    let mut found: Option<CallParticipantData> = None;
    let updated: Vec<CallParticipantData> = (0..data.participants.row_count())
        .map(|i| {
            let mut p = data.participants.row_data(i).unwrap_or_default();
            if p.user_id.to_string() == target_user_id {
                f(&mut p);
                found = Some(p.clone());
            }
            p
        })
        .collect();
    data.participants = ModelRc::new(VecModel::from(updated));
    window
        .global::<crate::CallView>()
        .set_active_call_data(data);
    found
}

/// Wire active call control callbacks.
pub fn wire_active_call(window: &MainWindow, ui_ctx: &Arc<ChatterClient>) {
    // Toggle mute
    window.global::<crate::CallView>().on_call_toggle_mute({
        let ui_ctx = ui_ctx.clone();
        let weak = window.as_weak();
        move || {
            let ui_ctx = ui_ctx.clone();
            let weak = weak.clone();
            slint::spawn_local(async move {
                let new_state = !ui_ctx.call_is_microphone_muted().await;
                ui_ctx.call_set_microphone_muted(new_state);
                tracing::info!("Microphone muted: {}", new_state);
                if let Some(w) = weak.upgrade() {
                    w.global::<crate::CallView>().set_call_is_muted(new_state);
                }
            })
            .unwrap();
        }
    });

    // Toggle video. Works for any call — including a call that started as
    // voice — so the user can escalate to video mid-call. Turning the camera on
    // the first time publishes the camera track (needs the connected room, like
    // screen share); after that, toggling just pauses/resumes capture.
    window.global::<crate::CallView>().on_call_toggle_video({
        let ui_ctx = ui_ctx.clone();
        let weak = window.as_weak();
        move || {
            let ui_ctx = ui_ctx.clone();
            let weak = weak.clone();
            slint::spawn_local(async move {
                let new_state = !ui_ctx.call_is_camera_enabled().await;
                if new_state {
                    // Camera publish needs the connected room — during the
                    // outgoing "Calling…" state there's no room yet.
                    if !ui_ctx.call_is_connected().await {
                        tracing::info!("Video unavailable — call not connected yet");
                        camera_error(
                            &weak,
                            &chatter_i18n::tr("Camera is available once the call connects."),
                        );
                        return;
                    }
                    // Android: a call that started as voice never requested the
                    // CAMERA permission. Ask on demand and carry on once it is
                    // granted; refused, bail so CameraX doesn't fail silently.
                    #[cfg(target_os = "android")]
                    {
                        use crate::platform::android::permissions;
                        if !permissions::ensure(&[permissions::CAMERA]).await {
                            tracing::info!("CAMERA permission refused — video stays off");
                            camera_error(
                                &weak,
                                &chatter_i18n::tr("Camera permission is needed for video calls"),
                            );
                            permissions::show_call_permission_denied("Camera");
                            return;
                        }
                    }
                    // Publishes a fresh camera track + starts capture.
                    if let Err(e) = ui_ctx.call_publish_camera(None).await {
                        tracing::error!("Failed to enable camera: {}", e);
                        if let Some(w) = weak.upgrade() {
                            w.global::<crate::CallView>()
                                .set_call_is_video_enabled(false);
                        }
                        camera_error(&weak, &chatter_i18n::tr("Camera unavailable"));
                        return;
                    }
                    tracing::info!("Camera enabled");
                } else {
                    // Stop capture AND unpublish the track so remote peers drop
                    // the frozen last frame and fall back to the avatar.
                    ui_ctx.call_stop_camera();
                    tracing::info!("Camera disabled");
                }
                let local_id = ui_ctx.session_current_user_id().map(|u| u.to_string());
                if let Some(w) = weak.upgrade() {
                    w.global::<crate::CallView>()
                        .set_call_is_video_enabled(new_state);
                    if let Some(id) = local_id {
                        update_participant(&w, &id, |p| p.is_video_enabled = new_state);
                    }
                }
            })
            .unwrap();
        }
    });

    // Swap camera lens (mobile). The button is only shown while the local
    // camera is on, so there is a live track to republish; core owns which
    // lens is active and flips to the opposite one.
    window.global::<crate::CallView>().on_call_swap_camera({
        let ui_ctx = ui_ctx.clone();
        let weak = window.as_weak();
        move || {
            let ui_ctx = ui_ctx.clone();
            let weak = weak.clone();
            slint::spawn_local(async move {
                if let Err(e) = ui_ctx.call_swap_camera().await {
                    tracing::error!("Failed to swap camera: {}", e);
                    camera_error(&weak, &chatter_i18n::tr("Could not switch camera"));
                }
            })
            .unwrap();
        }
    });

    // Toggle screen share.
    window
        .global::<crate::CallView>()
        .on_call_toggle_screen_share({
            let ui_ctx = ui_ctx.clone();
            let weak = window.as_weak();
            move || {
                let _ui_ctx = ui_ctx.clone();
                let _weak = weak.clone();
                #[cfg(target_os = "ios")]
                camera_error(&_weak, "Screen sharing is not available on iPhone yet.");
                #[cfg(not(any(target_os = "android", target_os = "ios")))]
                slint::spawn_local(async move {
                    let new_state = !_ui_ctx.call_is_screen_sharing().await;
                    if new_state {
                        // No room during the outgoing "Calling…" state — starting a
                        // share now fails NotInCall. Gate on the connected room.
                        if !_ui_ctx.call_is_connected().await {
                            tracing::info!("Screen share unavailable — call not connected yet");
                            return;
                        }
                        match ScreenCapture::primary_source() {
                            Ok(source) => {
                                if let Err(e) = _ui_ctx.call_publish_screen_share(source).await {
                                    tracing::error!("Failed to start screen share: {}", e);
                                } else {
                                    tracing::info!("Screen share started");
                                    let local_id =
                                        _ui_ctx.session_current_user_id().map(|u| u.to_string());
                                    if let Some(w) = _weak.upgrade() {
                                        w.global::<crate::CallView>()
                                            .set_call_is_screen_sharing(true);
                                        if let Some(id) = local_id {
                                            set_local_participant_screen_sharing(&w, &id, true);
                                        }
                                    }
                                }
                            }
                            Err(e) => {
                                tracing::error!("No screen source available: {}", e);
                            }
                        }
                    } else {
                        _ui_ctx.call_stop_screen_share();
                        tracing::info!("Screen share stopped");
                        let local_id = _ui_ctx.session_current_user_id().map(|u| u.to_string());
                        if let Some(w) = _weak.upgrade() {
                            w.global::<crate::CallView>()
                                .set_call_is_screen_sharing(false);
                            if let Some(id) = local_id {
                                set_local_participant_screen_sharing(&w, &id, false);
                            }
                        }
                    }
                })
                .unwrap();
                #[cfg(target_os = "android")]
                slint::spawn_local(async move {
                    let new_state = !_ui_ctx.call_is_screen_sharing().await;
                    if new_state {
                        if !_ui_ctx.call_is_connected().await {
                            camera_error(
                                &_weak,
                                &chatter_i18n::tr(
                                    "Screen share unavailable until the call connects.",
                                ),
                            );
                            return;
                        }
                        if let Err(error) = _ui_ctx.call_publish_screen_share().await {
                            tracing::warn!("Android screen share unavailable: {error}");
                            camera_error(&_weak, &chatter_i18n::tr("Screen share unavailable"));
                            return;
                        }
                        let local_id = _ui_ctx.session_current_user_id().map(|id| id.to_string());
                        if let Some(window) = _weak.upgrade() {
                            window
                                .global::<crate::CallView>()
                                .set_call_is_screen_sharing(true);
                            if let Some(id) = local_id {
                                set_local_participant_screen_sharing(&window, &id, true);
                            }
                        }
                        watch_android_screen(_weak, _ui_ctx);
                    } else {
                        _ui_ctx.call_stop_screen_share();
                        let local_id = _ui_ctx.session_current_user_id().map(|id| id.to_string());
                        if let Some(window) = _weak.upgrade() {
                            window
                                .global::<crate::CallView>()
                                .set_call_is_screen_sharing(false);
                            if let Some(id) = local_id {
                                set_local_participant_screen_sharing(&window, &id, false);
                            }
                        }
                    }
                })
                .unwrap();
            }
        });

    // Per-peer local audio mute toggle.
    window
        .global::<crate::CallView>()
        .on_call_peer_audio_mute_toggle({
            let ui_ctx = ui_ctx.clone();
            let weak = window.as_weak();
            move |user_id: SharedString| {
                let Some(w) = weak.upgrade() else { return };
                let uid = user_id.to_string();
                let updated = update_participant(&w, &uid, |p| {
                    p.is_audio_muted_locally = !p.is_audio_muted_locally;
                });
                let Some(p) = updated else { return };
                ui_ctx.call_set_peer_audio_muted(uid.clone(), p.is_audio_muted_locally);
                tracing::info!(
                    peer = %uid,
                    muted = p.is_audio_muted_locally,
                    "Per-peer audio mute toggled (local)"
                );
            }
        });

    // Per-peer local video pause toggle. Flipping `is_video_enabled` makes
    // the tile fall back to the avatar while paused, since the core layer
    // also drops the cached frame from `shared_frames`.
    window
        .global::<crate::CallView>()
        .on_call_peer_video_pause_toggle({
            let ui_ctx = ui_ctx.clone();
            let weak = window.as_weak();
            move |user_id: SharedString| {
                let Some(w) = weak.upgrade() else { return };
                let uid = user_id.to_string();
                let updated = update_participant(&w, &uid, |p| {
                    p.is_video_paused_locally = !p.is_video_paused_locally;
                    if p.is_video_paused_locally {
                        p.is_video_enabled = false;
                    } else {
                        // Resuming — let the next decoded frame flip the tile
                        // back to video by re-marking video as enabled. If no
                        // frames arrive, the TrackUnsubscribed handler will
                        // clear it again.
                        p.is_video_enabled = true;
                    }
                });
                let Some(p) = updated else { return };
                ui_ctx.call_set_peer_video_paused(uid.clone(), p.is_video_paused_locally);
                tracing::info!(
                    peer = %uid,
                    paused = p.is_video_paused_locally,
                    "Per-peer video pause toggled (local)"
                );
            }
        });

    // End call
    window.global::<crate::CallView>().on_call_end({
        let weak = window.as_weak();
        let ui_ctx = ui_ctx.clone();

        move || {
            let ui_ctx = ui_ctx.clone();
            let weak = weak.clone();
            tracing::info!("End call");
            let pending = super::outgoing::cancel_pending_start();
            let cancelled_accept = super::incoming::cancel_pending_accept();
            let named = weak
                .upgrade()
                .map(|w| w.global::<crate::CallView>().get_active_call_data());
            let cancelled_outgoing = named.as_ref().is_some_and(|data| {
                !data.is_connected && ui_ctx.cancel_call_start(data.call_id.as_str())
            });
            if let Some((ref call_id, _)) = cancelled_accept {
                ui_ctx.cancel_incoming_accept(call_id);
            }

            // Transition UI out of active/answering state synchronously BEFORE
            // any async work so the modal never lingers and a late accept paint
            // cannot match the cleared call_id.
            stop_call_timer();
            stop_video_frame_timer();
            if let Some(w) = weak.upgrade() {
                let view = w.global::<crate::CallView>();
                view.set_active_call_visible(false);
                view.set_active_call_data(crate::ActiveCallData::default());
            }

            let _ = slint::spawn_local(async move {
                if pending {
                    return;
                }
                if let Some((call_id, revision)) = cancelled_accept {
                    let ctx = ui_ctx.clone();
                    tokio::spawn(async move {
                        ctx.finish_cancelled_accept(&call_id, revision).await;
                    });
                    return;
                }
                if cancelled_outgoing {
                    if let Some(data) = named {
                        let ctx = ui_ctx.clone();
                        tokio::spawn(async move {
                            ctx.end_cancelled_call(
                                data.call_id.to_string(),
                                data.channel_id.to_string(),
                                data.is_video_call,
                            )
                            .await;
                        });
                    }
                    return;
                }
                // Core resolves call kind (DM/group) from orchestrator state.
                let ctx = ui_ctx.clone();
                tokio::spawn(async move {
                    if let Err(e) = ctx.end_active_call().await {
                        tracing::error!(error = %e, "Failed to end active call");
                    }
                });
            });
        }
    });
}

#[cfg(target_os = "android")]
fn watch_android_screen(weak: slint::Weak<MainWindow>, ui_ctx: Arc<ChatterClient>) {
    slint::Timer::single_shot(std::time::Duration::from_millis(500), move || {
        let Some(window) = weak.upgrade() else { return };
        if !window
            .global::<crate::CallView>()
            .get_call_is_screen_sharing()
        {
            return;
        }
        let weak_next = weak.clone();
        slint::spawn_local(async move {
            if !ui_ctx.call_is_screen_sharing().await {
                ui_ctx.call_stop_screen_share();
                let local_id = ui_ctx.session_current_user_id().map(|id| id.to_string());
                if let Some(window) = weak_next.upgrade() {
                    window
                        .global::<crate::CallView>()
                        .set_call_is_screen_sharing(false);
                    if let Some(id) = local_id {
                        set_local_participant_screen_sharing(&window, &id, false);
                    }
                }
            } else {
                watch_android_screen(weak_next, ui_ctx);
            }
        })
        .unwrap();
    });
}

/// Wire call hangup handler to process remote hangup events.
///
/// Subscribes to the typed remote-hangup stream on [`ChatterClient`] and
/// calls `leave_call()` on the CallService to disconnect from LiveKit.
pub fn wire_call_hangup_handler(window: &MainWindow, ui_ctx: &Arc<ChatterClient>) {
    let mut event_rx = ui_ctx.subscribe_remote_call_hangups();
    let weak = window.as_weak();
    let ui_ctx = ui_ctx.clone();

    // Spawn a task to handle incoming hangup events
    slint::spawn_local(async move {
        loop {
            let hangup = match event_rx.recv().await {
                Ok(hangup) => hangup,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                    tracing::warn!(
                        dropped_count = n,
                        "Remote call hangup receiver lagged, continuing"
                    );
                    continue;
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            };
            let chatter_core::client::events::RemoteCallHangup {
                call_id,
                peer_id,
                reason,
            } = hangup;
            tracing::info!(
                call_id = %call_id,
                peer_id = %peer_id,
                reason = %reason,
                "Processing remote call hangup"
            );

            // Core gates on active-call match internally — UI just forwards.
            let ctx = ui_ctx.clone();
            let call_id_owned = call_id.clone();
            tokio::spawn(async move {
                if let Err(e) = ctx.handle_remote_hangup(&call_id_owned).await {
                    tracing::error!(error = %e, "Failed to handle remote hangup");
                }
            });

            // Only the call this hangup names leaves the screen; a hangup for
            // another call (or "answered elsewhere" for one still ringing,
            // which the orchestrator withdraws) must not touch the call shown.
            if let Some(w) = weak.upgrade() {
                if w.global::<crate::CallView>().get_active_call_visible()
                    && w.global::<crate::CallView>().get_active_call_data().call_id
                        == call_id.as_str()
                {
                    stop_call_timer();
                    stop_video_frame_timer();
                    w.global::<crate::CallView>().set_active_call_visible(false);
                }
                if w.global::<crate::CallView>().get_incoming_call_visible()
                    && w.global::<crate::CallView>()
                        .get_incoming_call_data()
                        .call_id
                        == call_id.as_str()
                {
                    w.global::<crate::CallView>()
                        .set_incoming_call_visible(false);
                }
            }
        }
    })
    .unwrap();
}

fn camera_error(weak: &slint::Weak<MainWindow>, message: &str) {
    if let Some(w) = weak.upgrade() {
        w.set_toast_message(message.into());
        w.set_toast_variant("error".into());
        w.set_toast_visible(true);
    }
}
