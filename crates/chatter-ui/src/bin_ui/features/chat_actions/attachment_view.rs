//! Attachment viewing handler.
//!
//! Handles viewing attachments (images, audio, video, code, PDF, etc.)
//! with secure in-memory decryption.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use slint::{ComponentHandle, SharedString};

use chatter_core::client::ChatterClient;
use chatter_core::domain::attachment::{
    AttachmentStatus, ContentLocation, FileCategory, FileMetadata,
};
use chatter_core::domain::ids::AttachmentId;
use chatter_core::media::ImageProcessor;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
use chatter_core::media::{FilePicker, FilePickerConfig};
#[cfg(not(any(target_os = "android", target_os = "ios")))]
use chatter_core::system::ExternalOpener;

use crate::MainWindow;
use crate::bin_ui::audio_state;
use crate::bin_ui::preview_state;
use crate::bin_ui::video_state;
use chatter_core::ui::format::format_file_size;

use super::timers::start_video_progress_timer;
use super::transfer_status::update_attachment_transfer_status;

const MAX_VIEWER_EDGE: u32 = 2560;
const LOCAL_IMAGE_PREVIEW_GRACE_MS: u64 = 150;

/// In-memory set of attachments with a live download task currently running in
/// this process. Distinguishes a genuine in-flight transfer from a stale
/// `AttachmentStatus::Downloading` persisted in SQLite after an interrupted
/// task, logout, or crash.
static ACTIVE_DOWNLOADS: LazyLock<Mutex<HashSet<AttachmentId>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

fn is_download_active(att_id: &AttachmentId) -> bool {
    ACTIVE_DOWNLOADS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(att_id)
}

struct ActiveDownloadGuard {
    att_id: AttachmentId,
}

impl ActiveDownloadGuard {
    fn try_acquire(att_id: AttachmentId) -> Option<Self> {
        let mut active = ACTIVE_DOWNLOADS.lock().unwrap_or_else(|e| e.into_inner());
        active.insert(att_id).then_some(Self { att_id })
    }
}

impl Drop for ActiveDownloadGuard {
    fn drop(&mut self) {
        ACTIVE_DOWNLOADS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.att_id);
    }
}

fn recover_stale_downloading_status(
    ui_ctx: &ChatterClient,
    attachment: &mut chatter_core::domain::attachment::Attachment,
    att_id: &AttachmentId,
) {
    if attachment.status == AttachmentStatus::Downloading && !is_download_active(att_id) {
        tracing::warn!(
            "Recovering stale Downloading status with no active in-memory download task"
        );
        attachment.status = if attachment.content_location == ContentLocation::OnFilesystem {
            AttachmentStatus::Ready
        } else {
            AttachmentStatus::Pending
        };
        if ui_ctx.update_attachment(attachment).is_err() {
            tracing::warn!("Failed to persist recovered attachment status");
        }
    }
}

fn viewer_dimensions(width: u32, height: u32) -> (u32, u32) {
    let longest = width.max(height);
    if longest <= MAX_VIEWER_EDGE {
        return (width, height);
    }
    let scale = |side: u32| {
        ((u64::from(side) * u64::from(MAX_VIEWER_EDGE)) / u64::from(longest)).max(1) as u32
    };
    (scale(width), scale(height))
}

fn decode_static_image_for_viewer(
    data: &[u8],
) -> Result<(Vec<u8>, u32, u32), chatter_core::error::MediaError> {
    let image = ImageProcessor::decode_untrusted(data)?;
    let (display_width, display_height) = viewer_dimensions(image.width(), image.height());
    let rgba = image.thumbnail(display_width, display_height).to_rgba8();
    let width = rgba.width();
    let height = rgba.height();
    Ok((rgba.into_raw(), width, height))
}

#[cfg(test)]
mod viewer_dimension_tests {
    use super::{decode_static_image_for_viewer, viewer_dimensions};

    #[test]
    fn bounds_both_orientations_without_upscaling() {
        assert_eq!(viewer_dimensions(4000, 3000), (2560, 1920));
        assert_eq!(viewer_dimensions(3000, 4000), (1920, 2560));
        assert_eq!(viewer_dimensions(800, 600), (800, 600));
    }

    #[test]
    fn viewer_decoder_rejects_forged_image_bomb_headers() {
        // Valid 1x1 PNG whose IHDR dimensions are forged to 20000x20000 (1.6 GiB RGBA).
        let mut png = Vec::new();
        image::DynamicImage::new_rgba8(1, 1)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        // IHDR width/height live at bytes 16..24 (big-endian u32 each).
        png[16..20].copy_from_slice(&20_000u32.to_be_bytes());
        png[20..24].copy_from_slice(&20_000u32.to_be_bytes());
        assert!(decode_static_image_for_viewer(&png).is_err());

        // Valid small PNG still decodes cleanly.
        let mut ok_png = Vec::new();
        image::DynamicImage::new_rgba8(32, 16)
            .write_to(
                &mut std::io::Cursor::new(&mut ok_png),
                image::ImageFormat::Png,
            )
            .unwrap();
        let (rgba, w, h) = decode_static_image_for_viewer(&ok_png).unwrap();
        assert_eq!((w, h), (32, 16));
        assert_eq!(rgba.len(), 32 * 16 * 4);
    }

    #[test]
    fn active_download_guard_tracks_and_releases_on_drop() {
        use super::{ActiveDownloadGuard, AttachmentId, is_download_active};
        let id = AttachmentId::new();
        assert!(!is_download_active(&id));
        {
            let guard = ActiveDownloadGuard::try_acquire(id).expect("first acquire succeeds");
            assert!(is_download_active(&id));
            assert!(
                ActiveDownloadGuard::try_acquire(id).is_none(),
                "concurrent duplicate acquire must be rejected"
            );
            drop(guard);
        }
        assert!(
            !is_download_active(&id),
            "dropping guard must immediately clear active download slot"
        );
    }
}

#[cfg(test)]
fn tracing_call_args(event: &str) -> &str {
    let open = event
        .find('(')
        .unwrap_or_else(|| panic!("expected '(' in tracing call: {event}"));
    let bytes = event.as_bytes();
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    let mut i = open;
    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if b == b'"' {
            in_string = true;
            i += 1;
            continue;
        }
        if b == b'\'' {
            if i + 2 < bytes.len() && bytes[i + 1] != b'\\' && bytes[i + 2] == b'\'' {
                i += 3;
                continue;
            }
            if i + 3 < bytes.len() && bytes[i + 1] == b'\\' && bytes[i + 3] == b'\'' {
                i += 4;
                continue;
            }
        }
        if b == b'(' {
            depth += 1;
        } else if b == b')' {
            depth -= 1;
            if depth == 0 {
                return &event[open + 1..i];
            }
        }
        i += 1;
    }
    panic!("unbalanced '(' in tracing call: {event}");
}

// The click, background lookup and transfer task run on separate threads.
// A thread-local test subscriber would miss the actual download events.
#[cfg(test)]
#[test]
fn attachment_view_traces_omit_private_fields() {
    let (_, viewer) = include_str!("attachment_view.rs")
        .split_once("\npub fn wire_view_attachment(")
        .unwrap();
    for event in viewer.split("tracing::").skip(1) {
        let args = tracing_call_args(event);
        for private in [
            "att_id",
            "attachment_id",
            "file_name",
            "filename",
            "cdn_key",
            "attachment.metadata",
        ] {
            assert!(
                !args.contains(private),
                "private attachment field in {args}"
            );
        }
    }
}

