//! GIF picker for the composer.
//!
//! Two models feed the drawer: `composer-gif-picker-recent` (the signed-in
//! account's sent GIFs, local, shown at once) and
//! `composer-gif-picker-results` (trending, or a search). Previews load per
//! tile; a tile stays unselectable until its preview is on screen, and a
//! preview that cannot be fetched is marked failed rather than left blank.

use std::rc::Rc;
use std::sync::Arc;

use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};

use chatter_core::client::{ChatterClient, ComposerSend};
use chatter_core::domain::ids::AttachmentId;
use chatter_core::state::{ActiveConversation, PendingAttachment};
use chatter_core::ui::picker_history::RecentGif;

use crate::{GifData, MainWindow};

pub(crate) fn wire_gif_clicked(window: &MainWindow, ui_ctx: &Arc<ChatterClient>) {
    window.on_composer_gif_closed(crate::bin_ui::gif_state::clear_picker_gifs);
    let weak_window = window.as_weak();
    let ui_ctx = ui_ctx.clone();

    // The drawer's GIFs tab. The query it kept is re-run, not cleared: a
    // tab switch must not throw away what was typed (an empty query shows
    // Recent and Trending).
    window.global::<crate::ChatPane>().on_gif_clicked(move || {
        let weak = weak_window.clone();
        let ui_ctx = ui_ctx.clone();
        tracing::debug!("GIF picker clicked");

        let _ = slint::invoke_from_event_loop(move || {
            if let Some(w) = weak.upgrade() {
                if w.global::<crate::ChatPane>()
                    .get_composer_gif_picker_visible()
                {
                    let query = w
                        .global::<crate::ChatPane>()
                        .get_composer_gif_picker_search()
                        .to_string();
                    request_gifs(&w, &ui_ctx, query);
                } else {
                    // Stop animations when picker is hidden
                    crate::bin_ui::gif_state::clear_picker_gifs();
                }
            }
        });
    });
}

pub(crate) fn wire_gif_search(window: &MainWindow, ui_ctx: &Arc<ChatterClient>) {
    let weak_window = window.as_weak();
    let ui_ctx = ui_ctx.clone();

    window
        .global::<crate::ChatPane>()
        .on_composer_gif_search_changed(move |query: SharedString| {
            tracing::debug!("GIF search requested");
            let Some(w) = weak_window.upgrade() else {
                return;
            };
            request_gifs(&w, &ui_ctx, query.to_string());
        });
}

/// One request for `query`: an empty query shows the account's recent GIFs
/// at once and asks for trending; anything else is a search. A new
/// generation retires every earlier completion.
fn request_gifs(w: &MainWindow, ui_ctx: &Arc<ChatterClient>, query: String) {
    // Allocate here, before launching the request, rather than relying on a
    // deferred Slint visibility change handler.
    w.set_composer_gif_generation(w.get_composer_gif_generation() + 1);
    let generation = w.get_composer_gif_generation();
    let session = ui_ctx.auth_snapshot().session_revision;
    let conversation = ui_ctx.active_conversation();
    w.global::<crate::ChatPane>()
        .set_composer_gif_picker_loading(true);
    w.global::<crate::ChatPane>()
        .set_composer_gif_picker_failed(false);
    crate::bin_ui::gif_state::clear_picker_gifs();

    // Recents are local and never depend on the provider answering. They are
    // read for the account signed in now and published only while it still
    // is: core returns nothing for a stale scope, and a scope that went stale
    // between that read and this publish publishes no history either.
    let scope = ui_ctx.picker_history_scope();
    let mut recent: Vec<RawGifData> = match scope {
        Some(scope) if query.is_empty() => ui_ctx
            .recent_gifs(scope)
            .into_iter()
            .map(|g| (g.id, g.preview_url, g.url, g.width, g.height))
            .collect(),
        _ => Vec::new(),
    };
    if !scope.is_some_and(|scope| ui_ctx.picker_scope_is_current(scope)) {
        recent.clear();
    }
    w.global::<crate::ChatPane>()
        .set_composer_gif_picker_recent(rows_model(&recent));
    spawn_previews(
        &recent,
        w.as_weak(),
        ui_ctx.clone(),
        generation,
        session,
        conversation,
    );

    let weak = w.as_weak();
    let ctx = ui_ctx.clone();
    tokio::spawn(async move {
        let raw_gifs = if query.is_empty() {
            fetch_trending_gifs_raw(&ctx, &conversation).await
        } else {
            search_gifs_raw(&query, &ctx, &conversation).await
        };
        load_gif_previews(raw_gifs, weak, ctx, generation, session, conversation);
    });
}

