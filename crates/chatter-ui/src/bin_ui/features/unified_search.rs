//! Unified search wiring — top-bar palette merging conversation navigation
//! ("Jump to") with message-content search ("Messages").
//!
//! Subsumes the former `quick_switcher.rs` and the search half of `header.rs`.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};

use chatter_core::client::ChatterClient;
use chatter_core::client::SearchQuery;
use chatter_core::domain::channel::ChannelType;
use chatter_core::ui::preview_fragments;

use crate::{CalendarDay, MainWindow, QuickSwitcherItem, SearchResult, SearchResultChannel};

/// Wire all unified-search callbacks.
pub fn wire(window: &MainWindow, ui_ctx: &Arc<ChatterClient>) {
    let requests = Arc::new(Mutex::new(SearchRequests::default()));
    let recent_mode = Arc::new(Mutex::new(None));
    wire_session(window, ui_ctx, requests.clone());
    wire_opened(window, ui_ctx, requests.clone(), recent_mode);
    wire_closed(window, ui_ctx, requests.clone());
    wire_changed(window, ui_ctx, requests.clone());
    wire_conversation_selected(window, ui_ctx, requests.clone());
    wire_message_selected(window, ui_ctx, requests.clone());
    wire_channel_selected(window, ui_ctx);
    wire_resolve(window, ui_ctx, requests.clone());
    wire_person_selected(window, ui_ctx, requests);
    wire_filters(window);
    wire_recents(window, ui_ctx);
    wire_calendar(window);
    wire_picker(window, ui_ctx);
    wire_more(window);
}

fn wire_more(window: &MainWindow) {
    let weak = window.as_weak();
    window
        .global::<crate::SearchPane>()
        .on_unified_search_show_more(move |section| {
            let Some(w) = weak.upgrade() else { return };
            let slots: &[usize] = match section.as_str() {
                "all" => &[2, 3, 4, 5, 6],
                "messages" => &[2],
                "media" => &[3],
                "files" => &[4],
                "links" => &[5],
                "voice" => &[6],
                _ => return,
            };
            let mut limits = w
                .global::<crate::SearchPane>()
                .get_unified_search_page_limits()
                .iter()
                .collect::<Vec<_>>();
            if limits.len() != 7 {
                return;
            }
            let counts = w.global::<crate::SearchPane>().get_unified_search_counts();
            let mut changed = false;
            for &slot in slots {
                if counts.row_data(slot).unwrap_or_default() > limits[slot] {
                    limits[slot] = limits[slot].saturating_add(50);
                    changed = true;
                }
            }
            if !changed {
                return;
            }
            w.global::<crate::SearchPane>()
                .set_unified_search_page_limits(ModelRc::new(VecModel::from(limits)));
            w.global::<crate::SearchPane>()
                .invoke_unified_search_changed(
                    w.global::<crate::SearchPane>().get_unified_search_query(),
                );
        });
}

fn wire_picker(window: &MainWindow, ui_ctx: &Arc<ChatterClient>) {
    let weak = window.as_weak();
    let ui_ctx = ui_ctx.clone();
    let generation = Arc::new(AtomicU64::new(0));
    window
        .global::<crate::SearchPane>()
        .on_unified_search_picker_request(move |kind, query| {
            let Some(w) = weak.upgrade() else { return };
            if !w.global::<crate::SearchPane>().get_unified_search_open() {
                return;
            }
            w.global::<crate::SearchPane>()
                .set_unified_search_picker_options(ModelRc::new(VecModel::default()));
            w.global::<crate::SearchPane>()
                .set_unified_search_picker_searching(true);
            let ticket = generation.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
            let generation = generation.clone();
            let session = ui_ctx.auth_snapshot().session_revision;
            let ui_ctx = ui_ctx.clone();
            let weak = weak.clone();
            let kind = kind.to_string();
            let query = query.to_string();
            let generation_cache = crate::bin_ui::decode_cache::thumbnail_generation();
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(120)).await;
                if generation.load(Ordering::Relaxed) != ticket
                    || ui_ctx.auth_snapshot().session_revision != session
                {
                    return;
                }
                let ui_ctx_bg = ui_ctx.clone();
                let Ok(rows) = tokio::task::spawn_blocking(move || {
                    let rows = ui_ctx_bg.search_filter_options(&kind, &query);
                    for option in &rows {
                        if let Some(bytes) = option.avatar.as_deref() {
                            crate::bin_ui::decode_cache::avatar_guarded(bytes, generation_cache);
                        }
                    }
                    rows
                })
                .await
                else {
                    return;
                };
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(w) = weak.upgrade() else { return };
                    if generation.load(Ordering::Relaxed) != ticket
                        || ui_ctx.auth_snapshot().session_revision != session
                        || !w.global::<crate::SearchPane>().get_unified_search_open()
                    {
                        return;
                    }
                    let rows = rows
                        .into_iter()
                        .map(|option| {
                            let avatar = option
                                .avatar
                                .as_deref()
                                .and_then(crate::bin_ui::converters::avatar_bytes_to_image);
                            QuickSwitcherItem {
                                id: option.id.into(),
                                name: option.name.into(),
                                conv_type: option.kind.into(),
                                presence_status: "".into(),
                                unread_count: 0,
                                private_channel: false,
                                has_avatar: avatar.is_some(),
                                avatar: avatar.unwrap_or_default(),
                            }
                        })
                        .collect::<Vec<_>>();
                    w.global::<crate::SearchPane>()
                        .set_unified_search_picker_options(ModelRc::new(VecModel::from(rows)));
                    w.global::<crate::SearchPane>()
                        .set_unified_search_picker_searching(false);
                });
            });
        });
}

fn month_name(month: u32) -> String {
    match month {
        1 => chatter_i18n::tr("January"),
        2 => chatter_i18n::tr("February"),
        3 => chatter_i18n::tr("March"),
        4 => chatter_i18n::tr("April"),
        5 => chatter_i18n::tr("May"),
        6 => chatter_i18n::tr("June"),
        7 => chatter_i18n::tr("July"),
        8 => chatter_i18n::tr("August"),
        9 => chatter_i18n::tr("September"),
        10 => chatter_i18n::tr("October"),
        11 => chatter_i18n::tr("November"),
        12 => chatter_i18n::tr("December"),
        _ => String::new(),
    }
}

