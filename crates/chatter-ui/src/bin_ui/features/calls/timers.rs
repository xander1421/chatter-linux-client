//! Call timer management.
//!
//! Manages call duration and video frame polling timers.

use std::cell::RefCell;
#[cfg(not(target_os = "linux"))]
use std::rc::Rc;
use std::sync::Arc;
#[cfg(target_os = "android")]
use std::sync::atomic::AtomicU64;
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(target_os = "android")]
use std::sync::{Mutex, OnceLock};

use slint::{ComponentHandle, Timer};
#[cfg(not(target_os = "linux"))]
use slint::{Model, ModelRc, VecModel};

use crate::MainWindow;
use chatter_core::calls::SharedVideoFrames;
use chatter_core::client::ChatterClient;

thread_local! {
    /// Cancels an in-flight core snapshot when this call ends or is replaced.
    static CALL_TIMER_STOP: RefCell<Option<Arc<AtomicBool>>> = const { RefCell::new(None) };
    /// Video frame keepalive timer (low-rate poll alongside the push subscriber).
    static VIDEO_FRAME_TIMER: RefCell<Option<Timer>> = const { RefCell::new(None) };
    /// Stop flag for the push-driven video frame subscriber task.
    static VIDEO_PUSH_STOP: RefCell<Option<Arc<AtomicBool>>> = const { RefCell::new(None) };
    /// Stable model backing `call_remote_video_frames` (non-Linux CPU path).
    ///
    /// We keep ONE `VecModel` for the whole call and mutate its rows in place
    /// (`set_row_data` / `push` / `remove`) instead of rebuilding a fresh
    /// `ModelRc::new(VecModel::from(..))` every frame. Rebuilding reset the
    /// model + reallocated + re-bound the Slint property on every pushed
    /// frame; at ~240 fps headroom on a multi-tile screen-share that churn
    /// was pure overhead.
    ///
    /// On Linux this is unused: the GL-texture path (`video::gl_call`) owns
    /// its own persistent model and uploads frames in place via
    /// `glTexSubImage2D` from inside the rendering notifier, avoiding the
    /// per-frame 30 MB Skia copy + GPU re-upload that `Image::from_rgba8`
    /// incurs. See `start_video_frame_timer`.
    #[cfg(not(target_os = "linux"))]
    static REMOTE_VIDEO_MODEL: RefCell<Option<Rc<VecModel<slint::Image>>>> =
        const { RefCell::new(None) };
}

/// Start presentation ticks from core's connected-time snapshot.
/// Must run on the UI thread. Signaling timestamps are key-exchange metadata,
/// not the duration baseline, and delayed UI mounting must not restart the clock.
pub fn start_call_timer(window: &MainWindow, ui_ctx: Arc<ChatterClient>) {
    start_call_presentation_with(window, move || {
        let ui_ctx = ui_ctx.clone();
        async move { ui_ctx.call_room_snapshot().await }
    });
}

#[cfg(test)]
fn start_call_timer_with<F, Fut>(window: &MainWindow, snapshot: F)
where
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = Option<chatter_core::domain::call::Call>> + Send,
{
    start_call_presentation_with(window, move || {
        let read = snapshot();
        async move {
            read.await
                .map(|call| chatter_core::client::calls::CallRoomSnapshot {
                    call,
                    remotes: None,
                    verification:
                        chatter_core::client::calls::CallEncryptionVerification::ExistingHandshake,
                })
        }
    });
}

// Poll even when the first read has no active call or is still ringing: room
// connection and UI mounting arrive through independent event streams.
fn start_call_presentation_with<F, Fut>(window: &MainWindow, snapshot: F)
where
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = Option<chatter_core::client::calls::CallRoomSnapshot>> + Send,
{
    stop_call_timer();
    let weak = window.as_weak();
    let presentation = window.global::<crate::CallView>().get_active_call_data();
    let expected_call_id = presentation.call_id;
    let expected_channel_id = presentation.channel_id;
    let stop = Arc::new(AtomicBool::new(false));
    CALL_TIMER_STOP.with(|cell| *cell.borrow_mut() = Some(stop.clone()));
    crate::rt_handle().spawn(async move {
        let mut ticks = tokio::time::interval(std::time::Duration::from_secs(1));
        let mut snapshot_call_id = None;
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ticks.tick().await;
            if stop.load(Ordering::Relaxed) {
                break;
            }
            let call = snapshot().await;
            if stop.load(Ordering::Relaxed) {
                break;
            }
            let Some(snapshot) = call else { continue };
            let call = snapshot.call;
            // Presentation IDs are domain call IDs.
            if call.id.to_string() != expected_call_id.as_str()
                || snapshot_call_id.is_some_and(|id| id != call.id)
            {
                continue;
            }
            snapshot_call_id = Some(call.id);
            let weak = weak.clone();
            let stop = stop.clone();
            let expected_call_id = expected_call_id.clone();
            let expected_channel_id = expected_channel_id.clone();
            if slint::invoke_from_event_loop(move || {
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                let Some(w) = weak.upgrade() else { return };
                let mut data = w.global::<crate::CallView>().get_active_call_data();
                if data.call_id != expected_call_id || data.channel_id != expected_channel_id {
                    return;
                }
                if let Some(remotes) = snapshot.remotes {
                    super::room_events::reconcile_roster(&mut data, remotes);
                }
                use chatter_core::client::calls::CallEncryptionVerification;
                match snapshot.verification {
                    CallEncryptionVerification::ExistingHandshake => {
                        // DM SAS belongs to the existing handshake.
                        data.verification_key_version = "".into();
                    }
                    CallEncryptionVerification::WaitingForKey => {
                        data.verification_emoji_1 = "".into();
                        data.verification_emoji_2 = "".into();
                        data.verification_emoji_3 = "".into();
                        data.verification_emoji_4 = "".into();
                        data.verification_key_version = "".into();
                    }
                    CallEncryptionVerification::MediaKey { epoch, emojis } => {
                        let [e1, e2, e3, e4] = emojis;
                        data.verification_emoji_1 = e1.into();
                        data.verification_emoji_2 = e2.into();
                        data.verification_emoji_3 = e3.into();
                        data.verification_emoji_4 = e4.into();
                        data.verification_key_version = epoch.to_string().into();
                    }
                }
                data.is_connected = call.connected_at.is_some();
                data.duration_seconds = call.duration_seconds().min(i32::MAX as i64) as i32;
                w.global::<crate::CallView>().set_active_call_data(data);
            })
            .is_err()
            {
                break;
            }
        }
    });
}

