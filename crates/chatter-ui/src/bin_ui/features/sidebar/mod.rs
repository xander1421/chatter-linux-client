//! Sidebar callbacks.
//!
//! Handles the conversation list, sections, archive, settings, and profile.
//! Opening a conversation lives in `features::chat::open`.

use slint::ComponentHandle;
mod anon_mode;
pub(crate) mod navigation;
pub mod sections;

use std::sync::Arc;
use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};
use std::time::Duration;

use chatter_core::client::ChatterClient;

use crate::{MainWindow, run_ui};

static NEXT_ARRIVAL_SERIAL: AtomicI32 = AtomicI32::new(1);
static NEXT_SAVED_PREVIEW: AtomicU64 = AtomicU64::new(1);

fn next_arrival_serial() -> i32 {
    NEXT_ARRIVAL_SERIAL.fetch_add(1, Ordering::Relaxed)
}

#[derive(Default)]
struct SidebarIndex {
    model: slint::ModelRc<crate::ChatRowData>,
    flat: slint::ModelRc<crate::SidebarRowData>,
    positions: std::collections::HashMap<String, usize>,
    flat_positions: std::collections::HashMap<String, usize>,
    section_headers: std::collections::HashMap<String, usize>,
    pinned: usize,
    foldered: std::collections::HashSet<String>,
}
thread_local! {
    static APPLIED_SAVED_PREVIEW: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static SIDEBAR_INDEX: std::cell::RefCell<SidebarIndex> = Default::default();
}

#[derive(Default)]
struct CardRefresh {
    client: std::sync::Weak<ChatterClient>,
    owner: Option<(u64, bool)>,
    pending: bool,
    dirty: bool,
    generation: u64,
}

thread_local! {
    static CARD_REFRESH: std::cell::RefCell<CardRefresh> = Default::default();
}

/// Coalesce repeated refreshes while the runtime reads the card snapshot.
/// The owner also changes on Shield transitions, which must clear old rows
/// before work using the new visibility policy can finish.
fn refresh_sidebar_cards(window: &MainWindow, client: &Arc<ChatterClient>) {
    let auth = client.auth_snapshot();
    let owner = auth
        .current_user_id
        .map(|_| (auth.session_revision, client.anon_mode_enabled()));
    let (changed_owner, generation) = CARD_REFRESH.with(|state| {
        let mut state = state.borrow_mut();
        let changed_owner = state.owner != owner;
        if changed_owner {
            state.owner = owner;
            state.generation += 1;
            state.pending = false;
            state.dirty = false;
        }
        if state.pending {
            state.dirty = true;
            return (changed_owner, None);
        }
        state.pending = owner.is_some();
        (changed_owner, owner.map(|_| state.generation))
    });
    if changed_owner {
        window
            .global::<crate::SidebarCards>()
            .set_cards(Default::default());
    }
    let (Some((revision, shield)), Some(generation)) = (owner, generation) else {
        return;
    };
    let client = client.clone();
    let weak = window.as_weak();
    tokio::spawn(async move {
        let cards = client.sidebar_cards();
        let avatar_generation = crate::bin_ui::decode_cache::thumbnail_generation();
        for bytes in cards
            .iter()
            .flat_map(|card| card.pinned.iter().chain(&card.rows))
            .filter_map(|row| row.chat_row.avatar_bytes.as_deref())
        {
            crate::bin_ui::decode_cache::avatar_guarded(bytes, avatar_generation);
        }
        run_ui!(weak, |w| {
            let dirty = CARD_REFRESH.with(|state| {
                let mut state = state.borrow_mut();
                if state.generation != generation {
                    return None;
                }
                state.pending = false;
                Some(std::mem::take(&mut state.dirty))
            });
            let Some(dirty) = dirty else { return };
            if !client.session_is_current(revision) || client.anon_mode_enabled() != shield {
                refresh_sidebar_cards(&w, &client);
                return;
            }
            apply_sidebar_cards(&w, &client, cards);
            if dirty {
                refresh_sidebar_cards(&w, &client);
            }
        });
    });
}

fn apply_sidebar_cards(
    window: &MainWindow,
    client: &ChatterClient,
    cards: Vec<chatter_core::client::sidebar::SidebarCard>,
) {
    use crate::bin_ui::converters::ChatRowExt;
    use chatter_core::client::sidebar::{SidebarCardKind, SidebarCardRow, SidebarCardRowKind};
    use slint::{Model, ModelRc, VecModel};

    let active = client.active_conversation();
    let saved_selected = client.active_conversation_type()
        == Some(chatter_core::domain::message::ConversationType::SavedMessages);
    let row_model = |rows: Vec<SidebarCardRow>| {
        ModelRc::new(VecModel::from(
            rows.into_iter()
                .map(|row| {
                    let mut chat_row = row.chat_row.to_slint();
                    chat_row.timestamp = row.time_label.clone().into();
                    chat_row.is_selected = if row.kind == SidebarCardRowKind::Saved {
                        saved_selected
                    } else {
                        row_is_active(&active, chat_row.conversation_type, &row.conversation_id)
                    };
                    crate::SidebarCardRow {
                        conversation_id: row.conversation_id.into(),
                        kind: match row.kind {
                            SidebarCardRowKind::Dm => "dm",
                            SidebarCardRowKind::PrivateGroup => "private_group",
                            SidebarCardRowKind::Channel => "channel",
                            SidebarCardRowKind::Saved => "saved",
                        }
                        .into(),
                        name: row.name.into(),
                        short_name: row.short_name.into(),
                        preview: row.preview.into(),
                        time_label: row.time_label.into(),
                        unread: row.unread as i32,
                        muted: row.muted,
                        online: row.online,
                        locked: row.locked,
                        avatar_source: chat_row.avatar_source.clone(),
                        has_avatar: chat_row.has_avatar,
                        initials: chat_row.initials.clone(),
                        chat_row,
                    }
                })
                .collect::<Vec<_>>(),
        ))
    };

    let global = window.global::<crate::SidebarCards>();
    let model = global.get_cards();
    let old_cards: Vec<_> = model.iter().collect();
    let cards: Vec<_> = cards
        .into_iter()
        .map(|card| {
            let pinned = row_model(card.pinned);
            let rows = row_model(card.rows);
            let mut next = crate::SidebarCard {
                id: card.id.into(),
                kind: match card.kind {
                    SidebarCardKind::Saved => "saved",
                    SidebarCardKind::Chats => "chats",
                    SidebarCardKind::Section => "section",
                }
                .into(),
                title: card.title.into(),
                emoji: card.emoji.unwrap_or_default().into(),
                collapsed: card.collapsed,
                unread: card.unread as i32,
                pinned,
                rows,
                show_empty_hint: card.show_empty_hint,
            };
            if let Some(old) = old_cards.iter().find(|old| old.id == next.id) {
                if old.pinned.iter().eq(next.pinned.iter()) {
                    next.pinned = old.pinned.clone();
                }
                if old.rows.iter().eq(next.rows.iter()) {
                    next.rows = old.rows.clone();
                }
            }
            next
        })
        .collect();
    let keep = cards.len();
    if let Some(vec) = model
        .as_any()
        .downcast_ref::<VecModel<crate::SidebarCard>>()
    {
        for (index, card) in cards.into_iter().enumerate() {
            match vec.row_data(index) {
                Some(old) if old != card => vec.set_row_data(index, card),
                Some(_) => {}
                None => vec.push(card),
            }
        }
        while vec.row_count() > keep {
            vec.remove(vec.row_count() - 1);
        }
    } else {
        global.set_cards(ModelRc::new(VecModel::from(cards)));
    }
}

