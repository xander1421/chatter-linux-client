//! Attachment handling for the composer.

use std::path::PathBuf;

use slint::{ComponentHandle, Image, Model, ModelRc, SharedString, VecModel, Weak};

use chatter_core::client::ChatterClient;
use chatter_core::domain::ids::AttachmentId;
use chatter_core::state::ActiveConversation;
use chatter_core::state::chat_state::PendingAttachment;
use std::sync::Arc;

use crate::bin_ui::converters::pending_attachment_to_slint;
use crate::{MainWindow, PendingAttachmentData};

thread_local! {
    /// The tray is rendered from several UI paths which hold only a client
    /// reference. Keep a weak handle for background preview work.
    static PREVIEW_JOBS: std::cell::RefCell<std::collections::HashSet<(u64, AttachmentId, PathBuf)>> =
        std::cell::RefCell::new(std::collections::HashSet::new());
    static PREVIEW_CLIENT: std::cell::RefCell<std::sync::Weak<chatter_core::client::ChatterClient>> =
        std::cell::RefCell::new(std::sync::Weak::new());
}

pub(crate) fn register_preview_client(
    client: &std::sync::Arc<chatter_core::client::ChatterClient>,
) {
    PREVIEW_CLIENT.with(|slot| *slot.borrow_mut() = std::sync::Arc::downgrade(client));
}

/// Process a single file and add it to pending attachments.
/// Used by both file picker and drag/drop.
pub(crate) async fn process_and_add_file(
    file_path: PathBuf,
    staged_size: Option<u64>,
    chat_state: &Arc<ChatterClient>,
    conversation: ActiveConversation,
    revision: u64,
    weak: &Weak<MainWindow>,
) -> Result<(), String> {
    if let Err(e) = chat_state
        .prepare_pending_file(file_path, staged_size, conversation, revision)
        .await
    {
        // Every picker/drop/paste path only logs the error; say it here once.
        if e.ends_with(" is empty") {
            let weak = weak.clone();
            let message = chatter_i18n::trf("Can't attach {}", &[&e]);
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(w) = weak.upgrade() {
                    w.set_toast_message(message.into());
                    w.set_toast_variant("error".into());
                    w.set_toast_visible(true);
                }
            });
        }
        return Err(e);
    }

    // The caller renders once it has staged its whole batch: rendering here,
    // per file, rebuilt the tray model N times for N dropped/picked files
    // (O(N²) repeater churn) and made the tiles trickle in. See the picker
    // loops and `render_attachments`, which now reconciles in place.
    let _ = weak;

    Ok(())
}

/// Update the UI with current pending attachments.
pub(crate) fn update_attachments_ui(chat_state: &Arc<ChatterClient>, weak: &Weak<MainWindow>) {
    let chat_state = chat_state.clone();
    let weak_update = weak.clone();

    let _ = slint::invoke_from_event_loop(move || {
        if let Some(w) = weak_update.upgrade() {
            render_attachments(&w, &chat_state.pending_attachments());
        }
    });
}

