//! Thread panel callbacks.

use std::sync::Arc;

use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};

use chatter_core::client::{ChatterClient, ComposerReply};
use chatter_core::domain::ids::MessageId;
use chatter_core::domain::message::Message;
use chatter_core::state::ThreadPanel;
use chatter_core::ui::chat_data::{ChannelGroupingRow, channel_message_is_continuation};

use super::chat::recompute_channel_continuations;
use super::history_owner::HistoryOwner;
use crate::{EmojiData, MainWindow, MentionSuggestion, MessageItemData};

fn grouping_row(message: &MessageItemData) -> ChannelGroupingRow<'_> {
    ChannelGroupingRow {
        sender_id: message.sender_id.as_str(),
        timestamp_ns: message.timestamp_ns.as_str().parse::<u64>().unwrap_or(0),
        day_label: message.date_separator_text.as_str(),
        is_system: message.is_system,
        is_call: message.is_call,
        is_deleted: message.is_deleted,
    }
}

fn update_reply_continuation(model: &VecModel<MessageItemData>, index: usize) {
    let Some(mut current) = model.row_data(index) else {
        return;
    };
    let previous = index.checked_sub(1).and_then(|i| model.row_data(i));
    let previous_row = previous.as_ref().map(grouping_row);
    let continued = channel_message_is_continuation(previous_row.as_ref(), &grouping_row(&current));
    if current.is_continuation != continued {
        current.is_continuation = continued;
        model.set_row_data(index, current);
    }
}

pub fn wire(window: &MainWindow, ui_ctx: &Arc<ChatterClient>) {
    let pane = window.global::<crate::ChatPane>();
    if let Some(width) = ui_ctx.thread_panel_width() {
        pane.set_thread_preferred_width(width);
    }
    let client = ui_ctx.clone();
    pane.on_save_thread_width(move |width| client.set_thread_panel_width(width));

    wire_close_thread(window, ui_ctx);
    wire_send_thread_reply(window, ui_ctx);
    wire_load_more_thread_replies(window, ui_ctx);
    wire_thread_composer(window, ui_ctx);
}