/// Chrono's English `%b`: three letters, "Sep" not "Sept".
fn month_abbr(month: u32) -> String {
    match month {
        1 => chatter_i18n::tr("Jan"),
        2 => chatter_i18n::tr("Feb"),
        3 => chatter_i18n::tr("Mar"),
        4 => chatter_i18n::tr("Apr"),
        5 => chatter_i18n::trc("month abbreviation", "May"),
        6 => chatter_i18n::tr("Jun"),
        7 => chatter_i18n::tr("Jul"),
        8 => chatter_i18n::tr("Aug"),
        9 => chatter_i18n::tr("Sep"),
        10 => chatter_i18n::tr("Oct"),
        11 => chatter_i18n::tr("Nov"),
        12 => chatter_i18n::tr("Dec"),
        _ => String::new(),
    }
}

fn wire_calendar(window: &MainWindow) {
    use chrono::Datelike;
    let today = chrono::Local::now().date_naive();
    let month = Arc::new(Mutex::new(
        chrono::NaiveDate::from_ymd_opt(today.year(), today.month(), 1).unwrap(),
    ));
    let weak = window.as_weak();
    window
        .global::<crate::SearchPane>()
        .on_unified_search_calendar_shift(move |delta| {
            let Some(w) = weak.upgrade() else { return };
            let mut current = lock_unpoisoned(&month);
            if delta != 0 {
                let index = current.year() * 12 + current.month0() as i32 + delta;
                let year = index.div_euclid(12);
                let month = index.rem_euclid(12) as u32 + 1;
                let Some(next) = chrono::NaiveDate::from_ymd_opt(year, month, 1) else {
                    return;
                };
                *current = next;
            }
            let month_label =
                chatter_i18n::trf("{0} {1}", &[&month_name(current.month()), &current.year()]);
            w.global::<crate::SearchPane>()
                .set_unified_search_calendar_month(month_label.into());
            let offset = current.weekday().num_days_from_monday() as i64;
            let first = *current - chrono::Duration::days(offset);
            let today = chrono::Local::now().date_naive();
            let days = (0..42)
                .map(|i| {
                    let date = first + chrono::Duration::days(i);
                    CalendarDay {
                        date: date.format("%Y-%m-%d").to_string().into(),
                        label: date.day().to_string().into(),
                        in_month: date.month() == current.month(),
                        is_today: date == today,
                        short: chatter_i18n::trfc(
                            "day month",
                            "{0} {1}",
                            &[&date.day(), &month_abbr(date.month())],
                        )
                        .into(),
                    }
                })
                .collect::<Vec<_>>();
            w.global::<crate::SearchPane>()
                .set_unified_search_calendar_days(ModelRc::new(VecModel::from(days)));
        });
}

fn wire_filters(window: &MainWindow) {
    let weak = window.as_weak();
    window
        .global::<crate::SearchPane>()
        .on_unified_search_filters_changed(move |_, _, _, _, _| {
            if let Some(w) = weak.upgrade() {
                w.global::<crate::SearchPane>()
                    .set_unified_search_selected_index(0);
                w.global::<crate::SearchPane>()
                    .set_unified_search_page_limits(ModelRc::new(VecModel::from(vec![50; 7])));
                w.global::<crate::SearchPane>()
                    .invoke_unified_search_changed(
                        w.global::<crate::SearchPane>().get_unified_search_query(),
                    );
            }
        });
}

fn set_recents(window: &MainWindow, rows: Vec<String>) {
    window
        .global::<crate::SearchPane>()
        .set_unified_search_recents(ModelRc::new(VecModel::from(
            rows.into_iter().map(SharedString::from).collect::<Vec<_>>(),
        )));
}

fn wire_recents(window: &MainWindow, ui_ctx: &Arc<ChatterClient>) {
    let weak = window.as_weak();
    window
        .global::<crate::SearchPane>()
        .on_unified_search_recent_selected(move |query| {
            if let Some(w) = weak.upgrade() {
                let pane = w.global::<crate::SearchPane>();
                pane.set_unified_search_query(query.clone());
                pane.set_unified_search_caret_end_seq(pane.get_unified_search_caret_end_seq() + 1);
                w.global::<crate::SearchPane>()
                    .invoke_unified_search_changed(query);
            }
        });
    let weak = window.as_weak();
    let clear_ctx = ui_ctx.clone();
    window
        .global::<crate::SearchPane>()
        .on_unified_search_recent_clear(move || {
            if let Some(w) = weak.upgrade() {
                set_recents(&w, clear_ctx.clear_recent_searches());
            }
        });
    let weak = window.as_weak();
    let ui_ctx = ui_ctx.clone();
    window
        .global::<crate::SearchPane>()
        .on_unified_search_recent_remove(move |query| {
            if let Some(w) = weak.upgrade() {
                set_recents(&w, ui_ctx.remove_recent_search(query.as_str()));
            }
        });
}

/// The person-lookup form of a query: trimmed, one leading `@` dropped.
/// People type handles the way the app shows them (`@nick.123`); the `@` is
/// display decoration, not part of the handle the lookup hashes.
fn person_query(q: &str) -> &str {
    let q = q.trim();
    q.strip_prefix('@').unwrap_or(q)
}

/// True when `q` is resolvable to a person: a full handle OR a pasted
/// `chatter://u/…` username link (shape check lives in core).
fn resolvable_person_query(q: &str) -> bool {
    chatter_core::ui::is_lookup_handle(q) || chatter_core::domain::UsernameLink::is_username_link(q)
}

