//! Composer callbacks.
//!
//! Handles message composer actions (attach, emoji, gif, mentions, drag/drop).

mod attachments;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub(crate) use attachments::capture_clipboard_image_async;
pub(crate) use attachments::render_attachments;
#[cfg(target_os = "android")]
pub(crate) use attachments::stage_owned_files;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
mod drag_drop;
mod emoji;
mod format_text;
pub(crate) use format_text::mention_query;
pub mod gif;
mod mentions;
mod voice;

use slint::ComponentHandle as _;
use std::sync::Arc;

use chatter_core::client::ChatterClient;

use crate::MainWindow;

/// Wire composer callbacks.
pub fn wire(window: &MainWindow, ui_ctx: &Arc<ChatterClient>) {
    attachments::register_preview_client(ui_ctx);
    attachments::wire_attachment_clicked(window, ui_ctx);
    attachments::wire_attach_source(window, ui_ctx);
    attachments::wire_remove_attachment(window, ui_ctx);
    attachments::wire_cancel_upload(window, ui_ctx);
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    attachments::wire_paste_image(window, ui_ctx);
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    drag_drop::wire_drag_drop(window, ui_ctx);
    emoji::wire_emoji_clicked(window, ui_ctx);
    gif::wire_gif_clicked(window, ui_ctx);
    gif::wire_gif_selected(window, ui_ctx);
    gif::wire_gif_search(window, ui_ctx);
    mentions::wire_mention_triggered(window, ui_ctx.clone());
    mentions::wire_mention_selected(window);
    voice::wire(window, ui_ctx);
    wire_text_format(window);
    wire_per_conversation_drafts(window, ui_ctx);
    wire_draft_autosave(window, ui_ctx);
    wire_thread_draft_autosave(window, ui_ctx);
    wire_type_to_compose(window);
}

/// A printable character typed while no field has focus is appended to the
/// composer; the UI then focuses it. Control characters and Slint's
/// private-use key codes (arrows, F-keys, …) are refused.
fn wire_type_to_compose(window: &MainWindow) {
    let weak = slint::ComponentHandle::as_weak(window);
    window
        .global::<crate::ChatPane>()
        .on_type_to_compose(move |text| {
            let mut chars = text.chars();
            let (Some(c), None) = (chars.next(), chars.next()) else {
                return false;
            };
            if c.is_control() || ('\u{f700}'..='\u{f8ff}').contains(&c) {
                return false;
            }
            let Some(w) = weak.upgrade() else {
                return false;
            };
            let pane = w.global::<crate::ChatPane>();
            pane.set_composer_text(format!("{}{c}", pane.get_composer_text()).into());
            pane.set_composer_caret_end_seq(pane.get_composer_caret_end_seq() + 1);
            true
        });
}

// Retry failed writes without needing another edit. Armed only when
// persistence is actually dirty and stopped as soon as the queue clears so
// idle foreground/background never wakes the Slint event loop every 5s.
std::thread_local! {
    static PERSISTENCE_RETRY_TIMER: std::cell::RefCell<Option<slint::Timer>> =
        const { std::cell::RefCell::new(None) };
}

fn ensure_persistence_retry(window: &MainWindow, ui_ctx: &Arc<ChatterClient>) {
    if !ui_ctx.composer_persistence_pending() {
        return;
    }
    PERSISTENCE_RETRY_TIMER.with(|cell| {
        if cell.borrow().is_some() {
            return;
        }
        let timer = slint::Timer::default();
        let weak = slint::ComponentHandle::as_weak(window);
        let ctx = ui_ctx.clone();
        let mut warned = false;
        timer.start(
            slint::TimerMode::Repeated,
            std::time::Duration::from_secs(5),
            move || {
                let Some(w) = weak.upgrade() else {
                    PERSISTENCE_RETRY_TIMER.with(|c| *c.borrow_mut() = None);
                    return;
                };
                if ctx.composer_persistence_pending() {
                    let pending = ctx.retry_dirty_composer_persistence();
                    if pending && !warned {
                        show_persistence_failure(&w);
                    }
                    warned = pending;
                    if !pending {
                        PERSISTENCE_RETRY_TIMER.with(|c| {
                            if let Some(t) = c.borrow_mut().take() {
                                t.stop();
                            }
                        });
                    }
                } else {
                    PERSISTENCE_RETRY_TIMER.with(|c| {
                        if let Some(t) = c.borrow_mut().take() {
                            t.stop();
                        }
                    });
                }
            },
        );
        *cell.borrow_mut() = Some(timer);
    });
}