fn wire_thread_composer(window: &MainWindow, ui_ctx: &Arc<ChatterClient>) {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    window.global::<crate::ChatPane>().on_thread_paste_image({
        let weak = window.as_weak();
        let client = ui_ctx.clone();
        move || {
            let Some(thread) = client.active_thread() else {
                return;
            };
            let revision = client.chat_snapshot().attachment_revision;
            let weak = weak.clone();
            let client = client.clone();
            let capture = crate::bin_ui::features::composer::capture_clipboard_image_async();
            tokio::spawn(async move {
                let Ok(path) = capture.await else {
                    return;
                };
                let staged = client.stage_owned_file(path.clone());
                if staged == path {
                    let _ = tokio::fs::remove_file(path).await;
                    return;
                }
                if let Err(error) =
                    add_thread_file(&client, thread.root_message_id, revision, staged.clone()).await
                {
                    tracing::warn!(%error, "thread clipboard image preparation failed");
                    client.release_staged_files(&[chatter_core::state::PendingAttachment::new(
                        chatter_core::domain::ids::AttachmentId::new(),
                        String::new(),
                        staged,
                        0,
                        String::new(),
                    )]);
                }
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(w) = weak.upgrade() else { return };
                    if w.global::<crate::ChatPane>()
                        .get_thread_root_message_id()
                        .as_str()
                        == thread.root_message_id.to_string()
                    {
                        render_thread_attachments(
                            &w,
                            &client.thread_pending_attachments(&thread.root_message_id),
                        );
                    }
                });
            });
        }
    });
    refresh_thread_emoji(window, ui_ctx);
    window
        .global::<crate::ChatPane>()
        .on_thread_emoji_category_changed({
            let weak = window.as_weak();
            let client = ui_ctx.clone();
            move |_| {
                if let Some(w) = weak.upgrade() {
                    refresh_thread_emoji(&w, &client);
                }
            }
        });
    window
        .global::<crate::ChatPane>()
        .on_thread_emoji_search_changed({
            let weak = window.as_weak();
            let client = ui_ctx.clone();
            move |_| {
                if let Some(w) = weak.upgrade() {
                    refresh_thread_emoji(&w, &client);
                }
            }
        });
    window
        .global::<crate::ChatPane>()
        .on_thread_emoji_skin_tone_changed({
            let weak = window.as_weak();
            let client = ui_ctx.clone();
            move |_| {
                if let Some(w) = weak.upgrade() {
                    refresh_thread_emoji(&w, &client);
                }
            }
        });
    window
        .global::<crate::ChatPane>()
        .on_thread_mention_triggered({
            let weak = window.as_weak();
            let client = ui_ctx.clone();
            move |query: SharedString| {
                let Some(w) = weak.upgrade() else { return };
                w.global::<crate::ChatPane>()
                    .set_thread_mention_query(query.clone());
                if query.is_empty() {
                    w.global::<crate::ChatPane>()
                        .set_thread_mention_visible(false);
                    return;
                }
                let Some(thread) = client.active_thread() else {
                    return;
                };
                let conversation = client.active_conversation();
                if !conversation.is_for_channel(thread.channel_id) {
                    return;
                }
                let session_revision = client.session_revision();
                let requested = query.clone();
                let weak = weak.clone();
                let client = client.clone();
                tokio::spawn(async move {
                    let name = query.strip_prefix('@').unwrap_or(&query);
                    let suggestions = client.search_mention_suggestions(&conversation, name).await;
                    let _ = slint::invoke_from_event_loop(move || {
                        let Some(w) = weak.upgrade() else { return };
                        if w.global::<crate::ChatPane>()
                            .get_thread_root_message_id()
                            .as_str()
                            != thread.root_message_id.to_string()
                            || client.active_conversation() != conversation
                            || client.session_revision() != session_revision
                        {
                            return;
                        }
                        if w.global::<crate::ChatPane>().get_thread_mention_query() != requested {
                            return;
                        }
                        let rows: Vec<_> = suggestions
                            .into_iter()
                            .map(|suggestion| MentionSuggestion {
                                id: suggestion.id.into(),
                                name: suggestion.name.into(),
                                mention_type: suggestion.kind.as_str().into(),
                                avatar: suggestion
                                    .avatar_bytes
                                    .as_deref()
                                    .and_then(crate::bin_ui::converters::avatar_bytes_to_image)
                                    .unwrap_or_default(),
                            })
                            .collect();
                        let pane = w.global::<crate::ChatPane>();
                        pane.set_thread_mention_visible(!rows.is_empty());
                        pane.set_thread_mention_suggestions(ModelRc::new(VecModel::from(rows)));
                        pane.set_thread_mention_selected_index(0);
                    });
                });
            }
        });
    window
        .global::<crate::ChatPane>()
        .on_thread_mention_selected({
            let weak = window.as_weak();
            move |_id: SharedString, display: SharedString| {
                let Some(w) = weak.upgrade() else { return };
                let pane = w.global::<crate::ChatPane>();
                let text = pane.get_thread_composer_text().to_string();
                let token = super::composer::mention_query(&text);
                if !token.is_empty() {
                    let at = text.len() - token.len();
                    pane.set_thread_composer_text(format!("{}{} ", &text[..at], display).into());
                    pane.set_thread_composer_caret_end_seq(
                        pane.get_thread_composer_caret_end_seq() + 1,
                    );
                }
                pane.set_thread_mention_visible(false);
                pane.set_thread_mention_query("".into());
            }
        });
    window.global::<crate::ChatPane>().on_thread_cancel_reply({
        let weak = window.as_weak();
        let client = ui_ctx.clone();
        move || {
            if let Some(thread) = client.active_thread() {
                client.set_thread_draft_reply(&thread.root_message_id, None);
            }
            if let Some(w) = weak.upgrade() {
                clear_thread_reply(&w);
            }
        }
    });
    window
        .global::<crate::ChatPane>()
        .on_thread_remove_attachment({
            let weak = window.as_weak();
            let client = ui_ctx.clone();
            move |id: SharedString| {
                let Some(thread) = client.active_thread() else {
                    return;
                };
                let Ok(id) = id.parse() else { return };
                let removed: Vec<_> = client
                    .thread_pending_attachments(&thread.root_message_id)
                    .into_iter()
                    .filter(|attachment| attachment.id == id)
                    .collect();
                client.remove_thread_pending_attachment(thread.root_message_id, id);
                client.release_staged_files(&removed);
                if let Some(w) = weak.upgrade() {
                    render_thread_attachments(
                        &w,
                        &client.thread_pending_attachments(&thread.root_message_id),
                    );
                }
            }
        });
    window
        .global::<crate::ChatPane>()
        .on_thread_attachment_clicked({
            let weak = window.as_weak();
            let client = ui_ctx.clone();
            move || {
                let Some(thread) = client.active_thread() else {
                    return;
                };
                let Some(w) = weak.upgrade() else { return };
                let revision = client.chat_snapshot().attachment_revision;
                let pane = w.global::<crate::ChatPane>();
                pane.set_thread_attachment_prepare_serial(
                    pane.get_thread_attachment_prepare_serial().wrapping_add(1),
                );
                let weak = weak.clone();
                let client = client.clone();
                tokio::spawn(async move {
                    #[cfg(not(any(target_os = "android", target_os = "ios")))]
                    let selected = {
                        use chatter_core::media::file_picker::{
                            FileFilter, FilePicker, FilePickerConfig,
                        };
                        crate::bin_ui::ui_helpers::picker_or_cancel(
                            &weak,
                            FilePicker::pick_files(
                                FilePickerConfig::new()
                                    .with_title(chatter_i18n::tr("Select attachment"))
                                    .with_filter(FileFilter::all())
                                    .with_multiple(true),
                            )
                            .await,
                        )
                    };
                    #[cfg(target_os = "android")]
                    let selected =
                        crate::platform::android::file_picker::pick_files(&["*/*"]).await;
                    #[cfg(target_os = "ios")]
                    let selected = crate::platform::ios::pick_image().await;
                    for path in selected {
                        #[cfg(target_os = "android")]
                        let path = {
                            let staged = client.stage_owned_file(path.clone());
                            if staged == path {
                                continue;
                            }
                            staged
                        };
                        #[cfg(target_os = "ios")]
                        let path = match client.stage_owned_file_async(path.clone()).await {
                            Ok(staged) if staged != path => staged,
                            _ => {
                                let _ = tokio::fs::remove_file(path).await;
                                continue;
                            }
                        };
                        if let Err(error) =
                            add_thread_file(&client, thread.root_message_id, revision, path.clone())
                                .await
                        {
                            tracing::warn!(%error, "thread attachment preparation failed");
                            #[cfg(any(target_os = "android", target_os = "ios"))]
                            client.release_staged_files(&[
                                chatter_core::state::PendingAttachment::new(
                                    chatter_core::domain::ids::AttachmentId::new(),
                                    String::new(),
                                    path,
                                    0,
                                    String::new(),
                                ),
                            ]);
                        }
                    }
                    let _ = slint::invoke_from_event_loop(move || {
                        let Some(w) = weak.upgrade() else { return };
                        let pane = w.global::<crate::ChatPane>();
                        if pane.get_thread_root_message_id().as_str()
                            == thread.root_message_id.to_string()
                        {
                            render_thread_attachments(
                                &w,
                                &client.thread_pending_attachments(&thread.root_message_id),
                            );
                            pane.set_thread_attachment_restore_serial(
                                pane.get_thread_attachment_restore_serial().wrapping_add(1),
                            );
                        }
                    });
                });
            }
        });
}