#[cfg(test)]
#[test]
fn tracing_call_args_inspects_past_nested_parens() {
    let args = tracing_call_args(
        "info!(has_remote_url = attachment.remote_url.is_some(), leaked = att_id, label = \"ok)\"); tail()",
    );
    assert!(args.contains("leaked = att_id"), "got {args}");
    assert!(!args.contains("tail"), "overshot into tail: {args}");
}

fn show_attachment_error(weak: &slint::Weak<MainWindow>, request: u64, message: String) {
    let weak = weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if !super::media_viewer::is_current(request) {
            return;
        }
        if let Some(window) = weak.upgrade() {
            window.set_toast_message(message.into());
            window.set_toast_variant("error".into());
            window.set_toast_visible(true);
        }
    });
}

/// Wire the view attachment callback.
pub fn wire_view_attachment(window: &MainWindow, ui_ctx: &Arc<ChatterClient>) {
    let ui_ctx = ui_ctx.clone();
    let tokio_handle = ui_ctx.runtime_handle().clone();
    let weak_window = window.as_weak();

    window
        .global::<crate::ChatPane>()
        .on_view_attachment(move |attachment_id: SharedString| {
            let Some(w) = weak_window.upgrade() else {
                return;
            };
            super::mini_player::note_click(&w, &ui_ctx, attachment_id.as_str());
            let viewer_already_open = w.global::<crate::ChatPane>().get_image_viewer_visible();
            let selection = super::media_viewer::select(&w, attachment_id.as_str());
            let request = selection.request;
            let seeded_preview = selection.seeded_preview;
            // Revisiting an already-decoded static image (or hitting a prefetched
            // neighbor): restore it in this same tick and skip decrypt/decode, so
            // navigating back and forth never flashes blank -> thumbnail -> full.
            if super::viewer_image_cache::try_restore(&w, attachment_id.as_str()) {
                prefetch_neighbors(&w, &ui_ctx, attachment_id.as_str(), request);
                return;
            }
            let attachment_id_str = attachment_id.to_string();
            let ui_ctx = ui_ctx.clone();
            let weak = weak_window.clone();
            let handle = tokio_handle.clone();

            tracing::debug!("View attachment clicked");

            // Move database lookup off UI thread
            std::thread::spawn(move || {
                // Try to parse as UUID first, then try as cdn_key-derived ID
                let att_id: AttachmentId = match attachment_id_str.parse() {
                    Ok(id) => id,
                    Err(_) => {
                        // Not a UUID - try as cdn_key
                        AttachmentId::from_cdn_key(&attachment_id_str)
                    }
                };

                // Look up attachment from service (now in background thread)
                let mut attachment = match ui_ctx.get_attachment(&att_id) {
                    Some(att) => att,
                    None => {
                        tracing::warn!("Attachment not found in local repository");
                        show_attachment_error(
                            &weak,
                            request,
                            chatter_i18n::tr("Attachment is no longer available"),
                        );
                        return;
                    }
                };

                // Check content location for secure in-memory flow
                let content_available =
                    attachment.content_location == ContentLocation::OnFilesystem;
                let needs_download = attachment.content_location == ContentLocation::NotDownloaded
                    && attachment.remote_url.is_some()
                    && attachment.encryption_key.is_some();

                // Debug builds also send event fields to logcat. Keep only
                // local states, never the peer's metadata or storage keys.
                tracing::info!(
                    content_location = ?attachment.content_location,
                    status = ?attachment.status,
                    content_available = content_available,
                    needs_download = needs_download,
                    has_remote_url = attachment.remote_url.is_some(),
                    has_encryption_key = attachment.encryption_key.is_some(),
                    "CLICK: Attachment lookup result"
                );

                // If SQLite still says Downloading with no live in-memory task
                // (e.g. an aborted/panicked task or interrupted session), recover
                // immediately instead of wedging the click for 30s.
                recover_stale_downloading_status(&ui_ctx, &mut attachment, &att_id);

                // Follow an existing active transfer without reopening an obsolete viewer request.
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
                while attachment.status == AttachmentStatus::Downloading
                    && is_download_active(&att_id)
                {
                    if !super::media_viewer::is_current(request) {
                        return;
                    }
                    if std::time::Instant::now() >= deadline {
                        show_attachment_error(
                            &weak,
                            request,
                            chatter_i18n::tr("Download is taking longer than expected. Try again."),
                        );
                        return;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(50));
                    let Some(updated) = ui_ctx.get_attachment(&att_id) else {
                        show_attachment_error(
                            &weak,
                            request,
                            chatter_i18n::tr("Attachment is no longer available"),
                        );
                        return;
                    };
                    attachment = updated;
                }
                // If the in-flight task disappeared (cancelled/panicked) leaving
                // Downloading in SQLite, reset it so this click can retry cleanly.
                recover_stale_downloading_status(&ui_ctx, &mut attachment, &att_id);
                let content_available =
                    attachment.content_location == ContentLocation::OnFilesystem;
                let needs_download = attachment.content_location == ContentLocation::NotDownloaded
                    && attachment.remote_url.is_some()
                    && attachment.encryption_key.is_some();

                // SECURE IN-MEMORY PLAYBACK: Content is available locally, decrypt to memory
                if content_available && attachment.status == AttachmentStatus::Ready {
                    handle_local_attachment(
                        weak,
                        ui_ctx.clone(),
                        att_id,
                        attachment_id,
                        &attachment.metadata.name,
                        attachment.metadata.size,
                        &attachment.metadata.mime_type,
                        request,
                        viewer_already_open,
                        seeded_preview,
                    );
                    return;
                }

                // SECURE DOWNLOAD: Download encrypted content to database (no disk)
                if needs_download {
                    handle_download_attachment(
                        handle,
                        weak,
                        ui_ctx.clone(),
                        attachment,
                        att_id,
                        request,
                        viewer_already_open,
                        seeded_preview,
                    );
                    return;
                }

                // No valid content source - show warning
                tracing::warn!(
                    "Attachment has no accessible content (location={:?}, status={:?})",
                    attachment.content_location,
                    attachment.status
                );
                show_attachment_error(
                    &weak,
                    request,
                    chatter_i18n::tr("Attachment is unavailable. Try again later."),
                );
            });
        });
}