fn index_sidebar(window: &MainWindow) {
    use slint::Model;
    let pane = window.global::<crate::SidebarPane>();
    let model = pane.get_chat_rows();
    let flat = pane.get_flat_rows();
    let mut index = SidebarIndex {
        model: model.clone(),
        flat: flat.clone(),
        ..Default::default()
    };
    for (i, row) in model.iter().enumerate() {
        index.pinned += usize::from(row.is_pinned);
        index.positions.insert(row.conversation_id.to_string(), i);
    }
    for section in pane.get_custom_sections().iter() {
        index.foldered.extend(
            section
                .conversations
                .iter()
                .map(|row| row.conversation_id.to_string()),
        );
    }
    for (i, row) in flat.iter().enumerate() {
        if row.kind == "section-header" {
            index
                .section_headers
                .insert(row.section.section_id.to_string(), i);
        }
        if row.kind == "chat" {
            index
                .flat_positions
                .insert(row.chat.conversation_id.to_string(), i);
        }
    }
    SIDEBAR_INDEX.with(|slot| *slot.borrow_mut() = index);
}

/// Patch the projected chat in place, including its move within the contiguous
/// main-chat block. Folder policy and ordering still come from core snapshots.
pub(crate) fn patch_flat_chat(
    window: &MainWindow,
    old_index: usize,
    new_index: usize,
    row: crate::ChatRowData,
) {
    use slint::Model;
    let pane = window.global::<crate::SidebarPane>();
    if pane.get_archive_open() {
        return;
    }
    let patched = SIDEBAR_INDEX.with(|slot| {
        let mut index = slot.borrow_mut();
        let Some(from) = index
            .flat_positions
            .get(row.conversation_id.as_str())
            .copied()
        else {
            return false;
        };
        let to = from - old_index + new_index;
        let Some(mut flat_row) = index.flat.row_data(from) else {
            return false;
        };
        flat_row.chat = row;
        if from == to {
            index.flat.set_row_data(to, flat_row);
        } else if let Some(vec) = index
            .flat
            .as_any()
            .downcast_ref::<slint::VecModel<crate::SidebarRowData>>()
        {
            vec.remove(from);
            vec.insert(to, flat_row);
        } else {
            return false;
        }
        for position in index.flat_positions.values_mut() {
            if *position == from {
                *position = to;
            } else if to <= *position && *position < from {
                *position += 1;
            } else if from < *position && *position <= to {
                *position -= 1;
            }
        }
        true
    });
    if !patched {
        refresh_flat_rows(window);
    }
}

/// Project the two retained source models into the one virtualized sidebar
/// model. Core owns the ordering and expanded-folder policy; this adapter
/// only attaches Slint values to those slots.
pub(crate) fn refresh_flat_rows(window: &MainWindow) {
    use chatter_core::ui::sidebar_data::{SidebarSlot, sidebar_slots};
    use slint::{Model, ModelRc, VecModel};

    let pane = window.global::<crate::SidebarPane>();
    let chats = pane.get_chat_rows();
    let sections = pane.get_custom_sections();
    let sections: Vec<_> = sections.iter().collect();
    let shape: Vec<_> = sections
        .iter()
        .map(|s| (s.is_expanded, s.conversations.row_count()))
        .collect();
    let mut rows: Vec<crate::SidebarRowData> = sidebar_slots(chats.row_count(), &shape)
        .into_iter()
        .map(|slot| {
            let (kind, chat, section) = match slot {
                SidebarSlot::Search => ("search", None, None),
                SidebarSlot::Saved => ("saved", None, None),
                SidebarSlot::Friends => ("friends", None, None),
                SidebarSlot::Calls => ("calls", None, None),
                SidebarSlot::Requests => ("requests", None, None),
                SidebarSlot::ChannelActions => ("channel-actions", None, None),
                SidebarSlot::Empty => ("empty", None, None),
                SidebarSlot::Loading => ("loading", None, None),
                SidebarSlot::Chat(index) => ("chat", chats.row_data(index), None),
                SidebarSlot::SectionHeader(index) => {
                    ("section-header", None, sections.get(index).cloned())
                }
                SidebarSlot::SectionChat(index, row) => (
                    "section-chat",
                    sections[index].conversations.row_data(row),
                    sections.get(index).cloned(),
                ),
                SidebarSlot::Bottom => ("bottom", None, None),
            };
            let key = match slot {
                SidebarSlot::Chat(_) => format!(
                    "chat:{}",
                    chat.as_ref().map_or("", |r| r.conversation_id.as_str())
                ),
                SidebarSlot::SectionHeader(_) => format!(
                    "section:{}",
                    section.as_ref().map_or("", |s| s.section_id.as_str())
                ),
                SidebarSlot::SectionChat(_, _) => format!(
                    "section-chat:{}:{}",
                    section.as_ref().map_or("", |s| s.section_id.as_str()),
                    chat.as_ref().map_or("", |r| r.conversation_id.as_str())
                ),
                _ => kind.to_string(),
            };
            crate::SidebarRowData {
                key: key.into(),
                kind: kind.into(),
                chat: chat.unwrap_or_default(),
                section: section.unwrap_or_default(),
            }
        })
        .collect();
    let archived = pane.get_archived_rows();
    let empty = |kind: &str| crate::SidebarRowData {
        key: kind.into(),
        kind: kind.into(),
        chat: Default::default(),
        section: Default::default(),
    };
    if pane.get_archive_open() {
        rows.clear();
        rows.push(empty("search"));
        rows.push(empty("channel-actions"));
        rows.push(empty("archive-back"));
        for chat in archived.iter() {
            rows.push(crate::SidebarRowData {
                key: format!("archived-chat:{}", chat.conversation_id).into(),
                kind: "archived-chat".into(),
                chat,
                section: Default::default(),
            });
        }
        if archived.row_count() == 0 {
            rows.push(empty("archive-empty"));
        }
        rows.push(empty("bottom"));
    } else if archived.row_count() > 0 {
        // Keep Saved and its pinned strip at the top of the phone list.
        rows.insert(2, empty("archive-entry"));
    }
    let model = pane.get_flat_rows();
    if let Some(vec) = model
        .as_any()
        .downcast_ref::<VecModel<crate::SidebarRowData>>()
    {
        let target_len = rows.len();
        let mut keys = (0..vec.row_count())
            .filter_map(|i| vec.row_data(i).map(|row| row.key.to_string()))
            .collect::<Vec<_>>();
        let mut positions = keys
            .iter()
            .enumerate()
            .map(|(i, key)| (key.clone(), i))
            .collect::<std::collections::HashMap<_, _>>();
        for (target, row) in rows.into_iter().enumerate() {
            let key = row.key.to_string();
            if positions.get(&key).copied() == Some(target) {
                if vec.row_data(target).is_some_and(|old| old != row) {
                    vec.set_row_data(target, row);
                }
                continue;
            }
            if let Some(from) = positions.get(&key).copied().filter(|&from| from > target) {
                vec.remove(from);
                keys.remove(from);
            }
            vec.insert(target, row);
            keys.insert(target, key);
            for i in target..keys.len() {
                positions.insert(keys[i].clone(), i);
            }
        }
        while vec.row_count() > target_len {
            vec.remove(vec.row_count() - 1);
        }
    } else {
        pane.set_flat_rows(ModelRc::new(VecModel::from(rows)));
    }
    index_sidebar(window);
    let client = CARD_REFRESH.with(|state| state.borrow().client.upgrade());
    if let Some(client) = client {
        refresh_sidebar_cards(window, &client);
    }
}