/// On open: populate conversations (empty query → recent), clear messages.
fn wire_opened(
    window: &MainWindow,
    ui_ctx: &Arc<ChatterClient>,
    requests: Arc<Mutex<SearchRequests>>,
    recent_mode: Arc<Mutex<Option<bool>>>,
) {
    // Chat menu "Search in chat": open search scoped to the open conversation.
    {
        let weak = window.as_weak();
        let ui_ctx = ui_ctx.clone();
        window
            .global::<crate::ChatPane>()
            .on_search_in_chat_clicked(move || {
                let Some(w) = weak.upgrade() else { return };
                let pane = w.global::<crate::SearchPane>();
                if let Some((id, name)) = ui_ctx.active_search_scope() {
                    pane.set_unified_search_in(id.into());
                    pane.set_unified_search_in_label(name.into());
                    pane.set_unified_search_query("".into());
                    CHAT_SCOPED.store(true, std::sync::atomic::Ordering::Relaxed);
                }
                pane.set_unified_search_selected_index(0);
                pane.set_unified_search_open(true);
                pane.invoke_unified_search_opened();
                // The closing chat menu takes focus back after the overlay
                // focused its field; focus it again once that has settled.
                let weak = w.as_weak();
                slint::Timer::single_shot(std::time::Duration::from_millis(50), move || {
                    if let Some(w) = weak.upgrade() {
                        let pane = w.global::<crate::SearchPane>();
                        pane.set_unified_search_caret_end_seq(
                            pane.get_unified_search_caret_end_seq() + 1,
                        );
                    }
                });
            });
    }
    let weak = window.as_weak();
    let ui_ctx = ui_ctx.clone();
    window
        .global::<crate::SearchPane>()
        .on_unified_search_opened(move || {
            if let Some(w) = weak.upgrade() {
                let mode = ui_ctx.anon_mode_enabled();
                w.global::<crate::SearchPane>()
                    .set_unified_search_page_limits(ModelRc::new(VecModel::from(vec![50; 7])));
                let mut previous_mode = lock_unpoisoned(&recent_mode);
                if previous_mode.is_some_and(|previous| previous != mode) {
                    w.global::<crate::SearchPane>()
                        .set_unified_search_recents(ModelRc::new(VecModel::default()));
                    w.global::<crate::SearchPane>()
                        .set_unified_search_from("".into());
                    w.global::<crate::SearchPane>()
                        .set_unified_search_in("".into());
                    w.global::<crate::SearchPane>()
                        .set_unified_search_from_label("".into());
                    w.global::<crate::SearchPane>()
                        .set_unified_search_in_label("".into());
                }
                *previous_mode = Some(mode);
                let recents_ctx = ui_ctx.clone();
                let recents_weak = weak.clone();
                let session = ui_ctx.auth_snapshot().session_revision;
                tokio::task::spawn_blocking(move || {
                    let recents = recents_ctx.recent_searches();
                    let _ = slint::invoke_from_event_loop(move || {
                        if recents_ctx.auth_snapshot().session_revision != session
                            || recents_ctx.anon_mode_enabled() != mode
                        {
                            return;
                        }
                        if let Some(w) = recents_weak.upgrade() {
                            if w.global::<crate::SearchPane>().get_unified_search_open() {
                                set_recents(&w, recents);
                            }
                        }
                    });
                });
                lock_unpoisoned(&requests).invalidate(session, "");
                // `invoke_unified_search_changed` clears rows immediately; skip
                // doing it twice on the opening frame.
                w.global::<crate::SearchPane>()
                    .invoke_unified_search_changed(
                        w.global::<crate::SearchPane>().get_unified_search_query(),
                    );
            }
        });
}

/// Account transitions retire both pending requests and already painted rows.
/// Subscribe before spawning so an immediate logout cannot be missed.
fn wire_session(
    window: &MainWindow,
    ui_ctx: &Arc<ChatterClient>,
    requests: Arc<Mutex<SearchRequests>>,
) {
    let weak = window.as_weak();
    let auth = ui_ctx.clone();
    let mut events = auth.subscribe_auth_snapshots();
    let mut revision = auth.auth_snapshot().session_revision;
    tokio::spawn(async move {
        loop {
            if matches!(
                events.recv().await,
                Err(tokio::sync::broadcast::error::RecvError::Closed)
            ) {
                break;
            }
            let next = auth.auth_snapshot().session_revision;
            if revision == next {
                continue;
            }
            revision = next;
            // Invalidate immediately, even before the UI processes the reset.
            lock_unpoisoned(&requests).invalidate(next, "");
            let requests = requests.clone();
            let weak = weak.clone();
            let auth = auth.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if auth.auth_snapshot().session_revision != next {
                    return;
                }
                if let Some(w) = weak.upgrade() {
                    lock_unpoisoned(&requests).invalidate(next, "");
                    clear_search_rows(&w);
                    w.global::<crate::SearchPane>()
                        .set_unified_search_conversations(ModelRc::new(VecModel::default()));
                    w.global::<crate::SearchPane>()
                        .set_unified_search_recents(ModelRc::new(VecModel::default()));
                    w.global::<crate::SearchPane>()
                        .set_unified_search_query("".into());
                    w.global::<crate::SearchPane>()
                        .set_unified_search_from("".into());
                    w.global::<crate::SearchPane>()
                        .set_unified_search_in("".into());
                    w.global::<crate::SearchPane>()
                        .set_unified_search_from_label("".into());
                    w.global::<crate::SearchPane>()
                        .set_unified_search_in_label("".into());
                    w.global::<crate::SearchPane>()
                        .set_unified_search_open(false);
                }
            });
        }
    });
}

/// Closing invalidates requests even if the same query is reopened later.
fn wire_closed(
    window: &MainWindow,
    ui_ctx: &Arc<ChatterClient>,
    requests: Arc<Mutex<SearchRequests>>,
) {
    let weak = window.as_weak();
    let ui_ctx = ui_ctx.clone();
    window
        .global::<crate::SearchPane>()
        .on_unified_search_closed(move || {
            lock_unpoisoned(&requests).invalidate(ui_ctx.auth_snapshot().session_revision, "");
            if let Some(w) = weak.upgrade() {
                let query = w
                    .global::<crate::SearchPane>()
                    .get_unified_search_query()
                    .trim()
                    .to_string();
                if !query.is_empty() {
                    let remember_ctx = ui_ctx.clone();
                    let remember_weak = weak.clone();
                    let session = ui_ctx.auth_snapshot().session_revision;
                    tokio::task::spawn_blocking(move || {
                        let recents = remember_ctx.remember_search(&query);
                        let _ = slint::invoke_from_event_loop(move || {
                            if remember_ctx.auth_snapshot().session_revision != session {
                                return;
                            }
                            if let Some(w) = remember_weak.upgrade() {
                                set_recents(&w, recents);
                            }
                        });
                    });
                }
                // A scope set by "Search in chat" ends with that search; the
                // next Ctrl+K searches everything again.
                if CHAT_SCOPED.swap(false, std::sync::atomic::Ordering::Relaxed) {
                    let pane = w.global::<crate::SearchPane>();
                    pane.set_unified_search_in("".into());
                    pane.set_unified_search_in_label("".into());
                    pane.set_unified_search_query("".into());
                }
                clear_search_rows(&w);
            }
        });
}