/// Show `attachments` in the composer's tray.
pub(crate) fn render_attachments(
    w: &MainWindow,
    attachments: &[chatter_core::state::PendingAttachment],
) {
    // Reconcile the tray model IN PLACE rather than replacing it wholesale.
    // A full replace tore down and rebuilt every tile's widget on each call,
    // so staging N files (one render per file, before this change) was O(N²)
    // repeater churn and threw away thumbnails already decoded for unchanged
    // tiles. Here: drop rows no longer staged, keep existing rows (and their
    // loaded previews) in place, and insert only the newly-staged ones.
    let pane = w.global::<crate::ChatPane>();
    let existing = pane.get_pending_attachments();
    if let Some(model) = existing
        .as_any()
        .downcast_ref::<VecModel<PendingAttachmentData>>()
    {
        let want: Vec<String> = attachments.iter().map(|a| a.id.to_string()).collect();
        for i in (0..model.row_count()).rev() {
            if let Some(row) = model.row_data(i) {
                if !want.iter().any(|id| id.as_str() == row.id.as_str()) {
                    model.remove(i);
                }
            }
        }
        // Staged order is append-only, so inserting a missing row at its
        // target index preserves order without reordering existing tiles.
        for (target, attachment) in attachments.iter().enumerate() {
            let id = attachment.id.to_string();
            let present =
                (0..model.row_count()).any(|i| model.row_data(i).is_some_and(|r| r.id == id));
            if !present {
                let row = pending_attachment_to_slint(attachment);
                if target <= model.row_count() {
                    model.insert(target, row);
                } else {
                    model.push(row);
                }
            }
        }
    } else {
        let slint_attachments: Vec<PendingAttachmentData> = attachments
            .iter()
            .map(pending_attachment_to_slint)
            .collect();
        pane.set_pending_attachments(ModelRc::new(VecModel::from(slint_attachments)));
    }

    // Ciphertext cannot be handed to Slint's path loader. Authenticate,
    // thumbnail and decode it off the UI thread, then update only the tray
    // entry that still owns this path (navigation/removal may have intervened).
    let client = PREVIEW_CLIENT.with(|slot| slot.borrow().upgrade());
    if let Some(client) = client {
        let revision = client.session_revision();
        let current: std::collections::HashSet<_> = attachments
            .iter()
            .map(|a| (revision, a.id, a.path.clone()))
            .collect();
        PREVIEW_JOBS.with(|jobs| jobs.borrow_mut().retain(|key| current.contains(key)));
        for (index, attachment) in ChatterClient::pending_preview_files(attachments) {
            let path = attachment.path.clone();
            let id = attachment.id;
            let key = (revision, id, path.clone());
            if !PREVIEW_JOBS.with(|jobs| jobs.borrow_mut().insert(key)) {
                continue;
            }
            let weak = w.as_weak();
            let client = client.clone();
            let session = crate::bin_ui::features::history_owner::SessionOwner::capture(&client);
            crate::rt_handle().spawn(async move {
                let worker_session = session.clone();
                let worker_path = path.clone();
                let worker_client = client.clone();
                let pixels = chatter_core::media::run_attachment_work(move || {
                    if !worker_session.is_current()
                        || !worker_client
                            .pending_attachments()
                            .iter()
                            .any(|a| a.id == id && a.path == worker_path)
                    {
                        return None;
                    }
                    crate::bin_ui::decode_cache::thumbnail(&id.to_string(), 0, || {
                        worker_client
                            .pending_image_pixels(&worker_path)
                            .map(image::DynamicImage::ImageRgba8)
                    })
                })
                .await
                .ok()
                .flatten();
                let Some(pixels) = pixels else { return };
                let _ = slint::invoke_from_event_loop(move || {
                    if !session.is_current()
                        || !client
                            .pending_attachments()
                            .iter()
                            .any(|a| a.id == id && a.path == path)
                    {
                        return;
                    }
                    let Some(w) = weak.upgrade() else { return };
                    let rows = w.global::<crate::ChatPane>().get_pending_attachments();
                    let Some(model) = rows
                        .as_any()
                        .downcast_ref::<VecModel<PendingAttachmentData>>()
                    else {
                        return;
                    };
                    let id = id.to_string();
                    let index = if model.row_data(index).is_some_and(|row| row.id == id) {
                        Some(index)
                    } else {
                        (0..model.row_count())
                            .find(|&i| model.row_data(i).is_some_and(|row| row.id == id))
                    };
                    if let Some(index) = index {
                        if let Some(mut row) = model.row_data(index) {
                            row.thumbnail = Image::from_rgba8(pixels);
                            row.has_thumbnail = true;
                            model.set_row_data(index, row);
                        }
                    }
                });
            });
        }
    }

    // Update placeholder text
    let pending_count = attachments.len();
    let placeholder = if pending_count == 0 {
        chatter_i18n::tr("Type a message...")
    } else {
        chatter_i18n::trn(
            "{n} file attached - type a message...",
            "{n} files attached - type a message...",
            pending_count as u64,
            &[],
        )
    };
    w.global::<crate::ChatPane>()
        .set_composer_placeholder(placeholder.into());
}