/// Handle locally available attachment (decrypt and display).
///
/// NOTE: This function is called from a background thread (std::thread::spawn),
/// so we can do synchronous decryption here without blocking the UI.
fn handle_local_attachment(
    weak: slint::Weak<MainWindow>,
    ui_ctx: Arc<ChatterClient>,
    att_id: AttachmentId,
    attachment_id: SharedString,
    filename: &str,
    file_size: u64,
    mime_type: &str,
    request: u64,
    viewer_already_open: bool,
    seeded_preview: bool,
) {
    if !super::media_viewer::is_current(request) {
        return;
    }
    tracing::debug!("Attachment ready, decrypting in background thread");

    let filename = filename.to_string();
    let mime_type = mime_type.to_string();

    // OPTIMIZATION: For audio, check if already playing BEFORE decrypting
    let is_audio = mime_type.starts_with("audio/");
    if is_audio {
        let currently_playing = audio_state::get_current_playing_id();
        if currently_playing.as_deref() == Some(attachment_id.as_str()) {
            // Already playing this audio - just toggle pause (no decrypt needed!)
            toggle_audio_playback(&weak);
            return;
        }
        play_audio(
            &weak,
            &ui_ctx,
            &att_id,
            attachment_id.as_str(),
            &mime_type,
            file_size,
        );
        return;
    }

    // Avoid thumbnail -> full-res double-load on fast local decodes and avoid
    // re-decoding a thumbnail that select() already seeded onto an open viewer.
    // If a large local image takes longer than LOCAL_IMAGE_PREVIEW_GRACE_MS to
    // decrypt/decode on a fresh open, reveal the thumbnail fallback so the tap
    // stays responsive; otherwise open once directly with crisp full-res pixels.
    let is_image = FileMetadata::is_image_file(&filename, &mime_type);
    let is_gif = mime_type == "image/gif" || filename.to_lowercase().ends_with(".gif");
    let preview_cancelled = Arc::new(AtomicBool::new(false));
    if is_image && !is_gif {
        if viewer_already_open && seeded_preview {
            // Viewer is already visible with the UI-seeded thumbnail and real
            // filename/size; skip redundant SQLite/WebP preview re-decode.
        } else if !viewer_already_open {
            let cancel = preview_cancelled.clone();
            let weak_fb = weak.clone();
            let ui_ctx_fb = ui_ctx.clone();
            let att_id_fb = att_id.clone();
            let selection_fb = attachment_id.to_string();
            let filename_fb = filename.clone();
            ui_ctx.runtime_handle().spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(
                    LOCAL_IMAGE_PREVIEW_GRACE_MS,
                ))
                .await;
                if cancel.load(Ordering::Acquire) || !super::media_viewer::is_current(request) {
                    return;
                }
                if seeded_preview {
                    let _ = slint::invoke_from_event_loop(move || {
                        if cancel.load(Ordering::Acquire)
                            || !super::media_viewer::is_current(request)
                        {
                            return;
                        }
                        if let Some(w) = weak_fb.upgrade() {
                            let pane = w.global::<crate::ChatPane>();
                            if pane.get_media_viewer_attachment_id().as_str() == selection_fb
                                && !pane.get_image_viewer_visible()
                            {
                                pane.set_image_viewer_visible(true);
                            }
                        }
                    });
                } else {
                    show_image_preview(
                        &weak_fb,
                        &ui_ctx_fb,
                        &att_id_fb,
                        &selection_fb,
                        &filename_fb,
                        file_size,
                        request,
                    );
                }
            });
        } else {
            show_image_preview(
                &weak,
                &ui_ctx,
                &att_id,
                attachment_id.as_str(),
                &filename,
                file_size,
                request,
            );
        }
    }

    // OPTIMIZATION: For GIFs, try to reuse inline animation frames (avoids re-decryption)
    // INLINE_GIFS is thread-local to UI thread, so we handle GIFs entirely on UI thread
    if is_gif {
        let att_id_str = attachment_id.to_string();
        let filename_for_gif = filename.clone();
        let size_display = format_file_size(file_size);
        let weak_for_gif = weak.clone();
        let ui_ctx_for_gif = ui_ctx.clone();
        let att_id_for_gif = att_id.clone();

        // Schedule on UI thread: check inline cache, then decrypt only if needed
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(w) = weak_for_gif.upgrade() {
                if !super::media_viewer::is_current(request) {
                    return;
                }
                if w.global::<crate::ChatPane>()
                    .get_media_viewer_attachment_id()
                    .as_str()
                    != att_id_str
                {
                    return;
                }
                let weak_inner = w.as_weak();

                // First, try to reuse inline frames (instant, no decryption)
                if let Some(first_frame) =
                    crate::bin_ui::gif_state::start_viewer_from_inline(&att_id_str, &weak_inner)
                {
                    w.global::<crate::ChatPane>()
                        .set_image_viewer_source(first_frame);
                    w.global::<crate::ChatPane>()
                        .set_image_viewer_filename(filename_for_gif.into());
                    w.global::<crate::ChatPane>()
                        .set_image_viewer_size(size_display.into());
                    w.global::<crate::ChatPane>().set_image_viewer_visible(true);
                    crate::bin_ui::gif_state::resume();
                    tracing::info!("Opened GIF viewer using cached inline frames (no decrypt)");
                    return;
                }

                // No inline frames - decrypt in background and display
                tracing::debug!("No inline GIF frames cached, decrypting");
                let weak_decrypt = weak_inner.clone();
                let att_id_str_decrypt = att_id_str.clone();
                std::thread::spawn(move || {
                    match ui_ctx_for_gif.decrypt_attachment_auto(&att_id_for_gif) {
                        Ok(buffer) => {
                            let data = buffer.as_slice().to_vec();
                            let first_frame =
                                crate::bin_ui::gif_state::prepare_first_gif_frame(&data);
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(w) = weak_decrypt.upgrade() {
                                    if !super::media_viewer::is_current(request) {
                                        return;
                                    }
                                    if w.global::<crate::ChatPane>()
                                        .get_media_viewer_attachment_id()
                                        .as_str()
                                        != att_id_str_decrypt
                                    {
                                        return;
                                    }
                                    let weak_anim = w.as_weak();
                                    if let Some(first_frame) =
                                        crate::bin_ui::gif_state::start_gif_animation_and_inline(
                                            &data,
                                            &weak_anim,
                                            &att_id_str_decrypt,
                                            first_frame,
                                        )
                                    {
                                        w.global::<crate::ChatPane>()
                                            .set_image_viewer_source(first_frame);
                                        w.global::<crate::ChatPane>()
                                            .set_image_viewer_filename(filename_for_gif.into());
                                        w.global::<crate::ChatPane>()
                                            .set_image_viewer_size(size_display.into());
                                        w.global::<crate::ChatPane>()
                                            .set_image_viewer_visible(true);
                                        crate::bin_ui::gif_state::resume();
                                    }
                                }
                            });
                        }
                        Err(_) => {
                            tracing::error!("Failed to decrypt GIF");
                        }
                    }
                });
            }
        });
        return; // GIF handled entirely above
    }

    // OPTIMIZATION: For large videos, stream decrypted ranges into the player
    // instead of decrypting the whole file to memory first. Playback starts
    // without the multi-second full-decrypt wall (and without holding the whole
    // plaintext in RAM). Small videos keep the simple full-decrypt path.
    if crate::platform::video_source::use_video_ranges(
        if FileCategory::from_mime_and_filename(&mime_type, &filename) == FileCategory::Video {
            "video/unknown"
        } else {
            &mime_type
        },
        file_size,
        cfg!(target_os = "android"),
    ) {
        match ui_ctx.open_attachment_range(&att_id) {
            Ok(dec) => {
                play_video_from_range(weak, std::sync::Arc::new(dec), &filename, request);
                return;
            }
            Err(_) => {
                tracing::warn!("Streaming video open failed");
                #[cfg(target_os = "android")]
                {
                    // An unavailable/unauthenticated range source must not
                    // trigger a multi-GiB plaintext allocation on a phone.
                    crate::platform::android::media::show_video_error();
                    return;
                }
                // Desktop retains its existing full-decrypt fallback.
            }
        }
    }

    #[cfg(target_os = "android")]
    if !is_audio
        && !is_image
        && FileCategory::from_mime_and_filename(&mime_type, &filename) != FileCategory::Video
        && !FileMetadata::is_code_file(&filename, &mime_type)
        && mime_type != "application/pdf"
        && !filename.to_lowercase().ends_with(".pdf")
    {
        let revision = ui_ctx.auth_snapshot().session_revision;
        let result =
            crate::platform::android::media_export::save_attachment(&ui_ctx, &att_id, revision);
        let _ = weak.upgrade_in_event_loop(move |w| {
            if !super::media_viewer::is_current(request)
                || ui_ctx.auth_snapshot().session_revision != revision
            {
                return;
            }
            let (message, variant) = match result {
                Ok(()) => (chatter_i18n::tr("Saved to Chatter downloads"), "success"),
                Err(error) => (error, "error"),
            };
            w.set_toast_message(message.into());
            w.set_toast_variant(variant.into());
            w.set_toast_visible(true);
        });
        return;
    }

    // Preview allocation is bounded by the authenticated reader's actual
    // plaintext length, not the peer-supplied display metadata.
    let preview_limit = if FileMetadata::is_code_file(&filename, &mime_type) {
        Some(4 * 1024 * 1024usize)
    } else if mime_type == "application/pdf" || filename.to_lowercase().ends_with(".pdf") {
        Some(32 * 1024 * 1024usize)
    } else {
        None
    };
    if let Some(limit) = preview_limit {
        let revision = ui_ctx.auth_snapshot().session_revision;
        let reader = match ui_ctx.open_attachment_range(&att_id) {
            Ok(reader) => reader,
            Err(_) => {
                tracing::warn!("Authenticated preview source unavailable");
                let _ = weak.upgrade_in_event_loop(move |w| {
                    if !super::media_viewer::is_current(request) {
                        return;
                    }
                    w.set_toast_message(chatter_i18n::tr("Unable to open attachment").into());
                    w.set_toast_variant("error".into());
                    w.set_toast_visible(true);
                });
                return;
            }
        };
        if reader.plaintext_size() > limit {
            let result = super::media_viewer::export(&ui_ctx, &att_id, false);
            let _ = weak.upgrade_in_event_loop(move |w| {
                if !super::media_viewer::is_current(request)
                    || ui_ctx.auth_snapshot().session_revision != revision
                {
                    return;
                }
                let (message, variant) = match result {
                    Ok(message) => (
                        chatter_i18n::trf("Too large to preview. {}", &[&message]),
                        "success",
                    ),
                    Err(error) => (
                        chatter_i18n::trf("Too large to preview. {}", &[&error]),
                        "error",
                    ),
                };
                w.set_toast_message(message.into());
                w.set_toast_variant(variant.into());
                w.set_toast_visible(true);
            });
            return;
        }
        let buffer =
            chatter_core::prelude::SecureBuffer::new(reader.read_range(0, reader.plaintext_size()));
        if buffer.as_slice().len() != reader.plaintext_size()
            || ui_ctx.auth_snapshot().session_revision != revision
            || !super::media_viewer::is_current(request)
        {
            return;
        }
        display_decrypted_content(
            ui_ctx.runtime_handle(),
            weak,
            ui_ctx.clone(),
            buffer,
            attachment_id.as_str(),
            &filename,
            file_size,
            &mime_type,
            request,
            None,
        );
        return;
    }

    // Decrypt synchronously (we're already in a background thread)
    let secure_buffer = match ui_ctx.decrypt_attachment_auto(&att_id) {
        Ok(buffer) => buffer,
        Err(_) => {
            preview_cancelled.store(true, Ordering::Release);
            tracing::error!("Failed to decrypt attachment");
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(w) = weak.upgrade() {
                    if !super::media_viewer::is_current(request) {
                        return;
                    }
                    w.global::<crate::ChatPane>()
                        .set_image_viewer_visible(false);
                }
            });
            return;
        }
    };

    display_decrypted_content(
        ui_ctx.runtime_handle(),
        weak,
        ui_ctx.clone(),
        secure_buffer,
        &attachment_id.to_string(),
        &filename,
        file_size,
        &mime_type,
        request,
        Some(preview_cancelled),
    );
}