/// Clear only the marked incarnation: a newer message may promote the same row
/// before the prior animation's first frame has rendered.
fn settle_arrivals(
    weak: slint::Weak<MainWindow>,
    model: slint::ModelRc<crate::ChatRowData>,
    arrivals: Vec<(slint::SharedString, i32)>,
) {
    if arrivals.is_empty() {
        return;
    }
    slint::Timer::single_shot(Duration::from_millis(16), move || {
        use slint::Model;
        for (id, serial) in arrivals {
            let index = SIDEBAR_INDEX.with(|slot| {
                let cached = slot.borrow();
                (cached.model == model)
                    .then(|| cached.positions.get(id.as_str()).copied())
                    .flatten()
            });
            if let Some(index) = index.filter(|&index| {
                model
                    .row_data(index)
                    .is_some_and(|row| row.arrival_serial == serial)
            }) {
                if let Some(mut row) = model.row_data(index) {
                    row.arrival_serial = 0;
                    model.set_row_data(index, row.clone());
                    if let Some(window) = weak.upgrade() {
                        if window.global::<crate::SidebarPane>().get_chat_rows() == model {
                            patch_flat_chat(&window, index, index, row);
                        }
                    }
                }
            }
        }
    });
}

// Re-export public functions

/// Wire sidebar callbacks (channel/DM selection, settings, profile).
pub fn wire(window: &MainWindow, ui_ctx: &Arc<ChatterClient>) {
    CARD_REFRESH.with(|state| state.borrow_mut().client = Arc::downgrade(ui_ctx));
    let focus_window = window.as_weak();
    window
        .global::<crate::SidebarPane>()
        .on_sidebar_focus_target(
            move |current, move_by, mobile, shield, requests, desktop_rail| {
                use slint::Model;
                let Some(window) = focus_window.upgrade() else {
                    return current;
                };
                let rows = window.global::<crate::SidebarPane>().get_flat_rows();
                let visible: Vec<_> = (0..rows.row_count())
                    .filter(|&index| {
                        rows.row_data(index)
                            .is_some_and(|row| match row.kind.as_str() {
                                "search" | "channel-actions" => desktop_rail,
                                "saved" => !shield && !desktop_rail,
                                "friends" | "calls" => !mobile && !desktop_rail,
                                "requests" => requests && !desktop_rail,
                                "chat" | "section-chat" | "archived-chat" => true,
                                "archive-entry" | "archive-back" | "section-header" => {
                                    !desktop_rail
                                }
                                _ => false,
                            })
                    })
                    .collect();
                chatter_core::ui::sidebar_data::sidebar_focus_target(
                    &visible,
                    current.max(0) as usize,
                    move_by,
                )
                .map_or(current, |index| index as i32)
            },
        );
    // Cards and the phone pinned strip share the existing conversation entry points.
    let card_window = window.as_weak();
    window
        .global::<crate::SidebarCards>()
        .on_open_row(move |row_id| {
            use slint::Model;
            let Some(window) = card_window.upgrade() else {
                return;
            };
            let cards = window.global::<crate::SidebarCards>().get_cards();
            let row = cards.iter().find_map(|card| {
                card.pinned
                    .iter()
                    .chain(card.rows.iter())
                    .find(|row| row.conversation_id == row_id)
            });
            let Some(row) = row else { return };
            let pane = window.global::<crate::SidebarPane>();
            pane.set_mobile_show_chat(true);
            crate::bin_ui::gif_state::resume_inline_if_needed();
            if row.kind == "saved" {
                pane.invoke_saved_messages_clicked();
            } else {
                pane.invoke_section_conversation_selected(row_id, row.chat_row.conversation_type);
            }
        });
    let toggle_window = window.as_weak();
    let toggle_client = ui_ctx.clone();
    window
        .global::<crate::SidebarCards>()
        .on_toggle_collapsed(move |card_id| {
            let Some(window) = toggle_window.upgrade() else {
                return;
            };
            if let Err(error) = toggle_client.toggle_card_collapsed(&card_id) {
                tracing::warn!(%error, card = %card_id, "Could not collapse or expand a sidebar card");
                return;
            }
            refresh_sidebar_cards(&window, &toggle_client);
        });
    let navigation_client = ui_ctx.clone();
    let navigation_window = window.as_weak();
    window
        .global::<crate::SidebarPane>()
        .on_navigate_chat(move |direction| {
            let Some(window) = navigation_window.upgrade() else {
                return;
            };
            let pane = window.global::<crate::SidebarPane>();
            if let Some(target) = navigation_client
                .adjacent_sidebar_conversation(direction > 0, pane.get_archive_open())
            {
                pane.set_active_tab("chats".into());
                pane.set_mobile_show_chat(true);
                super::chat::open::select_conversation(&window, target);
            }
        });
    wire_context_menu_mute(window, ui_ctx);
    wire_context_menu_mark_read(window, ui_ctx);
    wire_context_menu_mark_unread(window, ui_ctx);
    wire_context_menu_mute_for(window, ui_ctx);

    // On a phone, leaving the chat pane left its conversation "active": the
    // next message there was marked read (and receipted) unseen, and its row
    // got no unread badge. Clear it the moment the pane closes.
    let (weak, ctx) = (slint::ComponentHandle::as_weak(window), ui_ctx.clone());
    window.on_chat_pane_closed(move || {
        crate::bin_ui::gif_state::pause_inline_for_chat_list();
        ctx.select_conversation(chatter_core::state::ActiveConversation::None);
        if let Some(w) = weak.upgrade() {
            w.invoke_refresh_screen_protection();
            refresh_selection(&w, &ctx);
        }
    });
    navigation::wire_settings_clicked(window, ui_ctx);
    navigation::wire_profile_clicked(window, ui_ctx);
    navigation::wire_toggle_sidebar(window, ui_ctx);
    navigation::load_sidebar_collapsed_state(window, ui_ctx);
    navigation::wire_message_requests_clicked(window, ui_ctx);
    navigation::load_pending_message_requests_count(window, ui_ctx);
    navigation::wire_group_invites_clicked(window, ui_ctx);
    navigation::load_pending_group_invites_count(window, ui_ctx);
    sections::wire_section_callbacks(window, ui_ctx);
    sections::load_sections(window, ui_ctx);
    wire_archive(window, ui_ctx);
    anon_mode::wire(window, ui_ctx);
    refresh_flat_rows(window);
}

