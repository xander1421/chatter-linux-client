//! Raw sidebar rows and their ordering rules.

use crate::domain::message::ConversationType;

/// The display order of the scrollable sidebar. Folder children are present
/// only while expanded, so the UI can virtualize one contiguous model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SidebarSlot {
    Search,
    Saved,
    Friends,
    Calls,
    Requests,
    ChannelActions,
    Empty,
    Loading,
    Chat(usize),
    SectionHeader(usize),
    SectionChat(usize, usize),
    Bottom,
}

pub fn sidebar_slots(chat_count: usize, sections: &[(bool, usize)]) -> Vec<SidebarSlot> {
    use SidebarSlot as S;
    let mut slots = vec![
        S::Search,
        S::Saved,
        S::Friends,
        S::Calls,
        S::Requests,
        S::ChannelActions,
    ];
    if chat_count == 0 && sections.is_empty() {
        slots.push(S::Empty);
    }
    if chat_count == 0 {
        slots.push(S::Loading);
    }
    slots.extend((0..chat_count).map(S::Chat));
    for (section, &(expanded, count)) in sections.iter().enumerate() {
        slots.push(S::SectionHeader(section));
        if expanded {
            slots.extend((0..count).map(|chat| S::SectionChat(section, chat)));
        }
    }
    slots.push(S::Bottom);
    slots
}