fn refresh_thread_emoji(w: &MainWindow, client: &ChatterClient) {
    use chatter_core::ui::emoji_data;
    let pane = w.global::<crate::ChatPane>();
    let query = pane.get_thread_emoji_search();
    let emojis = if query.is_empty() {
        let recent = client
            .picker_history_scope()
            .map(|scope| client.recent_emoji(scope))
            .unwrap_or_default();
        emoji_data::listing(
            pane.get_thread_emoji_category(),
            pane.get_thread_emoji_skin_tone(),
            &recent,
        )
    } else {
        emoji_data::search(&query)
    };
    let rows: Vec<_> = emojis
        .into_iter()
        .map(|emoji| EmojiData {
            emoji: emoji.emoji.into(),
            name: emoji.name.into(),
            category: emoji.category,
        })
        .collect();
    pane.set_thread_emoji_list(ModelRc::new(VecModel::from(rows)));
}

async fn add_thread_file(
    client: &ChatterClient,
    root: MessageId,
    revision: u64,
    path: std::path::PathBuf,
) -> Result<(), String> {
    let metadata = tokio::fs::metadata(&path)
        .await
        .map_err(|error| error.to_string())?;
    let filename = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("unknown")
        .to_owned();
    let mime = mime_guess::from_path(&path)
        .first_or_octet_stream()
        .to_string();
    let size = client.staged_file_size(&path).unwrap_or(metadata.len());
    client.add_thread_pending_attachment_for(
        root,
        revision,
        chatter_core::state::PendingAttachment::new(
            chatter_core::domain::ids::AttachmentId::new(),
            filename,
            path,
            size,
            mime,
        ),
    );
    Ok(())
}

fn show_thread_reply(w: &MainWindow, reply: ComposerReply) {
    let thumbnail = reply.thumbnail.as_ref().map(|(bytes, width, height)| {
        slint::Image::from_rgba8(
            slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(bytes, *width, *height),
        )
    });
    render_thread_reply(w, reply, thumbnail);
}

pub(crate) fn show_thread_reply_image(
    w: &MainWindow,
    client: &ChatterClient,
    reply: ComposerReply,
    thumbnail: Option<slint::Image>,
) {
    let Some(thread) = visible_thread(w, client) else {
        return;
    };
    let mut reply = reply;
    reply.thumbnail = thumbnail
        .as_ref()
        .and_then(slint::Image::to_rgba8)
        .map(|pixels| (pixels.as_bytes().to_vec(), pixels.width(), pixels.height()));
    client.set_thread_draft_reply(&thread.root_message_id, Some(reply.clone()));
    render_thread_reply(w, reply, thumbnail);
    let pane = w.global::<crate::ChatPane>();
    pane.set_thread_reply_focus_serial(pane.get_thread_reply_focus_serial().wrapping_add(1));
}

fn visible_thread(w: &MainWindow, client: &ChatterClient) -> Option<ThreadPanel> {
    let pane = w.global::<crate::ChatPane>();
    let thread = client.active_thread()?;
    (pane.get_thread_panel_visible()
        && !pane.get_thread_pinned_mode()
        && pane.get_thread_root_message_id() == thread.root_message_id.to_string().as_str())
    .then_some(thread)
}

fn render_thread_reply(w: &MainWindow, reply: ComposerReply, thumbnail: Option<slint::Image>) {
    let pane = w.global::<crate::ChatPane>();
    pane.set_thread_reply_to_sender_name(reply.sender_name.into());
    pane.set_thread_reply_preview(reply.preview.into());
    pane.set_thread_reply_has_thumbnail(thumbnail.is_some());
    pane.set_thread_reply_thumbnail(thumbnail.unwrap_or_default());
    pane.set_thread_composer_is_replying(true);
}

pub(crate) fn clear_thread_reply(w: &MainWindow) {
    let pane = w.global::<crate::ChatPane>();
    pane.set_thread_composer_is_replying(false);
    pane.set_thread_reply_to_sender_name("".into());
    pane.set_thread_reply_preview("".into());
    pane.set_thread_reply_has_thumbnail(false);
    pane.set_thread_reply_thumbnail(slint::Image::default());
}

pub(crate) fn render_thread_attachments(
    w: &MainWindow,
    attachments: &[chatter_core::state::PendingAttachment],
) {
    let rows: Vec<_> = attachments
        .iter()
        .map(crate::bin_ui::converters::pending_attachment_to_slint)
        .collect();
    w.global::<crate::ChatPane>()
        .set_thread_pending_attachments(ModelRc::new(VecModel::from(rows)));
}

/// Show every pinned message of the open chat in the side panel, as the chat
/// renders them (bubbles, date separators), oldest first. Returns false when
/// the pins cannot be read as stored messages (private groups keep their own
/// store), so the caller can fall back to the plain list.
pub(crate) fn open_pinned_panel(window: &MainWindow, ui_ctx: &Arc<ChatterClient>) -> bool {
    use chatter_core::state::ActiveConversation;
    let conversation = ui_ctx.active_conversation();
    if matches!(conversation, ActiveConversation::AnonGroup(_)) {
        return false;
    }
    // A thread that was open gives the panel up first, as closing it would.
    window
        .global::<crate::ChatPane>()
        .invoke_close_thread_clicked();
    let owner = HistoryOwner::capture(ui_ctx, conversation);
    let weak = window.as_weak();
    let ui_ctx = ui_ctx.clone();
    tokio::spawn(async move {
        let messages = ui_ctx.pinned_timeline(conversation);
        let generation = crate::bin_ui::decode_cache::thumbnail_generation();
        let display = crate::bin_ui::converters::prepare_rows(
            ui_ctx.message_rows(&messages),
            true,
            generation,
        )
        .await;
        let current_user_id = ui_ctx
            .session_current_user_id()
            .map(|id| id.to_string())
            .unwrap_or_default();
        let _ = slint::invoke_from_event_loop(move || {
            if !owner.is_current() {
                return;
            }
            let Some(w) = weak.upgrade() else { return };
            let rows: Vec<_> = display
                .iter()
                .map(|d| d.to_slint_with_user(&current_user_id))
                .collect();
            let model = VecModel::from(rows);
            recompute_channel_continuations(&model);
            let pane = w.global::<crate::ChatPane>();
            pane.set_thread_root_message_id(SharedString::default());
            pane.set_thread_reply_count(0);
            pane.set_thread_loading(false);
            pane.set_thread_replies(ModelRc::new(model));
            pane.set_thread_pinned_mode(true);
            pane.set_thread_panel_visible(true);
            request_thread_tail(&w);
        });
    });
    true
}