pub(crate) fn wire_attachment_clicked(
    window: &MainWindow,
    ui_ctx: &std::sync::Arc<chatter_core::client::ChatterClient>,
) {
    let weak_window = window.as_weak();
    let ui_ctx_attach = ui_ctx.clone();
    let chat_state = ui_ctx.clone();

    window
        .global::<crate::ChatPane>()
        .on_attachment_clicked(move || {
            let weak = weak_window.clone();
            let chat_state = chat_state.clone();
            let ui_ctx_attach = ui_ctx_attach.clone();
            tracing::debug!("Attachment clicked");
            let Some(w) = weak.upgrade() else { return };
            if w.get_composer_attachment_picker_open() {
                return;
            }
            // Settle IME and retain native selection BEFORE the picker can pause
            // Android or take desktop focus. This is the real callback boundary,
            // covering both Attach and the attachment tray's Add action.
            w.invoke_prepare_attachment_picker();
            i_slint_core::properties::ChangeTracker::run_change_handlers();

            // Before the active-conversation check below, not after: a mesh room or
            // cell is not an `ActiveConversation` at all — that enum is the
            // server-side conversation — so the `None` early return would swallow
            // the tap and the picker would never open. `intercept_send` sits in the
            // same position in the send path, for the same reason.
            //
            // A mesh file is fragmented onto the radio, never uploaded, and never
            // staged: staging exists for a later send with text attached.
            #[cfg(feature = "mesh")]
            if crate::bin_ui::features::mesh::intercept_attachment(&ui_ctx_attach, weak.clone()) {
                return;
            }

            // Check if we have an active conversation BEFORE opening file picker
            let snapshot = chat_state.chat_snapshot();
            let conversation = snapshot.active_conversation;
            let revision = snapshot.attachment_revision;
            let picker_session = chat_state.session_guard();

            tracing::info!(
                conversation = ?conversation,
                "Attachment clicked - checking context"
            );

            if matches!(conversation, ActiveConversation::None) {
                tracing::warn!("Cannot upload: no active conversation selected");
                w.invoke_finish_attachment_picker(true);
                return;
            }

            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            {
                // Desktop picks the user's own files by path; nothing to shelter.
                let _ = &ui_ctx_attach;
                tokio::spawn(async move {
                    use chatter_core::media::file_picker::{
                        FileFilter, FilePicker, FilePickerConfig,
                    };

                    let config = FilePickerConfig::new()
                        .with_title(chatter_i18n::tr("Select attachment"))
                        .with_filter(FileFilter::all()) // Default to all files
                        .with_filter(FileFilter::images())
                        .with_filter(FileFilter::videos())
                        .with_filter(FileFilter::audio())
                        .with_filter(FileFilter::documents())
                        .with_multiple(true);

                    let selected_files = crate::bin_ui::ui_helpers::picker_or_cancel(
                        &weak,
                        FilePicker::pick_files(config).await,
                    );
                    finish_picker(&weak, &chat_state, conversation, revision);

                    if selected_files.is_empty() {
                        tracing::debug!("File picker cancelled or no files selected");
                        return;
                    }

                    tracing::info!("Selected {} file(s) for attachment", selected_files.len());

                    for file_path in selected_files {
                        if !picker_session.is_current() {
                            break;
                        }
                        if let Err(e) = process_and_add_file(
                            file_path,
                            None,
                            &chat_state,
                            conversation,
                            revision,
                            &weak,
                        )
                        .await
                        {
                            tracing::error!("{}", e);
                        }
                    }

                    // One render for the whole selection: all placeholder tiles
                    // appear at once, then thumbnails fill in off-thread.
                    update_attachments_ui(&chat_state, &weak);
                    tracing::info!("Added file(s) to pending attachments");
                });
            }
            #[cfg(any(target_os = "android", target_os = "ios"))]
            {
                // Open the themed source sheet for this platform.
                // The chosen tile fires `composer-attach-source`, which launches
                // that source and runs the staging pipeline (wire_attach_source).
                let _ = (
                    &chat_state,
                    &ui_ctx_attach,
                    &revision,
                    &picker_session,
                    &weak,
                );
                w.global::<crate::ChatPane>()
                    .set_composer_attach_sheet_visible(true);
            }
        });
}

