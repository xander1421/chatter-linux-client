//! Viewport observation and pixel publication only; loading lives in core.
//!
//! Runs on demand (woken by viewport scroll, message model mutations, focus,
//! and transfer completions) and stops its timer automatically once there are
//! no pending viewport decodes or retryable misses — zero wakeups while idle.
use crate::{ChatPane, MainWindow};
use chatter_core::media::performance_trace as trace;
use chatter_core::{client::ChatterClient, media::static_preview::StaticPreviewLoader};
use i_slint_core::model::{ModelChangeListener, ModelChangeListenerContainer};
use slint::{ComponentHandle, Model, Timer, TimerMode};
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    pin::Pin,
    sync::Arc,
    time::{Duration, Instant},
};

const POLL_INTERVAL: Duration = Duration::from_millis(80);
const RETRY_BACKOFF: Duration = Duration::from_secs(2);
const MAX_RETRY_ATTEMPTS: u8 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NextTick {
    Stop,
    Repeat(Duration),
    RetryOnce(Duration),
}

fn decide_next_tick(
    pending_count: usize,
    has_undispatched_ready: bool,
    min_retry_wait: Option<Duration>,
) -> NextTick {
    if pending_count > 0 || has_undispatched_ready {
        NextTick::Repeat(POLL_INTERVAL)
    } else if let Some(wait) = min_retry_wait {
        NextTick::RetryOnce(wait.max(POLL_INTERVAL))
    } else {
        NextTick::Stop
    }
}

struct StaticImagesModelWatch {
    queued: Cell<bool>,
}

impl StaticImagesModelWatch {
    fn changed(self: Pin<&Self>) {
        if self.queued.replace(true) {
            return;
        }
        Timer::single_shot(Duration::ZERO, || {
            MODEL_WATCH.with(|slot| {
                if let Some((_, watch)) = slot.borrow().as_ref() {
                    watch.queued.set(false);
                }
            });
            wake();
        });
    }
}

impl ModelChangeListener for StaticImagesModelWatch {
    fn row_changed(self: Pin<&Self>, _: usize) {
        self.changed();
    }
    fn row_added(self: Pin<&Self>, _: usize, _: usize) {
        self.changed();
    }
    fn row_removed(self: Pin<&Self>, _: usize, _: usize) {
        self.changed();
    }
    fn reset(self: Pin<&Self>) {
        self.changed();
    }
}