fn wire_close_thread(window: &MainWindow, ui_ctx: &Arc<ChatterClient>) {
    let weak_window = window.as_weak();
    let client = ui_ctx.clone();
    window
        .global::<crate::ChatPane>()
        .on_close_thread_clicked(move || {
            let owner = HistoryOwner::capture(&client, client.active_conversation());
            let chat = client.clone();
            let weak = weak_window.clone();
            if let Some(w) = weak_window.upgrade() {
                // An edit in progress gives the field its draft back first.
                crate::bin_ui::features::chat::edit::end_thread_edit(&w);
                // The text stays with its thread; root first, so the text
                // change's autosave has no thread to overwrite it under.
                crate::bin_ui::features::composer::autosave_thread_draft(&w, &client);
                w.global::<crate::ChatPane>().set_thread_pinned_mode(false);
                w.global::<crate::ChatPane>()
                    .set_thread_root_message_id(SharedString::default());
                w.global::<crate::ChatPane>()
                    .set_thread_composer_text(SharedString::default());
                clear_thread_reply(&w);
                render_thread_attachments(&w, &[]);
            }
            // One panel shows them all: closing only the active thread would
            // make the one opened before it active, and keep the panel up.
            while let Some(thread) = client.active_thread() {
                client.close_thread(thread.root_message_id);
            }
            let _ = slint::invoke_from_event_loop(move || {
                if !owner.is_current() || chat.active_thread().is_some() {
                    return;
                }
                if let Some(w) = weak.upgrade() {
                    // Opening the pinned page reuses this panel without an
                    // active thread. Its rows may arrive before this queued
                    // close runs; do not erase the newly opened page.
                    if w.global::<crate::ChatPane>().get_thread_pinned_mode() {
                        return;
                    }
                    w.global::<crate::ChatPane>()
                        .set_thread_panel_visible(false);
                    w.global::<crate::ChatPane>()
                        .set_thread_replies(ModelRc::new(VecModel::default()));
                }
            });
        });
}

fn wire_send_thread_reply(window: &MainWindow, ui_ctx: &Arc<ChatterClient>) {
    let weak_window = window.as_weak();
    let ui_ctx = ui_ctx.clone();
    window
        .global::<crate::ChatPane>()
        .on_send_thread_reply(move |text: SharedString| {
            let text = text.to_string();
            let Some(w) = weak_window.upgrade() else {
                return false;
            };
            let weak = weak_window.clone();
            let ui_ctx = ui_ctx.clone();
            let Some(thread) = visible_thread(&w, &ui_ctx) else {
                return false;
            };
            let root = thread.root_message_id;
            let send = match ui_ctx.begin_thread_composer_send(root, text) {
                Ok(send) => send,
                Err(message) => {
                    w.set_toast_message(message.into());
                    w.set_toast_variant("error".into());
                    w.set_toast_visible(true);
                    return false;
                }
            };
            let text = send.text.clone();
            if send.reply.is_some() {
                ui_ctx.set_thread_draft_reply(&root, None);
                clear_thread_reply(&w);
            }
            render_thread_attachments(&w, &[]);
            // The panel cleared its composer on tap: the persisted draft goes
            // now, not after the autosave delay, so a restart cannot resend it.
            // A reply that then fails is given back below.
            ui_ctx.set_thread_draft(&root, "");
            let session_revision = send.session_revision;
            let owner = HistoryOwner::thread(&ui_ctx, root, false);
            tokio::spawn(async move {
                if !owner.is_current() {
                    // Not sent, but the draft is already cleared: give it back.
                    ui_ctx.park_failed_thread_composer_reply(
                        &root,
                        &text,
                        send.reply.clone(),
                        session_revision,
                    );
                    for attachment in send.attachments {
                        ui_ctx.add_thread_pending_attachment_for(
                            root,
                            ui_ctx.chat_snapshot().attachment_revision,
                            attachment,
                        );
                    }
                    return;
                }
                let sent = ui_ctx.send_thread_composer_message(&send, root).await;
                if let Err(error) = &sent {
                    tracing::error!(%error, "thread reply send failed");
                }
                let sent_message = sent.ok();
                if sent_message.is_none() {
                    let failed_reply = send.reply.clone();
                    for attachment in send.attachments {
                        ui_ctx.add_thread_pending_attachment_for(
                            root,
                            ui_ctx.chat_snapshot().attachment_revision,
                            attachment,
                        );
                    }
                    // The panel cleared its composer on tap. A reply that did not
                    // leave must say so and give the text back — it used to vanish.
                    let _ = slint::invoke_from_event_loop(move || {
                        if !ui_ctx.composer_session_is_current(session_revision) {
                            return;
                        }
                        let Some(w) = weak.upgrade() else { return };
                        // Still this thread's panel with nothing typed since:
                        // straight back into the box, and its autosave follows.
                        // Any other panel, or newer text in this one: back to the
                        // thread's own draft, where opening it finds the text —
                        // never over what was typed since (core keeps the newer).
                        let shown = owner.is_current()
                            && w.global::<crate::ChatPane>()
                                .get_thread_root_message_id()
                                .as_str()
                                == root.to_string();
                        if shown {
                            render_thread_attachments(
                                &w,
                                &ui_ctx.thread_pending_attachments(&root),
                            );
                        }
                        let message = if shown
                            && w.global::<crate::ChatPane>()
                                .get_thread_composer_text()
                                .is_empty()
                        {
                            ui_ctx.park_failed_thread_composer_reply(
                                &root,
                                &text,
                                failed_reply.clone(),
                                session_revision,
                            );
                            if let Some(restored) = ui_ctx.take_failed_thread_reply(&root) {
                                let pane = w.global::<crate::ChatPane>();
                                pane.set_thread_composer_text(restored.into());
                                pane.set_thread_composer_caret_end_seq(
                                    pane.get_thread_composer_caret_end_seq() + 1,
                                );
                            }
                            if let Some(reply) = ui_ctx.thread_draft_reply(&root) {
                                show_thread_reply(&w, reply);
                            }
                            chatter_i18n::tr("Couldn't send your reply. Try again.")
                        } else {
                            ui_ctx.park_failed_thread_composer_reply(
                                &root,
                                &text,
                                failed_reply,
                                session_revision,
                            );
                            if ui_ctx.has_failed_thread_reply(&root) {
                                // Parked behind newer text; it comes back once
                                // the box and the draft are empty.
                                chatter_i18n::tr(
                                    "Couldn't send your reply. It's kept with this thread.",
                                )
                            } else {
                                chatter_i18n::tr(
                                    "Couldn't send your reply. It's saved as this thread's draft.",
                                )
                            }
                        };
                        w.set_toast_message(message.into());
                        w.set_toast_variant("error".into());
                        w.set_toast_visible(true);
                    });
                    return;
                }
                if sent_message.is_some() {
                    ui_ctx.release_staged_files(&send.attachments);
                }
                if !owner.is_current() {
                    return;
                }
                if let Some(msg) = sent_message {
                    ui_ctx.update_thread_reply_count(root, thread.reply_count + 1);
                    // Show our own reply in the panel immediately — the send path
                    // stores it locally but emits no MessageReceived event, so
                    // without this it only appeared after re-opening the thread.
                    let Some(reply) = thread_reply_display(&ui_ctx, &msg).await else {
                        return;
                    };
                    let current_user_id = ui_ctx
                        .session_current_user_id()
                        .map(|id| id.to_string())
                        .unwrap_or_default();
                    let root_id = root;
                    let _ = slint::invoke_from_event_loop(move || {
                        if !owner.is_current() {
                            return;
                        }
                        if let Some(w) = weak.upgrade() {
                            // The panel cleared its box on tap; clearing it again
                            // here would wipe a reply typed since.
                            apply_live_thread_reply(
                                &w,
                                &root_id,
                                reply.to_slint_with_user(&current_user_id),
                                true,
                            );
                            // The box is free again: an earlier reply that did
                            // not leave comes back into it, never sent on its own.
                            if w.global::<crate::ChatPane>()
                                .get_thread_root_message_id()
                                .as_str()
                                == root_id.to_string()
                                && w.global::<crate::ChatPane>()
                                    .get_thread_composer_text()
                                    .is_empty()
                            {
                                offer_failed_thread_reply(&w, &ui_ctx, &root_id);
                            }
                        }
                    });
                }
            });
            true
        });
}