/// Wire the mobile attachment-source sheet. A tile fires `composer-attach-source`
/// with the chosen source (0 gallery, 1 file, 2 camera photo, 3 camera video);
/// launch that source and stage whatever it returns through the same pipeline the
/// plain picker uses. On desktop the sheet never opens, so this is a no-op.
pub(crate) fn wire_attach_source(
    window: &MainWindow,
    ui_ctx: &std::sync::Arc<chatter_core::client::ChatterClient>,
) {
    let weak_window = window.as_weak();
    let chat_state = ui_ctx.clone();

    window
        .global::<crate::ChatPane>()
        .set_composer_attach_gallery_only(cfg!(target_os = "ios"));
    window
        .global::<crate::ChatPane>()
        .on_composer_attach_source(move |source: i32| {
            // Negative source = the sheet was dismissed without a choice (scrim
            // tap). Reset the picker-open latch that prepare-attachment-picker
            // set when the sheet opened, otherwise the guard in
            // on_attachment_clicked (get_composer_attachment_picker_open) stays
            // true and the Attach button never reopens the sheet.
            if source < 0 || (cfg!(target_os = "ios") && source != 0) {
                if let Some(w) = weak_window.upgrade() {
                    w.invoke_finish_attachment_picker(true);
                }
                return;
            }
            let _ = (&weak_window, &chat_state, source);
            #[cfg(any(target_os = "android", target_os = "ios"))]
            {
                let weak = weak_window.clone();
                let chat_state = chat_state.clone();
                let Some(w) = weak.upgrade() else { return };

                let snapshot = chat_state.chat_snapshot();
                let conversation = snapshot.active_conversation;
                let revision = snapshot.attachment_revision;
                let picker_session = chat_state.session_guard();
                if matches!(conversation, ActiveConversation::None) {
                    w.invoke_finish_attachment_picker(true);
                    return;
                }

                tokio::spawn(async move {
                    #[cfg(target_os = "android")]
                    let selected_files =
                        crate::platform::android::file_picker::pick_source(source).await;
                    #[cfg(target_os = "ios")]
                    let selected_files: Vec<_> = crate::platform::ios::pick_image()
                        .await
                        .into_iter()
                        .collect();
                    finish_picker(&weak, &chat_state, conversation, revision);
                    if selected_files.is_empty() {
                        tracing::debug!("Attachment source cancelled or produced nothing");
                        return;
                    }
                    stage_owned_files(
                        selected_files,
                        &chat_state,
                        conversation,
                        revision,
                        picker_session,
                        &weak,
                    )
                    .await;
                });
            }
        });
}

/// Stage cache-dir copies of picked/shared/captured files into `conversation`'s
/// tray. They are ours: each is encrypted into core's staging dir (removing the
/// cache copy) before it is shown. If the account changed while the files were
/// being fetched they are deleted instead.
#[cfg(any(target_os = "android", target_os = "ios"))]
pub(crate) async fn stage_owned_files(
    selected_files: Vec<PathBuf>,
    chat_state: &Arc<ChatterClient>,
    conversation: ActiveConversation,
    revision: u64,
    picker_session: chatter_core::client::SessionGuard,
    weak: &Weak<MainWindow>,
) {
    tracing::info!("Selected {} file(s) for attachment", selected_files.len());
    for file_path in selected_files {
        // Mobile picker/share copies land in the purgeable cache dir and are
        // ours: move them where a restart finds them (core owns it).
        let origin = file_path;
        if !picker_session.is_current() {
            let _ = tokio::fs::remove_file(&origin).await;
            #[cfg(target_os = "android")]
            if let Some(parent) = origin.parent() {
                let _ = tokio::fs::remove_dir(parent).await;
            }
            continue;
        }
        let staged = match chat_state.stage_owned_file_async(origin.clone()).await {
            Ok(path) => path,
            Err(error) => {
                let _ = tokio::fs::remove_file(&origin).await;
                tracing::error!(%error, "Attachment staging failed");
                continue;
            }
        };
        if staged == origin {
            let _ = tokio::fs::remove_file(&origin).await;
            tracing::warn!("Could not encrypt selected attachment");
            continue;
        }
        if let Err(e) = process_and_add_file(
            staged.clone(),
            None,
            chat_state,
            conversation,
            revision,
            weak,
        )
        .await
        {
            chat_state.release_staged_files(&[PendingAttachment::new(
                AttachmentId::new(),
                String::new(),
                staged,
                0,
                String::new(),
            )]);
            tracing::error!("{}", e);
        }
    }
    update_attachments_ui(chat_state, weak);
}