/// Toggle audio playback (pause/resume).
pub(super) fn toggle_audio_playback(weak: &slint::Weak<MainWindow>) {
    let player_arc = audio_state::get_audio_player();
    if let Ok(mut player_guard) = player_arc.lock() {
        if let Some(ref mut player) = *player_guard {
            if player.is_paused() {
                if let Err(e) = player.play() {
                    tracing::error!("Failed to resume audio: {}", e);
                } else {
                    audio_state::set_resumed();
                    let weak_for_resume = weak.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(w) = weak_for_resume.upgrade() {
                            w.global::<crate::ChatPane>().set_is_media_playing(true);
                        }
                    });
                }
            } else {
                player.pause();
                audio_state::set_paused();
                let weak_for_pause = weak.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(w) = weak_for_pause.upgrade() {
                        w.global::<crate::ChatPane>().set_is_media_playing(false);
                    }
                });
            }
        }
    }
}

/// Show image preview (thumbnail) while loading full image.
fn show_image_preview(
    weak: &slint::Weak<MainWindow>,
    ui_ctx: &Arc<ChatterClient>,
    att_id: &AttachmentId,
    selection_id: &str,
    filename: &str,
    file_size: u64,
    request: u64,
) {
    let weak_loading = weak.clone();
    let expected_selection = selection_id.to_owned();
    let preview_filename = filename.to_string();
    let preview_size = format_file_size(file_size);

    // Get preview from service layer (fast, sync)
    let preview_data = ui_ctx.get_attachment_preview_image(att_id);

    let _ = slint::invoke_from_event_loop(move || {
        if let Some(w) = weak_loading.upgrade() {
            if !super::media_viewer::is_current(request) {
                return;
            }
            if w.global::<crate::ChatPane>()
                .get_media_viewer_attachment_id()
                .as_str()
                != expected_selection
            {
                return;
            }
            if let Some((rgba, width, height)) = preview_data {
                // Show thumbnail preview immediately
                w.global::<crate::ChatPane>().set_image_viewer_source(
                    crate::bin_ui::slint_conversions::rgba_to_slint_image(&rgba, width, height),
                );
                w.global::<crate::ChatPane>().set_image_viewer_filename(
                    chatter_i18n::trf("{} (loading...)", &[&preview_filename]).into(),
                );
                w.global::<crate::ChatPane>()
                    .set_image_viewer_size(preview_size.into());
            } else {
                // No preview available
                w.global::<crate::ChatPane>()
                    .set_image_viewer_filename(chatter_i18n::tr("Loading...").into());
                w.global::<crate::ChatPane>()
                    .set_image_viewer_size(chatter_i18n::tr("Decrypting...").into());
            }
            w.global::<crate::ChatPane>().set_image_viewer_visible(true);
        }
    });
}