/// Put the failed reply parked for `root` into the empty thread box and say
/// so. Core moves it only when the thread's draft is empty too; the user
/// still taps send — nothing is resent on its own.
fn offer_failed_thread_reply(w: &MainWindow, ui_ctx: &ChatterClient, root: &MessageId) {
    let Some(text) = ui_ctx.take_failed_thread_reply(root) else {
        return;
    };
    let pane = w.global::<crate::ChatPane>();
    pane.set_thread_composer_text(text.into());
    pane.set_thread_composer_caret_end_seq(pane.get_thread_composer_caret_end_seq() + 1);
    if let Some(reply) = ui_ctx.thread_draft_reply(root) {
        show_thread_reply(w, reply);
    }
    w.set_toast_message(
        chatter_i18n::tr("Your earlier reply that didn't send is back in the box.").into(),
    );
    w.set_toast_variant("info".into());
    w.set_toast_visible(true);
}

fn wire_load_more_thread_replies(window: &MainWindow, ui_ctx: &Arc<ChatterClient>) {
    let weak_window = window.as_weak();
    let ui_ctx = ui_ctx.clone();
    window
        .global::<crate::ChatPane>()
        .on_load_more_thread_replies(move || {
            let weak = weak_window.clone();
            let ui_ctx = ui_ctx.clone();
            // Cursor = the oldest reply on screen. Read on the UI thread: a Slint
            // Weak never upgrades inside tokio::spawn.
            let Some(w) = weak.upgrade() else { return };
            let Some(oldest) = w
                .global::<crate::ChatPane>()
                .get_thread_replies()
                .row_data(0)
                .and_then(|row| row.message_id.parse::<MessageId>().ok())
            else {
                return;
            };
            let Some(thread) = ui_ctx.active_thread() else {
                return;
            };
            let root = thread.root_message_id;
            let owner = HistoryOwner::thread(&ui_ctx, root, false);
            tokio::spawn(async move {
                if !owner.is_current() {
                    return;
                }
                let Ok(page) = ui_ctx.list_thread_replies(&root, Some(&oldest), 50) else {
                    return;
                };
                if page.is_empty() {
                    return;
                }
                let generation = crate::bin_ui::decode_cache::thumbnail_generation();
                let display = crate::bin_ui::converters::prepare_rows(
                    ui_ctx.message_rows(&page),
                    true,
                    generation,
                )
                .await;
                let current_user_id = ui_ctx
                    .session_current_user_id()
                    .map(|id| id.to_string())
                    .unwrap_or_default();
                let _ = slint::invoke_from_event_loop(move || {
                    if !owner.is_current() {
                        return;
                    }
                    let Some(w) = weak.upgrade() else { return };
                    // The user may have switched threads while this page loaded.
                    if w.global::<crate::ChatPane>().get_thread_root_message_id()
                        != root.to_string().as_str()
                    {
                        return;
                    }
                    let current = w.global::<crate::ChatPane>().get_thread_replies();
                    // Another load may have prepended this cursor's page while
                    // this request was in flight. Do not insert it twice.
                    if current
                        .row_data(0)
                        .and_then(|row| row.message_id.parse::<MessageId>().ok())
                        != Some(oldest)
                    {
                        return;
                    }
                    let rows: Vec<MessageItemData> = display
                        .iter()
                        .map(|d| d.to_slint_with_user(&current_user_id))
                        .collect();
                    if let Some(model) =
                        current.as_any().downcast_ref::<VecModel<MessageItemData>>()
                    {
                        let inserted = rows.len();
                        for row in rows.into_iter().rev() {
                            model.insert(0, row);
                        }
                        for index in 0..=inserted {
                            update_reply_continuation(model, index);
                        }
                    }
                });
            });
        });
}