/// Whether the open search was scoped by the chat menu's "Search in chat".
static CHAT_SCOPED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn clear_search_rows(w: &MainWindow) {
    w.global::<crate::SearchPane>()
        .set_unified_search_picker_options(ModelRc::new(VecModel::default()));
    w.global::<crate::SearchPane>()
        .set_unified_search_picker_searching(false);
    w.global::<crate::SearchPane>()
        .set_unified_search_messages(ModelRc::new(VecModel::default()));
    w.global::<crate::SearchPane>()
        .set_unified_search_discover_channels(ModelRc::new(VecModel::default()));
    w.global::<crate::SearchPane>()
        .set_unified_search_counts(ModelRc::new(VecModel::from(vec![0; 7])));
    w.global::<crate::SearchPane>()
        .set_unified_search_thumbnails(ModelRc::new(VecModel::default()));
    w.global::<crate::SearchPane>()
        .set_unified_search_has_thumbnails(ModelRc::new(VecModel::default()));
    w.global::<crate::SearchPane>()
        .set_unified_search_message_kinds(ModelRc::new(VecModel::default()));
    w.global::<crate::SearchPane>()
        .set_unified_search_searching(false);
    w.global::<crate::SearchPane>()
        .set_unified_search_selected_index(0);
    w.global::<crate::SearchPane>()
        .set_unified_search_person_status("".into());
    w.global::<crate::SearchPane>()
        .set_unified_search_person_id("".into());
    w.global::<crate::SearchPane>()
        .set_unified_search_person_name("".into());
    w.global::<crate::SearchPane>()
        .set_unified_search_person_handle("".into());
    w.global::<crate::SearchPane>()
        .set_unified_search_person_error("".into());
    w.global::<crate::SearchPane>()
        .set_unified_search_query_is_handle(false);
}

/// Whether a query may go to the server's public-channel search. Never in
/// Shield, and never while the search is scoped to one chat: that text is
/// about the chat's messages, which only this device holds.
fn discovers_channels(query: &str, category: &str, in_chat: &str, shield: bool) -> bool {
    !shield && in_chat.is_empty() && !query.trim().is_empty() && matches!(category, "all" | "chats")
}