/// Display decrypted content based on file type.
fn display_decrypted_content(
    handle: &tokio::runtime::Handle,
    weak: slint::Weak<MainWindow>,
    ui_ctx: Arc<ChatterClient>,
    secure_buffer: chatter_core::prelude::SecureBuffer,
    attachment_id: &str,
    filename: &str,
    file_size: u64,
    mime_type: &str,
    request: u64,
    preview_cancelled: Option<Arc<AtomicBool>>,
) {
    if !super::media_viewer::is_current(request) {
        return;
    }
    let is_image = FileMetadata::is_image_file(filename, mime_type);
    let is_video = FileCategory::from_mime_and_filename(mime_type, filename) == FileCategory::Video;
    let is_code = FileMetadata::is_code_file(filename, mime_type);
    let is_pdf = mime_type == "application/pdf" || filename.to_lowercase().ends_with(".pdf");

    if is_image {
        display_image_from_buffer(
            weak,
            ui_ctx,
            secure_buffer,
            attachment_id,
            filename,
            file_size,
            request,
            preview_cancelled,
        );
    } else if is_video {
        play_video_from_buffer(weak, secure_buffer, filename, request);
    } else if is_code {
        display_code_from_buffer(weak, secure_buffer, filename, request);
    } else if is_pdf {
        display_pdf_from_buffer(weak, secure_buffer, filename, request);
    } else {
        // For other files, show Save As dialog. Spawned, never blocked on:
        // this runs both on a plain thread and inside a runtime task, and
        // `block_on` in the latter panics.
        #[cfg(not(target_os = "android"))]
        handle.spawn(save_file_from_buffer(
            weak,
            secure_buffer,
            filename.to_string(),
        ));
        #[cfg(target_os = "android")]
        {
            // Android generic files are exported from authenticated ranges
            // before decryption; refuse a bypass of that session-guarded path.
            let _ = (secure_buffer, filename);
            let _ = weak.upgrade_in_event_loop(move |w| {
                if !super::media_viewer::is_current(request) {
                    return;
                }
                w.set_toast_message(
                    chatter_i18n::tr("Unable to save attachment. Reopen it and try again.").into(),
                );
                w.set_toast_variant("error".into());
                w.set_toast_visible(true);
            });
            let _ = handle;
        }
    }
}

/// Load and start an audio attachment whose content is on this device.
/// `false` when it could not be played. Worker thread: decrypts.
fn play_audio(
    weak: &slint::Weak<MainWindow>,
    ui_ctx: &ChatterClient,
    att_id: &AttachmentId,
    attachment_id: &str,
    mime_type: &str,
    file_size: u64,
) -> bool {
    // rodio's decoder is Read+Seek, so a large track pulls decrypted ranges
    // on demand instead of being held in RAM whole.
    const AUDIO_STREAM_THRESHOLD: u64 = 4 * 1024 * 1024; // 4MB
    let range = (file_size >= AUDIO_STREAM_THRESHOLD)
        .then(|| ui_ctx.open_attachment_range(att_id))
        .and_then(|opened| {
            opened
                .map_err(|_| {
                    tracing::warn!("Streaming audio open failed, falling back to full decrypt")
                })
                .ok()
        });
    let memory = match range {
        Some(_) => None,
        None => match ui_ctx.decrypt_attachment_auto(att_id) {
            Ok(buffer) => Some(buffer),
            Err(_) => {
                tracing::error!("Failed to decrypt audio");
                return false;
            }
        },
    };

    let Ok(mut player_guard) = audio_state::get_audio_player().lock() else {
        tracing::error!("Failed to lock audio player");
        return false;
    };
    let Some(player) = player_guard.as_mut() else {
        tracing::error!("Audio player not initialized");
        return false;
    };
    let loaded = match (range, memory) {
        (Some(dec), _) => player.load_from_range(Arc::new(dec), Some(mime_type.to_string())),
        (None, Some(buffer)) => player.load_from_memory(buffer.as_slice().to_vec()),
        (None, None) => return false,
    };
    let duration = match loaded {
        Ok(duration) => duration,
        Err(e) => {
            tracing::error!("Failed to load audio: {}", e);
            return false;
        }
    };
    if let Err(e) = player.play() {
        tracing::error!("Failed to play audio: {}", e);
        return false;
    }
    audio_state::set_playing_with_duration(attachment_id, duration);
    drop(player_guard);
    // Not tied to the viewer request: the audio is already playing, and
    // playback outlives both the viewer and the conversation.
    super::mini_player::started(weak.clone(), attachment_id);
    true
}

/// Play the track the queue advanced to, fetching it first when it has not
/// been downloaded. Bypasses the media viewer: the user did not open anything.
pub(super) fn play_queued_audio(
    weak: slint::Weak<MainWindow>,
    ui_ctx: Arc<ChatterClient>,
    att_id: AttachmentId,
) {
    std::thread::spawn(move || {
        let still_queued = || {
            ui_ctx
                .now_playing()
                .is_some_and(|track| track.attachment_id == att_id)
        };
        let play = || {
            let mut attachment = ui_ctx.get_attachment(&att_id)?;
            if attachment.content_location == ContentLocation::NotDownloaded {
                ui_ctx
                    .runtime_handle()
                    .block_on(ui_ctx.download_attachment_to_filesystem(&att_id))
                    .map_err(|_| tracing::warn!("Queued audio download failed"))
                    .ok()?;
                attachment = ui_ctx.get_attachment(&att_id)?;
            }
            // Something else was started, or the player closed, meanwhile.
            if !still_queued() {
                return Some(true);
            }
            Some(
                attachment.content_location == ContentLocation::OnFilesystem
                    && play_audio(
                        &weak,
                        &ui_ctx,
                        &att_id,
                        &att_id.to_string(),
                        &attachment.metadata.mime_type,
                        attachment.metadata.size,
                    ),
            )
        };
        if !play().unwrap_or(false) && still_queued() {
            let _ = weak.upgrade_in_event_loop(|w| super::mini_player::stop(&w));
        }
    });
}