pub(crate) fn wire_gif_selected(window: &MainWindow, ui_ctx: &Arc<ChatterClient>) {
    let weak_window = window.as_weak();
    let ui_ctx = ui_ctx.clone();

    window.global::<crate::ChatPane>().on_composer_gif_selected(
        move |gif_id: SharedString, gif_url: SharedString| {
            let Some(w) = weak_window.upgrade() else {
                return;
            };
            let id = gif_id.to_string();
            let url = gif_url.to_string();
            tracing::debug!("GIF selected");
            // What the picker knew about the tile, read while the models are up.
            let picked = find_gif_row(&w, &id);
            // Who is picking, before anything is consumed.
            let scope = ui_ctx.picker_history_scope();

            // Validate FIRST. An editing session, a read-only channel or a
            // changed conversation refuses the send with a toast, and the picker
            // stays open with the tile still there — nothing was consumed and
            // nothing is remembered.
            let Some(send) = begin_gif_send(&w, &ui_ctx) else {
                return;
            };

            // Accepted: the drawer gives way, and the pick is remembered for the
            // account it was made under, so a failed upload can be repicked.
            w.invoke_finish_gif_picker_send();
            crate::bin_ui::gif_state::clear_picker_gifs();
            if let Some(scope) = scope {
                let record_ctx = ui_ctx.clone();
                let recent_gif = RecentGif {
                    id: id.clone(),
                    url: url.clone(),
                    preview_url: picked
                        .as_ref()
                        .map(|g| g.preview_url.to_string())
                        .unwrap_or_default(),
                    width: picked.as_ref().map_or(0, |g| g.width.max(0) as u32),
                    height: picked.as_ref().map_or(0, |g| g.height.max(0) as u32),
                };
                tokio::task::spawn_blocking(move || {
                    record_ctx.record_recent_gif(scope, recent_gif);
                });
            }
            // The pending row goes in now, not when `deliver` starts: the first
            // and slowest part of a GIF send (fetch, encrypt, upload) left the
            // composer empty and the drawer closed with nothing on screen saying
            // a send was under way.
            show_gif_pending(&w, &ui_ctx, &send);
            let (weak, ctx) = (w.as_weak(), ui_ctx.clone());
            tokio::spawn(async move {
                let upload = upload_gif(ctx.clone(), url, id, send.conversation);
                if let Some(failed) = finish_gif_send(weak.clone(), ctx.clone(), send, upload).await
                {
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(w) = weak.upgrade() {
                            recover_gif_send(&w, &ctx, failed);
                        }
                    });
                }
            });
        },
    );
}

/// Freeze the composer for a GIF send, at the moment the GIF is picked: the
/// conversation, the caption, the reply and whatever is staged go with it,
/// and leave the composer as Send leaves it. `None` (told to the user, nothing
/// consumed) where it cannot be sent.
pub fn begin_gif_send(w: &MainWindow, ui_ctx: &Arc<ChatterClient>) -> Option<ComposerSend> {
    match crate::bin_ui::features::chat::send_message::take_composer_send(w, ui_ctx) {
        Ok(send) => Some(send),
        Err(message) => {
            toast(w, &message);
            None
        }
    }
}