/// Stop ticks and invalidate any outstanding core snapshot request.
pub fn stop_call_timer() {
    CALL_TIMER_STOP.with(|cell| {
        if let Some(stop) = cell.borrow_mut().take() {
            stop.store(true, Ordering::Relaxed);
        }
    });
}

/// Start the video frame UI subscriber.
///
/// Core owns the push + rate-limit loop (`SharedVideoFrames::subscribe`).
/// The subscriber callback runs on a tokio worker.
///
/// **Linux (GL path).** The callback publishes each participant's latest
/// `Arc<Vec<u8>>` RGBA + (w, h, rotation, generation) into the
/// `video::gl_call` inbox — a cheap Arc refcount bump, NO 30 MB copy and NO
/// `slint::Image` construction on the tokio thread. It then asks the UI
/// thread to redraw. The real work — uploading each frame into a *persistent*
/// per-participant GL texture in place (`glTexSubImage2D`) and populating the
/// `call_remote_video_frames` model with `BorrowedOpenGLTexture` images —
/// happens on the GL thread inside `gl_linux`'s rendering notifier. This
/// avoids the per-frame ~30 MB Skia `Data::new_copy` + fresh GPU upload that
/// the old `clone_from_slice` + `Image::from_rgba8` path forced on every
/// present (`from_rgba8` yields `ImageCacheKey::Invalid`).
///
/// **Non-Linux (CPU path).** No `gl_call` module exists, so the callback
/// keeps the prior behavior: deep-copy each frame into a `SharedPixelBuffer`
/// OFF the UI thread, then wrap it in a `slint::Image` on the UI thread and
/// update the persistent `VecModel` in place.
///
/// `ui_busy` provides backpressure on both paths: if the prior push hasn't
/// landed on the UI thread yet, the next one is dropped. A stale frame is
/// preferable to a stalled input queue.
///
/// The push rate-limit is deliberately small (≈4 ms ⇒ ~240 fps headroom)
/// rather than the old 33 ms (hard 30 fps). It is NOT the real throttle —
/// `ui_busy` + the compositor's vsync coalesce frames the renderer can't
/// keep up with. Capping at 33 ms was the single biggest reason a 60 fps
/// source rendered at 30; lifting it lets the source/refresh rate win.
/// On desktop/Linux, a small push interval (~4 ms -> 240 fps headroom) lets
/// high-refresh-rate screenshares win. On Android's CPU `from_rgba8` path,
/// cap to ~60 Hz and gate on real frame presentation so tokio never outruns
/// mobile GPU upload & swap.
#[cfg(not(target_os = "android"))]
const VIDEO_PUSH_MIN_INTERVAL: std::time::Duration = std::time::Duration::from_millis(4);
#[cfg(target_os = "android")]
const VIDEO_PUSH_MIN_INTERVAL: std::time::Duration = std::time::Duration::from_millis(16);

#[cfg(target_os = "android")]
const ANDROID_FRAME_PRESENT_DEADLINE_MS: u64 = 120;

#[cfg(target_os = "android")]
static ANDROID_EPOCH: OnceLock<std::time::Instant> = OnceLock::new();
#[cfg(target_os = "android")]
static ANDROID_FRAME_PENDING_MS: AtomicU64 = AtomicU64::new(0);
#[cfg(target_os = "android")]
static ANDROID_DROPPED_WHILE_PRESENTING: AtomicBool = AtomicBool::new(false);
#[cfg(target_os = "android")]
static ANDROID_VIDEO_NOTIFIER: OnceLock<Mutex<Option<Arc<tokio::sync::Notify>>>> = OnceLock::new();

#[cfg(target_os = "android")]
fn android_now_ms() -> u64 {
    ANDROID_EPOCH
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_millis()
        .max(1) as u64
}