/// Resolve a roving focus move among the indices of currently visible rows.
/// `move_by` is -1/1 for a step, -2/2 for Home/End.
pub fn sidebar_focus_target(visible: &[usize], current: usize, move_by: i32) -> Option<usize> {
    if visible.is_empty() {
        return None;
    }
    let position = visible.iter().position(|&index| index == current);
    match move_by {
        -2 => visible.first().copied(),
        2 => visible.last().copied(),
        -1 => position
            .and_then(|index| index.checked_sub(1))
            .and_then(|index| visible.get(index).copied())
            .or_else(|| visible.first().copied()),
        1 => position
            .and_then(|index| visible.get(index + 1).copied())
            .or_else(|| visible.first().copied()),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ChatRowLabel {
    #[default]
    Plain,
    IncomingSecretRequest,
    OutgoingSecretRequest,
}

/// Remove directional formatting controls from screen-reader text while
/// leaving the displayed preview's bidi isolation intact.
#[must_use]
pub fn plain_label(text: &str) -> String {
    text.chars()
        .filter(|c| {
            !matches!(
                *c,
                '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
            )
        })
        .collect()
}

#[must_use]
pub fn chat_row_accessible_label(
    display_name: &str,
    unread_count: u32,
    last_message: &str,
) -> String {
    let mut label = plain_label(display_name);
    if unread_count > 0 {
        label.push_str(&format!(", {unread_count} unread"));
    }
    if !last_message.is_empty() {
        label.push_str(", last message ");
        label.push_str(&plain_label(last_message));
    }
    label
}

// ============================================================================
// Chat list row
// ============================================================================

/// One row of the chat list — a friend DM, an anon DM, a channel (current or
/// former) or a private group — Send-safe, so it is built off the UI thread
/// and turned into a `slint::Image`-carrying row on it.
///
/// The chat list is ONE list ordered by activity (Signal/Telegram), so every
/// kind shares this shape; fields a kind does not use stay at their default.
#[derive(Clone, Debug)]
pub struct ChatRowSendData {
    pub kind: ConversationType,
    /// The conversation key: the peer's user id for a friend DM, the anon DM
    /// id, the channel id, the group id.
    pub id: String,
    /// DM rows: the peer. Empty otherwise.
    pub user_id: String,
    pub display_name: String,
    pub label: ChatRowLabel,
    /// Raw avatar bytes (a DM peer's photo, a channel's icon).
    pub avatar_bytes: Option<Vec<u8>>,
    pub presence_status: String,
    pub last_message: String,
    /// Body of a parked draft preview; empty when the message preview is shown.
    pub draft_preview: String,
    /// Activity time shown at the right of the row, before local formatting.
    pub timestamp_at: Option<chrono::DateTime<chrono::Utc>>,
    pub unread_count: u32,
    pub mention_count: u32,
    pub is_typing: bool,
    /// Local-only pin flag; pinned rows lead the list.
    pub is_pinned: bool,
    /// Persisted notification mute state for this conversation.
    pub is_muted: bool,
    /// Channel rows: invite-only (lock glyph rather than #).
    pub private_channel: bool,
    /// Private-group rows.
    pub member_count: u32,
    /// Channel rows: core's `can_leave_channel`.
    pub can_leave: bool,
    /// "Delete chat" in the row menu: DM rows by kind
    /// (`ConversationType::can_delete_from_list`), channel rows when
    /// `is_former_channel`, private-group rows once removed.
    pub can_delete: bool,
    /// Row menu offers Mute (`ConversationType::can_mute`).
    pub can_mute: bool,
    /// Mute offers durations (`ConversationType::can_mute_timed`).
    pub can_mute_timed: bool,
    /// When the conversation last saw activity: the order key. `None` (no
    /// messages yet) sinks below every dated row.
    pub last_activity: Option<chrono::DateTime<chrono::Utc>>,
}

impl ChatRowSendData {
    /// The name the row shows: a secret-chat request carries its envelope
    /// mark, an outgoing one also "(pending)". Initials still come from the
    /// bare `display_name`.
    #[must_use]
    pub fn shown_name(&self) -> String {
        match self.label {
            ChatRowLabel::Plain => self.display_name.clone(),
            ChatRowLabel::IncomingSecretRequest => format!("\u{1F4E9} {}", self.display_name),
            ChatRowLabel::OutgoingSecretRequest => {
                format!("\u{1F4EE} {} (pending)", self.display_name)
            }
        }
    }

    /// The activity time shown at the right of the row; empty without one.
    #[must_use]
    pub fn timestamp_text(&self) -> String {
        self.timestamp_at
            .map(crate::ui::format::sidebar_time)
            .unwrap_or_default()
    }

    /// A row of `kind` with everything else empty; builders fill what they know.
    #[must_use]
    pub fn new(
        kind: ConversationType,
        id: impl Into<String>,
        display_name: impl Into<String>,
    ) -> Self {
        let display_name = display_name.into();
        let (can_delete, can_mute, can_mute_timed) = (
            kind.can_delete_from_list(),
            kind.can_mute(),
            kind.can_mute_timed(),
        );
        Self {
            kind,
            id: id.into(),
            user_id: String::new(),
            display_name,
            label: ChatRowLabel::Plain,
            avatar_bytes: None,
            presence_status: String::new(),
            last_message: String::new(),
            draft_preview: String::new(),
            timestamp_at: None,
            unread_count: 0,
            mention_count: 0,
            is_typing: false,
            is_pinned: false,
            is_muted: false,
            private_channel: false,
            member_count: 0,
            can_leave: false,
            can_delete,
            can_mute,
            can_mute_timed,
            last_activity: None,
        }
    }

    /// True for anonymous (ephemeral) DMs.
    #[must_use]
    pub fn is_anon_dm(&self) -> bool {
        self.kind == ConversationType::AnonDm
    }
}

/// The chat list's order: pinned first, then newest activity first, rows with
/// no activity last. Stable, so rows that tie keep the order they were built in.
pub fn order_chat_rows(rows: &mut [ChatRowSendData]) {
    rows.sort_by(|a, b| b.last_activity.cmp(&a.last_activity));
    rows.sort_by_key(|r| !r.is_pinned);
}

/// Where a row with new activity goes, in a list already in
/// [`order_chat_rows`] order (`others` = every other row's pin flag, top
/// down): an unpinned row just below the last pinned one, never above a pin;
/// a pinned row to the top of the pinned block.
pub fn chat_row_top_slot(is_pinned: bool, others: impl IntoIterator<Item = bool>) -> usize {
    let pins: Vec<bool> = others.into_iter().collect();
    if is_pinned {
        pins.iter().position(|&p| p).unwrap_or(0)
    } else {
        pins.iter().rposition(|&p| p).map_or(0, |i| i + 1)
    }
}

/// Placement in an already pin-ordered sidebar when its cached pin count is known.
pub fn chat_row_top_slot_from_pinned_count(is_pinned: bool, other_pinned_count: usize) -> usize {
    if is_pinned { 0 } else { other_pinned_count }
}

/// Send-safe intermediate struct for FriendData (Friends-tab rows).
/// Unifies server-side friendships and accepted anon-DM peers so both
/// appear in the same list — `is_anon` is the discriminator, `user_id`
/// doubles as the anon_dm_id for anon rows.
#[derive(Clone, Debug)]
pub struct FriendDataSendData {
    pub user_id: String,
    pub display_name: String,
    pub username: String,
    pub avatar_bytes: Option<Vec<u8>>,
    pub presence_status: String,
    pub custom_status: String,
    pub is_anon: bool,
}

/// Filter the already name-ordered Contacts rows for the New Chat picker.
/// A leading @ is optional when searching a known handle.
pub fn matching_friend_rows(rows: &[FriendDataSendData], query: &str) -> Vec<FriendDataSendData> {
    let needle = query.trim().trim_start_matches('@').to_lowercase();
    rows.iter()
        .filter(|row| {
            needle.is_empty()
                || row.display_name.to_lowercase().contains(&needle)
                || (!row.username.is_empty() && row.username.to_lowercase().contains(&needle))
        })
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chat_rows_pinned_first_then_newest_activity() {
        let row = |id: &str, kind: ConversationType, at: Option<i64>, pinned: bool| {
            let mut r = ChatRowSendData::new(kind, id, id);
            r.last_activity = at.map(|s| chrono::DateTime::from_timestamp(s, 0).unwrap());
            r.is_pinned = pinned;
            r
        };
        let mut rows = vec![
            row("old-dm", ConversationType::ServerDm, Some(10), false),
            row("silent-channel", ConversationType::Channel, None, false),
            row("new-channel", ConversationType::Channel, Some(30), false),
            row("pinned-old", ConversationType::ServerDm, Some(1), true),
            row("group", ConversationType::AnonGroup, Some(20), false),
        ];
        order_chat_rows(&mut rows);
        let ids: Vec<_> = rows.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "pinned-old",
                "new-channel",
                "group",
                "old-dm",
                "silent-channel"
            ]
        );
    }

    #[test]
    fn live_activity_never_lands_above_a_pin() {
        assert_eq!(chat_row_top_slot(false, [true, true, false, false]), 2);
        assert_eq!(chat_row_top_slot(false, [false, false]), 0);
        assert_eq!(chat_row_top_slot(false, []), 0);
        assert_eq!(chat_row_top_slot(true, [true, false]), 0);
        assert_eq!(chat_row_top_slot(true, [false, false]), 0);
    }
}

#[cfg(test)]
mod pinned_count_placement_tests {
    use super::*;
    #[test]
    fn cached_count_matches_existing_placement_in_core_sorted_sidebar() {
        for pinned_count in 0..50 {
            for is_pinned in [false, true] {
                let pins =
                    std::iter::repeat_n(true, pinned_count).chain(std::iter::repeat_n(false, 50));
                assert_eq!(
                    chat_row_top_slot_from_pinned_count(is_pinned, pinned_count),
                    chat_row_top_slot(is_pinned, pins)
                );
            }
        }
    }
}