struct StaticImagesState {
    weak: slint::Weak<MainWindow>,
    client: Arc<ChatterClient>,
    loader: Arc<StaticPreviewLoader>,
    revision: u64,
    pending: HashMap<String, tokio_util::sync::CancellationToken>,
    retry: HashMap<String, (Instant, u8)>,
    settled: Option<(slint::ModelRc<crate::MessageItemData>, usize, usize, u64)>,
    /// Previous first-visible row, for scroll-direction-aware prewarm.
    last_first: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RunningTimerKind {
    Repeating,
    SingleShot,
}

thread_local! {
    static STATE: RefCell<Option<StaticImagesState>> = const { RefCell::new(None) };
    static TIMER: RefCell<Option<(RunningTimerKind, Timer)>> = const { RefCell::new(None) };
    static MODEL_WATCH: RefCell<Option<(
        slint::ModelRc<crate::MessageItemData>,
        Pin<Box<ModelChangeListenerContainer<StaticImagesModelWatch>>>,
    )>> = const { RefCell::new(None) };
}

fn attach_model_watch(messages: &slint::ModelRc<crate::MessageItemData>) -> bool {
    MODEL_WATCH.with(|slot| {
        let mut slot = slot.borrow_mut();
        if let Some((existing, _)) = slot.as_ref() {
            if *existing == *messages {
                return false;
            }
        }
        let watch = Box::pin(ModelChangeListenerContainer::new(StaticImagesModelWatch {
            queued: Cell::new(false),
        }));
        messages
            .model_tracker()
            .attach_peer(watch.as_ref().model_peer());
        *slot = Some((messages.clone(), watch));
        true
    })
}

fn stop_timer() {
    TIMER.with(|slot| {
        if let Some((_, timer)) = slot.borrow_mut().take() {
            timer.stop();
        }
    });
}

fn apply_schedule(next: NextTick) {
    match next {
        NextTick::Stop => stop_timer(),
        NextTick::Repeat(interval) => {
            TIMER.with(|slot| {
                let mut slot = slot.borrow_mut();
                if matches!(slot.as_ref(), Some((RunningTimerKind::Repeating, t)) if t.running()) {
                    return;
                }
                if let Some((_, old)) = slot.take() {
                    old.stop();
                }
                let timer = Timer::default();
                timer.start(TimerMode::Repeated, interval, || {
                    run_step_and_schedule();
                });
                *slot = Some((RunningTimerKind::Repeating, timer));
            });
        }
        NextTick::RetryOnce(delay) => {
            TIMER.with(|slot| {
                let mut slot = slot.borrow_mut();
                if let Some((_, old)) = slot.take() {
                    old.stop();
                }
                let timer = Timer::default();
                timer.start(TimerMode::SingleShot, delay, || {
                    run_step_and_schedule();
                });
                *slot = Some((RunningTimerKind::SingleShot, timer));
            });
        }
    }
}

fn run_step_and_schedule() {
    let next = STATE.with(|slot| {
        let Ok(mut guard) = slot.try_borrow_mut() else {
            // Re-entrant call while already stepping (e.g. model mutation from
            // synchronous cache restore): keep a single tick scheduled if needed.
            return Some(NextTick::RetryOnce(Duration::ZERO));
        };
        let state = guard.as_mut()?;
        Some(step(state))
    });
    if let Some(next) = next {
        apply_schedule(next);
    } else {
        stop_timer();
    }
}

/// Wake the static-image prewarm loop on demand (scroll, message change, focus).
pub(crate) fn wake() {
    STATE.with(|slot| {
        if let Ok(mut guard) = slot.try_borrow_mut() {
            if let Some(state) = guard.as_mut() {
                state.settled = None;
            }
        }
    });
    run_step_and_schedule();
}

/// Wake after an attachment finishes downloading so any earlier backoff resets.
pub(crate) fn wake_with_retry_reset() {
    STATE.with(|slot| {
        if let Ok(mut guard) = slot.try_borrow_mut() {
            if let Some(state) = guard.as_mut() {
                state.settled = None;
                state.retry.clear();
            }
        }
    });
    run_step_and_schedule();
}

fn on_task_done() {
    run_step_and_schedule();
}

pub fn wire(window: &MainWindow, client: &Arc<ChatterClient>) {
    stop_timer();
    MODEL_WATCH.with(|slot| slot.borrow_mut().take());
    let state = StaticImagesState {
        weak: window.as_weak(),
        client: client.clone(),
        loader: Arc::new(StaticPreviewLoader::default()),
        revision: client.session_revision(),
        pending: HashMap::new(),
        retry: HashMap::new(),
        settled: None,
        last_first: usize::MAX,
    };
    STATE.with(|slot| *slot.borrow_mut() = Some(state));
    // Run one initial pass: if no conversation rows are visible yet (e.g. at
    // boot / login screen), this attaches the model watcher and leaves the
    // timer stopped until rows actually appear.
    run_step_and_schedule();
}

fn step(state: &mut StaticImagesState) -> NextTick {
    let Some(window) = state.weak.upgrade() else {
        return NextTick::Stop;
    };
    if state.client.session_revision() != state.revision
        || !state.client.is_app_visible()
        || !state.loader.is_current()
    {
        let _reset = trace::section(c"chatter.media.static.ui_reset");
        for token in state.pending.values() {
            token.cancel();
        }
        state.pending.clear();
        state.retry.clear();
        state.settled = None;
        state.loader = Arc::new(StaticPreviewLoader::default());
        state.revision = state.client.session_revision();
    }
    if !state.client.is_app_visible() {
        return NextTick::Stop;
    }
    let pane = window.global::<ChatPane>();
    let messages = pane.get_messages();
    if attach_model_watch(&messages) {
        state.retry.clear();
        state.settled = None;
    }
    if pane.get_message_last_visible_row() < 0 {
        let _hidden = trace::section(c"chatter.media.static.ui_no_rows");
        for token in state.pending.values() {
            token.cancel();
        }
        state.pending.clear();
        return NextTick::Stop;
    }
    let first = pane.get_message_first_visible_row().max(0) as usize;
    let last = pane.get_message_last_visible_row().max(0) as usize;
    let model_revision = messages
        .as_any()
        .downcast_ref::<crate::bin_ui::message_model::MessageModel>()
        .map(|model| model.revision.get());
    let current = model_revision.map(|revision| (messages.clone(), first, last, revision));
    if current.is_some() && current == state.settled && state.pending.is_empty() {
        return NextTick::Stop;
    }
    let mut visible = HashSet::new();
    let mut candidates = Vec::new();
    // Scroll-direction-aware prewarm cushion (was a symmetric ±8). Decode a
    // generous band ahead in the travel direction plus a small trailing band,
    // so opening a conversation and scrolling hit warm RAM (~2ms) and paint on
    // the first frame instead of decoding reactively after the row is on
    // screen (the "pop-in"). Variable-height rows make indices approximate.
    // Bounded: rows beyond the band are still cancelled below, so peak decode
    // and memory stay ~band-sized. The per-album cap (album_index >= 10) and
    // the pending cap of 12 bound it further.
    let (above, below) = if state.last_first == usize::MAX || first == state.last_first {
        (16usize, 16usize) // open / at rest: symmetric
    } else if first > state.last_first {
        (8usize, 24usize) // scrolling toward newer/higher rows: lead below
    } else {
        (24usize, 8usize) // scrolling toward older/lower rows: lead above
    };
    state.last_first = first;
    let last_row = messages.row_count().saturating_sub(1);
    // Viewport first so a scroll during prewarm fills the visible rows before
    // the cushion (core's Semaphore(3) takes candidates in dispatch order).
    let rows = (first..=last.min(last_row))
        .chain(first.saturating_sub(above)..first)
        .chain((last + 1)..=(last + below).min(last_row));
    for row in rows {
        let Some(message) = messages.row_data(row) else {
            continue;
        };
        let attachments = message.attachments;
        for att_idx in 0..attachments.row_count() {
            let Some(mut attachment) = attachments.row_data(att_idx) else {
                continue;
            };
            if !attachment.is_image
                || attachment.mime_type == "image/gif"
                || attachment.filename.to_lowercase().ends_with(".gif")
                || (attachment.album_count >= 2 && attachment.album_index >= 10)
                || attachment.has_thumbnail
            {
                continue;
            }
            let id = attachment.id.to_string();
            // Reuse warm decoded pixels from decode_cache synchronously before
            // invoking StaticPreviewLoader (avoids duplicating into core's cache).
            if let Some(pixels) = crate::bin_ui::decode_cache::cached_thumbnail(&id, 0) {
                attachment.thumbnail = slint::Image::from_rgba8(pixels);
                attachment.has_thumbnail = true;
                attachments.set_row_data(att_idx, attachment);
                continue;
            }
            visible.insert(id.clone());
            candidates.push(id);
        }
    }
    state.pending.retain(|id, token| {
        if !visible.contains(id) {
            let _cancel = trace::section(c"chatter.media.static.ui_cancel_offscreen");
            token.cancel();
            false
        } else {
            true
        }
    });
    state.retry.retain(|id, _| visible.contains(id));
    state.pending.retain(|_, token| !token.is_cancelled());

    let mut has_undispatched_ready = false;
    let mut min_retry_wait: Option<Duration> = None;

    for id in candidates {
        if state.pending.contains_key(&id) {
            continue;
        }
        if let Some((at, attempts)) = state.retry.get(&id).copied() {
            if attempts >= MAX_RETRY_ATTEMPTS {
                continue;
            }
            let elapsed = at.elapsed();
            if elapsed < RETRY_BACKOFF {
                let remaining = RETRY_BACKOFF - elapsed;
                min_retry_wait = Some(match min_retry_wait {
                    Some(prev) => prev.min(remaining),
                    None => remaining,
                });
                continue;
            }
        }
        // Dispatch the whole visible set up to 12 at once instead of 3 per
        // tick so an album fills smoothly; core's Semaphore(3) caps decode
        // concurrency regardless.
        if state.pending.len() >= 12 {
            has_undispatched_ready = true;
            break;
        }
        let Ok(attachment_id) = id.parse() else {
            continue;
        };
        let token = tokio_util::sync::CancellationToken::new();
        let job = trace::Job::new();
        job.event(c"chatter.media.static.demand");
        let demand = job.span(c"chatter.media.static.demand_to_publish");
        let queued = job.span(c"chatter.media.static.runtime_queue");
        state.pending.insert(id.clone(), token.clone());
        let attempts = state
            .retry
            .get(&id)
            .map(|(_, count)| count.saturating_add(1))
            .unwrap_or(1);
        state.retry.insert(id.clone(), (Instant::now(), attempts));
        let generation = crate::bin_ui::decode_cache::thumbnail_generation();
        let loader = state.loader.clone();
        let client = state.client.clone();
        let weak = state.weak.clone();
        let owner =
            super::history_owner::HistoryOwner::capture(&client, client.active_conversation());
        crate::rt_handle().spawn(async move {
            drop(queued);
            let result = loader
                .clone()
                // 768 = INLINE_THUMBNAIL_MAX_SIZE: match the sidecar's native
                // resolution so inline images are crisp on a HiDPI phone (640
                // downscaled them below the bubble's physical pixels).
                .load_traced(client.clone(), attachment_id, 768, token.clone(), job)
                .await;
            // Mark completion even on failure; the next pass can retry sidecars
            // that arrived after the row was first displayed, or stop the timer
            // once all work settles.
            token.cancel();
            let Some(result) = result else {
                job.event(c"chatter.media.static.no_result");
                let _ = slint::invoke_from_event_loop(on_task_done);
                return;
            };
            let pixels = {
                let _copy = trace::section(c"chatter.media.static.pixel_copy");
                slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(
                    &result.rgba,
                    result.width,
                    result.height,
                )
            };
            // Warm RAM cache (ref-shared with the row below), so scrolling the
            // row off and back restores synchronously in refresh_visible_media
            // instead of re-decoding here — the re-entry "pop-in".
            crate::bin_ui::decode_cache::put_thumbnail_pixels(&id, generation, &pixels);
            let publication = job.span(c"chatter.media.static.ui_queue");
            let scheduled = slint::invoke_from_event_loop(move || {
                drop(publication);
                let _demand = demand;
                let _publish = trace::section(c"chatter.media.static.ui_publish");
                if owner.is_current() && client.is_app_visible() && loader.is_current() {
                    if let Some(window) = weak.upgrade() {
                        let messages = window.global::<ChatPane>().get_messages();
                        let first = window
                            .global::<ChatPane>()
                            .get_message_first_visible_row()
                            .max(0) as usize;
                        let last = window
                            .global::<ChatPane>()
                            .get_message_last_visible_row()
                            .max(0) as usize;
                        for row in first.saturating_sub(8)
                            ..=(last + 8).min(messages.row_count().saturating_sub(1))
                        {
                            let Some(message) = messages.row_data(row) else {
                                continue;
                            };
                            let attachments = message.attachments;
                            for index in 0..attachments.row_count() {
                                let Some(mut attachment) = attachments.row_data(index) else {
                                    continue;
                                };
                                if attachment.id.as_str() != id.as_str() {
                                    continue;
                                }
                                attachment.thumbnail = slint::Image::from_rgba8(pixels.clone());
                                attachment.has_thumbnail = true;
                                // Dimensions come from stored metadata in the core
                                // mapping (converters/attachment.rs sets width/height
                                // from meta.width/height); the reserved box is final
                                // on first layout, so no post-decode write-back / reflow.
                                attachments.set_row_data(index, attachment);
                                job.event(c"chatter.media.static.published");
                            }
                        }
                    }
                } else {
                    job.event(c"chatter.media.static.ui_invalid");
                }
                on_task_done();
            });
            if scheduled.is_err() {
                let _ = slint::invoke_from_event_loop(on_task_done);
            }
        });
    }
    state.pending.retain(|_, token| !token.is_cancelled());
    trace::counter(
        c"chatter.media.static.ui_pending",
        state.pending.len() as i64,
    );

    let next = decide_next_tick(state.pending.len(), has_undispatched_ready, min_retry_wait);
    if next == NextTick::Stop {
        state.settled = current;
    }
    next
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timer_stops_when_idle_and_polls_only_while_work_remains() {
        assert_eq!(decide_next_tick(0, false, None), NextTick::Stop);
        assert_eq!(
            decide_next_tick(2, false, None),
            NextTick::Repeat(POLL_INTERVAL)
        );
        assert_eq!(
            decide_next_tick(0, true, None),
            NextTick::Repeat(POLL_INTERVAL)
        );
        assert_eq!(
            decide_next_tick(0, false, Some(Duration::from_millis(1500))),
            NextTick::RetryOnce(Duration::from_millis(1500))
        );
        // Short remaining backoff still clamps up to POLL_INTERVAL to prevent spin.
        assert_eq!(
            decide_next_tick(0, false, Some(Duration::from_millis(1))),
            NextTick::RetryOnce(POLL_INTERVAL)
        );
    }
}