fn wire_context_menu_mute(window: &MainWindow, ui_ctx: &Arc<ChatterClient>) {
    let ctx = ui_ctx.clone();
    let weak = window.as_weak();
    window
        .global::<crate::SidebarPane>()
        .on_row_context_menu_opened(move |row_id, kind| {
            let Some(w) = weak.upgrade() else { return };
            let kind = crate::bin_ui::converters::conversation_type(kind);
            let muted = ctx
                .resolve_row_conversation(row_id.as_str(), &kind)
                .and_then(|conv| ctx.is_conversation_muted(conv).ok())
                .unwrap_or(false);
            w.global::<crate::SidebarPane>()
                .set_row_context_menu_muted(muted);
        });

    let ctx = ui_ctx.clone();
    let weak = window.as_weak();
    window
        .global::<crate::SidebarPane>()
        .on_set_conversation_muted(move |row_id, kind, muted| {
            let Some(w) = weak.upgrade() else { return };
            let kind = crate::bin_ui::converters::conversation_type(kind);
            let Some(conv) = ctx.resolve_row_conversation(row_id.as_str(), &kind) else {
                return;
            };
            match ctx.mute_conversation(conv, muted) {
                Ok(()) => {
                    w.global::<crate::SidebarPane>()
                        .set_row_context_menu_muted(muted);
                    refresh_mute_rows(&w, &ctx);
                }
                Err(error) => {
                    tracing::error!(%error, "Could not update conversation mute");
                    w.set_toast_message(chatter_i18n::tr("Couldn't update mute setting").into());
                    w.set_toast_variant("error".into());
                    w.set_toast_visible(true);
                }
            }
        });
}

/// Row menu "Mute…" durations: 1 hour / 8 hours / 1 day, or 0 = always.
fn wire_context_menu_mute_for(window: &MainWindow, ui_ctx: &Arc<ChatterClient>) {
    let ctx = ui_ctx.clone();
    let weak = window.as_weak();
    window
        .global::<crate::SidebarPane>()
        .on_set_conversation_muted_for(move |row_id, kind, seconds| {
            let Some(w) = weak.upgrade() else { return };
            let kind = crate::bin_ui::converters::conversation_type(kind);
            let Some(conv) = ctx.resolve_row_conversation(row_id.as_str(), &kind) else {
                return;
            };
            let seconds = u64::try_from(seconds).ok().filter(|s| *s > 0);
            match ctx.mute_conversation_for(conv, seconds) {
                Ok(()) => {
                    w.global::<crate::SidebarPane>()
                        .set_row_context_menu_muted(true);
                    refresh_mute_rows(&w, &ctx);
                    // Redraw the row when the mute runs out; a restart before then
                    // rebuilds the list from the lapsed state anyway.
                    if let Some(seconds) = seconds {
                        let (weak, ctx) = (weak.clone(), ctx.clone());
                        tokio::spawn(async move {
                            tokio::time::sleep(std::time::Duration::from_secs(seconds + 1)).await;
                            history_changed(&weak, &ctx);
                        });
                    }
                }
                Err(error) => {
                    tracing::error!(%error, "Could not update conversation mute");
                    w.set_toast_message(chatter_i18n::tr("Couldn't update mute setting").into());
                    w.set_toast_variant("error".into());
                    w.set_toast_visible(true);
                }
            }
        });
}

/// Row menu "Mark as unread": badges the chat again without opening it.
fn wire_context_menu_mark_unread(window: &MainWindow, ui_ctx: &Arc<ChatterClient>) {
    let ctx = ui_ctx.clone();
    let weak = window.as_weak();
    window
        .global::<crate::SidebarPane>()
        .on_mark_conversation_unread(move |row_id, kind| {
            let kind = crate::bin_ui::converters::conversation_type(kind);
            let Some(conv) = ctx.resolve_row_conversation(row_id.as_str(), &kind) else {
                return;
            };
            if let Err(error) = ctx.conversation(conv).mark_as_unread() {
                tracing::warn!(%error, "Could not mark conversation unread");
            }
            let (weak, ctx) = (weak.clone(), ctx.clone());
            tokio::spawn(async move { history_changed(&weak, &ctx) });
        });
}

/// Row menu "Mark as read": clears the chat's unread without opening it.
fn wire_context_menu_mark_read(window: &MainWindow, ui_ctx: &Arc<ChatterClient>) {
    let ctx = ui_ctx.clone();
    let weak = window.as_weak();
    window
        .global::<crate::SidebarPane>()
        .on_mark_conversation_read(move |row_id, kind| {
            let kind = crate::bin_ui::converters::conversation_type(kind);
            let Some(conv) = ctx.resolve_row_conversation(row_id.as_str(), &kind) else {
                return;
            };
            let ctx = ctx.clone();
            let weak = weak.clone();
            tokio::spawn(async move {
                if let Err(error) = ctx.conversation(conv).mark_as_read().await {
                    tracing::warn!(%error, "Could not mark conversation read");
                }
                history_changed(&weak, &ctx);
            });
        });
}

/// Refresh loose, archived and section rows after a persisted mute change.
pub(crate) fn refresh_mute_rows(window: &MainWindow, ui_ctx: &Arc<ChatterClient>) {
    let weak = window.as_weak();
    let ui_ctx = ui_ctx.clone();
    tokio::spawn(async move { history_changed(&weak, &ui_ctx) });
}