/// Display image from decrypted buffer.
fn display_image_from_buffer(
    weak: slint::Weak<MainWindow>,
    ui_ctx: Arc<ChatterClient>,
    secure_buffer: chatter_core::prelude::SecureBuffer,
    attachment_id: &str,
    filename: &str,
    file_size: u64,
    request: u64,
    preview_cancelled: Option<Arc<AtomicBool>>,
) {
    if !super::media_viewer::is_current(request) {
        if let Some(cancel) = &preview_cancelled {
            cancel.store(true, Ordering::Release);
        }
        return;
    }
    let data = secure_buffer.as_slice();
    let filename_for_ui = filename.to_string();
    let size_display = format_file_size(file_size);
    let att_id_for_inline = attachment_id.to_string();

    // Check if it's a GIF first (quick header check)
    let is_gif = data.len() >= 6 && (&data[0..6] == b"GIF89a" || &data[0..6] == b"GIF87a");

    tracing::info!(
        is_gif = is_gif,
        data_len = data.len(),
        "CLICK: display_image_from_buffer called"
    );

    if is_gif {
        if let Some(cancel) = &preview_cancelled {
            cancel.store(true, Ordering::Release);
        }
        let data = data.to_vec();
        let first_frame = crate::bin_ui::gif_state::prepare_first_gif_frame(&data);
        // GIF: Handle on UI thread
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(w) = weak.upgrade() {
                if !super::media_viewer::is_current(request) {
                    return;
                }
                if w.global::<crate::ChatPane>()
                    .get_media_viewer_attachment_id()
                    .as_str()
                    != att_id_for_inline
                {
                    return;
                }
                let weak_for_gif = w.as_weak();
                tracing::info!("CLICK: Calling start_gif_animation_and_inline");
                if let Some(first_frame) = crate::bin_ui::gif_state::start_gif_animation_and_inline(
                    &data,
                    &weak_for_gif,
                    &att_id_for_inline,
                    first_frame,
                ) {
                    tracing::info!("CLICK: Got first frame, setting viewer source");
                    w.global::<crate::ChatPane>()
                        .set_image_viewer_source(first_frame);
                    w.global::<crate::ChatPane>()
                        .set_image_viewer_filename(filename_for_ui.into());
                    w.global::<crate::ChatPane>()
                        .set_image_viewer_size(size_display.into());
                    w.global::<crate::ChatPane>().set_image_viewer_visible(true);
                    crate::bin_ui::gif_state::resume();
                    tracing::info!("Opened animated GIF in viewer");
                } else {
                    tracing::warn!(
                        "CLICK: start_gif_animation_and_inline returned None, trying static"
                    );
                    // Not animated, decode as bounded static image
                    match decode_static_image_for_viewer(&data) {
                        Ok((rgba, width, height)) => {
                            let img = crate::bin_ui::slint_conversions::rgba_to_slint_image(
                                &rgba, width, height,
                            );
                            w.global::<crate::ChatPane>().set_image_viewer_source(img);
                            w.global::<crate::ChatPane>()
                                .set_image_viewer_filename(filename_for_ui.into());
                            w.global::<crate::ChatPane>()
                                .set_image_viewer_size(size_display.into());
                            w.global::<crate::ChatPane>().set_image_viewer_visible(true);
                            tracing::info!("CLICK: Loaded GIF as static image");
                        }
                        Err(e) => tracing::error!("Failed to load GIF as static: {:?}", e),
                    }
                }
            }
        });
    } else {
        // Static image: decode synchronously (already on a background thread).
        let t0 = std::time::Instant::now();
        match decode_static_image_for_viewer(data) {
            Ok((rgba_data, width, height)) => {
                if let Some(cancel) = &preview_cancelled {
                    cancel.store(true, Ordering::Release);
                }
                let mb = rgba_data.len() as f64 / (1024.0 * 1024.0);
                let decode_ms = t0.elapsed();
                tracing::info!(
                    "IMG TIMING decode={:?} {}x{} rgba={:.1}MB",
                    decode_ms,
                    width,
                    height,
                    mb
                );

                let queued = std::time::Instant::now();
                let ui_ctx_prefetch = ui_ctx.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    let invoke_latency = queued.elapsed();
                    if let Some(w) = weak.upgrade() {
                        if !super::media_viewer::is_current(request) {
                            return;
                        }
                        if w.global::<crate::ChatPane>()
                            .get_media_viewer_attachment_id()
                            .as_str()
                            != att_id_for_inline
                        {
                            return;
                        }
                        let clone_start = std::time::Instant::now();
                        let img = crate::bin_ui::slint_conversions::rgba_to_slint_image(
                            &rgba_data, width, height,
                        );
                        let clone_ms = clone_start.elapsed();
                        let filename: slint::SharedString = filename_for_ui.into();
                        let size: slint::SharedString = size_display.into();
                        w.global::<crate::ChatPane>()
                            .set_image_viewer_source(img.clone());
                        w.global::<crate::ChatPane>()
                            .set_image_viewer_filename(filename.clone());
                        w.global::<crate::ChatPane>()
                            .set_image_viewer_size(size.clone());
                        w.global::<crate::ChatPane>().set_image_viewer_visible(true);
                        // Cache the decoded full image so paging back to it skips
                        // the decrypt/decode and never flashes (see viewer_image_cache).
                        super::viewer_image_cache::put(&att_id_for_inline, img, filename, size);
                        prefetch_neighbors(&w, &ui_ctx_prefetch, &att_id_for_inline, request);
                        tracing::info!(
                            "IMG TIMING invoke_latency={:?} clone+setsource={:?} total={:?} — Opened image in viewer",
                            invoke_latency,
                            clone_ms,
                            t0.elapsed()
                        );
                    }
                });
            }
            Err(e) => {
                if let Some(cancel) = &preview_cancelled {
                    cancel.store(true, Ordering::Release);
                }
                tracing::error!("Failed to load image from memory: {:?}", e);
                // Never leave the viewer on "Decrypting..." forever.
                show_attachment_error(&weak, request, chatter_i18n::tr("Image can't be opened"));
                let weak = weak.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(w) = weak.upgrade() {
                        if super::media_viewer::is_current(request) {
                            w.global::<crate::ChatPane>()
                                .set_image_viewer_visible(false);
                        }
                    }
                });
            }
        }
    }
}

#[cfg(target_os = "android")]
fn play_video_from_buffer(
    _weak: slint::Weak<MainWindow>,
    buffer: chatter_core::prelude::SecureBuffer,
    filename: &str,
    request: u64,
) {
    if !super::media_viewer::is_current(request) {
        return;
    }
    if crate::platform::android::media::play_video_guarded(
        crate::platform::video_source::VideoSource::Memory(buffer),
        filename,
        request,
    )
    .is_err()
    {
        tracing::warn!("Native video launch failed");
        crate::platform::android::media::show_video_error();
    }
}

#[cfg(target_os = "android")]
fn play_video_from_range(
    _weak: slint::Weak<MainWindow>,
    dec: std::sync::Arc<chatter_core::media::CbcRangeDecryptor>,
    filename: &str,
    request: u64,
) {
    if !super::media_viewer::is_current(request) {
        return;
    }
    if crate::platform::android::media::play_video_guarded(
        crate::platform::video_source::VideoSource::Range(dec),
        filename,
        request,
    )
    .is_err()
    {
        tracing::warn!("Native video launch failed");
        crate::platform::android::media::show_video_error();
    }
}

/// Play video from decrypted buffer.
#[cfg(not(target_os = "android"))]
fn play_video_from_buffer(
    weak: slint::Weak<MainWindow>,
    secure_buffer: chatter_core::prelude::SecureBuffer,
    filename: &str,
    request: u64,
) {
    if !super::media_viewer::is_current(request) {
        return;
    }
    let data = secure_buffer.as_slice().to_vec();
    let filename_for_video = filename.to_string();

    video_state::start_video_from_memory_guarded_async(
        data,
        filename_for_video.clone(),
        move || super::media_viewer::is_current(request),
        move |result| match result {
            Ok((_, duration_str)) => {
                let filename_for_ui = filename_for_video.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(w) = weak.upgrade() {
                        if !super::media_viewer::is_current(request) {
                            return;
                        }
                        w.global::<crate::ChatPane>()
                            .set_video_player_filename(filename_for_ui.into());
                        w.global::<crate::ChatPane>()
                            .set_video_player_duration(duration_str.into());
                        w.global::<crate::ChatPane>()
                            .set_video_player_elapsed("0:00".into());
                        w.global::<crate::ChatPane>().set_video_player_progress(0.0);
                        w.global::<crate::ChatPane>()
                            .set_video_player_is_playing(true);
                        w.global::<crate::ChatPane>().set_video_player_volume(1.0);
                        w.global::<crate::ChatPane>()
                            .set_image_viewer_visible(false);
                        w.global::<crate::ChatPane>().set_video_player_visible(true);
                        start_video_progress_timer(&w);
                        tracing::info!("Started video from memory");
                    }
                });
            }
            Err(e) => {
                tracing::error!("Failed to start video from memory: {}", e);
            }
        },
    );
}