/// A cancelled or failed chooser still completes the input handover. A picker
/// opened in another conversation/session must never focus that new composer.
fn finish_picker(
    weak: &Weak<MainWindow>,
    chat_state: &Arc<ChatterClient>,
    conversation: ActiveConversation,
    revision: u64,
) {
    let weak = weak.clone();
    let chat_state = chat_state.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(w) = weak.upgrade() {
            let restore = chat_state.active_conversation() == conversation
                && chat_state.chat_snapshot().attachment_revision == revision;
            w.invoke_finish_attachment_picker(restore);
        }
    });
}

/// Wire the paste-image callback: on Ctrl/Cmd+V, attach an image from the
/// clipboard (if any) as a pending attachment. Text paste is handled by the
/// TextInput itself; this only fires the image path.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub(crate) fn wire_paste_image(
    window: &MainWindow,
    ui_ctx: &std::sync::Arc<chatter_core::client::ChatterClient>,
) {
    let weak_window = window.as_weak();
    let chat_state = ui_ctx.clone();
    let ui_ctx = ui_ctx.clone();

    window.global::<crate::ChatPane>().on_paste_image(move || {
        let weak = weak_window.clone();
        let chat_state = chat_state.clone();
        let ui_ctx = ui_ctx.clone();

        let snapshot = chat_state.chat_snapshot();
        let conversation = snapshot.active_conversation;
        let revision = snapshot.attachment_revision;
        // No point reading the clipboard if there's nowhere to attach.
        if matches!(conversation, ActiveConversation::None) {
            return;
        }

        // Start capture before spawning so macOS reads NSPasteboard on the UI
        // thread before TextInput handles the rejected Cmd+V event.
        let staging_dir = ui_ctx.directories().cache_dir().to_path_buf();
        let capture = capture_clipboard_image_async_in(Ok(staging_dir));
        tokio::spawn(async move {
            let path = match capture.await {
                Ok(path) => path,
                Err(e) => {
                    // Common, benign case: clipboard holds text, not an image.
                    tracing::debug!("Clipboard paste: no image to attach ({e})");
                    return;
                }
            };

            // Clipboard bytes are app-owned. Move the PNG out of the shared
            // system temp directory before keeping it in a recoverable tray.
            let staged = match ui_ctx.stage_owned_file_async(path.clone()).await {
                Ok(staged) => staged,
                Err(error) => {
                    let _ = tokio::fs::remove_file(&path).await;
                    tracing::error!(%error, "Paste staging failed");
                    return;
                }
            };
            if staged == path {
                let _ = tokio::fs::remove_file(&path).await;
                tracing::warn!("Could not stage pasted image");
                return;
            }
            match process_and_add_file(
                staged.clone(),
                None,
                &chat_state,
                conversation,
                revision,
                &weak,
            )
            .await
            {
                Ok(()) => {
                    update_attachments_ui(&chat_state, &weak);
                    tracing::info!("Attached image pasted from clipboard");
                }
                Err(e) => {
                    ui_ctx.release_staged_files(&[PendingAttachment::new(
                        AttachmentId::new(),
                        String::new(),
                        staged,
                        0,
                        String::new(),
                    )]);
                    tracing::error!("{e}");
                }
            }
        });
    });
}