/// Called from Android's `set_frame_presented_callback` right after Slint
/// submits a frame to the SurfaceView. Releases in-flight video backpressure
/// and immediately wakes the subscriber if a fresher frame arrived mid-render.
#[cfg(target_os = "android")]
pub fn on_android_frame_presented() {
    ANDROID_FRAME_PENDING_MS.store(0, Ordering::Release);
    if ANDROID_DROPPED_WHILE_PRESENTING.swap(false, Ordering::AcqRel)
        && let Some(cell) = ANDROID_VIDEO_NOTIFIER.get()
        && let Ok(guard) = cell.lock()
        && let Some(notify) = guard.as_ref()
    {
        notify.notify_one();
    }
}

/// On Android, Skia scales <=1080p textures on the GPU in <0.2 ms, whereas
/// pure-Rust `imageops::resize` burns ~30 ms/frame on older Snapdragon CPUs.
/// Keep CPU resizing only for >1080p desktop ultrawide shares or tiny PiP tiles.
#[cfg(any(not(target_os = "linux"), test))]
fn should_cpu_resize_for_display(
    width: u32,
    height: u32,
    target_width: u32,
    target_height: u32,
    contain: bool,
) -> bool {
    if target_width == 0 || target_height == 0 {
        return false;
    }
    let src_pixels = (width as u64).saturating_mul(height as u64);
    if src_pixels > 2_100_000 {
        return true;
    }
    let (fit_w, fit_h) = chatter_core::media::display_frame::fit_dimensions(
        width,
        height,
        target_width,
        target_height,
        contain,
    );
    let fit_pixels = (fit_w as u64).saturating_mul(fit_h as u64);
    fit_pixels.saturating_mul(4) <= src_pixels
}