/// Play a large video by streaming decrypted ranges on demand.
///
/// No full decrypt-to-memory: the GL pipeline pulls plaintext ranges from
/// `dec` as it needs them (see `video_state::start_video_from_range_async`).
#[cfg(not(target_os = "android"))]
fn play_video_from_range(
    weak: slint::Weak<MainWindow>,
    dec: std::sync::Arc<chatter_core::media::CbcRangeDecryptor>,
    filename: &str,
    request: u64,
) {
    if !super::media_viewer::is_current(request) {
        return;
    }
    let filename_for_video = filename.to_string();

    video_state::start_video_from_range_guarded_async(
        dec,
        filename_for_video.clone(),
        move || super::media_viewer::is_current(request),
        move |result| match result {
            Ok((_, duration_str)) => {
                let filename_for_ui = filename_for_video.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(w) = weak.upgrade() {
                        if !super::media_viewer::is_current(request) {
                            return;
                        }
                        w.global::<crate::ChatPane>()
                            .set_video_player_filename(filename_for_ui.into());
                        w.global::<crate::ChatPane>()
                            .set_video_player_duration(duration_str.into());
                        w.global::<crate::ChatPane>()
                            .set_video_player_elapsed("0:00".into());
                        w.global::<crate::ChatPane>().set_video_player_progress(0.0);
                        w.global::<crate::ChatPane>()
                            .set_video_player_is_playing(true);
                        w.global::<crate::ChatPane>().set_video_player_volume(1.0);
                        w.global::<crate::ChatPane>()
                            .set_image_viewer_visible(false);
                        w.global::<crate::ChatPane>().set_video_player_visible(true);
                        start_video_progress_timer(&w);
                        tracing::info!("Started streaming video");
                    }
                });
            }
            Err(e) => {
                tracing::error!("Failed to start streaming video: {}", e);
            }
        },
    );
}

/// Display code file from decrypted buffer as plain text.
///
/// Syntax-highlighted rendering (previously via `slint-code-view`) has been
/// removed; the preview panel shows the file name, line count and plain text.
fn display_code_from_buffer(
    weak: slint::Weak<MainWindow>,
    secure_buffer: chatter_core::prelude::SecureBuffer,
    filename: &str,
    request: u64,
) {
    let data = secure_buffer.as_slice().to_vec();
    let text = String::from_utf8_lossy(&data).to_string();
    let filename_for_ui = filename.to_string();
    let filename_for_state = filename.to_string();

    // Install content only after validating the viewer request on the UI thread.
    let line_count = text.lines().count() as i32;

    let _ = slint::invoke_from_event_loop(move || {
        if let Some(w) = weak.upgrade() {
            if !super::media_viewer::is_current(request) {
                return;
            }
            preview_state::clear_code_preview();
            preview_state::set_code_preview_content(filename_for_state, data);
            w.global::<crate::ChatPane>()
                .set_code_preview_filename(filename_for_ui.into());
            w.global::<crate::ChatPane>()
                .set_code_preview_language("".into());
            w.global::<crate::ChatPane>()
                .set_code_preview_line_count(line_count);
            w.global::<crate::ChatPane>()
                .set_code_preview_plain_text(text.into());
            w.global::<crate::ChatPane>().set_code_preview_visible(true);
        }
    });
}

/// Display PDF from decrypted buffer.
fn display_pdf_from_buffer(
    weak: slint::Weak<MainWindow>,
    secure_buffer: chatter_core::prelude::SecureBuffer,
    filename: &str,
    request: u64,
) {
    let mut data = zeroize::Zeroizing::new(secure_buffer.as_slice().to_vec());
    let filename_for_ui = filename.to_string();
    let filename_for_state = filename.to_string();
    #[cfg(feature = "desktop")]
    let data_for_render = data.to_vec();
    #[cfg(target_os = "android")]
    let data_for_render = zeroize::Zeroizing::new(data.to_vec());

    // Install content only after validating the viewer request on the UI thread.
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(w) = weak.upgrade() {
            if !super::media_viewer::is_current(request) {
                return;
            }
            preview_state::clear_pdf_preview();
            preview_state::set_pdf_preview_content(filename_for_state, std::mem::take(&mut *data));
            w.global::<crate::ChatPane>()
                .set_pdf_preview_filename(filename_for_ui.into());
            w.global::<crate::ChatPane>().set_pdf_preview_page_count(0);
            w.global::<crate::ChatPane>()
                .set_pdf_preview_error("".into());
            w.global::<crate::ChatPane>().set_pdf_preview_visible(true);

            // Android renders on a worker; desktop uses pdfium-render.
            #[cfg(any(feature = "desktop", target_os = "android"))]
            super::pdf_preview::render_pdf_preview(&w, &data_for_render);
            #[cfg(all(not(feature = "desktop"), not(target_os = "android")))]
            super::pdf_preview::render_pdf_preview(&w, &[]);

            tracing::info!("Opened PDF preview");
        }
    });
}

/// Save file to user-selected location.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
async fn save_file_from_buffer(
    weak: slint::Weak<MainWindow>,
    secure_buffer: chatter_core::prelude::SecureBuffer,
    filename_for_save: String,
) {
    let data = secure_buffer.as_slice().to_vec();

    let config = FilePickerConfig::new()
        .with_title(chatter_i18n::tr("Save attachment as"))
        .with_default_path(
            dirs::download_dir()
                .unwrap_or_else(|| std::path::PathBuf::from("/tmp"))
                .join(super::media_viewer::export_basename(&filename_for_save)),
        );

    let destination =
        crate::bin_ui::ui_helpers::picker_or_cancel(&weak, FilePicker::save_file(config).await);

    if let Some(destination) = destination {
        match super::media_viewer::save_export(&destination, &data) {
            Ok(destination) => {
                tracing::info!("Exported attachment");
                let opener = ExternalOpener;
                if opener.reveal_in_folder(&destination).is_err() {
                    tracing::warn!("Could not show exported file");
                }
            }
            Err(_) => {
                tracing::error!("Failed to save attachment");
            }
        }
    } else {
        tracing::debug!("Save As dialog cancelled");
    }
}

#[cfg(target_os = "ios")]
async fn save_file_from_buffer(
    _weak: slint::Weak<MainWindow>,
    _secure_buffer: chatter_core::prelude::SecureBuffer,
    _filename: String,
) {
    tracing::warn!("Save file not supported on mobile");
}