/// Recompute `is_selected` on every sidebar model item from the typed
/// `ActiveConversation` held by the client. Call after any selection change
/// so highlighting stays in sync without stringly-typed window properties.
///
/// Match logic is delegated to `ActiveConversation::matches_*` in `chatter-core`;
/// this function only iterates Slint models and writes the flag.
pub(crate) fn refresh_selection(window: &MainWindow, ui_ctx: &Arc<ChatterClient>) {
    use slint::Model;

    let active = ui_ctx.active_conversation();

    // A server-backed conversation was selected, so whatever mesh conversation
    // was open no longer is. `ActiveConversation` has no mesh arm — mesh rows
    // are keyed by a transport scope the server never hears about — so the two
    // selections are cleared against each other here, in the one place every
    // selection path already funnels through.
    #[cfg(feature = "mesh")]
    if !matches!(active, chatter_core::state::ActiveConversation::None) {
        crate::bin_ui::features::mesh::clear_active(window);
    }

    // The chat list: one model, every kind. Rows are edited in place, so no
    // model swap and no scroll reset.
    {
        let model = window.global::<crate::SidebarPane>().get_chat_rows();
        for i in 0..model.row_count() {
            if let Some(mut item) = model.row_data(i) {
                let selected = row_is_active(
                    &active,
                    item.conversation_type,
                    item.conversation_id.as_str(),
                );
                if item.is_selected != selected {
                    item.is_selected = selected;
                    model.set_row_data(i, item);
                }
            }
        }
    }

    {
        let model = window.global::<crate::SidebarPane>().get_archived_rows();
        for i in 0..model.row_count() {
            if let Some(mut item) = model.row_data(i) {
                let selected = row_is_active(
                    &active,
                    item.conversation_type,
                    item.conversation_id.as_str(),
                );
                if item.is_selected != selected {
                    item.is_selected = selected;
                    model.set_row_data(i, item);
                }
            }
        }
    }

    // Custom-section conversations mirror the above across all kinds.
    refresh_section_selection(window, ui_ctx);
}

/// Re-mark the open conversation inside the folder models.
///
/// Rows now hang off their own section (pre-grouped in Rust), so this walks a
/// model of models rather than one flat list. Split out because rebuilding the
/// folders always clears the flag, and the rebuild happens on paths that must
/// not pay for the whole `refresh_selection` sweep.
pub(crate) fn refresh_section_selection(window: &MainWindow, ui_ctx: &Arc<ChatterClient>) {
    use slint::Model;

    let active = ui_ctx.active_conversation();
    let sections = window.global::<crate::SidebarPane>().get_custom_sections();
    for section in sections.iter() {
        let rows = section.conversations;
        for j in 0..rows.row_count() {
            if let Some(mut item) = rows.row_data(j) {
                let selected = row_is_active(
                    &active,
                    item.conversation_type,
                    item.conversation_id.as_str(),
                );
                if item.is_selected != selected {
                    item.is_selected = selected;
                    rows.set_row_data(j, item);
                }
            }
        }
    }
    refresh_flat_rows(window);
}

/// Does this chat-list or folder row point at the currently open conversation?
///
/// `kind` is core's `ConversationType`, typed (`converters::conversation_kind`).
fn row_is_active(
    active: &chatter_core::state::ActiveConversation,
    kind: crate::ConversationKind,
    conv_id: &str,
) -> bool {
    use crate::ConversationKind as K;
    match kind {
        K::Channel | K::SavedMessages => conv_id
            .parse()
            .map(|id| active.matches_channel(&id))
            .unwrap_or(false),
        K::ServerDm | K::AnonDm => {
            // Rows may carry an anon_dm_id, a channel_id, or a peer_id in
            // `conversation_id`. Match against all shapes.
            let anon = conv_id
                .parse()
                .map(|id| active.matches_anon_dm(&id))
                .unwrap_or(false);
            let peer = conv_id
                .parse()
                .map(|p| active.matches_dm_peer(&p))
                .unwrap_or(false);
            let chan = match (conv_id.parse(), conv_id.parse()) {
                (Ok(cid), Ok(pid)) => active.matches_dm(&cid, &pid),
                _ => false,
            };
            anon || peer || chan
        }
        K::AnonGroup => conv_id
            .parse()
            .map(|id| active.matches_anon_group(&id))
            .unwrap_or(false),
        // Mesh conversations are never filed into folders.
        K::Mesh | K::MeshDm => false,
    }
}

/// Refresh an existing folder member after its messages are read. Unfiled rows
/// incur no folder work; unknown membership is handled by structural snapshots.
pub(crate) fn refresh_section_member(window: &MainWindow, client: &Arc<ChatterClient>, key: &str) {
    if SIDEBAR_INDEX.with(|index| index.borrow().foldered.contains(key)) {
        sections::refresh_member(window, client, key);
    }
}

/// Rebuild the folder models, but only when folders exist.
///
/// Folder badges (per-row and the header aggregate) used to be frozen from app
/// launch: `load_sections` ran once at startup and only a folder MUTATION
/// refreshed them, so no message arrival or read ever moved them. This is the
/// hook the message and read paths call.
///
/// The row-count guard keeps the common case free — a user with no folders
/// pays nothing. With folders, the queries run on the runtime, not here on the
/// UI thread: this is called for every received message, and a reconnect
/// burst used to stall the UI on one rebuild per message.
pub(crate) fn refresh_section_badges(window: &MainWindow, ui_ctx: &Arc<ChatterClient>) {
    refresh_sidebar_cards(window, ui_ctx);
    use slint::Model;
    if window
        .global::<crate::SidebarPane>()
        .get_custom_sections()
        .row_count()
        == 0
    {
        return;
    }
    sections::queue_refresh(window, ui_ctx);
}

/// Update a sidebar item's preview text and timestamp, moving it to the top
/// (MRU). Its unread badge is left alone — for a received message use
/// [`apply_received_to_sidebar`].
///
/// Works for all conversation types: DM, Channel, and Private Group.
pub(crate) fn update_sidebar_preview(
    window: &MainWindow,
    ui_ctx: &Arc<ChatterClient>,
    conversation: chatter_core::state::ActiveConversation,
    preview: &str,
    timestamp: &str,
) {
    update_sidebar_row(window, ui_ctx, conversation, preview, timestamp, None, None);
}