fn show_persistence_failure(w: &MainWindow) {
    w.set_toast_message(
        chatter_i18n::tr(
            "Couldn't save drafts on this device. New changes are kept only while the app is open.",
        )
        .into(),
    );
    w.set_toast_variant("error".into());
    w.set_toast_visible(true);
}

pub fn flush_drafts(w: &MainWindow, ctx: &ChatterClient) {
    autosave_composer_draft(w, ctx);
    autosave_thread_draft(w, ctx);
    if ctx.flush_composer_persistence() {
        show_persistence_failure(w);
    }
}

/// Store what the composer shows right now under the conversation it belongs
/// to, so an app restart brings it back. Core decides the owner and whether
/// the session is still the one the text was typed under. Edit mode borrows
/// the composer for a message's text; that is never a draft.
pub fn autosave_composer_draft(w: &MainWindow, ctx: &ChatterClient) {
    if w.global::<crate::ChatPane>().get_composer_is_editing() {
        return;
    }
    ctx.autosave_composer_draft(chatter_core::client::ComposerDraft {
        text: w
            .global::<crate::ChatPane>()
            .get_composer_text()
            .to_string(),
        reply: crate::bin_ui::features::chat::send_message::composer_reply(w),
    });
}

/// Store the thread panel's text under the thread it is for. Nothing is
/// stored while no thread is loaded (the root id is cleared when the panel
/// closes), so a late tick cannot wipe the draft the close just parked.
pub fn autosave_thread_draft(w: &MainWindow, ctx: &ChatterClient) {
    // An edit borrows the field; its text is not the thread's draft.
    if w.global::<crate::ChatPane>()
        .get_thread_composer_is_editing()
    {
        return;
    }
    let Ok(root) = w
        .global::<crate::ChatPane>()
        .get_thread_root_message_id()
        .parse::<chatter_core::domain::ids::MessageId>()
    else {
        return;
    };
    ctx.set_thread_draft(
        &root,
        &w.global::<crate::ChatPane>().get_thread_composer_text(),
    );
}

/// The thread panel's text, debounced like the composer's. The thread shown
/// when the change happened is captured with the session: a tick after the
/// panel moved to another thread, or closed, is dropped.
fn wire_thread_draft_autosave(window: &MainWindow, ui_ctx: &Arc<ChatterClient>) {
    let weak = slint::ComponentHandle::as_weak(window);
    let ctx = ui_ctx.clone();
    let timer = slint::Timer::default();
    window
        .global::<crate::ChatPane>()
        .on_thread_draft_changed(move || {
            let Some(w) = weak.upgrade() else { return };
            let root = w.global::<crate::ChatPane>().get_thread_root_message_id();
            if root.is_empty() {
                return;
            }
            let weak = weak.clone();
            let ctx = ctx.clone();
            let session = crate::bin_ui::features::history_owner::SessionOwner::capture(&ctx);
            timer.start(
                slint::TimerMode::SingleShot,
                std::time::Duration::from_millis(400),
                move || {
                    let Some(w) = weak.upgrade() else { return };
                    if !session.is_current()
                        || w.global::<crate::ChatPane>().get_thread_root_message_id() != root
                    {
                        return;
                    }
                    autosave_thread_draft(&w, &ctx);
                    ensure_persistence_retry(&w, &ctx);
                },
            );
        });
}

/// Every text or reply-bar change schedules one autosave shortly after the
/// typing pauses; a change inside the window restarts the wait. Lifecycle
/// edges (Android pause, desktop exit, send) call the save directly.
///
/// The session and the conversation owning the composer are captured when
/// the change happens. A tick that fires after either moved on (sign-out,
/// account switch, navigation that already parked the text) is dropped
/// rather than storing whatever the composer shows by then; core checks the
/// same two things again under its lock.
fn wire_draft_autosave(window: &MainWindow, ui_ctx: &Arc<ChatterClient>) {
    ensure_persistence_retry(window, ui_ctx);
    let weak = slint::ComponentHandle::as_weak(window);
    let ctx = ui_ctx.clone();
    let timer = slint::Timer::default();
    window
        .global::<crate::ChatPane>()
        .on_composer_draft_changed(move || {
            let weak = weak.clone();
            let ctx = ctx.clone();
            let session = crate::bin_ui::features::history_owner::SessionOwner::capture(&ctx);
            let owner = ctx.composer_owner_key();
            timer.start(
                slint::TimerMode::SingleShot,
                std::time::Duration::from_millis(400),
                move || {
                    if !session.is_current() || ctx.composer_owner_key() != owner {
                        return;
                    }
                    if let Some(w) = weak.upgrade() {
                        autosave_composer_draft(&w, &ctx);
                        ensure_persistence_retry(&w, &ctx);
                    }
                },
            );
        });
}