/// On query change: filter conversations (sync, core) + search messages (bg).
fn wire_changed(
    window: &MainWindow,
    ui_ctx: &Arc<ChatterClient>,
    requests: Arc<Mutex<SearchRequests>>,
) {
    let weak = window.as_weak();
    let ui_ctx = ui_ctx.clone();
    window
        .global::<crate::SearchPane>()
        .on_unified_search_changed(move |query: SharedString| {
            let query_str = query.to_string();
            if let Some(w) = weak.upgrade() {
                if !lock_unpoisoned(&requests).same_query(&query_str) {
                    w.global::<crate::SearchPane>()
                        .set_unified_search_page_limits(ModelRc::new(VecModel::from(vec![50; 7])));
                }
            }
            let ticket = lock_unpoisoned(&requests)
                .invalidate(ui_ctx.auth_snapshot().session_revision, &query_str);

            // People: flag handle-shaped queries (enables the resolve-on-Enter
            // prompt) and invalidate any prior resolution for the new query.
            if let Some(w) = weak.upgrade() {
                clear_search_rows(&w);
                set_conversations(&w, Vec::new());
                let person = person_query(&query_str);
                w.global::<crate::SearchPane>()
                    .set_unified_search_query_is_handle(resolvable_person_query(person));
                w.global::<crate::SearchPane>()
                    .set_unified_search_person_handle(person.into());
                w.global::<crate::SearchPane>()
                    .set_unified_search_person_status("".into());
            }

            // Debounce the database-backed conversation scan and apply only the
            // current request's rows on the event loop.
            let conversations_ctx = ui_ctx.clone();
            let conversations_requests = requests.clone();
            let conversations_weak = weak.clone();
            let conversations_query = query_str.clone();
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(160)).await;
                if !lock_unpoisoned(&conversations_requests)
                    .pending(ticket, conversations_ctx.auth_snapshot().session_revision)
                {
                    return;
                }
                let ctx_bg = conversations_ctx.clone();
                let Ok(entries) = tokio::task::spawn_blocking(move || {
                    ctx_bg.quick_switcher_entries(&conversations_query)
                })
                .await
                else {
                    return;
                };
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(w) = conversations_weak.upgrade() else {
                        return;
                    };
                    if !w.global::<crate::SearchPane>().get_unified_search_open()
                        || !lock_unpoisoned(&conversations_requests)
                            .pending(ticket, conversations_ctx.auth_snapshot().session_revision)
                    {
                        return;
                    }
                    let count = entries.len() as i32;
                    let category = w
                        .global::<crate::SearchPane>()
                        .get_unified_search_category();
                    if matches!(category.as_str(), "all" | "chats") {
                        set_conversations(&w, conversation_items(entries));
                    } else {
                        set_conversations(&w, Vec::new());
                    }
                    let mut counts = w
                        .global::<crate::SearchPane>()
                        .get_unified_search_counts()
                        .iter()
                        .collect::<Vec<_>>();
                    if counts.len() == 7 {
                        counts[1] = count;
                        counts[0] = count + counts[2..].iter().sum::<i32>();
                        w.global::<crate::SearchPane>()
                            .set_unified_search_counts(ModelRc::new(VecModel::from(counts)));
                    }
                });
            });

            // Public channels (discover): server search, shown as its own
            // section so a public channel can be found and joined from search.
            // Only for the conversation-bearing categories; member channels are
            // dropped here because they already list under "Jump to".
            if weak.upgrade().is_some_and(|w| {
                let pane = w.global::<crate::SearchPane>();
                discovers_channels(
                    &query_str,
                    pane.get_unified_search_category().as_str(),
                    pane.get_unified_search_in().as_str(),
                    ui_ctx.anon_mode_enabled(),
                )
            }) {
                let channels_ctx = ui_ctx.clone();
                let channels_requests = requests.clone();
                let channels_weak = weak.clone();
                let channels_query = query_str.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                    if !lock_unpoisoned(&channels_requests)
                        .pending(ticket, channels_ctx.auth_snapshot().session_revision)
                    {
                        return;
                    }
                    let Ok(found) = channels_ctx
                        .search_channels_filtered(&channels_query, 20, 0, vec![ChannelType::Public])
                        .await
                    else {
                        return;
                    };
                    // slint::Image is !Send: ship raw bytes, build rows on the loop.
                    let raw: Vec<(String, String, String, Option<Vec<u8>>)> = found
                        .into_iter()
                        .filter(|ch| !channels_ctx.is_channel_member(&ch.id))
                        .map(|ch| {
                            (
                                ch.id.to_string(),
                                ch.name,
                                ch.description.unwrap_or_default(),
                                ch.icon,
                            )
                        })
                        .collect();
                    let _ = slint::invoke_from_event_loop(move || {
                        let Some(w) = channels_weak.upgrade() else {
                            return;
                        };
                        if !w.global::<crate::SearchPane>().get_unified_search_open()
                            || !lock_unpoisoned(&channels_requests)
                                .pending(ticket, channels_ctx.auth_snapshot().session_revision)
                        {
                            return;
                        }
                        let rows = raw
                            .into_iter()
                            .map(|(id, name, description, icon)| {
                                let icon_img = icon
                                    .as_deref()
                                    .and_then(crate::bin_ui::converters::avatar_bytes_to_image);
                                SearchResultChannel {
                                    id: id.into(),
                                    name: name.into(),
                                    description: description.into(),
                                    member_count: 0,
                                    joined: false,
                                    has_icon: icon_img.is_some(),
                                    icon: icon_img.unwrap_or_default(),
                                }
                            })
                            .collect::<Vec<_>>();
                        w.global::<crate::SearchPane>()
                            .set_unified_search_discover_channels(ModelRc::new(VecModel::from(
                                rows,
                            )));
                    });
                });
            }

            // Messages: empty query clears unless a sender, chat, or date filter is active.
            if weak.upgrade().is_some_and(|w| {
                let pane = w.global::<crate::SearchPane>();
                should_clear_empty_message_search(
                    &query_str,
                    pane.get_unified_search_category().as_str(),
                    pane.get_unified_search_from().as_str(),
                    pane.get_unified_search_in().as_str(),
                    pane.get_unified_search_date().as_str(),
                )
            }) {
                if let Some(w) = weak.upgrade() {
                    w.global::<crate::SearchPane>()
                        .set_unified_search_messages(ModelRc::new(VecModel::default()));
                    w.global::<crate::SearchPane>()
                        .set_unified_search_searching(false);
                }
                return;
            }

            if let Some(w) = weak.upgrade() {
                w.global::<crate::SearchPane>()
                    .set_unified_search_searching(true);
            }
            let weak_bg = weak.clone();
            let ui_ctx = ui_ctx.clone();
            let requests = requests.clone();
            let (category, sort, date, from, in_chat, page_limits) = if let Some(w) = weak.upgrade()
            {
                (
                    w.global::<crate::SearchPane>()
                        .get_unified_search_category()
                        .to_string(),
                    w.global::<crate::SearchPane>()
                        .get_unified_search_sort()
                        .to_string(),
                    w.global::<crate::SearchPane>()
                        .get_unified_search_date()
                        .to_string(),
                    w.global::<crate::SearchPane>()
                        .get_unified_search_from()
                        .to_string(),
                    w.global::<crate::SearchPane>()
                        .get_unified_search_in()
                        .to_string(),
                    w.global::<crate::SearchPane>()
                        .get_unified_search_page_limits()
                        .iter()
                        .collect::<Vec<_>>(),
                )
            } else {
                return;
            };
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(160)).await;
                if !lock_unpoisoned(&requests)
                    .pending(ticket, ui_ctx.auth_snapshot().session_revision)
                {
                    return;
                }
                let ctx_bg = ui_ctx.clone();
                let Ok((results, mut counts, thumbnails, kinds)) =
                    tokio::task::spawn_blocking(move || {
                        search_messages(
                            &ctx_bg,
                            &query_str,
                            &category,
                            &sort,
                            &date,
                            &from,
                            &in_chat,
                            &page_limits,
                        )
                    })
                    .await
                else {
                    return;
                };
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(w) = weak_bg.upgrade() {
                        let ids = results
                            .iter()
                            .map(|row| row.message_id.to_string())
                            .collect();
                        lock_unpoisoned(&requests).complete_messages(
                            ticket,
                            ui_ctx.auth_snapshot().session_revision,
                            w.global::<crate::SearchPane>().get_unified_search_open(),
                            ids,
                            || {
                                let chat_count = w
                                    .global::<crate::SearchPane>()
                                    .get_unified_search_counts()
                                    .row_data(1)
                                    .unwrap_or(0);
                                counts[0] += chat_count;
                                counts[1] = chat_count;
                                w.global::<crate::SearchPane>().set_unified_search_counts(
                                    ModelRc::new(VecModel::from(counts.to_vec())),
                                );
                                let mut images = Vec::with_capacity(thumbnails.len());
                                let mut has_images = Vec::with_capacity(thumbnails.len());
                                for thumb in thumbnails {
                                    if let Some(thumb) = thumb {
                                        images.push(
                                            slint::Image::from_rgba8(slint::SharedPixelBuffer::<
                                                slint::Rgba8Pixel,
                                            >::clone_from_slice(
                                                &thumb.pixels,
                                                thumb.width,
                                                thumb.height,
                                            )),
                                        );
                                        has_images.push(true);
                                    } else {
                                        images.push(slint::Image::default());
                                        has_images.push(false);
                                    }
                                }
                                w.global::<crate::SearchPane>()
                                    .set_unified_search_thumbnails(ModelRc::new(VecModel::from(
                                        images,
                                    )));
                                w.global::<crate::SearchPane>()
                                    .set_unified_search_has_thumbnails(ModelRc::new(
                                        VecModel::from(has_images),
                                    ));
                                w.global::<crate::SearchPane>()
                                    .set_unified_search_message_kinds(ModelRc::new(
                                        VecModel::from(
                                            kinds
                                                .into_iter()
                                                .map(SharedString::from)
                                                .collect::<Vec<_>>(),
                                        ),
                                    ));
                                w.global::<crate::SearchPane>().set_unified_search_messages(
                                    ModelRc::new(VecModel::from(results)),
                                );
                                w.global::<crate::SearchPane>()
                                    .set_unified_search_searching(false);
                            },
                        );
                    }
                });
            });
        });
}