/// [`update_sidebar_preview`] for a received message, also setting the row's
/// unread badge and the total to the absolute values core computed
/// (`ChatterClient::unread_badges`, read off the UI thread). The UI never
/// counts: its old `+1` disagreed with every rebuild.
///
/// A conversation with no row yet (a first message from a new peer) is not
/// hand-built here: core decides whether it gets one — a DM filed into a
/// folder does not — so the list is rebuilt from core instead.
pub fn apply_received_to_sidebar(
    window: &MainWindow,
    ui_ctx: &Arc<ChatterClient>,
    conversation: chatter_core::state::ActiveConversation,
    preview: &str,
    timestamp: &str,
    badges: chatter_core::client::UnreadBadges,
    mention_count: u32,
) {
    if !update_sidebar_row(
        window,
        ui_ctx,
        conversation,
        preview,
        timestamp,
        Some(badges.row as i32),
        Some(mention_count as i32),
    ) {
        let (weak, ui_ctx) = (slint::ComponentHandle::as_weak(window), ui_ctx.clone());
        tokio::spawn(async move { rebuild_chat_list(&weak, &ui_ctx) });
    }
    window
        .global::<crate::SidebarPane>()
        .set_total_unread_count(badges.total as i32);
}

/// Thread replies count as unread in their channel without changing the main
/// chat's preview, timestamp, or position.
pub fn apply_thread_reply_badges(
    window: &MainWindow,
    ui_ctx: &Arc<ChatterClient>,
    conversation: chatter_core::state::ActiveConversation,
    badges: chatter_core::client::UnreadBadges,
    mention_count: u32,
) {
    use chatter_core::state::ActiveConversation;
    let key = match conversation {
        ActiveConversation::ServerDm { peer_id } => peer_id.to_string(),
        ActiveConversation::Channel(id) => id.to_string(),
        ActiveConversation::AnonGroup(id) => id.to_string(),
        ActiveConversation::AnonDm(id) => id.to_string(),
        ActiveConversation::None => String::new(),
    };
    let model = window.global::<crate::SidebarPane>().get_chat_rows();
    let mut found = false;
    use slint::Model as _;
    if let Some(vec) = model
        .as_any()
        .downcast_ref::<slint::VecModel<crate::ChatRowData>>()
    {
        if let Some(i) = (0..vec.row_count()).find(|&i| {
            vec.row_data(i)
                .is_some_and(|row| row.conversation_id.as_str() == key.as_str())
        }) {
            if let Some(mut row) = vec.row_data(i) {
                found = true;
                row.unread_count = badges.row as i32;
                row.mention_count = mention_count as i32;
                crate::bin_ui::converters::channel::refresh_row_accessible_label(&mut row);
                vec.set_row_data(i, row);
                refresh_flat_rows(window);
            }
        }
    }
    refresh_sidebar_cards(window, ui_ctx);
    let foldered = SIDEBAR_INDEX.with(|slot| slot.borrow().foldered.contains(&key));
    if !found && foldered {
        sections::refresh_member(window, ui_ctx, &key);
    }
    if !found && !foldered {
        let (weak, ui_ctx) = (window.as_weak(), ui_ctx.clone());
        tokio::spawn(async move { rebuild_chat_list(&weak, &ui_ctx) });
    }
    window
        .global::<crate::SidebarPane>()
        .set_total_unread_count(badges.total as i32);
}

/// Move the row for `conversation` to the top with a new preview line, and
/// set its unread badge when `unread` is given. "The top" is core's rule
/// (`chat_row_top_slot`): pinned rows stay first, so an unpinned row lands
/// just below them. False when the list has no row for it.
fn update_sidebar_row(
    window: &MainWindow,
    ui_ctx: &Arc<ChatterClient>,
    conversation: chatter_core::state::ActiveConversation,
    preview: &str,
    timestamp: &str,
    unread: Option<i32>,
    mentions: Option<i32>,
) -> bool {
    use chatter_core::state::ActiveConversation;
    use slint::Model;

    refresh_sidebar_cards(window, ui_ctx);
    let key = match conversation {
        ActiveConversation::ServerDm { peer_id } => peer_id.to_string(),
        ActiveConversation::Channel(id) => id.to_string(),
        ActiveConversation::AnonGroup(id) => id.to_string(),
        ActiveConversation::AnonDm(id) => id.to_string(),
        ActiveConversation::None => return true,
    };
    let model = window.global::<crate::SidebarPane>().get_chat_rows();
    let Some(vec) = model
        .as_any()
        .downcast_ref::<slint::VecModel<crate::ChatRowData>>()
    else {
        return false;
    };
    let valid = SIDEBAR_INDEX.with(|slot| {
        let index = slot.borrow();
        index.model == model
            && index.positions.len() == vec.row_count()
            && index.flat == window.global::<crate::SidebarPane>().get_flat_rows()
    });
    if !valid {
        index_sidebar(window);
    }
    let Some(i) = SIDEBAR_INDEX.with(|slot| slot.borrow().positions.get(&key).copied()) else {
        let foldered = SIDEBAR_INDEX.with(|slot| slot.borrow().foldered.contains(&key));
        if foldered {
            sections::refresh_member(window, ui_ctx, &key);
        }
        return foldered;
    };
    if !vec
        .row_data(i)
        .is_some_and(|row| row.conversation_id.as_str() == key)
    {
        index_sidebar(window);
        return false;
    }
    let mut row = vec.row_data(i).expect("located sidebar row");
    row.last_message = preview.into();
    row.timestamp = timestamp.into();
    if let Some(n) = unread {
        row.unread_count = n;
    }
    if let Some(n) = mentions {
        row.mention_count = n;
    }
    crate::bin_ui::converters::channel::refresh_row_accessible_label(&mut row);
    let pinned = SIDEBAR_INDEX.with(|index| index.borrow().pinned);
    let slot = chatter_core::ui::sidebar_data::chat_row_top_slot_from_pinned_count(
        row.is_pinned,
        pinned.saturating_sub(usize::from(row.is_pinned)),
    );
    let projected_row = row.clone();
    if i == slot {
        vec.set_row_data(i, row);
    } else {
        row.arrival_serial = next_arrival_serial();
        let arrival = (row.conversation_id.clone(), row.arrival_serial);
        vec.remove(i);
        vec.insert(slot, row);
        settle_arrivals(window.as_weak(), model.clone(), vec![arrival]);
    }
    SIDEBAR_INDEX.with(|index| {
        for position in index.borrow_mut().positions.values_mut() {
            if *position == i {
                *position = slot;
            } else if slot <= *position && *position < i {
                *position += 1;
            } else if i < *position && *position <= slot {
                *position -= 1;
            }
        }
    });
    // Use the actual row after its arrival serial was set.
    patch_flat_chat(window, i, slot, vec.row_data(slot).unwrap_or(projected_row));
    true
}