/// Clear only composer presentation when its account is being signed out.
/// Core clears the matching drafts, files and pending send intents.
pub fn reset_session(window: &MainWindow, ui_ctx: &ChatterClient) {
    use slint::ComponentHandle;
    // On automatic session expiry or device unlink, core already flushed
    // drafts/recovery and retired the session revision; deleting persisted rows
    // or bumping session_revision again would both drop those drafts and
    // re-trigger wire_logout.
    if ui_ctx.auth_snapshot().session_ended {
        ui_ctx.reset_composer_for_ended_session();
    } else {
        // Invalidate old completions synchronously, before clearing presentation.
        // This also removes any draft a queued navigation callback re-parked.
        ui_ctx.clear_composer_session();
    }
    #[cfg(feature = "mesh")]
    crate::bin_ui::features::mesh::clear_active(window);
    window.global::<crate::VoiceRecording>().invoke_cancel();
    window
        .global::<crate::ChatPane>()
        .set_composer_emoji_picker_visible(false);
    window
        .global::<crate::ChatPane>()
        .set_composer_gif_picker_visible(false);
    // The old account's GIF rows and their animation frames do not outlive it.
    window
        .global::<crate::ChatPane>()
        .set_composer_gif_picker_results(slint::ModelRc::new(
            slint::VecModel::<crate::GifData>::default(),
        ));
    window
        .global::<crate::ChatPane>()
        .set_composer_gif_picker_recent(slint::ModelRc::new(
            slint::VecModel::<crate::GifData>::default(),
        ));
    crate::bin_ui::gif_state::clear_picker_gifs();
    window.invoke_release_text_focus();
    window.invoke_settle_composer();
    crate::bin_ui::features::chat::edit::end_edit(window);
    window
        .global::<crate::ChatPane>()
        .set_composer_text("".into());
    crate::bin_ui::features::chat::send_message::clear_reply(window);
    render_attachments(window, &[]);
    // Root first, so the text change's autosave finds no thread to write to.
    window
        .global::<crate::ChatPane>()
        .set_thread_root_message_id("".into());
    window
        .global::<crate::ChatPane>()
        .set_thread_composer_text("".into());
}

/// Wire the pure text operations independently of network/client callbacks.
pub fn wire_text_format(window: &MainWindow) {
    format_text::wire_format_text(window);
}

/// Each conversation keeps its own unsent text (OPEN-ITEMS §112x). Every
/// conversation switch goes through `ChatState`, so watch it: on a change of
/// active conversation, park the composer under the one left and restore the
/// one entered. UI navigation also synchronizes immediately after committing
/// selection, before any header/history work; this subscriber covers other paths.
fn wire_per_conversation_drafts(window: &MainWindow, ui_ctx: &Arc<ChatterClient>) {
    let key = |d: &chatter_core::state::ChatStateData| {
        d.active_channel_id
            .map(|id| id.to_string())
            .unwrap_or_default()
    };
    // Which files are staged where. A change rewrites the account's recovery
    // row (rare: a file added, removed, sent or restored — never a keystroke).
    let trays = |d: &chatter_core::state::ChatStateData| {
        let mut ids: Vec<String> = d
            .pending_attachments
            .iter()
            .map(|a| format!("{:?}:{}", d.active_channel_id, a.id))
            .collect();
        for (tray, staged) in &d.attachment_trays {
            ids.extend(staged.iter().map(|a| format!("{tray:?}:{}", a.id)));
        }
        for (root, staged) in &d.thread_attachment_trays {
            ids.extend(staged.iter().map(|a| format!("thread:{root}:{}", a.id)));
        }
        ids.sort();
        ids
    };
    let mut rx = ui_ctx.subscribe_chat_snapshots();
    let initial = ui_ctx.chat_snapshot();
    let mut current = key(&initial);
    let mut current_revision = initial.attachment_revision;
    let mut current_trays = trays(&initial);
    // The composer starts out holding `current`'s draft.
    let draft = ui_ctx.swap_composer_draft("", Default::default(), &current);
    if !draft.text.is_empty() {
        let pane = window.global::<crate::ChatPane>();
        pane.set_composer_text(draft.text.into());
        pane.set_composer_caret_end_seq(pane.get_composer_caret_end_seq() + 1);
    }
    if let Some(reply) = draft.reply {
        crate::bin_ui::features::chat::send_message::show_reply(window, reply);
    }
    let weak = slint::ComponentHandle::as_weak(window);
    let ctx = ui_ctx.clone();
    tokio::spawn(async move {
        loop {
            let snapshot = match rx.recv().await {
                Ok(snap) => snap,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    Arc::new(ctx.chat_snapshot())
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            };
            let staged = trays(&snapshot);
            if staged != current_trays && ctx.persist_composer_recovery() {
                current_trays = staged;
            }
            let entering = key(&snapshot);
            if entering == current && snapshot.attachment_revision == current_revision {
                continue;
            }
            current = entering;
            let revision = snapshot.attachment_revision;
            current_revision = revision;
            let session = crate::bin_ui::features::history_owner::SessionOwner::capture(&ctx);
            let ctx = ctx.clone();
            let weak = weak.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if !session.is_current() {
                    return;
                }
                if let Some(w) = weak.upgrade() {
                    sync_composer_draft(&w, &ctx, revision);
                }
            });
        }
    });
}