/// On Enter over a `nickname.discriminator` query or a pasted
/// `chatter://u/…` username link: exact resolution to a single account.
/// Core decrypts username links locally and verifies the handle against the
/// link owner with the same exact-match lookup as a typed handle.
fn wire_resolve(
    window: &MainWindow,
    ui_ctx: &Arc<ChatterClient>,
    requests: Arc<Mutex<SearchRequests>>,
) {
    let weak = window.as_weak();
    let ui_ctx = ui_ctx.clone();
    window
        .global::<crate::SearchPane>()
        .on_unified_search_resolve(move |query: SharedString| {
            let handle = person_query(&query).to_string();
            if !resolvable_person_query(&handle) {
                return;
            }
            let Some(w) = weak.upgrade() else { return };
            if !w.global::<crate::SearchPane>().get_unified_search_open()
                || person_query(&w.global::<crate::SearchPane>().get_unified_search_query())
                    != handle
            {
                return;
            }
            let ticket = lock_unpoisoned(&requests)
                .begin_person(ui_ctx.auth_snapshot().session_revision, &query);
            {
                w.global::<crate::SearchPane>()
                    .set_unified_search_person_status("".into());
                w.global::<crate::SearchPane>()
                    .set_unified_search_person_id("".into());
                w.global::<crate::SearchPane>()
                    .set_unified_search_person_name("".into());
                w.global::<crate::SearchPane>()
                    .set_unified_search_person_error("".into());
                w.global::<crate::SearchPane>()
                    .set_unified_search_person_handle(handle.clone().into());
                w.global::<crate::SearchPane>()
                    .set_unified_search_person_status("searching".into());
            }
            let weak_bg = weak.clone();
            let ui_ctx = ui_ctx.clone();
            let requests = requests.clone();
            tokio::spawn(async move {
                let is_link = chatter_core::domain::UsernameLink::is_username_link(&handle);
                let (shown_handle, looked_up) = if is_link {
                    match ui_ctx.resolve_username_link(&handle).await {
                        Ok((username, uid)) => (username.unwrap_or_default(), Ok(Some(uid))),
                        Err(e) => (handle.clone(), Err(e)),
                    }
                } else {
                    (handle.clone(), ui_ctx.lookup_by_username(&handle).await)
                };
                let mut error = String::new();
                let (status, id, name) = match looked_up {
                    Ok(Some(uid)) => {
                        let display = ui_ctx
                            .get_user_profile(&uid)
                            .await
                            .map(|p| p.display_name)
                            .unwrap_or_default();
                        let name = if let Some(local) =
                            ui_ctx.contact_name(&uid).filter(|name| !name.is_empty())
                        {
                            local
                        } else if display.is_empty() && shown_handle.is_empty() {
                            chatter_core::ui::friend_display_name_placeholder(&uid)
                        } else if display.is_empty() {
                            shown_handle.clone()
                        } else {
                            display
                        };
                        ("found".to_string(), uid.to_string(), name)
                    }
                    Ok(None) => ("notfound".to_string(), String::new(), String::new()),
                    // Not "No user": a refusal (Shield) or a failure is not an
                    // answer about the handle. Core words it.
                    Err(e) => {
                        error = e.user_message();
                        ("error".to_string(), String::new(), String::new())
                    }
                };
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(w) = weak_bg.upgrade() {
                        let row = PersonRow {
                            id,
                            handle: shown_handle,
                            name,
                            status,
                            error,
                        };
                        lock_unpoisoned(&requests).complete_person(
                            ticket,
                            ui_ctx.auth_snapshot().session_revision,
                            w.global::<crate::SearchPane>().get_unified_search_open(),
                            row,
                            |row| {
                                // Status publishes the row last; all identity fields
                                // belong to this one lookup and this one UI turn.
                                w.global::<crate::SearchPane>()
                                    .set_unified_search_person_status("".into());
                                w.global::<crate::SearchPane>()
                                    .set_unified_search_person_id(row.id.clone().into());
                                w.global::<crate::SearchPane>()
                                    .set_unified_search_person_handle(row.handle.clone().into());
                                w.global::<crate::SearchPane>()
                                    .set_unified_search_person_name(row.name.clone().into());
                                w.global::<crate::SearchPane>()
                                    .set_unified_search_person_error(row.error.clone().into());
                                w.global::<crate::SearchPane>()
                                    .set_unified_search_person_status(row.status.clone().into());
                            },
                        );
                    }
                });
            });
        });
}

/// On selecting a resolved person: open their profile modal (where the
/// add-friend / safety-number actions live).
fn wire_person_selected(
    window: &MainWindow,
    ui_ctx: &Arc<ChatterClient>,
    requests: Arc<Mutex<SearchRequests>>,
) {
    let weak = window.as_weak();
    let ui_ctx = ui_ctx.clone();
    window
        .global::<crate::SearchPane>()
        .on_unified_search_person_selected(move |uid: SharedString| {
            let Some(w) = weak.upgrade() else { return };
            if !lock_unpoisoned(&requests).person_selectable(
                uid.as_str(),
                ui_ctx.auth_snapshot().session_revision,
                w.global::<crate::SearchPane>().get_unified_search_open(),
            ) {
                return;
            }
            let user_id = match uid.to_string().parse::<chatter_core::domain::ids::UserId>() {
                Ok(id) => id,
                Err(_) => return,
            };
            if let Some(w) = weak.upgrade() {
                crate::bin_ui::features::modals::open_user_profile(&w, &user_id, Some(&ui_ctx));
                crate::bin_ui::features::back::push(&w, "user-profile");
            }
        });
}