/// Show `send` as a "sending" row in its conversation, with a placeholder
/// GIF attachment (a box labelled "GIF" and the indeterminate sending line)
/// until the upload returns the real one. The row id is `deliver`'s, so the
/// upload's end replaces it in place with the GIF, the stored message
/// replaces that, and [`recover_gif_send`] removes it on failure. Shown only
/// while this is the open conversation of the session it was picked in
/// (`show_pending_bubble` checks both).
fn show_gif_pending(w: &MainWindow, ui_ctx: &Arc<ChatterClient>, send: &ComposerSend) {
    let auth = ui_ctx.auth_snapshot();
    let user_id = auth
        .current_user_id
        .map(|id| id.to_string())
        .unwrap_or_default();
    let user_name = auth.display_name.unwrap_or_else(|| chatter_i18n::tr("Me"));
    let mut shown = send.clone();
    shown.attachments.push(PendingAttachment::new(
        AttachmentId::new(),
        chatter_i18n::tr("GIF"),
        std::path::PathBuf::new(),
        0,
        "image/gif".to_string(),
    ));
    crate::bin_ui::features::chat::send_message::show_pending_bubble(
        &w.as_weak(),
        ui_ctx,
        &shown,
        &user_id,
        &user_name,
    );
}

/// Download the GIF, encrypt it and upload it to our CDN, as an attachment
/// that is already uploaded.
async fn upload_gif(
    ui_ctx: Arc<ChatterClient>,
    url: String,
    gif_id: String,
    conversation: chatter_core::state::ActiveConversation,
) -> Result<PendingAttachment, String> {
    let upload = ui_ctx
        .download_and_upload_gif_to(&url, &gif_id, &conversation)
        .await
        .map_err(|e| e.to_string())?;
    tracing::info!("GIF uploaded to CDN (encrypted on filesystem)");
    Ok(PendingAttachment::with_pointer(
        upload.attachment_id,
        std::path::PathBuf::new(), // No temp file - already uploaded
        upload.file_name.clone(),
        upload.plaintext_size,
        "image/gif".to_string(),
        upload.to_attachment_pointer(),
    ))
}

/// Complete a GIF send begun by [`begin_gif_send`] once `upload` resolves: the
/// frozen send plus the GIF, to the conversation it was picked in, whatever
/// is open or typed by then. `Some` is the send handed back unsent — with the
/// GIF if the upload got that far — for [`recover_gif_send`].
pub async fn finish_gif_send(
    weak: slint::Weak<MainWindow>,
    ui_ctx: Arc<ChatterClient>,
    mut send: ComposerSend,
    upload: impl std::future::Future<Output = Result<PendingAttachment, String>>,
) -> Option<ComposerSend> {
    match upload.await {
        Ok(gif) => send.attachments.push(gif),
        Err(_) => {
            tracing::error!("GIF upload failed");
            return Some(send);
        }
    }
    // A logout/login may complete while the upload is in flight. An old
    // account's content must neither be sent nor restored in the new session.
    if !ui_ctx.composer_session_is_current(send.session_revision) {
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(w) = weak.upgrade() {
                crate::bin_ui::features::chat::send_message::remove_pending_bubble(&w, &send);
            }
        });
        return None;
    }
    let started = std::time::Instant::now();
    if crate::bin_ui::features::chat::send_message::deliver(weak, ui_ctx, send.clone(), started)
        .await
    {
        return None;
    }
    Some(send)
}

/// A GIF send that did not go: back into its own composer if that is open
/// and empty, otherwise kept by core until it is (never over newer input).
pub fn recover_gif_send(w: &MainWindow, ui_ctx: &ChatterClient, send: ComposerSend) {
    // The row `show_gif_pending` put up. A failure past the upload has had it
    // removed by `deliver` already; before the upload it is still there. The
    // id is this attempt's alone, so a list that has since been reloaded for
    // another conversation or account matches nothing.
    crate::bin_ui::features::chat::send_message::remove_pending_bubble(w, &send);
    if !ui_ctx.composer_session_is_current(send.session_revision) {
        return;
    }
    use crate::bin_ui::features::chat::send_message::{composer_is_empty, restore_composer};
    match ui_ctx.recover_composer_send(send, composer_is_empty(w)) {
        Some(send) => {
            restore_composer(w, ui_ctx, send);
            toast(
                w,
                &chatter_i18n::tr(
                    "The GIF was not sent. Your message is back in the composer; the GIF is under Recent.",
                ),
            );
        }
        None => toast(
            w,
            &chatter_i18n::tr(
                "The GIF was not sent. Your message is kept: open its chat again with an empty composer to get it back.",
            ),
        ),
    }
}