/// Rebuild the chat list from core (`ChatterClient::sidebar_rows`) — the one
/// writer of the `chat-rows` model. Core's queries run on the calling
/// thread, so call this from the runtime, never the UI thread
/// ([`refresh_chat_list`] is the UI-thread entry). Every rebuild re-marks the
/// open conversation and recomputes the Chats-tab badge, which counts the
/// same rows.
pub(crate) fn rebuild_chat_list(weak: &slint::Weak<MainWindow>, ui_ctx: &Arc<ChatterClient>) {
    let rows = ui_ctx.sidebar_rows();
    let generation = crate::bin_ui::decode_cache::thumbnail_generation();
    for bytes in rows.iter().filter_map(|row| row.avatar_bytes.as_deref()) {
        crate::bin_ui::decode_cache::avatar_guarded(bytes, generation);
    }
    let saved = SavedPreview::read(ui_ctx);
    let snap_active = ui_ctx.active_conversation();
    let snap_badge = ui_ctx.unread_badges(&snap_active).row as i32;
    let ui_ctx = ui_ctx.clone();
    run_ui!(weak, |w| {
        saved.apply(&w, &ui_ctx);
        apply_chat_list_with_badge(&w, &ui_ctx, rows, Some((snap_active, snap_badge)));
    });
}

/// Rebuild local row previews after a composer draft is parked or restored.
pub(crate) fn refresh_draft_rows(window: &MainWindow, ui_ctx: &Arc<ChatterClient>) {
    let weak = window.as_weak();
    let ui_ctx = ui_ctx.clone();
    tokio::spawn(async move {
        // `rebuild_chat_list` -> `apply_chat_list` already spawns `rebuild_archived_list`.
        rebuild_chat_list(&weak, &ui_ctx);
        sections::refresh_sections_ui(&weak, &ui_ctx);
    });
}

fn rebuild_archived_list(weak: &slint::Weak<MainWindow>, ui_ctx: &Arc<ChatterClient>) {
    let rows = ui_ctx.archived_sidebar_rows();
    let generation = crate::bin_ui::decode_cache::thumbnail_generation();
    for bytes in rows.iter().filter_map(|row| row.avatar_bytes.as_deref()) {
        crate::bin_ui::decode_cache::avatar_guarded(bytes, generation);
    }
    let snap_active = ui_ctx.active_conversation();
    let snap_badge = ui_ctx.unread_badges(&snap_active).row as i32;
    let ui_ctx = ui_ctx.clone();
    run_ui!(weak, |w| {
        use crate::bin_ui::converters::ChatRowExt;
        use slint::Model;
        let active = ui_ctx.active_conversation();
        let mut rows = rows
            .into_iter()
            .map(|row| {
                let mut row = row.to_slint();
                row.is_selected =
                    row_is_active(&active, row.conversation_type, row.conversation_id.as_str());
                row
            })
            .collect::<Vec<_>>();
        // As in `apply_chat_list`: reuse the worker-computed badge unless the
        // active conversation changed while the snapshot was in flight.
        if let Some(row) = rows.iter_mut().find(|row| row.is_selected) {
            row.unread_count = if active == snap_active {
                snap_badge
            } else {
                ui_ctx.unread_badges(&active).row as i32
            };
            if row.unread_count == 0 {
                row.mention_count = 0;
            }
            crate::bin_ui::converters::channel::refresh_row_accessible_label(row);
        }
        let pane = w.global::<crate::SidebarPane>();
        let model = pane.get_archived_rows();
        if let Some(vec) = model
            .as_any()
            .downcast_ref::<slint::VecModel<crate::ChatRowData>>()
        {
            reconcile_chat_rows(vec, rows, false);
        } else {
            pane.set_archived_rows(slint::ModelRc::new(slint::VecModel::from(rows)));
        }
        refresh_selection(&w, &ui_ctx);
    });
}

fn wire_archive(window: &MainWindow, ui_ctx: &Arc<ChatterClient>) {
    let weak = window.as_weak();
    window
        .global::<crate::SidebarPane>()
        .on_archive_view_changed(move || {
            if let Some(w) = weak.upgrade() {
                refresh_flat_rows(&w);
            }
        });
    let weak = window.as_weak();
    let ui_ctx = ui_ctx.clone();
    window
        .global::<crate::SidebarPane>()
        .on_set_conversation_archived(move |id, archived| {
            let weak = weak.clone();
            let ui_ctx = ui_ctx.clone();
            tokio::spawn(async move {
                if let Err(error) = ui_ctx.set_conversation_archived(id.as_str(), archived) {
                    tracing::error!(%error, "Failed to change chat archive state");
                    let message = chatter_i18n::trf("Couldn't change archive: {}", &[&error]);
                    run_ui!(weak, |w| {
                        w.set_toast_message(message.into());
                        w.set_toast_variant("error".into());
                        w.set_toast_visible(true);
                    });
                    return;
                }
                rebuild_chat_list(&weak, &ui_ctx);
                sections::refresh_sections_ui(&weak, &ui_ctx);
            });
        });
}

pub(crate) struct SavedPreview {
    revision: u64,
    generation: u64,
    preview: String,
    time: String,
}

impl SavedPreview {
    /// Read on the runtime, alongside the other sidebar data.
    pub(crate) fn read(client: &ChatterClient) -> Self {
        let revision = client.auth_snapshot().session_revision;
        let generation = NEXT_SAVED_PREVIEW.fetch_add(1, Ordering::Relaxed);
        let (preview, time) = client.saved_messages_sidebar_preview();
        Self {
            revision,
            generation,
            preview,
            time,
        }
    }

    pub(crate) fn apply(self, window: &MainWindow, client: &Arc<ChatterClient>) {
        if !client.session_is_current(self.revision) {
            return;
        }
        // A slow rebuild can finish after a newer message update.
        if !APPLIED_SAVED_PREVIEW.with(|applied| {
            if self.generation <= applied.get() {
                return false;
            }
            applied.set(self.generation);
            true
        }) {
            return;
        }
        let pane = window.global::<crate::SidebarPane>();
        pane.set_saved_preview(self.preview.into());
        pane.set_saved_time(self.time.into());
        refresh_sidebar_cards(window, client);
    }
}

pub(crate) fn clear_saved_messages(window: &MainWindow) {
    CARD_REFRESH.with(|state| {
        let mut state = state.borrow_mut();
        state.owner = None;
        state.pending = false;
        state.dirty = false;
        state.generation += 1;
    });
    window
        .global::<crate::SidebarCards>()
        .set_cards(Default::default());
    let pane = window.global::<crate::SidebarPane>();
    pane.set_saved_preview("".into());
    pane.set_saved_time("".into());
}

