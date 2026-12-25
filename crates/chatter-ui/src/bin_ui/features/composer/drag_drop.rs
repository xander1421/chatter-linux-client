//! Drag and drop file handling for the composer.
//!
//! Allows users to drag files from the file manager directly into the window
//! to attach them to messages.

use std::path::PathBuf;
use std::sync::Arc;

use i_slint_backend_winit::{EventResult, WinitWindowAccessor};
use slint::ComponentHandle;
use winit::event::{ElementState, MouseButton, WindowEvent};

use chatter_core::client::ChatterClient;
use chatter_core::state::ActiveConversation;

use super::attachments::process_and_add_file;
use crate::MainWindow;

/// Wire up drag and drop file handling, and report window focus to core
/// (flushing pending drafts when focus leaves).
///
/// Files dropped anywhere on the window will be added as pending attachments
/// if there's an active conversation.
///
/// Focus lives here because a window has exactly one winit event filter —
/// registering a second one elsewhere would silently replace this one. A
/// window without focus is "not visible" to core: nothing is marked read or
/// receipted until the user is back (`ChatterClient::set_app_visible`).
pub(crate) fn wire_drag_drop(window: &MainWindow, ui_ctx: &Arc<ChatterClient>) {
    let weak = window.as_weak();
    let state = ui_ctx.clone();
    let activity_client = ui_ctx.clone();
    let ui_ctx = ui_ctx.clone();

    window.window().on_winit_window_event(move |_win, event| {
        match event {
            #[cfg(target_os = "macos")]
            WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. } => {
                // AppKit has laid out its controls before delivering resize.
                // Correct them in the same event, before the next frame.
                crate::platform::macos::refresh_window_button_insets(_win);
                EventResult::Propagate
            }
            WindowEvent::MouseInput {
                state,
                button: MouseButton::Back | MouseButton::Forward,
                ..
            } => {
                // Both edges are consumed; navigate once per physical click.
                if *state == ElementState::Pressed {
                    if let Some(w) = weak.upgrade() {
                        w.invoke_mouse_navigation(matches!(
                            event,
                            WindowEvent::MouseInput {
                                button: MouseButton::Forward,
                                ..
                            }
                        ));
                    }
                }
                EventResult::PreventDefault
            }
            WindowEvent::Focused(focused) => {
                let _rt = crate::rt_handle().enter();
                if !*focused {
                    // Leaving the window is the desktop's lifecycle edge: a
                    // session logout or kill may follow, so store the draft
                    // now rather than after the autosave delay.
                    if let Some(w) = weak.upgrade() {
                        super::flush_drafts(&w, &ui_ctx);
                    }
                }
                ui_ctx.set_app_visible(*focused);
                if *focused {
                    crate::bin_ui::features::app_lock::cancel_unfocus_lock_timer();
                    crate::bin_ui::features::static_images::wake();
                }
                if let Some(w) = weak.upgrade() {
                    crate::bin_ui::features::app_lock::on_focus_changed(&w, &ui_ctx, *focused);
                }
                EventResult::Propagate
            }
            WindowEvent::DroppedFile(path) => {
                handle_dropped_file(path.clone(), &state, &weak);
                EventResult::PreventDefault
            }
            WindowEvent::HoveredFile(_path) => {
                // Could show a visual drop indicator here in the future
                tracing::trace!("File hovering over window");
                EventResult::Propagate
            }
            WindowEvent::HoveredFileCancelled => {
                // Could hide the visual drop indicator here
                tracing::trace!("File hover cancelled");
                EventResult::Propagate
            }
            // Mouse and keyboard use is presence activity: reading and
            // clicking around kept an auto-away (5 min without typing or
            // sending) showing Away to contacts. At most once a minute, and
            // never while the app lock screen covers the UI.
            WindowEvent::KeyboardInput { .. }
            | WindowEvent::MouseInput { .. }
            | WindowEvent::MouseWheel { .. } => {
                let pane_locked = weak
                    .upgrade()
                    .is_some_and(|w| w.global::<crate::AppLockPane>().get_locked());
                if is_unlocked_for_interaction(pane_locked, activity_client.app_lock_is_locked()) {
                    static LAST: std::sync::atomic::AtomicU64 =
                        std::sync::atomic::AtomicU64::new(0);
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |d| d.as_secs());
                    if now.saturating_sub(LAST.load(std::sync::atomic::Ordering::Relaxed)) >= 60 {
                        LAST.store(now, std::sync::atomic::Ordering::Relaxed);
                        let _rt = crate::rt_handle().enter();
                        let client = activity_client.clone();
                        tokio::spawn(async move { client.record_presence_activity().await });
                    }
                }
                EventResult::Propagate
            }
            _ => EventResult::Propagate,
        }
    });

    tracing::debug!("Drag and drop file handling wired");
}

/// Gate desktop drag-drop and presence-activity ticks while locked.
fn is_unlocked_for_interaction(pane_locked: bool, core_locked: bool) -> bool {
    !pane_locked && !core_locked
}

/// Handle a file dropped onto the window.
fn handle_dropped_file(
    path: PathBuf,
    chat_state: &Arc<ChatterClient>,
    weak: &slint::Weak<MainWindow>,
) {
    let Some(window) = weak.upgrade() else { return };
    if !is_unlocked_for_interaction(
        window.global::<crate::AppLockPane>().get_locked(),
        chat_state.app_lock_is_locked(),
    ) {
        return;
    }
    if window.get_current_view().as_str() != "main"
        || window.get_active_modal().as_str() != "none"
        || window
            .global::<crate::SearchPane>()
            .get_unified_search_open()
        || window
            .global::<crate::SidebarPane>()
            .get_active_tab()
            .as_str()
            != "chats"
        || window
            .global::<crate::ChatPane>()
            .get_thread_panel_visible()
    {
        show_drop_error(weak, chatter_i18n::tr("Open a chat to attach a file."));
        return;
    }

    let snapshot = chat_state.chat_snapshot();
    let conversation = snapshot.active_conversation;
    let revision = snapshot.attachment_revision;
    // Check if we have an active conversation
    if matches!(conversation, ActiveConversation::None) {
        show_drop_error(
            weak,
            chatter_i18n::tr("Open a conversation before dropping a file."),
        );
        return;
    }

    // Process the file asynchronously
    let chat_state = chat_state.clone();
    let weak = weak.clone();

    tokio::spawn(async move {
        match process_and_add_file(path, None, &chat_state, conversation, revision, &weak).await {
            Ok(()) => {
                super::attachments::update_attachments_ui(&chat_state, &weak);
            }
            Err(e) => {
                tracing::warn!("Dropped file could not be staged: {e}");
                show_drop_error(
                    &weak,
                    chatter_i18n::tr(
                        "Couldn't attach that file. Check that it is still available and try again.",
                    ),
                );
            }
        }
    });
}

fn show_drop_error(weak: &slint::Weak<MainWindow>, message: String) {
    let weak = weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(window) = weak.upgrade() {
            window.set_toast_message(message.into());
            window.set_toast_variant("error".into());
            window.set_toast_visible(true);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::is_unlocked_for_interaction;

    #[test]
    fn locked_ui_or_core_blocks_drag_drop_and_presence_activity() {
        assert!(is_unlocked_for_interaction(false, false));
        assert!(!is_unlocked_for_interaction(true, false));
        assert!(!is_unlocked_for_interaction(false, true));
        assert!(!is_unlocked_for_interaction(true, true));
    }
}