fn toast(w: &MainWindow, message: &str) {
    w.set_toast_message(message.into());
    w.set_toast_variant("error".into());
    w.set_toast_visible(true);
}

/// (id, preview url, full url, width, height)
type RawGifData = (String, String, String, u32, u32);

fn rows_model(rows: &[RawGifData]) -> ModelRc<GifData> {
    let gifs: Vec<GifData> = rows
        .iter()
        .map(|(id, preview_url, full_url, width, height)| GifData {
            id: id.clone().into(),
            preview: slint::Image::default(),
            preview_url: preview_url.clone().into(),
            full_url: full_url.clone().into(),
            width: *width as i32,
            height: *height as i32,
            failed: false,
        })
        .collect();
    ModelRc::from(Rc::new(VecModel::from(gifs)))
}

/// The tile the picker shows for `id`, from either section.
fn find_gif_row(w: &MainWindow, id: &str) -> Option<GifData> {
    [
        w.global::<crate::ChatPane>()
            .get_composer_gif_picker_recent(),
        w.global::<crate::ChatPane>()
            .get_composer_gif_picker_results(),
    ]
    .iter()
    .find_map(|model| model.iter().find(|gif| gif.id.as_str() == id))
}

/// Apply `change` to every tile with `id`, in both sections.
fn update_gif_rows(w: &MainWindow, id: &str, change: impl Fn(&mut GifData)) {
    for model in [
        w.global::<crate::ChatPane>()
            .get_composer_gif_picker_recent(),
        w.global::<crate::ChatPane>()
            .get_composer_gif_picker_results(),
    ] {
        for i in 0..model.row_count() {
            if let Some(mut gif) = model.row_data(i) {
                if gif.id.as_str() == id {
                    change(&mut gif);
                    model.set_row_data(i, gif);
                }
            }
        }
    }
}

/// Still the request these rows belong to: the drawer is open on the GIF
/// tab, nothing newer was asked for, and the account has not changed.
fn request_is_current(
    w: &MainWindow,
    ui_ctx: &ChatterClient,
    generation: i32,
    session: u64,
    conversation: ActiveConversation,
) -> bool {
    w.global::<crate::ChatPane>()
        .get_composer_gif_picker_visible()
        && w.get_composer_gif_generation() == generation
        && ui_ctx.composer_session_is_current(session)
        && ui_ctx.active_conversation() == conversation
}

/// Raw decoded frames (Send-safe).
struct RawGifFrames {
    id: String,
    frames: Vec<(slint::SharedPixelBuffer<slint::Rgba8Pixel>, u64)>,
}