/// Route a thread reply into the live UI (must run on the UI thread).
///
/// Both halves of "a reply just happened": append it to the thread panel when
/// that thread is the one on screen, and bump the "N replies" pill on the root
/// bubble in the main list. Used by the receive path and by our own send, so a
/// reply shows up without re-navigating the channel.
pub fn apply_live_thread_reply(
    w: &MainWindow,
    root_message_id: &MessageId,
    reply: MessageItemData,
    panel_shows_this_thread: bool,
) {
    if panel_shows_this_thread {
        let replies = w.global::<crate::ChatPane>().get_thread_replies();
        let already_present = replies.iter().any(|m| m.message_id == reply.message_id);
        if !already_present {
            let own_reply = reply.is_own;
            match replies.as_any().downcast_ref::<VecModel<MessageItemData>>() {
                Some(model) => {
                    let index = model.row_count();
                    model.push(reply);
                    update_reply_continuation(model, index);
                }
                None => {
                    let mut all: Vec<MessageItemData> = replies.iter().collect();
                    all.push(reply);
                    let model = VecModel::from(all);
                    update_reply_continuation(&model, model.row_count() - 1);
                    w.global::<crate::ChatPane>()
                        .set_thread_replies(ModelRc::new(model));
                }
            }
            if own_reply {
                request_thread_tail(w);
            }
            w.global::<crate::ChatPane>()
                .set_thread_reply_count(w.global::<crate::ChatPane>().get_thread_reply_count() + 1);
        }
    }

    adjust_root_reply_count(w, &root_message_id.to_string(), 1);
}

/// Presentation intent survives both a model replacement and deferred row layout.
fn request_thread_tail(w: &MainWindow) {
    let pane = w.global::<crate::ChatPane>();
    pane.set_thread_tail_serial(pane.get_thread_tail_serial().wrapping_add(1));
}

/// Patch an edited message into the open thread panel (must run on the UI
/// thread). The panel keeps its own model, so the main-list patch never reaches
/// it; without this an edited reply kept its old text until the thread was
/// reopened. Also refreshes the root preview when the root itself was edited.
/// The caller has already checked the edit is for the conversation on screen.
pub fn apply_thread_edit(
    w: &MainWindow,
    members: &[chatter_core::domain::mention::MentionMember],
    broadcast: bool,
    message_id: &str,
    author: &str,
    target_sent_timestamp: u64,
    new_text: &str,
) {
    patch_edited_row(
        &w.global::<crate::ChatPane>().get_thread_replies(),
        members,
        broadcast,
        message_id,
        author,
        target_sent_timestamp,
        new_text,
    );
    if !message_id.is_empty()
        && w.global::<crate::ChatPane>()
            .get_thread_root_message_id()
            .as_str()
            == message_id
    {
        w.global::<crate::ChatPane>()
            .set_thread_root_content_preview(
                chatter_core::domain::message::truncate_preview_text(new_text, 100).into(),
            );
    }
}

/// Find the edited row — by (author, sent timestamp), the Signal-style key,
/// or by message id only when there is no timestamp — and apply the edit.
/// Only the author's own row matches: a timestamp alone let one member
/// rewrite another's reply by reusing its timestamp. Returns whether a row
/// matched.
fn patch_edited_row(
    rows: &ModelRc<MessageItemData>,
    members: &[chatter_core::domain::mention::MentionMember],
    broadcast: bool,
    message_id: &str,
    author: &str,
    target_sent_timestamp: u64,
    new_text: &str,
) -> bool {
    let ts = target_sent_timestamp.to_string();
    let hit = (0..rows.row_count()).find(|&i| {
        rows.row_data(i).is_some_and(|m| {
            m.sender_id.as_str() == author
                && if target_sent_timestamp > 0 {
                    m.timestamp_ns.as_str() == ts
                } else {
                    m.message_id.as_str() == message_id
                }
        })
    });
    let Some(i) = hit else {
        return false;
    };
    let model = rows;
    let Some(mut row) = model.row_data(i) else {
        return false;
    };
    crate::bin_ui::converters::apply_edit(&mut row, new_text, members, broadcast);
    model.set_row_data(i, row);
    true
}

/// Increment the "N replies" indicator on a thread root bubble in the main list.
fn adjust_root_reply_count(w: &MainWindow, root_id: &str, delta: i32) {
    let messages = w.global::<crate::ChatPane>().get_messages();
    let model = &messages;
    for i in 0..messages.row_count() {
        let Some(msg) = messages.row_data(i) else {
            continue;
        };
        if msg.message_id.as_str() != root_id {
            continue;
        }
        let mut updated = msg;
        updated.reply_count = (updated.reply_count + delta).max(0);
        updated.reply_count_text = chatter_i18n::trn(
            "{n} reply",
            "{n} replies",
            updated.reply_count.max(0) as u64,
            &[],
        )
        .into();
        model.set_row_data(i, updated);
        return;
    }
}