pub fn start_video_frame_timer(
    window: &MainWindow,
    shared_frames: SharedVideoFrames,
    ui_ctx: Arc<ChatterClient>,
) {
    stop_video_frame_timer();
    #[cfg(target_os = "android")]
    {
        ANDROID_FRAME_PENDING_MS.store(0, Ordering::Release);
        ANDROID_DROPPED_WHILE_PRESENTING.store(false, Ordering::Release);
        if let Ok(mut guard) = ANDROID_VIDEO_NOTIFIER
            .get_or_init(|| Mutex::new(None))
            .lock()
        {
            *guard = Some(shared_frames.notifier());
        }
    }
    let targets = Arc::new(std::sync::Mutex::new(std::collections::HashMap::<
        String,
        (u32, u32, bool, bool),
    >::new()));
    let layout_targets = targets.clone();
    let layout_window = window.as_weak();
    let layout_ctx = ui_ctx;
    window
        .global::<crate::CallView>()
        .on_report_call_video_size(move |id, width, height, screen| {
            let Some(w) = layout_window.upgrade() else {
                return;
            };
            let scale = w.window().scale_factor();
            let mut notify_occluded: Option<(String, bool)> = None;
            if let Ok(mut targets) = layout_targets.lock() {
                if id.is_empty() {
                    // ActiveCallView closed/minimized: unhide all tiles so the
                    // compact return-to-call bar still receives frames.
                    let mut had_occluded = false;
                    for entry in targets.values_mut() {
                        if entry.3 {
                            entry.3 = false;
                            had_occluded = true;
                        }
                    }
                    if had_occluded {
                        notify_occluded = Some((String::new(), false));
                    }
                } else if width < 0.0 || height < 0.0 {
                    let key = id.to_string();
                    let was_occluded = targets.get(&key).is_some_and(|e| e.3);
                    targets.insert(key.clone(), (0, 0, screen, true));
                    if !was_occluded {
                        notify_occluded = Some((key, true));
                    }
                } else {
                    let key = id.to_string();
                    let was_occluded = targets.get(&key).is_some_and(|e| e.3);
                    targets.insert(
                        key.clone(),
                        (
                            (width * scale).ceil() as u32,
                            (height * scale).ceil() as u32,
                            screen,
                            false,
                        ),
                    );
                    if was_occluded {
                        notify_occluded = Some((key, false));
                    }
                }
            }
            if let Some((frame_key, occluded)) = notify_occluded {
                layout_ctx.call_set_remote_video_occluded(frame_key, occluded);
            }
        });
    let call_view = window.global::<crate::CallView>();
    call_view
        .set_call_video_layout_revision(call_view.get_call_video_layout_revision().wrapping_add(1));
    #[cfg(target_os = "linux")]
    let mut prepared =
        std::collections::HashMap::<String, (u64, (u32, u32, bool), Arc<Vec<u8>>, u32, u32)>::new();
    let weak = window.as_weak();
    let first_frame_logged = Arc::new(AtomicBool::new(false));
    let first_for_cb = first_frame_logged.clone();
    #[cfg(not(target_os = "linux"))]
    let ui_busy = Arc::new(AtomicBool::new(false));
    #[cfg(not(target_os = "linux"))]
    let ui_busy_for_cb = ui_busy.clone();
    // Frame id last handed to the UI per participant: an unchanged frame is
    // neither copied nor re-wrapped (CPU path only).
    #[cfg(not(target_os = "linux"))]
    let mut pushed_ids = std::collections::HashMap::<String, (u64, (u32, u32, bool, bool))>::new();

    let stop = shared_frames.subscribe(
        crate::rt_handle(),
        VIDEO_PUSH_MIN_INTERVAL,
        move |snapshot| {
            // Drop this frame if the previous push hasn't landed on the UI
            // thread yet (or, on Android, hasn't presented on the SurfaceView
            // yet within the safety deadline). Better coalesce than stall.
            #[cfg(target_os = "android")]
            {
                let pending = ANDROID_FRAME_PENDING_MS.load(Ordering::Acquire);
                if pending != 0
                    && android_now_ms().saturating_sub(pending) < ANDROID_FRAME_PRESENT_DEADLINE_MS
                {
                    ANDROID_DROPPED_WHILE_PRESENTING.store(true, Ordering::Release);
                    return;
                }
            }
            #[cfg(not(target_os = "linux"))]
            if ui_busy_for_cb.swap(true, Ordering::Relaxed) {
                #[cfg(target_os = "android")]
                ANDROID_DROPPED_WHILE_PRESENTING.store(true, Ordering::Release);
                return;
            }

            // Core supplies stable participant order for positional tiles.
            let snapshot_len = snapshot.len();

            #[cfg(target_os = "linux")]
            {
                // GL path: publish Arc-cloned frames into the gl_call inbox
                // (no pixel copy), then request a redraw so the notifier
                // drains the inbox and uploads on the GL thread.
                let batch: Vec<(String, Arc<Vec<u8>>, u32, u32, u32, u64)> = snapshot
                    .iter()
                    .map(|(id, frame)| {
                        let target = targets
                            .lock()
                            .ok()
                            .and_then(|targets| targets.get(id).copied())
                            .map(|(w, h, s, _hidden)| (w, h, s))
                            .unwrap_or((0, 0, true));
                        let entry = prepared.entry(
                            id.clone()).or_insert_with(|| (u64::MAX,(0,0,false),Arc::new(Vec::new()),0,0));
                        if entry.0 != frame.frame_id || entry.1 != target {
                            let (pixels,width,height) = chatter_core::media::display_frame::rgba_for_display(
                                frame.rgba_data.clone(),
                            frame.width,
                            frame.height,target.0,target.1,target.2);
                            *entry = (frame.frame_id,target,pixels,width,height);
                        }
                        let (pixels,width,height) = (entry.2.clone(),entry.3,entry.4);
                        (
                            id.clone(),
                            pixels,
                            width,
                            height,
                            frame.rotation_degrees,
                            frame.frame_id,
                        )
                    })
                    .collect();
                prepared.retain(|id, _| snapshot.iter().any(|(sid,_)| sid == id));
                if !crate::bin_ui::video::gl_call::publish_batch(batch) { return; }

                let weak_invoke = weak.clone();
                let first_inner = first_for_cb.clone();
                let dispatch = slint::invoke_from_event_loop(move || {
                    if let Some(w) = weak_invoke.upgrade() {
                        // Lazily install the GL rendering notifier only once
                        // call video actually starts delivering frames.
                        crate::bin_ui::video::ensure_hw_video_notifier(&w);
                        if !first_inner.swap(true, Ordering::Relaxed) {
                            tracing::info!(
                                "Video subscriber: first frames received, publishing {} remote video frames (GL path)",
                                snapshot_len
                            );
                        }
                        // The notifier's BeforeRendering does the upload +
                        // model update; we only need to provoke a present.
                        w.window().request_redraw();
                    }
                });
                if dispatch.is_err() {
                    crate::bin_ui::video::gl_call::clear_redraw_pending();
                }
            }

            #[cfg(not(target_os = "linux"))]
            {
                // CPU path: deep-copy each visible, changed frame OFF the UI
                // thread. Hidden/occluded tiles (e.g. remote camera behind a
                // maximized screen share) are skipped completely.
                let mut any_changed = false;
                let buffers: Vec<(String, Option<slint::SharedPixelBuffer<slint::Rgba8Pixel>>)> = {
                    let pushed = &mut pushed_ids;
                    pushed.retain(|id, _| snapshot.iter().any(|(sid, _)| sid == id));
                    snapshot
                        .iter()
                        .map(|(id, frame)| {
                            let target = targets
                                .lock()
                                .ok()
                                .and_then(|targets| targets.get(id).copied())
                                .unwrap_or((0, 0, true, false));
                            if target.3 {
                                // Tile is occluded behind a maximized stage.
                                return (id.clone(), None);
                            }
                            let key = (frame.frame_id, target);
                            let changed = pushed.insert(id.clone(), key) != Some(key);
                            if changed {
                                any_changed = true;
                            }
                            (id.clone(), changed.then(|| {
                                let (pixels, width, height) = if cfg!(target_os = "android")
                                    && !should_cpu_resize_for_display(
                                        frame.width,
                                        frame.height,
                                        target.0,
                                        target.1,
                                        target.2,
                                    )
                                {
                                    (frame.rgba_data.clone(), frame.width, frame.height)
                                } else {
                                    chatter_core::media::display_frame::rgba_for_display(
                                        frame.rgba_data.clone(),
                                        frame.width,
                                        frame.height,
                                        target.0,
                                        target.1,
                                        target.2,
                                    )
                                };
                                slint::SharedPixelBuffer::clone_from_slice(&pixels, width, height)
                            }))
                        })
                        .collect()
                };
                if !any_changed {
                    ui_busy_for_cb.store(false, Ordering::Relaxed);
                    return;
                }

                #[cfg(target_os = "android")]
                ANDROID_FRAME_PENDING_MS.store(android_now_ms(), Ordering::Release);

                let weak_invoke = weak.clone();
                let first_inner = first_for_cb.clone();
                let ui_busy_for_invoke = ui_busy_for_cb.clone();
                let dispatch = slint::invoke_from_event_loop(move || {
                    if let Some(w) = weak_invoke.upgrade() {
                        if !first_inner.swap(true, Ordering::Relaxed) {
                            tracing::info!(
                                "Video subscriber: first frames received, pushing {} remote video frames",
                                snapshot_len
                            );
                        }
                        // The last tile is the local "You" participant; its
                        // frame draws into `local-video-frame`, not a remote row.
                        // Remote slots MIRROR the tiles (same order, looked up by
                        // user_id, blank where a peer has no frame) — as the GL
                        // path does — so a video-off peer can't shift everyone
                        // else's frame onto the wrong tile.
                        let participants = w.global::<crate::CallView>().get_active_call_data().participants;
                        let tile_ids: Vec<String> = participants.iter()
                            .map(|p| p.user_id.to_string())
                            .collect();
                        let mut frames: std::collections::HashMap<String, _> = buffers.into_iter().collect();
                        let (remote_ids, local_id) = tile_ids.split_at(tile_ids.len().saturating_sub(1));
                        // Some(None): frame unchanged, keep the shown image.
                        match local_id.first().and_then(|id| frames.remove(id)) {
                            Some(Some(buffer)) => w.global::<crate::CallView>()
                                .set_call_local_video_frame(slint::Image::from_rgba8(buffer)),
                            Some(None) => {}
                            None => w.global::<crate::CallView>()
                                .set_call_local_video_frame(slint::Image::default()),
                        }
                        let remote_images: Vec<Option<slint::Image>> = remote_ids
                            .iter()
                            .map(|id| match frames.remove(id) {
                                Some(Some(buffer)) => Some(slint::Image::from_rgba8(buffer)),
                                Some(None) => None,
                                None => Some(slint::Image::default()),
                            })
                            .collect();
                        apply_remote_video_frames(&w, remote_images);
                    }
                    ui_busy_for_invoke.store(false, Ordering::Relaxed);
                });
                if dispatch.is_err() {
                    pushed_ids.clear();
                    #[cfg(target_os = "android")]
                    ANDROID_FRAME_PENDING_MS.store(0, Ordering::Release);
                    ui_busy_for_cb.store(false, Ordering::Relaxed);
                }
            }
        },
    );

    VIDEO_PUSH_STOP.with(|cell| *cell.borrow_mut() = Some(stop));
    tracing::debug!("Video frame subscriber started (core-driven push, 4ms rate limit)");
}