/// On conversation pick: navigate (channel/dm/private group).
fn wire_conversation_selected(
    window: &MainWindow,
    ui_ctx: &Arc<ChatterClient>,
    requests: Arc<Mutex<SearchRequests>>,
) {
    let weak = window.as_weak();
    let ui_ctx = ui_ctx.clone();
    window
        .global::<crate::SearchPane>()
        .on_unified_search_conversation_selected(
            move |id: SharedString, conv_type: SharedString| {
                if let Some(w) = weak.upgrade() {
                    if !lock_unpoisoned(&requests).session_current(
                        ui_ctx.auth_snapshot().session_revision,
                        w.global::<crate::SearchPane>().get_unified_search_open(),
                    ) || !w
                        .global::<crate::SearchPane>()
                        .get_unified_search_conversations()
                        .iter()
                        .any(|row| row.id == id && row.conv_type == conv_type)
                    {
                        return;
                    }
                    open_conversation(&w, id, conv_type.as_str());
                }
            },
        );
}

/// Open a conversation by its palette `(id, conv_type)` — the one way a
/// jump-to row and a message hit (core `search_hit_target`) navigate.
fn open_conversation(w: &MainWindow, id: SharedString, conv_type: &str) {
    match conv_type {
        "channel" => w.global::<crate::SidebarPane>().invoke_channel_selected(id),
        "dm" | "anon_dm" => w.global::<crate::SidebarPane>().invoke_dm_selected(id),
        "private_group" => w
            .global::<crate::SidebarPane>()
            .invoke_private_group_selected(id),
        "saved_messages" => w
            .global::<crate::SidebarPane>()
            .invoke_saved_messages_clicked(),
        // Mesh rows open through the same global callback the sidebar
        // uses, so there is one way into a mesh conversation.
        #[cfg(feature = "mesh")]
        "mesh" => w
            .global::<crate::MeshGlobal>()
            .invoke_conversation_selected(id),
        // No mesh in this build: the row cannot exist, but a stored message
        // from a mesh-enabled run can. Clearing the spinner is the honest
        // outcome — any view left open would be the wrong conversation.
        _ => w.global::<crate::ChatPane>().set_loading_messages(false),
    }
}

/// On discover-channel pick: open it if already a member, else join from its
/// id and open — the same open/join the Join-channel modal does, reached from
/// search so a public channel can be found and entered in one place.
fn wire_channel_selected(window: &MainWindow, ui_ctx: &Arc<ChatterClient>) {
    let weak = window.as_weak();
    let ui_ctx = ui_ctx.clone();
    window
        .global::<crate::SearchPane>()
        .on_unified_search_channel_selected(move |id: SharedString| {
            let Some(w) = weak.upgrade() else { return };
            let id_str = id.to_string();
            let Ok(channel_id) = id_str.parse::<chatter_core::domain::ids::ChannelId>() else {
                return;
            };
            w.global::<crate::ChatPane>().set_loading_messages(true);
            // Already a member: open it, no second join round trip.
            if ui_ctx.is_channel_member(&channel_id) {
                open_conversation(&w, id, "channel");
                return;
            }
            let session = ui_ctx.auth_snapshot().session_revision;
            let weak = weak.clone();
            let ui_ctx = ui_ctx.clone();
            tokio::spawn(async move {
                match ui_ctx.join_channel_from_input(&id_str, None).await {
                    Ok(channel) => {
                        let cid = channel.id;
                        let cid_str = cid.to_string();
                        // The joined channel's row comes from core, like every row.
                        crate::bin_ui::features::sidebar::rebuild_chat_list(&weak, &ui_ctx);
                        let _ = slint::invoke_from_event_loop(move || {
                            let Some(w) = weak.upgrade() else { return };
                            if ui_ctx.auth_snapshot().session_revision != session {
                                return;
                            }
                            ui_ctx.prepare_channel_selection(cid);
                            w.global::<crate::SidebarPane>()
                                .invoke_channel_selected(cid_str.into());
                        });
                    }
                    Err(e) => {
                        tracing::error!(error = %e, "unified search: join public channel failed");
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(w) = weak.upgrade() {
                                w.global::<crate::ChatPane>().set_loading_messages(false);
                            }
                        });
                    }
                }
            });
        });
}

/// On message pick: navigate to the message (port of header.rs search_result_clicked).
fn wire_message_selected(
    window: &MainWindow,
    ui_ctx: &Arc<ChatterClient>,
    requests: Arc<Mutex<SearchRequests>>,
) {
    let weak = window.as_weak();
    let ui_ctx = ui_ctx.clone();
    window
        .global::<crate::SearchPane>()
        .on_unified_search_message_selected(move |message_id: SharedString| {
            let Some(w) = weak.upgrade() else { return };
            let session = ui_ctx.auth_snapshot().session_revision;
            if !lock_unpoisoned(&requests).message_selectable(
                message_id.as_str(),
                session,
                w.global::<crate::SearchPane>().get_unified_search_open(),
            ) {
                return;
            }
            // Local lookup and target selection are synchronous: an edit/clear
            // cannot overtake a queued navigation task after the row was clicked.
            let Ok(msg_id) = message_id
                .as_str()
                .parse::<chatter_core::domain::ids::MessageId>()
            else {
                return;
            };
            let Some(message) = ui_ctx.get_message_local(&msg_id) else {
                return;
            };
            let (conv_type, conv_id) = ui_ctx.search_hit_target(&message);
            w.global::<crate::ChatPane>().set_loading_messages(true);
            open_conversation(&w, conv_id.into(), conv_type);
            jump_once_open(
                w.as_weak(),
                ui_ctx.clone(),
                message_id.to_string(),
                session,
                50,
            );
        });
}