/// Apply queued navigation to the actual current conversation and draft owner.
/// Intermediate snapshots may have been overtaken; old-account callbacks expire.
pub fn sync_composer_draft(w: &MainWindow, ctx: &Arc<ChatterClient>, revision: u64) {
    let latest = ctx.chat_snapshot();
    if latest.attachment_revision != revision {
        return;
    }
    let entering = if let Some(id) = latest.active_channel_id {
        id.to_string()
    } else {
        mesh_draft_key(w)
    };
    let leaving = ctx.composer_owner_key();
    if entering != leaving {
        switch_composer_draft(w, ctx, &leaving, &entering);
    }
}

/// Core represents every mesh scope as None; the UI owns its exact id.
fn mesh_draft_key(w: &MainWindow) -> String {
    #[cfg(feature = "mesh")]
    {
        use slint::ComponentHandle;
        if crate::bin_ui::features::mesh::active().is_some() {
            return format!("mesh:{}", w.global::<crate::MeshGlobal>().get_active_id());
        }
    }
    let _ = w;
    String::new()
}

/// Park the composer under `leaving` and load `entering`'s draft.
pub fn switch_composer_draft(
    w: &MainWindow,
    ctx: &Arc<ChatterClient>,
    leaving: &str,
    entering: &str,
) {
    w.global::<crate::ChatPane>()
        .set_composer_emoji_picker_visible(false);
    w.global::<crate::ChatPane>()
        .set_composer_gif_picker_visible(false);
    // Mention suggestions belong to the text being left.
    w.global::<crate::ChatPane>()
        .set_mention_autocomplete_visible(false);
    // A word the input method is still composing belongs to the conversation
    // being left; fold it in and end the composition before the text moves.
    // The settle reads a mirror kept by `changed` handlers. Slint runs those
    // at the end of every key/IME event it processes; run any still pending
    // in case the mirrored state changed some other way since.
    i_slint_core::properties::ChangeTracker::run_change_handlers();
    w.invoke_settle_composer();
    // Left mid-edit: the edit is cancelled and the draft it
    // held aside is what gets parked, not the edit text.
    crate::bin_ui::features::chat::edit::end_edit(w);
    // The reply bar's target stays with its conversation, like the text.
    let leaving_draft = chatter_core::client::ComposerDraft {
        text: w
            .global::<crate::ChatPane>()
            .get_composer_text()
            .to_string(),
        reply: crate::bin_ui::features::chat::send_message::composer_reply(w),
    };
    crate::bin_ui::features::chat::send_message::clear_reply(w);
    let (entering_draft, leaving_changed) = ctx.swap_composer_draft_ex(leaving, leaving_draft, entering);
    if leaving_changed {
        crate::bin_ui::features::sidebar::refresh_draft_rows(w, ctx);
    }
    let pane = w.global::<crate::ChatPane>();
    pane.set_composer_text(entering_draft.text.into());
    pane.set_composer_caret_end_seq(pane.get_composer_caret_end_seq() + 1);
    if let Some(reply) = entering_draft.reply {
        crate::bin_ui::features::chat::send_message::show_reply(w, reply);
    }
    render_attachments(w, &ctx.pending_attachments());
    // A GIF send that failed while this conversation was not open.
    let empty = crate::bin_ui::features::chat::send_message::composer_is_empty(w);
    if let Some(mut send) = ctx.take_parked_send(empty) {
        // Core installed these trays as part of the durable intent transfer.
        send.attachments.clear();
        crate::bin_ui::features::chat::send_message::restore_composer(w, ctx, send);
    }
}
