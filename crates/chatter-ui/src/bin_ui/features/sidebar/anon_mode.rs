//! Anon Mode toggle + PIN gate handlers.
//!
//! The button lives in the sidebar's bottom utility bar (see
//! `ui/sidebar/sidebar.slint`'s `anon-mode-clicked` callback) and routes
//! through the window's `toggle-anon-mode` callback. Logic:
//!
//! - If anon mode is currently OFF: open the PIN modal. On submit, call
//!   `ChatterClient::verify_pin_for_anon_mode(pin)`. On success: flip the
//!   in-memory flag, flip the Slint `AnonMode.enabled` global, refresh
//!   sidebar models. On failure: show inline error in the modal.
//!
//! - If anon mode is currently ON: flip both flags off + refresh. No PIN
//!   required to LEAVE anon mode (the property we protect is "harder to
//!   accidentally enter", not "harder to leave").

use std::sync::Arc;

use slint::ComponentHandle;

use chatter_core::client::ChatterClient;

use crate::{AnonMode, MainWindow};

/// Wire both the sidebar's `toggle-anon-mode` callback and the PIN modal's
/// `submit-anon-mode-pin` callback. Idempotent — call once per window.
pub(crate) fn wire(window: &MainWindow, ui_ctx: &Arc<ChatterClient>) {
    wire_toggle(window, ui_ctx);
    wire_submit_pin(window, ui_ctx);
}

fn wire_toggle(window: &MainWindow, ui_ctx: &Arc<ChatterClient>) {
    let weak = window.as_weak();
    let ui_ctx = ui_ctx.clone();

    window.on_toggle_anon_mode(move || {
        let weak = weak.clone();
        let ui_ctx = ui_ctx.clone();

        let _ = slint::invoke_from_event_loop(move || {
            let Some(w) = weak.upgrade() else { return };
            if ui_ctx.anon_mode_enabled() {
                // Leaving anon mode — no PIN gate.
                ui_ctx.set_anon_mode_enabled(false);
                if ui_ctx.anon_mode_enabled() {
                    return;
                }
                w.invoke_refresh_screen_protection();
                w.global::<AnonMode>().set_enabled(false);
                w.global::<crate::ChatPane>()
                    .set_composer_gifs_available(ui_ctx.gif_picker_available());
                refresh_sidebar(&w, &ui_ctx);
                tracing::info!("Anon Mode disabled");
            } else if !ui_ctx.shield_available() {
                w.set_toast_message(chatter_i18n::tr("Shield unavailable").into());
                w.set_toast_variant("info".into());
                w.set_toast_visible(true);
            } else {
                // Entering anon mode — prompt for PIN.
                w.set_anon_mode_pin("".into());
                w.set_anon_mode_pin_error("".into());
                w.set_anon_mode_verifying(false);
                crate::bin_ui::features::back::push(&w, "anon-mode-pin");
            }
        });
    });
}

fn wire_submit_pin(window: &MainWindow, ui_ctx: &Arc<ChatterClient>) {
    let weak = window.as_weak();
    let ui_ctx = ui_ctx.clone();

    window.on_submit_anon_mode_pin(move |pin| {
        let weak = weak.clone();
        let ui_ctx = ui_ctx.clone();
        let pin = pin.to_string();

        let _ = slint::invoke_from_event_loop(move || {
            let Some(w) = weak.upgrade() else { return };
            if w.get_anon_mode_verifying() {
                return;
            }
            w.set_anon_mode_verifying(true);
            w.set_anon_mode_pin_error("".into());

            tokio::spawn(async move {
                let pin = zeroize::Zeroizing::new(pin);
                let result = ui_ctx.verify_pin_for_anon_mode(&pin).await;
                if let chatter_core::client::PinVerification::Error(category) = result {
                    tracing::warn!(?category, "Shield PIN verification failed");
                }
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(w) = weak.upgrade() else { return };
                    w.set_anon_mode_verifying(false);
                    if w.get_active_modal() != "anon-mode-pin" {
                        return;
                    }

                    if result == chatter_core::client::PinVerification::Match {
                        if let Err(error) = ui_ctx.try_set_anon_mode_enabled(true) {
                            w.global::<AnonMode>().set_enabled(false);
                            w.set_anon_mode_pin("".into());
                            let message = match error {
                                chatter_core::error::NetworkError::ShieldBlockedByActiveCall => {
                                    chatter_i18n::tr("End the active call before enabling Shield.")
                                }
                                _ => chatter_i18n::tr("Shield unavailable"),
                            };
                            w.set_anon_mode_pin_error(message.into());
                            return;
                        }
                        #[cfg(target_os = "android")]
                        crate::platform::android::activity::request_shield_background_network();
                        w.invoke_refresh_screen_protection();
                        w.global::<AnonMode>().set_enabled(true);
                        w.global::<crate::ChatPane>()
                            .set_composer_gifs_available(ui_ctx.gif_picker_available());
                        crate::bin_ui::features::back::close(&w, "anon-mode-pin");
                        w.set_anon_mode_pin("".into());
                        close_hidden_conversation(&w, &ui_ctx);
                        refresh_sidebar(&w, &ui_ctx);
                        tracing::info!("Anon Mode enabled");
                    } else {
                        w.set_anon_mode_pin_error(result.message().into());
                    }
                });
            });
        });
    });
}

/// Screens pushed for the open conversation (its settings and invite, pinned
/// list, header menu, a message's info or forward picker).
const CONVERSATION_SCREENS: [&str; 6] = [
    "channel-settings",
    "invite-member",
    "pinned-messages",
    "chat-menu",
    "message-info",
    "forward-message",
];

/// Entering Shield hid the open conversation's row (a channel or Saved
/// Messages, per core's `visible_in_mode`), but its header, messages and
/// composer stayed on screen until another chat was opened. Close it and the
/// screens pushed for it.
fn close_hidden_conversation(window: &MainWindow, ui_ctx: &Arc<ChatterClient>) {
    if ui_ctx.active_conversation_visible_in_mode() {
        return;
    }
    for screen in CONVERSATION_SCREENS {
        crate::bin_ui::features::back::close(window, screen);
    }
    crate::bin_ui::features::chat::open::close_open_conversation(window, ui_ctx);
    crate::bin_ui::features::chat::open::nav_history::clear(window);
}

/// Rebuild the chat list so the anon-mode filter takes effect: core's
/// `sidebar_rows` applies `anon_mode_enabled()` to every kind. Contacts and
/// the New Chat picker are mode-exclusive the same way (`friends_tab_entries`),
/// and used to keep the other mode's rows: a refresh while in Shield painted
/// its anon-peer list, and leaving Shield left "0 Friends" up until some
/// later refresh happened to run.
/// The Activity feed and the system share sheet follow the mode too, and
/// neither hears of the change by itself.
fn refresh_sidebar(window: &MainWindow, ui_ctx: &Arc<ChatterClient>) {
    crate::bin_ui::features::sidebar::refresh_chat_list(window, ui_ctx);
    crate::bin_ui::features::auth::initial_data::refresh_friends_list_for_mode(
        window.as_weak(),
        ui_ctx.clone(),
    );
    crate::bin_ui::features::activity::refresh(window, ui_ctx);
    #[cfg(target_os = "android")]
    crate::platform::android::share_targets::refresh(ui_ctx);
}