async fn fetch_full_gif_frames<F>(
    id: String,
    url: &str,
    ui_ctx: &std::sync::Arc<ChatterClient>,
    generation: u64,
    session: chatter_core::client::SessionGuard,
    conversation: ActiveConversation,
    // Called once, the instant the first frame is decoded, so the tile can
    // show immediately instead of waiting for the whole animation to decode.
    on_first_frame: F,
) -> Option<RawGifFrames>
where
    F: FnOnce(slint::SharedPixelBuffer<slint::Rgba8Pixel>) + Send + 'static,
{
    // Bound fetched originals waiting for shared decode admission. Several at
    // once: each preview is a gRPC round-trip proxied to the GIF provider, so a
    // single permit serialized all ~20 trending fetches end to end (fetch then
    // decode then the next) — the "mega slow" load. With a pool of permits the
    // fetches overlap and one slow URL no longer blocks the rest.
    static FETCH: std::sync::LazyLock<Arc<tokio::sync::Semaphore>> =
        std::sync::LazyLock::new(|| Arc::new(tokio::sync::Semaphore::new(6)));
    let current =
        move || session.is_current() && generation == crate::bin_ui::gif_state::picker_generation();
    let fetch = FETCH.clone().acquire_owned().await.ok()?;
    if !current() || ui_ctx.active_conversation() != conversation {
        return None;
    }
    // Time-box the fetch: without it a hung or dead preview URL holds its permit
    // forever, and the picker reopened after a send stalled on "Loading" because
    // a stranded fetch never released (OPEN-ITEMS: GIF picker stall after send).
    let fetch_timeout = if ui_ctx.anon_mode_enabled() { 30 } else { 8 };
    let bytes = match tokio::time::timeout(
        std::time::Duration::from_secs(fetch_timeout),
        ui_ctx.fetch_gif_media_in(&conversation, url),
    )
    .await
    {
        Ok(Ok(b)) => b,
        Ok(Err(_)) => {
            tracing::warn!("GIF preview fetch failed");
            return None;
        }
        Err(_) => {
            tracing::warn!("GIF preview fetch timed out");
            return None;
        }
    };

    if !current() {
        return None;
    }
    let (tx, rx) = tokio::sync::oneshot::channel();
    static REQUEST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let request = REQUEST.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    chatter_core::media::gif::workers::submit(format!("picker:{request}"), true, move || {
        let decoded = (move || {
            let _fetch = fetch;
            let mut on_first_frame = Some(on_first_frame);
            if !current() {
                return None;
            }
            use image::AnimationDecoder;
            let decoder =
                chatter_core::media::gif::bounded_gif_decoder(std::io::Cursor::new(&bytes)).ok()?;
            let mut selected = chatter_core::media::gif::DecimatedGif::default();
            for frame in decoder.into_frames() {
                if !current() {
                    return None;
                }
                let frame = frame.ok()?;
                let (numer, denom) = frame.delay().numer_denom_ms();
                let delay = if denom == 0 {
                    100
                } else {
                    chatter_core::media::gif::animator::normalize_delay_ms(
                        numer as u64 / denom as u64,
                    )
                };
                let buffer = frame.into_buffer();
                let (w, h) = buffer.dimensions();
                let (raw, w, h) =
                    crate::bin_ui::gif_state::fit_frame(buffer.into_raw(), w, h, 160, 160);
                if raw.is_empty() {
                    continue;
                }
                let size = raw.len();
                let pixels =
                    slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(&raw, w, h);
                // Show the tile the moment its first frame exists; the rest of
                // the animation keeps decoding below.
                if let Some(publish) = on_first_frame.take() {
                    publish(pixels.clone());
                }
                selected = chatter_core::media::gif::decimate_gif_frame(
                    selected,
                    pixels,
                    delay,
                    size,
                    30,
                    2 * 1024 * 1024,
                );
            }
            if selected.frames.is_empty() {
                return None;
            }
            Some(RawGifFrames {
                id,
                frames: selected
                    .frames
                    .into_iter()
                    .map(|f| (f.frame, f.delay_ms))
                    .collect(),
            })
        })();
        let _ = tx.send(decoded);
    });
    rx.await.ok().flatten()
}

/// Publish the provider's answer as the results section, then fetch its
/// previews. On failure the section is empty and `failed` is set; the
/// recent section is untouched either way.
fn load_gif_previews(
    raw_gifs: Result<Vec<RawGifData>, chatter_core::error::NetworkError>,
    weak_window: slint::Weak<MainWindow>,
    ui_ctx: std::sync::Arc<ChatterClient>,
    generation: i32,
    session: u64,
    conversation: ActiveConversation,
) {
    let raw_gifs = match raw_gifs {
        Ok(gifs) => gifs,
        Err(_) => {
            tracing::warn!("GIF request failed");
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(w) = weak_window.upgrade() {
                    if !request_is_current(&w, &ui_ctx, generation, session, conversation) {
                        return;
                    }
                    w.global::<crate::ChatPane>()
                        .set_composer_gif_picker_results(ModelRc::new(
                            VecModel::<GifData>::default(),
                        ));
                    w.global::<crate::ChatPane>()
                        .set_composer_gif_picker_failed(true);
                    w.global::<crate::ChatPane>()
                        .set_composer_gif_picker_loading(false);
                }
            });
            return;
        }
    };

    let _ = slint::invoke_from_event_loop(move || {
        if let Some(w) = weak_window.upgrade() {
            if !request_is_current(&w, &ui_ctx, generation, session, conversation) {
                return;
            }
            w.global::<crate::ChatPane>()
                .set_composer_gif_picker_results(rows_model(&raw_gifs));
            w.global::<crate::ChatPane>()
                .set_composer_gif_picker_failed(false);
            w.global::<crate::ChatPane>()
                .set_composer_gif_picker_loading(false);
            spawn_previews(
                &raw_gifs,
                w.as_weak(),
                ui_ctx.clone(),
                generation,
                session,
                conversation,
            );
        }
    });
}