/// Apply a new batch of remote video frames to the UI, reusing the persistent
/// `VecModel` and updating rows in place.
///
/// `images` is one slot per remote tile, in tile order (blank = no frame). We
/// `set_row_data` for existing rows, `push` for new participants and `remove`
/// trailing rows when a participant leaves — never rebuilding the model. This
/// keeps the `call_remote_video_frames` property bound to one `ModelRc` for
/// the lifetime of the call, so Slint only re-renders the rows that changed
/// instead of resetting + re-binding the whole list on every frame.
///
/// Must run on the UI thread (driven from `invoke_from_event_loop`).
///
/// CPU path only; on Linux the GL texture path owns its own model.
#[cfg(not(target_os = "linux"))]
fn apply_remote_video_frames(w: &MainWindow, images: Vec<Option<slint::Image>>) {
    REMOTE_VIDEO_MODEL.with(|cell| {
        let mut slot = cell.borrow_mut();
        let model = match slot.as_ref() {
            Some(m) => m.clone(),
            None => {
                // First batch of this call: create the stable model and bind
                // it to the property exactly once.
                let m = Rc::new(VecModel::<slint::Image>::default());
                w.global::<crate::CallView>()
                    .set_call_remote_video_frames(ModelRc::from(m.clone()));
                *slot = Some(m.clone());
                m
            }
        };

        let new_len = images.len();
        let old_len = model.row_count();

        // Overwrite / append.
        // `None` keeps an existing row's image (its frame did not change).
        for (i, img) in images.into_iter().enumerate() {
            match img {
                Some(img) if i < old_len => model.set_row_data(i, img),
                Some(img) => model.push(img),
                None if i < old_len => {}
                None => model.push(slint::Image::default()),
            }
        }

        // Drop trailing rows for participants that went away. Remove from the
        // back so earlier indices stay valid.
        for i in (new_len..old_len).rev() {
            model.remove(i);
        }
    });
}