/// Re-read the reply count of every thread root in the open list (UI
/// thread). For a delete whose thread is no longer known.
pub(crate) fn refresh_root_reply_counts(w: &MainWindow, ui_ctx: &ChatterClient) {
    let messages = w.global::<crate::ChatPane>().get_messages();
    let model = &messages;
    for i in 0..model.row_count() {
        let Some(mut row) = model.row_data(i) else {
            continue;
        };
        if row.reply_count == 0 {
            continue;
        }
        let Ok(root) = row.message_id.parse::<MessageId>() else {
            continue;
        };
        let count = ui_ctx.thread_reply_count(&root) as i32;
        if count != row.reply_count {
            row.reply_count = count;
            row.reply_count_text =
                chatter_i18n::trn("{n} reply", "{n} replies", count.max(0) as u64, &[]).into();
            model.set_row_data(i, row);
        }
    }
}

/// Drop removed rows from the open thread panel (must run on the UI thread).
/// The panel keeps its own model, so a delete or expiry applied to the main
/// list never reached it: a reply deleted for everyone stayed in the panel and
/// the root's "N replies" kept counting it until the channel was reloaded.
pub(crate) fn remove_thread_replies_where(w: &MainWindow, gone: impl Fn(&MessageItemData) -> bool) {
    let pane = w.global::<crate::ChatPane>();
    let replies = pane.get_thread_replies();
    let Some(model) = replies.as_any().downcast_ref::<VecModel<MessageItemData>>() else {
        return;
    };
    let mut removed = 0;
    for i in (0..model.row_count()).rev() {
        if model.row_data(i).is_some_and(|m| gone(&m)) {
            model.remove(i);
            if i < model.row_count() {
                update_reply_continuation(model, i);
            }
            removed += 1;
        }
    }
    if removed > 0 {
        pane.set_thread_reply_count((pane.get_thread_reply_count() - removed).max(0));
        adjust_root_reply_count(w, pane.get_thread_root_message_id().as_str(), -removed);
    }
}

/// Convert a freshly sent thread reply for display in the panel.
///
/// Returns the thread-safe display data — `MessageItemData` holds a
/// `slint::Image` and can't cross the thread hop.
pub async fn thread_reply_display(
    ui_ctx: &Arc<ChatterClient>,
    message: &Message,
) -> Option<crate::bin_ui::converters::MessageDisplayData> {
    let generation = crate::bin_ui::decode_cache::thumbnail_generation();
    let display = crate::bin_ui::converters::prepare_rows(
        ui_ctx.message_rows(std::slice::from_ref(message)),
        true,
        generation,
    )
    .await;
    display.into_iter().next()
}

pub fn load_thread_data(
    window: slint::Weak<MainWindow>,
    ui_ctx: Arc<ChatterClient>,
    root_message_id: MessageId,
) {
    let visible_replies: std::collections::HashSet<String> = window
        .upgrade()
        .filter(|w| {
            w.global::<crate::ChatPane>().get_thread_root_message_id()
                == root_message_id.to_string().as_str()
        })
        .map(|w| {
            w.global::<crate::ChatPane>()
                .get_thread_replies()
                .iter()
                .map(|row| row.message_id.to_string())
                .collect()
        })
        .unwrap_or_default();
    let owner = HistoryOwner::thread(&ui_ctx, root_message_id, true);
    tokio::spawn(async move {
        if !owner.is_current() {
            return;
        }
        if let Some(root_message) = ui_ctx.get_message_local(&root_message_id) {
            let sender_name = root_message
                .sender_id
                .as_ref()
                .map(|id| ui_ctx.display_name(id))
                .unwrap_or_else(|| chatter_i18n::tr("Anonymous"));
            let content_preview = root_message
                .as_text()
                .map(|t| chatter_core::domain::message::truncate_preview_text(t, 100))
                // No text body: say what the root is (a call record, a
                // notice, attachments) as the chat list does, not "[Attachment]".
                .unwrap_or_else(|| root_message.sidebar_preview(None, None, None));
            let replies = ui_ctx
                .list_thread_replies(&root_message_id, None, 50)
                .unwrap_or_default();
            // The true total, not the page size: the panel offers "earlier
            // replies" while it shows fewer than this.
            let total_replies = ui_ctx.thread_reply_count(&root_message_id);
            let generation = crate::bin_ui::decode_cache::thumbnail_generation();
            let display = crate::bin_ui::converters::prepare_rows(
                ui_ctx.message_rows(&replies),
                true,
                generation,
            )
            .await;
            let current_user_id = ui_ctx
                .session_current_user_id()
                .map(|id| id.to_string())
                .unwrap_or_default();
            let draft = ui_ctx.thread_draft(&root_message_id);
            let ctx = ui_ctx.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if !owner.is_current() {
                    return;
                }
                if let Some(w) = window.upgrade() {
                    // Switching threads: what was typed for the one shown
                    // until now stays its draft; this thread's comes back.
                    // Reloading the same thread keeps what is being typed.
                    let root_id = root_message_id.to_string();
                    let switching = w
                        .global::<crate::ChatPane>()
                        .get_thread_root_message_id()
                        .as_str()
                        != root_id;
                    crate::bin_ui::features::composer::autosave_thread_draft(&w, &ctx);
                    w.global::<crate::ChatPane>().set_thread_pinned_mode(false);
                    w.global::<crate::ChatPane>().set_thread_panel_visible(true);
                    w.global::<crate::ChatPane>()
                        .set_thread_root_message_id(root_id.into());
                    if switching {
                        let pane = w.global::<crate::ChatPane>();
                        pane.set_thread_composer_text(draft.into());
                        pane.set_thread_composer_caret_end_seq(
                            pane.get_thread_composer_caret_end_seq() + 1,
                        );
                        clear_thread_reply(&w);
                        w.global::<crate::ChatPane>()
                            .set_thread_mention_visible(false);
                        w.global::<crate::ChatPane>()
                            .set_thread_mention_query("".into());
                        render_thread_attachments(
                            &w,
                            &ctx.thread_pending_attachments(&root_message_id),
                        );
                        // Nothing typed for this thread: a reply that failed
                        // behind newer text, if any, comes back into the box.
                        if w.global::<crate::ChatPane>()
                            .get_thread_composer_text()
                            .is_empty()
                        {
                            offer_failed_thread_reply(&w, &ctx, &root_message_id);
                        }
                    }
                    w.global::<crate::ChatPane>()
                        .set_thread_root_sender_name(sender_name.into());
                    w.global::<crate::ChatPane>()
                        .set_thread_root_content_preview(content_preview.into());
                    // The root's picture, from its row in the open chat (already
                    // decoded there); none when the root has no preview.
                    {
                        use slint::Model as _;
                        let pane = w.global::<crate::ChatPane>();
                        let root_id = root_message_id.to_string();
                        let thumb = pane
                            .get_messages()
                            .iter()
                            .find(|row| row.message_id.as_str() == root_id)
                            .and_then(|row| row.attachments.iter().find(|a| a.has_thumbnail))
                            .map(|a| a.thumbnail);
                        pane.set_thread_root_has_thumbnail(thumb.is_some());
                        pane.set_thread_root_thumbnail(thumb.unwrap_or_default());
                    }
                    w.global::<crate::ChatPane>().set_thread_loading(false);
                    let slint_replies: Vec<_> = display
                        .iter()
                        .map(|d| d.to_slint_with_user(&current_user_id))
                        .collect();
                    let model = VecModel::from(slint_replies);
                    let mut count = total_replies as i32;
                    if !switching {
                        let pane = w.global::<crate::ChatPane>();
                        let mut preserved_live = false;
                        for row in pane.get_thread_replies().iter() {
                            if !visible_replies.contains(row.message_id.as_str())
                                && !(0..model.row_count()).any(|index| {
                                    model
                                        .row_data(index)
                                        .is_some_and(|loaded| loaded.message_id == row.message_id)
                                })
                            {
                                model.push(row);
                                preserved_live = true;
                            }
                        }
                        if preserved_live {
                            count = count.max(pane.get_thread_reply_count());
                        }
                    }
                    count = count.max(model.row_count() as i32);
                    w.global::<crate::ChatPane>().set_thread_reply_count(count);
                    recompute_channel_continuations(&model);
                    // A jump to a reply (pin, search, Activity) opens on that
                    // reply rather than the tail, if it is in the loaded page.
                    let pane = w.global::<crate::ChatPane>();
                    let focus = pane.get_thread_focus_reply_id();
                    pane.set_thread_focus_reply_id(SharedString::default());
                    let focus_index = (!focus.is_empty())
                        .then(|| model.iter().position(|row| row.message_id == focus))
                        .flatten();
                    pane.set_thread_replies(ModelRc::new(model));
                    match focus_index {
                        Some(index) => show_thread_reply_at(&w, index, focus),
                        None => request_thread_tail(&w),
                    }
                }
            });
        }
    });
}