/// Read an image off the clipboard and write it to a temp PNG, returning its
/// path so it can flow through the normal attachment pipeline.
///
/// Call on the UI thread (before `tokio::spawn`): on macOS this reads
/// `NSPasteboard` synchronously on the main thread before returning the future
/// and encodes the PNG on a blocking worker; other desktops read and encode on
/// the blocking worker.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn clipboard_staging_dir() -> Result<PathBuf, String> {
    if let Some(dir) = PREVIEW_CLIENT.with(|slot| {
        slot.borrow()
            .upgrade()
            .map(|client| client.directories().cache_dir().to_path_buf())
    }) {
        return Ok(dir);
    }
    chatter_core::system::Directories::new()
        .map(|dirs| dirs.cache_dir().to_path_buf())
        .map_err(|e| format!("failed to resolve private cache directory: {e}"))
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub(crate) fn capture_clipboard_image_async()
-> impl std::future::Future<Output = Result<PathBuf, String>> + Send {
    capture_clipboard_image_async_in(clipboard_staging_dir())
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn capture_clipboard_image_async_in(
    staging_dir: Result<PathBuf, String>,
) -> impl std::future::Future<Output = Result<PathBuf, String>> + Send {
    #[cfg(target_os = "macos")]
    let captured = crate::platform::clipboard::on_main_thread(read_clipboard_image_rgba)
        .and_then(|inner| inner);

    async move {
        let staging_dir = staging_dir?;
        #[cfg(target_os = "macos")]
        let (width, height, bytes) = captured?;

        let encode = move || -> Result<PathBuf, String> {
            #[cfg(not(target_os = "macos"))]
            let (width, height, bytes) = read_clipboard_image_rgba()?;
            encode_clipboard_image(&staging_dir, width, height, bytes)
        };

        match tokio::task::spawn_blocking(encode).await {
            Ok(result) => result,
            Err(e) => {
                tracing::error!("Clipboard image task failed: {e}");
                Err(e.to_string())
            }
        }
    }
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn read_clipboard_image_rgba() -> Result<(u32, u32, Vec<u8>), String> {
    let mut clipboard = arboard::Clipboard::new().map_err(|e| e.to_string())?;
    let img = clipboard.get_image().map_err(|e| e.to_string())?;
    let width =
        u32::try_from(img.width).map_err(|_| "clipboard image width overflows u32".to_string())?;
    let height = u32::try_from(img.height)
        .map_err(|_| "clipboard image height overflows u32".to_string())?;
    Ok((width, height, img.bytes.into_owned()))
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn encode_clipboard_image(
    staging_dir: &std::path::Path,
    width: u32,
    height: u32,
    bytes: Vec<u8>,
) -> Result<PathBuf, String> {
    // arboard yields raw RGBA8; rebuild an image buffer to re-encode as PNG.
    let buffer = image::RgbaImage::from_raw(width, height, bytes)
        .ok_or_else(|| "clipboard image dimensions don't match buffer".to_string())?;

    std::fs::create_dir_all(staging_dir)
        .map_err(|e| format!("failed to prepare clipboard staging dir: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(staging_dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("failed to secure clipboard staging dir: {e}"))?;
    }

    let mut file = tempfile::Builder::new()
        .prefix("chatter-paste-")
        .suffix(".png")
        .tempfile_in(staging_dir)
        .map_err(|e| format!("failed to create pasted image: {e}"))?;
    image::DynamicImage::ImageRgba8(buffer)
        .write_to(&mut file, image::ImageFormat::Png)
        .map_err(|e| format!("failed to encode pasted image: {e}"))?;
    let (_file, path) = file
        .keep()
        .map_err(|e| format!("failed to keep pasted image: {e}"))?;
    Ok(path)
}

/// Wire the per-file cancel-upload callback: the X on an in-flight bubble tile
/// aborts just that file's upload in core, leaving the rest of the send intact.
pub(crate) fn wire_cancel_upload(
    window: &MainWindow,
    ui_ctx: &std::sync::Arc<chatter_core::client::ChatterClient>,
) {
    let ui_ctx = ui_ctx.clone();
    window
        .global::<crate::ChatPane>()
        .on_cancel_upload(move |attachment_id: SharedString| {
            let id_str = attachment_id.to_string();
            match id_str.parse::<AttachmentId>() {
                Ok(id) => {
                    tracing::info!("Cancel upload requested: {}", id_str);
                    ui_ctx.cancel_attachment_upload(id);
                }
                Err(e) => {
                    tracing::error!("Cannot cancel upload, bad attachment id '{id_str}': {e}");
                }
            }
        });
}

/// Wire up the remove-attachment callback.
pub(crate) fn wire_remove_attachment(
    window: &MainWindow,
    ui_ctx: &std::sync::Arc<chatter_core::client::ChatterClient>,
) {
    let weak_window = window.as_weak();
    let ui_ctx = ui_ctx.clone();

    window
        .global::<crate::ChatPane>()
        .on_remove_attachment(move |attachment_id: SharedString| {
            let chat_state = &ui_ctx;
            let id_str = attachment_id.to_string();
            tracing::debug!("Remove attachment clicked: {}", id_str);

            // Parse the attachment ID
            let parsed_id: Result<AttachmentId, _> = id_str.parse();
            match parsed_id {
                Ok(id) => {
                    let removed: Vec<PendingAttachment> = chat_state
                        .pending_attachments()
                        .into_iter()
                        .filter(|a| a.id == id)
                        .collect();
                    chat_state.remove_pending_attachment(id);
                    // A sheltered copy leaves with its tray entry; a user's
                    // original is only a reference and stays.
                    ui_ctx.release_staged_files(&removed);
                    tracing::info!("Removed pending attachment: {}", id_str);

                    // Refresh the UI
                    update_attachments_ui(chat_state, &weak_window);
                }
                Err(e) => {
                    tracing::error!("Failed to parse attachment ID '{}': {}", id_str, e);
                }
            }
        });
}

#[cfg(test)]
mod tests {
    #[test]
    fn batch_preparation_inside_slint_future_keeps_event_loop_responsive() {
        const CHILD: &str = "CHATTER_BATCH_PREPARATION_TEST_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let test = format!(
                "{}::batch_preparation_inside_slint_future_keeps_event_loop_responsive",
                module_path!().split_once("::").unwrap().1
            );
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", &test, "--nocapture", "--test-threads=1"])
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
            return;
        }
        i_slint_backend_testing::init_integration_test_with_system_time();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _runtime = runtime.enter();
        let ui_thread = std::thread::current().id();
        let responsive = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let event_seen = responsive.clone();
        let notifier = std::thread::spawn(move || {
            entered_rx
                .recv_timeout(std::time::Duration::from_secs(10))
                .unwrap();
            slint::invoke_from_event_loop(move || {
                event_seen.store(true, std::sync::atomic::Ordering::SeqCst);
                release_tx.send(()).unwrap();
            })
            .unwrap();
        });
        let completed = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let results = completed.clone();
        slint::spawn_local(async move {
            let first = chatter_core::media::run_attachment_work(move || {
                assert_ne!(std::thread::current().id(), ui_thread);
                entered_tx.send(()).unwrap();
                // ONLY the event loop can release this worker. Inline work
                // deadlocks until the watchdog fails, independent of speed.
                release_rx
                    .recv_timeout(std::time::Duration::from_secs(10))
                    .unwrap();
                assert!(responsive.load(std::sync::atomic::Ordering::SeqCst));
                0
            })
            .await
            .unwrap();
            results.borrow_mut().push(first);
            for index in 1..8 {
                results.borrow_mut().push(
                    chatter_core::media::run_attachment_work(move || index)
                        .await
                        .unwrap(),
                );
            }
            slint::quit_event_loop().unwrap();
        })
        .unwrap();
        slint::run_event_loop().unwrap();
        notifier.join().unwrap();
        assert_eq!(*completed.borrow(), (0..8).collect::<Vec<_>>());
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    #[test]
    fn encode_clipboard_image_writes_png_in_private_cache_dir_and_rejects_bad_size() {
        let dir = tempfile::tempdir().unwrap();
        let staging_dir = dir.path().join("private-cache");

        let err = super::encode_clipboard_image(&staging_dir, 2, 2, vec![0; 4]).unwrap_err();
        assert!(err.contains("dimensions"), "unexpected error: {err}");
        assert!(
            !staging_dir.exists(),
            "invalid image must not create staging files"
        );

        let path =
            super::encode_clipboard_image(&staging_dir, 1, 1, vec![255, 0, 128, 255]).unwrap();
        assert_eq!(
            path.parent(),
            Some(staging_dir.as_path()),
            "clipboard PNG must be staged inside the private cache directory, not system /tmp"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&staging_dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "clipboard staging dir must have 0700 mode");
        }
        let bytes = std::fs::read(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert!(bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
    }
}