/// Fetch and decode each row's preview; the first frame goes into the tile,
/// the rest into the picker animation. A row whose preview cannot be had is
/// marked failed so it never offers a blank hit target.
fn spawn_previews(
    rows: &[RawGifData],
    weak_window: slint::Weak<MainWindow>,
    ui_ctx: std::sync::Arc<ChatterClient>,
    generation: i32,
    session: u64,
    conversation: ActiveConversation,
) {
    for (id, preview_url, _full_url, _width, _height) in rows {
        let weak = weak_window.clone();
        let gif_id = id.clone();
        let preview_url = preview_url.clone();
        let ui_ctx_fetch = ui_ctx.clone();

        let picker_generation = crate::bin_ui::gif_state::picker_generation();
        let preview_session = ui_ctx.session_guard();
        tokio::spawn(async move {
            // Publish the first frame to the tile the instant it decodes, so the
            // grid fills in progressively instead of each tile waiting for its
            // whole animation to finish decoding.
            let weak_first = weak.clone();
            let gif_id_first = gif_id.clone();
            let ctx_first = ui_ctx_fetch.clone();
            let publish_first = move |pixels: slint::SharedPixelBuffer<slint::Rgba8Pixel>| {
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(w) = weak_first.upgrade() else {
                        return;
                    };
                    if !request_is_current(&w, &ctx_first, generation, session, conversation) {
                        return;
                    }
                    let img = slint::Image::from_rgba8(pixels);
                    update_gif_rows(&w, &gif_id_first, |gif| {
                        gif.preview = img.clone();
                        gif.failed = false;
                    });
                });
            };
            let decoded = fetch_full_gif_frames(
                gif_id.clone(),
                &preview_url,
                &ui_ctx_fetch,
                picker_generation,
                preview_session,
                conversation,
                publish_first,
            )
            .await;
            let _ = slint::invoke_from_event_loop(move || {
                let Some(w) = weak.upgrade() else { return };
                if !request_is_current(&w, &ui_ctx_fetch, generation, session, conversation) {
                    return;
                }
                let Some(decoded) = decoded else {
                    update_gif_rows(&w, &gif_id, |gif| gif.failed = true);
                    return;
                };
                let first_image = slint::Image::from_rgba8(decoded.frames[0].0.clone());
                update_gif_rows(&w, &gif_id, |gif| {
                    gif.preview = first_image.clone();
                    gif.failed = false;
                });
                // Animates regardless of Reduce animations, like GIFs in the chat:
                // the motion is the content being picked, not UI chrome.
                crate::bin_ui::gif_state::register_picker_gif(decoded.id, decoded.frames);
            });
        });
    }
}

async fn fetch_trending_gifs_raw(
    ui_ctx: &ChatterClient,
    conversation: &ActiveConversation,
) -> Result<Vec<RawGifData>, chatter_core::error::NetworkError> {
    Ok(ui_ctx
        .trending_gifs_in(conversation, 20)
        .await?
        .into_iter()
        .map(|r| {
            let width = r.dims.first().copied().unwrap_or(0) as u32;
            let height = r.dims.get(1).copied().unwrap_or(0) as u32;
            (r.id, r.preview_url, r.url, width, height)
        })
        .collect())
}

async fn search_gifs_raw(
    query: &str,
    ui_ctx: &ChatterClient,
    conversation: &ActiveConversation,
) -> Result<Vec<RawGifData>, chatter_core::error::NetworkError> {
    Ok(ui_ctx
        .search_gifs_in(conversation, query, 20)
        .await?
        .into_iter()
        .map(|r| {
            let width = r.dims.first().copied().unwrap_or(0) as u32;
            let height = r.dims.get(1).copied().unwrap_or(0) as u32;
            (r.id, r.preview_url, r.url, width, height)
        })
        .collect())
}