/// Scroll the thread panel to reply `index` and flash it, as a jump in the
/// main list does (`message_list::jump::jump_to_message`). UI thread.
fn show_thread_reply_at(w: &MainWindow, index: usize, message_id: SharedString) {
    let pane = w.global::<crate::ChatPane>();
    pane.set_thread_focus_index(index as i32);
    pane.set_thread_focus_serial(pane.get_thread_focus_serial().wrapping_add(1));
    pane.set_thread_highlighted_id(message_id);
    let weak = w.as_weak();
    slint::Timer::single_shot(std::time::Duration::from_millis(1500), move || {
        if let Some(w) = weak.upgrade() {
            w.global::<crate::ChatPane>()
                .set_thread_highlighted_id(SharedString::default());
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: &str, ts: &str, text: &str) -> MessageItemData {
        MessageItemData {
            message_id: id.into(),
            sender_id: "alice".into(),
            timestamp_ns: ts.into(),
            content: text.into(),
            ..Default::default()
        }
    }

    #[test]
    fn closing_the_panel_closes_every_open_thread() {
        i_slint_backend_testing::init_no_event_loop();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _guard = runtime.enter();
        let dir = tempfile::tempdir().unwrap();
        let db_path = chatter_core::system::Directories::with_base_dir(dir.path().to_path_buf())
            .unwrap()
            .database_path();
        // Off the real keyring: the marker must exist before the client opens.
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
        let window = MainWindow::new().unwrap();
        wire_close_thread(&window, &client);
        let channel = chatter_core::domain::ids::ChannelId::new();
        client.select_conversation(chatter_core::state::ActiveConversation::Channel(channel));
        client.open_thread(channel, MessageId::new());
        client.open_thread(channel, MessageId::new());

        window
            .global::<crate::ChatPane>()
            .invoke_close_thread_clicked();
        assert!(client.active_thread().is_none());
        assert!(client.chat_snapshot().open_threads.is_empty());
    }

    #[test]
    fn edit_patches_the_matching_thread_reply_only() {
        let rows: ModelRc<MessageItemData> = ModelRc::new(VecModel::from(vec![
            row("a", "100", "one"),
            row("b", "200", "two"),
        ]));

        // Another member reusing the reply's timestamp does not rewrite it.
        assert!(!patch_edited_row(
            &rows,
            &[],
            false,
            "b",
            "mallory",
            200,
            "forged"
        ));
        assert_eq!(rows.row_data(1).unwrap().content, "two");

        assert!(patch_edited_row(
            &rows,
            &[],
            false,
            "b",
            "alice",
            200,
            "two edited"
        ));
        assert_eq!(rows.row_data(1).unwrap().content, "two edited");
        assert!(rows.row_data(1).unwrap().is_edited);
        assert_eq!(rows.row_data(0).unwrap().content, "one");

        // Timestamp is the identity: a message-id match on another row is not enough.
        assert!(!patch_edited_row(
            &rows,
            &[],
            false,
            "a",
            "alice",
            999,
            "wrong"
        ));
        assert_eq!(rows.row_data(0).unwrap().content, "one");
    }
}