/// Apply a core sidebar snapshot on the UI thread after the caller's guards.
pub(crate) fn apply_chat_list(
    window: &MainWindow,
    ui_ctx: &Arc<ChatterClient>,
    rows: Vec<chatter_core::ui::sidebar_data::ChatRowSendData>,
) {
    apply_chat_list_with_badge(window, ui_ctx, rows, None);
}

fn apply_chat_list_with_badge(
    window: &MainWindow,
    ui_ctx: &Arc<ChatterClient>,
    rows: Vec<chatter_core::ui::sidebar_data::ChatRowSendData>,
    precomputed_badge: Option<(chatter_core::state::ActiveConversation, i32)>,
) {
    use crate::bin_ui::converters::ChatRowExt;
    use slint::Model;
    let active = ui_ctx.active_conversation();
    // Reuse the worker-computed badge when the active conversation has not
    // changed in flight, avoiding a synchronous SQLite query on the UI thread.
    let active_badge = match precomputed_badge {
        Some((snap_active, badge)) if snap_active == active => badge,
        _ => ui_ctx.unread_badges(&active).row as i32,
    };
    let rows: Vec<_> = rows
        .into_iter()
        .map(|r| {
            let mut row = r.to_slint();
            row.is_selected =
                row_is_active(&active, row.conversation_type, row.conversation_id.as_str());
            if row.is_selected {
                row.unread_count = active_badge;
                if active_badge == 0 {
                    row.mention_count = 0;
                }
            }
            row
        })
        .collect();
    let model = window.global::<crate::SidebarPane>().get_chat_rows();
    let arrivals;
    if let Some(vec) = model
        .as_any()
        .downcast_ref::<slint::VecModel<crate::ChatRowData>>()
    {
        // Apply the core snapshot by identity. Replacing the ModelRc made
        // every row disappear and reappear for one changed preview.
        arrivals = reconcile_chat_rows(vec, rows, true);
    } else {
        arrivals = Vec::new();
        window
            .global::<crate::SidebarPane>()
            .set_chat_rows(slint::ModelRc::new(slint::VecModel::from(rows)));
    }
    settle_arrivals(
        window.as_weak(),
        window.global::<crate::SidebarPane>().get_chat_rows(),
        arrivals,
    );
    refresh_selection(window, ui_ctx);
    let (weak, archive_ctx) = (window.as_weak(), ui_ctx.clone());
    tokio::spawn(async move { rebuild_archived_list(&weak, &archive_ctx) });
    crate::bin_ui::features::auth::inbox::domain_handler::recompute_total_unread(window, ui_ctx);
    #[cfg(target_os = "android")]
    crate::platform::android::notification_route::open_pending(window);
}

/// Apply a keyed snapshot while preserving delegates for unchanged rows.
pub(super) fn reconcile_chat_rows(
    vec: &slint::VecModel<crate::ChatRowData>,
    rows: Vec<crate::ChatRowData>,
    animate: bool,
) -> Vec<(slint::SharedString, i32)> {
    use slint::Model;
    let had_rows = vec.row_count() > 0;
    let mut keys = (0..vec.row_count())
        .filter_map(|i| vec.row_data(i).map(|row| row.conversation_id.to_string()))
        .collect::<Vec<_>>();
    let mut positions = keys
        .iter()
        .enumerate()
        .map(|(i, key)| (key.clone(), i))
        .collect::<std::collections::HashMap<_, _>>();
    let mut arrivals = Vec::new();
    let target_len = rows.len();
    for (target, mut row) in rows.into_iter().enumerate() {
        let key = row.conversation_id.to_string();
        if positions.get(&key).copied() == Some(target) {
            if vec.row_data(target).is_some_and(|old| old != row) {
                vec.set_row_data(target, row);
            }
            continue;
        }
        let from = positions.get(&key).copied().filter(|&from| from > target);
        if animate && (from.is_some() || had_rows) {
            row.arrival_serial = next_arrival_serial();
            arrivals.push((row.conversation_id.clone(), row.arrival_serial));
        }
        if let Some(from) = from {
            vec.remove(from);
            keys.remove(from);
        }
        vec.insert(target, row);
        keys.insert(target, key);
        for i in target..keys.len() {
            positions.insert(keys[i].clone(), i);
        }
    }
    while vec.row_count() > target_len {
        vec.remove(vec.row_count() - 1);
    }
    arrivals
}

/// A conversation's stored history changed without a new message arriving —
/// an edit, a delete for everyone or for me — so its row's preview (and, for
/// a deleted last message, its place in the list) may be stale. Rows are
/// rebuilt from core, which reads storage; core has applied the change before
/// announcing it. Runtime thread, like [`rebuild_chat_list`].
pub(crate) fn history_changed(weak: &slint::Weak<MainWindow>, ui_ctx: &Arc<ChatterClient>) {
    sections::refresh_sections_ui(weak, ui_ctx);
    rebuild_chat_list(weak, ui_ctx);
}

/// `conv` no longer exists on this device (a deleted chat, a left or
/// kicked-from group): empty the chat pane if it was open, then rebuild the
/// folders and the chat list. Runtime thread, like [`rebuild_chat_list`].
pub(crate) fn conversation_removed(
    weak: &slint::Weak<MainWindow>,
    ui_ctx: &Arc<ChatterClient>,
    conv: chatter_core::state::ActiveConversation,
) {
    let ui_ctx_ui = ui_ctx.clone();
    let session_revision = ui_ctx.auth_snapshot().session_revision;
    run_ui!(weak, |w| {
        if ui_ctx_ui.composer_session_is_current(session_revision) {
            super::chat::open::nav_history::remove(&w, conv);
            if ui_ctx_ui.active_conversation() == conv {
                super::chat::open::close_open_conversation(&w, &ui_ctx_ui);
            }
        }
    });
    sections::refresh_sections_ui(weak, ui_ctx);
    rebuild_chat_list(weak, ui_ctx);
}

/// [`rebuild_chat_list`] from the UI thread. Rows are rebuilt from local
/// state at once, then again after friends are synced from the server —
/// `list_friends_with_profiles` persists each accepted friend locally — so a
/// friendship accepted on another device shows up too. The first rebuild must
/// not wait on that sync: after entering Shield it runs over a cold Tor link,
/// and the channel rows Shield hides stayed listed until Tor connected.
pub fn refresh_chat_list(window: &MainWindow, ui_ctx: &Arc<ChatterClient>) {
    refresh_sidebar_cards(window, ui_ctx);
    let weak = slint::ComponentHandle::as_weak(window);
    let ui_ctx = ui_ctx.clone();
    tokio::spawn(async move {
        rebuild_chat_list(&weak, &ui_ctx);
        let _ = ui_ctx.list_friends_with_profiles().await;
        rebuild_chat_list(&weak, &ui_ctx);
    });
}