/// Warm the viewer LRU with adjacent local static images (next, then previous)
/// so swiping through an album lands on decoded full-res pixels with no reload.
/// Stops immediately if the user navigates away or closes the viewer.
fn prefetch_neighbors(w: &MainWindow, ui_ctx: &Arc<ChatterClient>, current_id: &str, request: u64) {
    let to_prefetch: Vec<String> = super::media_viewer::neighbors(current_id)
        .into_iter()
        .filter(|id| !super::viewer_image_cache::contains(id))
        .collect();
    if to_prefetch.is_empty() {
        return;
    }
    let ui_ctx = ui_ctx.clone();
    let weak = w.as_weak();
    std::thread::spawn(move || {
        for neighbor_id in to_prefetch {
            if !super::media_viewer::is_current(request) {
                return;
            }
            let parsed_id: AttachmentId = neighbor_id
                .parse()
                .unwrap_or_else(|_| AttachmentId::from_cdn_key(&neighbor_id));
            let Some(att) = ui_ctx.get_attachment(&parsed_id) else {
                continue;
            };
            if att.content_location != ContentLocation::OnFilesystem
                || att.status != AttachmentStatus::Ready
            {
                continue;
            }
            let is_image = FileMetadata::is_image_file(&att.metadata.name, &att.metadata.mime_type);
            let is_gif = att.metadata.mime_type == "image/gif"
                || att.metadata.name.to_lowercase().ends_with(".gif");
            if !is_image || is_gif {
                continue;
            }
            let Ok(buffer) = ui_ctx.decrypt_attachment_auto(&parsed_id) else {
                continue;
            };
            if !super::media_viewer::is_current(request) {
                return;
            }
            let data = buffer.as_slice();
            if data.len() >= 6 && (&data[0..6] == b"GIF89a" || &data[0..6] == b"GIF87a") {
                continue;
            }
            let Ok((rgba_data, width, height)) = decode_static_image_for_viewer(data) else {
                continue;
            };
            let name_for_ui = att.metadata.name.clone();
            let size_for_ui = format_file_size(att.metadata.size);
            let weak_ui = weak.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(w) = weak_ui.upgrade() {
                    if !super::media_viewer::is_current(request) {
                        return;
                    }
                    let img = crate::bin_ui::slint_conversions::rgba_to_slint_image(
                        &rgba_data, width, height,
                    );
                    if super::viewer_image_cache::put_if_visible(
                        &w,
                        &neighbor_id,
                        img.clone(),
                        name_for_ui.into(),
                        size_for_ui.into(),
                    ) {
                        super::media_viewer::refresh_neighbor_preview(&w, &neighbor_id, img);
                    }
                }
            });
        }
    });
}

/// Handle attachment that needs to be downloaded first.
fn handle_download_attachment(
    handle: tokio::runtime::Handle,
    weak: slint::Weak<MainWindow>,
    ui_ctx: Arc<ChatterClient>,
    attachment: chatter_core::domain::attachment::Attachment,
    att_id: AttachmentId,
    request: u64,
    viewer_already_open: bool,
    seeded_preview: bool,
) {
    // Atomically register an active in-memory transfer; drop guard cleans up on
    // completion, cancellation, or panic.
    let Some(download_guard) = ActiveDownloadGuard::try_acquire(att_id) else {
        tracing::debug!("Attachment download already active in memory; skipping duplicate spawn");
        return;
    };

    // Mark as downloading immediately to prevent duplicate downloads
    let mut att_to_update = attachment.clone();
    att_to_update.status = AttachmentStatus::Downloading;
    if ui_ctx.update_attachment(&att_to_update).is_err() {
        tracing::warn!("Failed to mark attachment as downloading");
    }

    let file_name = attachment.metadata.name.clone();
    let mime_type = attachment.metadata.mime_type.clone();
    let file_size = attachment.metadata.size;
    let att_id_str = att_id.to_string();

    tracing::info!("Downloading encrypted attachment");

    // Update UI to show downloading state
    let weak_for_ui = weak.clone();
    let att_id_for_ui = att_id_str.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(window) = weak_for_ui.upgrade() {
            update_attachment_transfer_status(&window, &att_id_for_ui, true, false, 0.0, false);
        }
    });

    // Spawn async download task using provided runtime handle
    let weak_for_completion = weak.clone();
    let att_id_str_for_task = att_id_str.clone();
    let ui_ctx_for_task = ui_ctx.clone();

    handle.spawn(async move {
        let _download_guard = download_guard;
        match ui_ctx_for_task
            .download_attachment_to_filesystem(&att_id)
            .await
        {
            Ok(()) => {
                tracing::info!("Encrypted attachment download complete");

                // Update UI to clear downloading state
                let weak_for_done = weak_for_completion.clone();
                let att_id_for_done = att_id_str_for_task.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(window) = weak_for_done.upgrade() {
                        update_attachment_transfer_status(
                            &window,
                            &att_id_for_done,
                            false,
                            false,
                            1.0,
                            false,
                        );
                    }
                });

                // Reuse the authenticated range path for downloaded videos;
                // do not allocate a second whole-file plaintext buffer.
                if crate::platform::video_source::use_video_ranges(
                    if FileCategory::from_mime_and_filename(&mime_type, &file_name)
                        == FileCategory::Video
                    {
                        "video/unknown"
                    } else {
                        &mime_type
                    },
                    file_size,
                    cfg!(target_os = "android"),
                ) {
                    handle_local_attachment(
                        weak,
                        ui_ctx_for_task.clone(),
                        att_id,
                        att_id_str.into(),
                        &file_name,
                        file_size,
                        &mime_type,
                        request,
                        viewer_already_open,
                        seeded_preview,
                    );
                    return;
                }

                #[cfg(target_os = "android")]
                if !mime_type.starts_with("audio/")
                    && !FileMetadata::is_image_file(&file_name, &mime_type)
                    && FileCategory::from_mime_and_filename(&mime_type, &file_name)
                        != FileCategory::Video
                    && !FileMetadata::is_code_file(&file_name, &mime_type)
                    && mime_type != "application/pdf"
                    && !file_name.to_lowercase().ends_with(".pdf")
                {
                    handle_local_attachment(
                        weak,
                        ui_ctx_for_task.clone(),
                        att_id,
                        att_id_str.into(),
                        &file_name,
                        file_size,
                        &mime_type,
                        request,
                        viewer_already_open,
                        seeded_preview,
                    );
                    return;
                }

                // Reuse local classification so downloaded PDF/code paths
                // enforce the same authenticated preview bound.
                handle_local_attachment(
                    weak,
                    ui_ctx_for_task.clone(),
                    att_id,
                    att_id_str.into(),
                    &file_name,
                    file_size,
                    &mime_type,
                    request,
                    viewer_already_open,
                    seeded_preview,
                );
            }
            Err(_) => {
                // Download errors may include the attachment ID or URL.
                tracing::error!("Encrypted attachment download failed");

                // Mark as failed so it can be retried
                if let Some(mut att) = ui_ctx_for_task.get_attachment(&att_id) {
                    att.status = AttachmentStatus::Failed;
                    let _ = ui_ctx_for_task.update_attachment(&att);
                }

                // Update UI to clear downloading state
                let att_id_for_ui = att_id_str_for_task.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(window) = weak_for_completion.upgrade() {
                        update_attachment_transfer_status(
                            &window,
                            &att_id_for_ui,
                            false,
                            false,
                            0.0,
                            true,
                        );
                        if super::media_viewer::is_current(request) {
                            window.set_toast_message(
                                chatter_i18n::tr("Download failed. Tap the attachment to retry.")
                                    .into(),
                            );
                            window.set_toast_variant("error".into());
                            window.set_toast_visible(true);
                        }
                    }
                });
            }
        }
    });
}