/// Stop the video frame subscriber (push task + keepalive timer).
pub fn stop_video_frame_timer() {
    VIDEO_FRAME_TIMER.with(|timer_cell| {
        if let Some(ref timer) = *timer_cell.borrow() {
            timer.stop();
        }
        *timer_cell.borrow_mut() = None;
    });
    VIDEO_PUSH_STOP.with(|cell| {
        if let Some(stop) = cell.borrow_mut().take() {
            stop.store(true, Ordering::Relaxed);
        }
    });
    #[cfg(target_os = "android")]
    {
        ANDROID_FRAME_PENDING_MS.store(0, Ordering::Release);
        ANDROID_DROPPED_WHILE_PRESENTING.store(false, Ordering::Release);
        if let Some(cell) = ANDROID_VIDEO_NOTIFIER.get()
            && let Ok(mut guard) = cell.lock()
        {
            *guard = None;
        }
    }

    // CPU path: drop the persistent model so the next call starts with a
    // fresh, empty list (and releases the held `slint::Image` textures).
    #[cfg(not(target_os = "linux"))]
    REMOTE_VIDEO_MODEL.with(|cell| {
        if let Some(model) = cell.borrow_mut().take() {
            model.set_vec(Vec::new());
        }
    });

    // GL path: clear the gl_call inbox so no stale frames are uploaded into
    // a subsequent call. The textures themselves are freed on rendering
    // teardown (`gl_call::on_teardown`); clearing the inbox makes the
    // texture set drain to empty on the next present, and a fresh call
    // refills it.
    #[cfg(target_os = "linux")]
    crate::bin_ui::video::gl_call::clear_inbox();

    tracing::debug!("Video frame subscriber stopped");
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use chatter_core::domain::call::{Call, CallType};
    use chatter_core::domain::ids::{ChannelId, UserId};
    use std::sync::Mutex;
    use std::time::Duration;

    pub(crate) fn runtime() -> &'static tokio::runtime::Runtime {
        static RUNTIME: std::sync::LazyLock<tokio::runtime::Runtime> =
            std::sync::LazyLock::new(|| tokio::runtime::Runtime::new().unwrap());
        crate::init_rt_handle(RUNTIME.handle().clone());
        &RUNTIME
    }

    pub(crate) fn timer_started() -> bool {
        CALL_TIMER_STOP.with(|cell| cell.borrow().is_some())
    }

    fn pump(window: &MainWindow, millis: u64) {
        Timer::single_shot(Duration::from_millis(millis), || {
            slint::quit_event_loop().unwrap();
        });
        window.show().unwrap();
        slint::run_event_loop().unwrap();
    }

    fn room_roster_restores_mount_overwrite_and_tracks_departures_and_rejoin() {
        use chatter_core::client::calls::CallRoomSnapshot;
        use chatter_core::ui::chat_data::CallParticipantInfo;
        use slint::{Model, ModelRc, VecModel};
        let window = MainWindow::new().unwrap();
        let mut call = Call::new(ChannelId::new(), UserId::new(), CallType::Group);
        call.start();
        let roster = |ids: &[&str]| {
            ids.iter()
                .map(|id| {
                    (
                        id.to_string(),
                        CallParticipantInfo {
                            display_name: id.to_string(),
                            ..Default::default()
                        },
                    )
                })
                .collect()
        };
        // Room joins already happened; mounting the outgoing view overwrites
        // them with its local-only placeholder. No more join events arrive.
        let mut data = window.global::<crate::CallView>().get_active_call_data();
        data.call_id = call.id.to_string().into();
        data.channel_id = call.channel_id.to_string().into();
        data.participants = ModelRc::new(VecModel::from(vec![crate::CallParticipantData {
            user_id: "me".into(),
            is_muted: true,
            ..Default::default()
        }]));
        window
            .global::<crate::CallView>()
            .set_active_call_data(data.clone());
        let source = Arc::new(Mutex::new(Some(CallRoomSnapshot {
            call: call.clone(),
            verification:
                chatter_core::client::calls::CallEncryptionVerification::ExistingHandshake,
            remotes: Some(roster(&["b", "a"])),
        })));
        let read = source.clone();
        start_call_presentation_with(&window, move || {
            let snapshot = read.lock().unwrap().clone();
            async move { snapshot }
        });
        pump(&window, 100);
        let mounted = window.global::<crate::CallView>().get_active_call_data();
        assert_eq!(mounted.participant_count, 3);
        assert_eq!(mounted.participants.row_data(0).unwrap().user_id, "a");
        assert_eq!(mounted.participants.row_data(2).unwrap().user_id, "me");
        assert!(mounted.participants.row_data(2).unwrap().is_muted);
        // Retain remote controls/media through reconciliation, remove a
        // departed peer and its screen tile without counting screens as peers.
        let mut a = mounted.participants.row_data(0).unwrap();
        a.is_video_enabled = true;
        a.is_audio_muted_locally = true;
        let mut with_media = mounted;
        with_media.participants = ModelRc::new(VecModel::from(vec![
            a,
            crate::CallParticipantData {
                user_id: "b".into(),
                ..Default::default()
            },
            crate::CallParticipantData {
                user_id: "b\u{1}screen".into(),
                is_screen_sharing: true,
                ..Default::default()
            },
            with_media.participants.row_data(2).unwrap(),
        ]));
        window
            .global::<crate::CallView>()
            .set_active_call_data(with_media);
        source.lock().unwrap().as_mut().unwrap().remotes = Some(roster(&["a"]));
        pump(&window, 1100);
        let departed = window.global::<crate::CallView>().get_active_call_data();
        assert_eq!(departed.participant_count, 2);
        assert_eq!(departed.participants.row_count(), 2);
        assert!(departed.participants.row_data(0).unwrap().is_video_enabled);
        assert!(
            departed
                .participants
                .row_data(0)
                .unwrap()
                .is_audio_muted_locally
        );
        // Re-mount/rejoin repeats the overwrite; the immediate read repairs it.
        window
            .global::<crate::CallView>()
            .set_active_call_data(data);
        let read = source.clone();
        start_call_presentation_with(&window, move || {
            let snapshot = read.lock().unwrap().clone();
            async move { snapshot }
        });
        pump(&window, 100);
        assert_eq!(
            window
                .global::<crate::CallView>()
                .get_active_call_data()
                .participant_count,
            2
        );
        let mut other = call.clone();
        other.id = chatter_core::domain::ids::CallId::new();
        *source.lock().unwrap() = Some(CallRoomSnapshot {
            call: other,
            verification:
                chatter_core::client::calls::CallEncryptionVerification::ExistingHandshake,
            remotes: Some(roster(&["wrong-room"])),
        });
        pump(&window, 1100);
        assert_eq!(
            window
                .global::<crate::CallView>()
                .get_active_call_data()
                .participants
                .row_data(0)
                .unwrap()
                .user_id,
            "a"
        );
        stop_call_timer();
    }

    fn verification_tracks_snapshot_with_identity_fences() {
        use chatter_core::client::calls::CallEncryptionVerification as Verification;
        use chatter_core::client::calls::CallRoomSnapshot;
        let window = MainWindow::new().unwrap();
        let call = Call::new(ChannelId::new(), UserId::new(), CallType::Group);
        let mut data = window.global::<crate::CallView>().get_active_call_data();
        data.call_id = call.id.to_string().into();
        data.channel_id = call.channel_id.to_string().into();
        window
            .global::<crate::CallView>()
            .set_active_call_data(data);
        let code = |epoch| Verification::MediaKey {
            epoch,
            emojis: if epoch == u32::MAX {
                ["🌟", "🐶", "🚲", "🍎"].map(String::from)
            } else {
                ["🐱", "🌳", "🚀", "🍋"].map(String::from)
            },
        };
        let source = Arc::new(Mutex::new(Some(CallRoomSnapshot {
            call: call.clone(),
            remotes: None,
            verification: code(7),
        })));
        let read = source.clone();
        start_call_presentation_with(&window, move || {
            let snapshot = read.lock().unwrap().clone();
            async move { snapshot }
        });
        let assert_code = |version: &str, expected: [&str; 4]| {
            let data = window.global::<crate::CallView>().get_active_call_data();
            assert_eq!(data.verification_key_version.as_str(), version);
            assert_eq!(
                [
                    data.verification_emoji_1.as_str(),
                    data.verification_emoji_2.as_str(),
                    data.verification_emoji_3.as_str(),
                    data.verification_emoji_4.as_str(),
                ],
                expected
            );
        };
        pump(&window, 100);
        assert_code("7", ["🐱", "🌳", "🚀", "🍋"]);
        source.lock().unwrap().as_mut().unwrap().verification = code(u32::MAX);
        pump(&window, 1100);
        assert_code("4294967295", ["🌟", "🐶", "🚲", "🍎"]);
        source.lock().unwrap().as_mut().unwrap().verification = Verification::WaitingForKey;
        pump(&window, 1100);
        assert_code("", ["", "", "", ""]);
        // A fresh key must replace every slot after pending, in the wire order.
        source.lock().unwrap().as_mut().unwrap().verification = code(9);
        pump(&window, 1100);
        assert_code("9", ["🐱", "🌳", "🚀", "🍋"]);
        // Handshake snapshots preserve the existing SAS.
        source.lock().unwrap().as_mut().unwrap().verification = Verification::ExistingHandshake;
        let read = source.clone();
        start_call_presentation_with(&window, move || {
            let snapshot = read.lock().unwrap().clone();
            async move { snapshot }
        });
        pump(&window, 100);
        assert_code("", ["🐱", "🌳", "🚀", "🍋"]);
        // A pending result from another core call cannot erase this code.
        source.lock().unwrap().as_mut().unwrap().call.id = chatter_core::domain::ids::CallId::new();
        source.lock().unwrap().as_mut().unwrap().verification = Verification::WaitingForKey;
        pump(&window, 1100);
        assert_code("", ["🐱", "🌳", "🚀", "🍋"]);
        stop_call_timer();
        // Hold a real production snapshot in flight, replace UI, then release it.
        let (send, receive) = tokio::sync::oneshot::channel();
        let receive = Arc::new(Mutex::new(Some(receive)));
        start_call_presentation_with(&window, move || {
            let receive = receive.lock().unwrap().take();
            async move {
                match receive {
                    Some(receive) => receive.await.unwrap(),
                    None => None,
                }
            }
        });
        pump(&window, 100);
        let mut replacement = window.global::<crate::CallView>().get_active_call_data();
        replacement.call_id = "replacement".into();
        replacement.verification_key_version = "123".into();
        window
            .global::<crate::CallView>()
            .set_active_call_data(replacement);
        send.send(Some(CallRoomSnapshot {
            call,
            remotes: None,
            verification: Verification::WaitingForKey,
        }))
        .unwrap();
        pump(&window, 100);
        assert_code("123", ["🐱", "🌳", "🚀", "🍋"]);
        stop_call_timer();
    }

    #[test]
    fn call_presentation_restores_roster_and_refreshes_timer_with_identity_and_cancellation_guards()
    {
        i_slint_backend_testing::init_integration_test_with_system_time();
        let _runtime = runtime();
        verification_tracks_snapshot_with_identity_fences();
        room_roster_restores_mount_overwrite_and_tracks_departures_and_rejoin();
        let window = MainWindow::new().unwrap();
        let mut call = Call::new(ChannelId::new(), UserId::new(), CallType::Group);
        call.ring();
        let mut data = window.global::<crate::CallView>().get_active_call_data();
        data.call_id = call.id.to_string().into();
        window
            .global::<crate::CallView>()
            .set_active_call_data(data);
        let snapshot = Arc::new(Mutex::new(None::<Call>));
        let source = snapshot.clone();
        start_call_timer_with(&window, move || {
            let call = source.lock().unwrap().clone();
            async move { call }
        });
        pump(&window, 100);
        assert!(
            !window
                .global::<crate::CallView>()
                .get_active_call_data()
                .is_connected
        );
        *snapshot.lock().unwrap() = Some(call.clone());
        pump(&window, 1100);
        assert_eq!(
            window
                .global::<crate::CallView>()
                .get_active_call_data()
                .duration_seconds,
            0
        );
        assert!(
            !window
                .global::<crate::CallView>()
                .get_active_call_data()
                .is_connected
        );
        call.start();
        call.connected_at = Some(chrono::Utc::now() - chrono::Duration::seconds(40));
        *snapshot.lock().unwrap() = Some(call.clone());
        pump(&window, 1100);
        let data = window.global::<crate::CallView>().get_active_call_data();
        assert!(data.is_connected);
        assert!(
            data.duration_seconds >= 40,
            "late connection must replace the ringing snapshot"
        );
        let before = data.duration_seconds;
        pump(&window, 1100);
        assert!(
            window
                .global::<crate::CallView>()
                .get_active_call_data()
                .duration_seconds
                > before
        );

        // Core may replace its call before the corresponding UI mount.
        let mut other = Call::new(ChannelId::new(), UserId::new(), CallType::Group);
        other.start();
        other.connected_at = Some(chrono::Utc::now() - chrono::Duration::seconds(500));
        *snapshot.lock().unwrap() = Some(other);
        let before = window
            .global::<crate::CallView>()
            .get_active_call_data()
            .duration_seconds;
        pump(&window, 1100);
        assert_eq!(
            window
                .global::<crate::CallView>()
                .get_active_call_data()
                .duration_seconds,
            before
        );
        *snapshot.lock().unwrap() = Some(call.clone());

        // A queued result for this call cannot paint a replacement UI.
        let mut replacement = window.global::<crate::CallView>().get_active_call_data();
        replacement.call_id = "replacement".into();
        replacement.duration_seconds = 0;
        replacement.is_connected = false;
        window
            .global::<crate::CallView>()
            .set_active_call_data(replacement);
        pump(&window, 1100);
        assert_eq!(
            window
                .global::<crate::CallView>()
                .get_active_call_data()
                .duration_seconds,
            0
        );
        assert!(
            !window
                .global::<crate::CallView>()
                .get_active_call_data()
                .is_connected
        );
        stop_call_timer();

        // The UI back on this call adopts its snapshot.
        let mut restored = window.global::<crate::CallView>().get_active_call_data();
        restored.call_id = call.id.to_string().into();
        restored.channel_id = call.channel_id.to_string().into();
        window
            .global::<crate::CallView>()
            .set_active_call_data(restored);
        let source = snapshot.clone();
        start_call_timer_with(&window, move || {
            let call = source.lock().unwrap().clone();
            async move { call }
        });
        pump(&window, 100);
        assert!(
            window
                .global::<crate::CallView>()
                .get_active_call_data()
                .is_connected
        );
        assert!(
            window
                .global::<crate::CallView>()
                .get_active_call_data()
                .duration_seconds
                >= 40
        );
        stop_call_timer();
        let mut data = window.global::<crate::CallView>().get_active_call_data();
        data.duration_seconds = 0;
        data.is_connected = false;
        window
            .global::<crate::CallView>()
            .set_active_call_data(data);

        // Cancel while the core read is in flight, then let that read finish.
        let (send, receive) = tokio::sync::oneshot::channel();
        let receive = Arc::new(Mutex::new(Some(receive)));
        start_call_timer_with(&window, move || {
            let receive = receive.lock().unwrap().take().unwrap();
            async move { receive.await.unwrap() }
        });
        pump(&window, 100);
        stop_call_timer();
        send.send(Some(call)).unwrap();
        pump(&window, 100);
        assert_eq!(
            window
                .global::<crate::CallView>()
                .get_active_call_data()
                .duration_seconds,
            0
        );
        assert!(
            !window
                .global::<crate::CallView>()
                .get_active_call_data()
                .is_connected
        );
    }

    #[test]
    fn android_display_resize_skips_1080p_stage_but_keeps_ultrawide_and_pip() {
        // S25 880x1920 screen share on S9+ dock (1440x1420) or fullscreen: GPU scales directly.
        assert!(!should_cpu_resize_for_display(880, 1920, 1440, 1420, true));
        assert!(!should_cpu_resize_for_display(880, 1920, 1440, 2960, true));
        // Tiny PiP thumbnail (<1/4 pixels) still downscales off-UI-thread.
        assert!(should_cpu_resize_for_display(880, 1920, 200, 400, true));
        // Desktop 5120x1440 ultrawide (>2.1M px) still downscales before texture upload.
        assert!(should_cpu_resize_for_display(5120, 1440, 1440, 1420, true));
    }
}