/// Jump to `message_id` once the conversation that holds it has finished
/// opening — every open path lowers `loading-messages` when its page is in.
/// Polled (100 ms, bounded) because the open paths have no completion hook.
fn jump_once_open(
    weak: slint::Weak<MainWindow>,
    ui_ctx: Arc<ChatterClient>,
    message_id: String,
    session: u64,
    tries: u32,
) {
    slint::Timer::single_shot(std::time::Duration::from_millis(100), move || {
        let Some(w) = weak.upgrade() else { return };
        if ui_ctx.auth_snapshot().session_revision != session {
            return;
        }
        if !w.global::<crate::ChatPane>().get_loading_messages() {
            crate::bin_ui::features::message_list::jump::jump_to_message(&w, &ui_ctx, &message_id);
        } else if tries > 0 {
            jump_once_open(weak, ui_ctx, message_id, session, tries - 1);
        }
    });
}

#[path = "unified_search_requests.rs"]
mod requests;
use requests::{PersonRow, SearchRequests};

// ---- helpers ----

/// Jump-to rows for `query`: core builds them from the mode-filtered sidebar
/// sources (folders included) and ranks them; this only converts.
fn conversation_items(
    entries: Vec<chatter_core::client::QuickSwitcherEntry>,
) -> Vec<QuickSwitcherItem> {
    entries
        .into_iter()
        .map(|e| QuickSwitcherItem {
            id: e.id.into(),
            name: e.name.into(),
            conv_type: e.conv_type.into(),
            presence_status: e.presence_status.into(),
            unread_count: e.unread_count,
            private_channel: e.private_channel,
            avatar: slint::Image::default(),
            has_avatar: false,
        })
        .collect()
}

fn set_conversations(window: &MainWindow, items: Vec<QuickSwitcherItem>) {
    window
        .global::<crate::SearchPane>()
        .set_unified_search_conversations(ModelRc::new(VecModel::from(items)));
}

/// Port of header.rs message-search shaping. Searches every conversation the
/// current mode shows (core filters; the palette has no per-channel scope).
struct SearchThumbnail {
    pixels: Vec<u8>,
    width: u32,
    height: u32,
}

fn search_messages(
    ui_ctx: &Arc<ChatterClient>,
    query: &str,
    category: &str,
    sort: &str,
    date: &str,
    from: &str,
    in_chat: &str,
    page_limits: &[i32],
) -> (
    Vec<SearchResult>,
    [i32; 7],
    Vec<Option<SearchThumbnail>>,
    Vec<String>,
) {
    let mut request = SearchQuery::from_controls(query, category, sort, date);
    request.from = (!from.is_empty()).then(|| from.to_owned());
    request.in_chat = (!in_chat.is_empty()).then(|| in_chat.to_owned());
    let page = ui_ctx.search_visible(request, page_limits);
    let mut rows = Vec::with_capacity(page.hits.len());
    let mut thumbnails = Vec::with_capacity(page.hits.len());
    let mut kinds = Vec::with_capacity(page.hits.len());
    for hit in page.hits {
        // Split inside the preview's bidi isolates: each fragment is its own
        // Text, and an unpaired U+2068/U+2069 left a stray node for TalkBack.
        let body = hit
            .preview
            .strip_prefix('\u{2068}')
            .and_then(|body| body.strip_suffix('\u{2069}'))
            .unwrap_or(&hit.preview);
        let (before, matched, after, start, end) = preview_fragments(body, query);
        rows.push(SearchResult {
            message_id: hit.message_id.into(),
            channel_id: hit.channel_id.into(),
            channel_name: hit.channel_name.into(),
            sender_name: hit.sender_name.into(),
            content_preview: hit.preview.into(),
            // The chat list's short date: today's hits read "23:04".
            timestamp: chatter_core::ui::format::sidebar_time(hit.created_at).into(),
            highlight_start: start,
            highlight_end: end,
            preview_before: before.into(),
            preview_match: matched.into(),
            preview_after: after.into(),
        });
        // The same sidecar the chat bubble shows; one inline pixel bound.
        thumbnails.push(
            hit.thumbnail
                .as_deref()
                .and_then(|bytes| {
                    chatter_core::media::ImageProcessor::inline_pixels_from_memory(bytes).ok()
                })
                .map(|rgba| SearchThumbnail {
                    width: rgba.width(),
                    height: rgba.height(),
                    pixels: rgba.into_raw(),
                }),
        );
        kinds.push(hit.category.as_str().to_string());
    }
    (rows, page.counts, thumbnails, kinds)
}

fn should_clear_empty_message_search(
    query: &str,
    category: &str,
    from: &str,
    in_chat: &str,
    date: &str,
) -> bool {
    if category == "chats" {
        return true;
    }
    if !query.trim().is_empty() {
        return false;
    }
    if !matches!(category, "all" | "messages") {
        return false;
    }
    let parsed_date = SearchQuery::from_controls("", "all", "relevance", date);
    from.is_empty()
        && in_chat.is_empty()
        && parsed_date.since.is_none()
        && parsed_date.until.is_none()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_unscoped_query_outside_shield_reaches_channel_search() {
        assert!(discovers_channels("rust", "all", "", false));
        assert!(discovers_channels("rust", "chats", "", false));
        assert!(!discovers_channels("rust", "all", "", true));
        assert!(!discovers_channels("rust", "all", "some-chat-id", false));
        assert!(!discovers_channels("  ", "all", "", false));
        assert!(!discovers_channels("rust", "messages", "", false));
    }

    #[test]
    fn person_query_drops_one_leading_at() {
        assert_eq!(person_query(" @dev13883.75 "), "dev13883.75");
        assert_eq!(person_query("dev13883.75"), "dev13883.75");
        assert!(resolvable_person_query(person_query("@dev13883.75")));
    }

    #[test]
    fn empty_query_with_date_filter_runs_under_all_and_messages() {
        // Empty query with no filters clears under All / Messages.
        assert!(should_clear_empty_message_search("", "all", "", "", ""));
        assert!(should_clear_empty_message_search("", "all", "", "", "all"));
        assert!(should_clear_empty_message_search(
            "   ", "messages", "", "", "all"
        ));
        assert!(should_clear_empty_message_search(
            "hello", "chats", "", "", "today"
        ));

        // Active date filters must NOT clear under All / Messages even when text is empty.
        for category in ["all", "messages"] {
            for date in [
                "today",
                "week",
                "month",
                "year",
                "custom:2026-01-01..2026-01-31",
            ] {
                assert!(
                    !should_clear_empty_message_search("", category, "", "", date),
                    "date filter {date} under {category} must execute search"
                );
            }
        }
    }
}
