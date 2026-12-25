use super::*;
use crate::domain::{ids::SectionId, message::ConversationType, section::CustomSection};
use crate::ui::sidebar_data::ChatRowSendData;

const SAVED_CARD_ID: &str = "saved";
const CHATS_CARD_ID: &str = "chats";
const CHATS_COLLAPSED_KEY: &str = "sidebar.chats_collapsed";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SidebarCardKind {
    Saved,
    Chats,
    Section,
}

#[derive(Clone, Debug)]
pub struct SidebarCard {
    pub id: String,
    pub kind: SidebarCardKind,
    pub title: String,
    pub emoji: Option<String>,
    pub collapsed: bool,
    pub unread: u32,
    pub pinned: Vec<SidebarCardRow>,
    pub rows: Vec<SidebarCardRow>,
    /// Chats card only: the account has no conversations in any card yet,
    /// so the card shows its first-friend hint. Filed chats count, so a user
    /// who moved every chat into sections does not see the hint.
    pub show_empty_hint: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SidebarCardRowKind {
    Dm,
    PrivateGroup,
    Channel,
    Saved,
}

#[derive(Clone, Debug)]
pub struct SidebarCardRow {
    pub conversation_id: String,
    pub kind: SidebarCardRowKind,
    pub name: String,
    pub short_name: String,
    pub preview: String,
    pub time_label: String,
    pub unread: u32,
    pub muted: bool,
    pub online: bool,
    pub locked: bool,
    /// Existing chat presentation, including avatar bytes and the exact open/menu kind.
    pub chat_row: ChatRowSendData,
}

impl From<ChatRowSendData> for SidebarCardRow {
    fn from(row: ChatRowSendData) -> Self {
        use SidebarCardRowKind as Kind;
        let kind = match row.kind {
            ConversationType::SavedMessages => Kind::Saved,
            ConversationType::AnonGroup => Kind::PrivateGroup,
            ConversationType::Channel | ConversationType::Mesh => Kind::Channel,
            ConversationType::ServerDm | ConversationType::AnonDm | ConversationType::MeshDm => {
                Kind::Dm
            }
        };
        let name = row.shown_name();
        let short_name = if kind == Kind::Dm {
            row.display_name
                .split_whitespace()
                .next()
                .unwrap_or("")
                .to_owned()
        } else {
            name.clone()
        };
        Self {
            conversation_id: row.id.clone(),
            kind,
            name,
            short_name,
            preview: row.last_message.clone(),
            time_label: row.timestamp_text(),
            unread: row.unread_count,
            muted: row.is_muted,
            online: row.presence_status == "online",
            locked: row.private_channel,
            chat_row: row,
        }
    }
}

impl ChatterClient {
    /// Sidebar cards in display order. Saved follows its existing Shield
    /// visibility policy, and only explicitly created sections are projected.
    pub fn sidebar_cards(&self) -> Vec<SidebarCard> {
        let mut cards = Vec::new();
        if self.visible_in_mode(&ConversationType::SavedMessages) {
            let title = chatter_i18n::tr("Saved messages");
            let (preview, time_label) = self.saved_messages_sidebar_preview();
            let mut row = SidebarCardRow::from(ChatRowSendData {
                last_message: preview,
                ..ChatRowSendData::new(
                    ConversationType::SavedMessages,
                    SAVED_CARD_ID,
                    title.as_str(),
                )
            });
            row.time_label = time_label;
            cards.push(SidebarCard {
                id: SAVED_CARD_ID.into(),
                kind: SidebarCardKind::Saved,
                title,
                emoji: None,
                collapsed: false,
                unread: 0,
                pinned: Vec::new(),
                rows: vec![row],
                show_empty_hint: false,
            });
        }

        let chats = self.sidebar_rows();
        let unread = chats
            .iter()
            .filter(|row| !row.is_muted)
            .map(|row| row.unread_count)
            .sum();
        let (pinned, rows) = chats
            .into_iter()
            .map(SidebarCardRow::from)
            .partition(|row| row.chat_row.is_pinned);
        cards.push(SidebarCard {
            id: CHATS_CARD_ID.into(),
            kind: SidebarCardKind::Chats,
            title: chatter_i18n::tr("Chats"),
            emoji: None,
            collapsed: self.chats_card_collapsed().unwrap_or_default(),
            unread,
            pinned,
            rows,
            show_empty_hint: false,
        });

        let sections = self.list_sections_with_conversations().unwrap_or_default();
        let rows = self.section_rows(&sections);
        cards.extend(sections.into_iter().zip(rows).map(|(section, rows)| {
            // Reuse the already-projected `is_muted` flags instead of issuing
            // per-conversation SQLite mute lookups for the folder badge.
            let unread = rows
                .iter()
                .filter(|row| !row.is_muted)
                .map(|row| row.unread_count)
                .sum();
            // A section pins like the Chats card: pinned chats leave the list
            // and sit in the card's pinned strip.
            let (pinned, rows): (Vec<_>, Vec<_>) = rows
                .into_iter()
                .map(SidebarCardRow::from)
                .partition(|row| row.chat_row.is_pinned);
            SidebarCard {
                id: section.id.to_string(),
                kind: SidebarCardKind::Section,
                title: section.name,
                emoji: Some(section.icon_emoji).filter(|emoji| !emoji.is_empty()),
                collapsed: !section.is_expanded,
                unread,
                pinned,
                rows,
                show_empty_hint: false,
            }
        }));
        let has_conversations = cards
            .iter()
            .filter(|card| card.kind != SidebarCardKind::Saved)
            .any(|card| !card.rows.is_empty() || !card.pinned.is_empty());
        if let Some(chats) = cards
            .iter_mut()
            .find(|card| card.kind == SidebarCardKind::Chats)
        {
            chats.show_empty_hint = !has_conversations;
        }
        cards
    }

    fn chats_card_collapsed(&self) -> Result<bool, SectionError> {
        Ok(self
            .channels()
            .settings_repo
            .get_bool(CHATS_COLLAPSED_KEY)?
            .unwrap_or(false))
    }

    pub fn toggle_card_collapsed(&self, card_id: &str) -> Result<(), SectionError> {
        if card_id == CHATS_CARD_ID {
            use crate::storage::repositories::settings_repo::SettingsRepository;
            let mut conn = self.channels().settings_repo.database().connection()?;
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(crate::error::StorageError::from)?;
            let collapsed: Option<bool> =
                SettingsRepository::get_with_connection(&tx, CHATS_COLLAPSED_KEY)?;
            SettingsRepository::set_with_connection(
                &tx,
                CHATS_COLLAPSED_KEY,
                &!collapsed.unwrap_or_default(),
            )?;
            tx.commit().map_err(crate::error::StorageError::from)?;
            return Ok(());
        }
        let id = card_id
            .parse::<SectionId>()
            .map_err(|_| SectionError::NotFound)?;
        self.sections().toggle_current_expansion(&id)
    }

    pub fn move_conversation_to_card(
        &self,
        conversation_id: &str,
        card_id: &str,
    ) -> Result<(), SectionError> {
        let kind = self.movable_card_row_kind(conversation_id)?;
        if card_id == CHATS_CARD_ID {
            return self.remove_conversation_from_section(conversation_id);
        }
        let section = card_id
            .parse::<SectionId>()
            .map_err(|_| SectionError::NotFound)?;
        self.move_conversation_to_section(conversation_id, kind, &section)
    }

    pub fn create_section_with(
        &self,
        conversation_id: &str,
        name: &str,
        emoji: &str,
    ) -> Result<CustomSection, SectionError> {
        let kind = self.movable_card_row_kind(conversation_id)?;
        self.create_section(name, emoji, Some((conversation_id, kind)))
    }

    fn movable_card_row_kind(&self, id: &str) -> Result<ConversationType, SectionError> {
        if id == SAVED_CARD_ID {
            return Err(SectionError::NotFound);
        }
        if let Some(row) = self.sidebar_rows().into_iter().find(|row| row.id == id) {
            return Ok(row.kind);
        }
        self.list_sections_with_conversations()?
            .into_iter()
            .flat_map(|section| section.conversations)
            .find(|row| row.conversation_id == id)
            .map(|row| row.conversation_type)
            .ok_or(SectionError::NotFound)
    }

    /// Return the adjacent visible conversation in the same slot order used by
    /// the sidebar. A missing selection starts at the corresponding edge.
    pub fn adjacent_sidebar_conversation(
        &self,
        forward: bool,
        archive_open: bool,
    ) -> Option<crate::state::ActiveConversation> {
        use crate::ui::sidebar_data::{SidebarSlot, sidebar_slots};

        let rows = if archive_open {
            self.archived_sidebar_rows()
        } else {
            self.sidebar_rows()
        };
        let sections = if archive_open {
            Vec::new()
        } else {
            self.list_sections_with_conversations().unwrap_or_default()
        };
        let shape: Vec<_> = sections
            .iter()
            .map(|section| (section.is_expanded, section.conversations.len()))
            .collect();
        let ordered: Vec<_> = sidebar_slots(rows.len(), &shape)
            .into_iter()
            .filter_map(|slot| match slot {
                SidebarSlot::Chat(index) => rows.get(index).map(|row| (&row.id, &row.kind)),
                SidebarSlot::SectionChat(section, index) => sections
                    .get(section)
                    .and_then(|section| section.conversations.get(index))
                    .map(|row| (&row.conversation_id, &row.conversation_type)),
                _ => None,
            })
            .filter_map(|(id, kind)| self.resolve_row_conversation(id, kind))
            .collect();
        let current = self.active_conversation();
        let index = ordered.iter().position(|&row| row == current);
        let next = match (index, forward) {
            (Some(i), true) => (i + 1) % ordered.len(),
            (Some(0), false) => ordered.len().checked_sub(1)?,
            (Some(i), false) => i - 1,
            (None, true) => 0,
            (None, false) => ordered.len().checked_sub(1)?,
        };
        ordered.get(next).copied()
    }

    const ARCHIVE_PREFIX: &'static str = "conv.archived.";

    /// Archive is a personal, device-local sidebar preference for every chat
    /// kind. ChannelService's archive RPC is owner-only channel management,
    /// so it cannot represent a member's personal chat archive.
    pub fn archived_conversation_ids(&self) -> std::collections::HashSet<String> {
        // Range-scan only `conv.archived.*` on the `settings` PRIMARY KEY B-tree
        // ('.' is 0x2E, '/' is 0x2F) instead of loading the full settings table.
        self.services
            .database
            .read_connection()
            .ok()
            .and_then(|conn| {
                let mut stmt = conn
                    .prepare(
                        "SELECT key, value FROM settings
                         WHERE key >= 'conv.archived.' AND key < 'conv.archived/'",
                    )
                    .ok()?;
                let rows = stmt
                    .query_map([], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    })
                    .ok()?;
                rows.collect::<Result<Vec<_>, _>>().ok()
            })
            .unwrap_or_default()
            .into_iter()
            .filter_map(|(key, value)| {
                (value.trim() == "true")
                    .then(|| key.strip_prefix(Self::ARCHIVE_PREFIX))
                    .flatten()
                    .map(str::to_owned)
            })
            .collect()
    }

    pub fn set_conversation_archived(
        &self,
        conversation_id: &str,
        archived: bool,
    ) -> Result<(), crate::error::StorageError> {
        let key = format!("{}{conversation_id}", Self::ARCHIVE_PREFIX);
        if archived {
            self.channels().settings_repo.set_bool(&key, true)
        } else {
            self.channels().settings_repo.delete(&key).map(|_| ())
        }
    }

    /// A new message returns an unmuted chat to the main list. Muted chats
    /// keep their place in Archive until explicitly unarchived.
    pub fn unarchive_on_incoming_message(
        self: &std::sync::Arc<Self>,
        message: &crate::domain::message::Message,
    ) -> Result<(), crate::error::StorageError> {
        let id = message.conversation_id.to_string();
        let key = format!("{}{id}", Self::ARCHIVE_PREFIX);
        if !self
            .channels()
            .settings_repo
            .get_bool(&key)?
            .unwrap_or(false)
        {
            return Ok(());
        }
        let Some(conversation) = self.resolve_row_conversation(&id, &message.conversation_type)
        else {
            return Ok(());
        };
        if self.is_conversation_muted(conversation).unwrap_or(true) {
            return Ok(());
        }
        self.set_conversation_archived(&id, false)
    }
    /// A folder's header badge: unread in its rows, leaving out muted ones,
    /// as Telegram's folder counters do (a muted chat keeps its own grey
    /// count on its row).
    pub fn section_unread_badge(&self, section: &crate::domain::section::CustomSection) -> u32 {
        use crate::domain::anon_group::{AnonGroupId, AnonGroupStatus};
        use crate::domain::message::ConversationType as CT;

        let unread_members: Vec<_> = section
            .conversations
            .iter()
            .filter(|c| c.unread_count > 0)
            .collect();
        if unread_members.is_empty() {
            return 0;
        }

        let needs_settings_mutes = unread_members
            .iter()
            .any(|c| matches!(c.conversation_type, CT::ServerDm | CT::AnonDm | CT::Channel));
        let muted_settings = if needs_settings_mutes {
            self.sidebar_muted_settings()
        } else {
            std::collections::HashSet::new()
        };

        let needs_anon_groups = unread_members
            .iter()
            .any(|c| c.conversation_type == CT::AnonGroup);
        let muted_anon_groups: std::collections::HashSet<AnonGroupId> = if needs_anon_groups {
            self.anon_groups()
                .list_groups()
                .unwrap_or_default()
                .into_iter()
                .filter(|g| g.status == AnonGroupStatus::Muted)
                .map(|g| g.id)
                .collect()
        } else {
            std::collections::HashSet::new()
        };

        unread_members
            .into_iter()
            .filter(|c| match c.conversation_type {
                CT::ServerDm => {
                    !muted_settings.contains(&format!("conv.muted.server_dm.{}", c.conversation_id))
                }
                CT::AnonDm => {
                    !muted_settings.contains(&format!("conv.muted.anon_dm.{}", c.conversation_id))
                }
                CT::Channel => {
                    !muted_settings.contains(&format!("conv.muted.channel.{}", c.conversation_id))
                }
                CT::AnonGroup => !c
                    .conversation_id
                    .parse::<AnonGroupId>()
                    .is_ok_and(|id| muted_anon_groups.contains(&id)),
                _ => true,
            })
            .map(|c| c.unread_count)
            .sum()
    }

    /// One member's exact contribution to the folder header (muted excluded).
    pub fn section_member_unread_badge(
        &self,
        conversation: &crate::domain::section::SectionConversation,
    ) -> u32 {
        if conversation.unread_count == 0 {
            return 0;
        }
        if self
            .resolve_row_conversation(
                &conversation.conversation_id,
                &conversation.conversation_type,
            )
            .is_none_or(|conv| !self.read_conversation_mute(&conv).unwrap_or(false))
        {
            conversation.unread_count
        } else {
            0
        }
    }

    // ── Sidebar sections (custom grouping) façade ────────────────────────

    /// Custom folders with their rows, already ordered by each folder's sort
    /// mode — minus anything the current mode hides.
    ///
    /// A folder is not a way around Anon Mode. The loose lists hide identified
    /// channels and friend DMs while the shield is on, and hide anon DMs while
    /// it is off; a conversation filed into a folder kept rendering — and
    /// stayed clickable — in the wrong mode.
    pub fn list_sections_with_conversations(
        &self,
    ) -> Result<
        Vec<crate::domain::section::CustomSection>,
        crate::services::section_service::SectionError,
    > {
        use crate::domain::anon_dm::{AnonDm, AnonDmId, AnonDmStatus};
        use crate::domain::ids::UserId;
        use crate::domain::message::ConversationType as CT;
        use std::collections::{HashMap, HashSet};

        let mut sections = self.sections().list_sections_with_conversations()?;
        let archived = self.archived_conversation_ids();

        let has_server_dm = sections.iter().any(|s| {
            s.conversations
                .iter()
                .any(|c| c.conversation_type == CT::ServerDm)
        });
        let has_anon_dm = sections.iter().any(|s| {
            s.conversations
                .iter()
                .any(|c| c.conversation_type == CT::AnonDm)
        });

        // Batch-load anon DMs once (needed for both blocked-conversation checks
        // and AnonDm display-name resolution).
        let anon_dms: Vec<AnonDm> = if has_server_dm || has_anon_dm {
            self.anon_dms().list_conversations().unwrap_or_default()
        } else {
            Vec::new()
        };

        // Batch-load blocked peer IDs once across all sections instead of 3
        // SQLite queries per ServerDm conversation.
        let blocked_peers: HashSet<UserId> = if has_server_dm {
            let mut blocked: HashSet<UserId> = self
                .anon_dms()
                .get_blocked_users()
                .unwrap_or_default()
                .into_iter()
                .collect();
            for dm in &anon_dms {
                if dm.status == AnonDmStatus::Blocked {
                    blocked.insert(UserId::from_uuid(*dm.id.as_uuid()));
                }
            }
            blocked.extend(self.users().blocked_local());
            blocked
        } else {
            HashSet::new()
        };

        for section in sections.iter_mut() {
            section.conversations.retain(|c| {
                let is_blocked = c.conversation_type == CT::ServerDm
                    && c.conversation_id
                        .parse::<UserId>()
                        .is_ok_and(|peer| blocked_peers.contains(&peer));
                self.visible_in_mode(&c.conversation_type)
                    && !is_blocked
                    && !archived.contains(&c.conversation_id)
            });
        }

        // Batch-resolve ServerDm display names across all sections in one query.
        let server_dm_peers: Vec<UserId> = sections
            .iter()
            .flat_map(|s| &s.conversations)
            .filter(|c| c.conversation_type == CT::ServerDm)
            .filter_map(|c| c.conversation_id.parse::<UserId>().ok())
            .collect();
        let server_dm_names: HashMap<UserId, String> = if server_dm_peers.is_empty() {
            HashMap::new()
        } else {
            self.users().get_display_names(&server_dm_peers)
        };

        // Batch-resolve AnonDm local contact-name overrides in one query.
        let anon_dm_by_id: HashMap<AnonDmId, AnonDm> = if has_anon_dm {
            anon_dms.into_iter().map(|dm| (dm.id, dm)).collect()
        } else {
            HashMap::new()
        };
        let anon_peer_ids: Vec<UserId> = if anon_dm_by_id.is_empty() {
            Vec::new()
        } else {
            sections
                .iter()
                .flat_map(|s| &s.conversations)
                .filter(|c| c.conversation_type == CT::AnonDm)
                .filter_map(|c| c.conversation_id.parse::<AnonDmId>().ok())
                .filter_map(|id| anon_dm_by_id.get(&id).map(|dm| dm.peer_id))
                .collect()
        };
        let anon_contact_names: HashMap<UserId, String> = if anon_peer_ids.is_empty() {
            HashMap::new()
        } else {
            let owner = self.session_current_user_id();
            crate::storage::repositories::UserRepository::new(self.services.database.clone())
                .display_name_sources(owner.as_ref(), &anon_peer_ids)
                .unwrap_or_default()
                .into_iter()
                .filter_map(|(id, (contact_name, _, _))| {
                    contact_name
                        .filter(|name| !name.is_empty())
                        .map(|name| (id, name))
                })
                .collect()
        };

        for section in sections.iter_mut() {
            for conversation in &mut section.conversations {
                if conversation.conversation_type == CT::ServerDm {
                    if let Ok(peer) = conversation.conversation_id.parse::<UserId>() {
                        if let Some(name) = server_dm_names.get(&peer) {
                            conversation.display_name = name.clone();
                        }
                    }
                } else if conversation.conversation_type == CT::AnonDm
                    && let Ok(id) = conversation.conversation_id.parse::<AnonDmId>()
                    && let Some(dm) = anon_dm_by_id.get(&id)
                {
                    conversation.display_name = anon_contact_names
                        .get(&dm.peer_id)
                        .cloned()
                        .or_else(|| dm.peer_display_name.clone().filter(|n| !n.is_empty()))
                        .unwrap_or_else(|| self.fallback_display_name(&dm.peer_id));
                }
            }
            crate::services::section_service::sort_conversations(
                &mut section.conversations,
                section.sort_mode,
            );
            // The aggregate badge counts what the folder actually shows.
            section.unread_count = section.conversations.iter().map(|c| c.unread_count).sum();
        }
        Ok(sections)
    }

    /// Whether a conversation of this kind may be shown (listed, searched,
    /// opened) in the current mode. Shield on: never channels or Saved
    /// Messages. Friend DMs show in both — one conversation whose transport
    /// follows the mode (`send_friend_dm_content`). Anon DMs are secret chats
    /// (Telegram-style): device-bound, carried over the onion channel in
    /// either mode, so they show in both, as their own rows beside the friend
    /// DM with the same person. Anon groups and mesh are serverless and show
    /// in both.
    pub fn visible_in_mode(&self, kind: &crate::domain::message::ConversationType) -> bool {
        use crate::domain::message::ConversationType;
        let anon = self.anon_mode_enabled();
        match kind {
            ConversationType::Channel | ConversationType::SavedMessages => !anon,
            ConversationType::AnonDm
            | ConversationType::ServerDm
            | ConversationType::AnonGroup
            | ConversationType::Mesh
            | ConversationType::MeshDm => true,
        }
    }

    /// Whether the open conversation may stay open in the current mode
    /// ([`Self::visible_in_mode`]). Nothing open counts as visible. Entering
    /// Shield with a channel or Saved Messages open must close it.
    pub fn active_conversation_visible_in_mode(&self) -> bool {
        self.active_conversation_type()
            .is_none_or(|kind| self.visible_in_mode(&kind))
    }

    pub fn create_section(
        &self,
        name: &str,
        emoji: &str,
        conversation: Option<(&str, crate::domain::message::ConversationType)>,
    ) -> Result<crate::domain::section::CustomSection, crate::services::section_service::SectionError>
    {
        self.sections().create_section(name, emoji, conversation)
    }

    pub fn delete_section(
        &self,
        id: &crate::domain::ids::SectionId,
    ) -> Result<(), crate::services::section_service::SectionError> {
        self.sections().delete_section(id)
    }

    pub fn rename_section(
        &self,
        id: &crate::domain::ids::SectionId,
        new_name: &str,
    ) -> Result<(), crate::services::section_service::SectionError> {
        self.sections().rename_section(id, new_name)
    }

    pub fn change_section_icon(
        &self,
        id: &crate::domain::ids::SectionId,
        new_emoji: &str,
    ) -> Result<(), crate::services::section_service::SectionError> {
        self.sections().change_icon(id, new_emoji)
    }

    pub fn toggle_section_expanded(
        &self,
        id: &crate::domain::ids::SectionId,
        expanded: bool,
    ) -> Result<(), crate::services::section_service::SectionError> {
        self.sections().toggle_expanded(id, expanded)
    }

    pub fn reorder_sections(
        &self,
        ids: &[crate::domain::ids::SectionId],
    ) -> Result<(), crate::services::section_service::SectionError> {
        self.sections().reorder_sections(ids)
    }

    /// Move a section one place up (`delta` -1) or down (`delta` +1).
    pub fn move_section(
        &self,
        id: &crate::domain::ids::SectionId,
        delta: i32,
    ) -> Result<(), crate::services::section_service::SectionError> {
        self.sections().move_section(id, delta)
    }

    /// Set how a section orders the conversations inside it.
    pub fn set_section_sort_mode(
        &self,
        id: &crate::domain::ids::SectionId,
        mode: crate::domain::section::SectionSortMode,
    ) -> Result<(), crate::services::section_service::SectionError> {
        self.sections().set_sort_mode(id, mode)
    }

    // ── Conversation pins (local-only) ───────────────────────────────────

    /// Pin or unpin a conversation by its sidebar id.
    pub fn set_conversation_pinned(&self, conversation_id: &str, pinned: bool) -> bool {
        match self.conversation_pins().set_pinned(conversation_id, pinned) {
            Ok(()) => true,
            Err(e) => {
                tracing::error!(error = %e, conversation_id, pinned, "failed to persist conversation pin");
                false
            }
        }
    }

    /// Whether a conversation is pinned.
    pub fn is_conversation_pinned(&self, conversation_id: &str) -> bool {
        self.conversation_pins().is_pinned(conversation_id)
    }

    /// Every pinned conversation id, in one query.
    pub fn pinned_conversation_ids(&self) -> std::collections::HashSet<String> {
        self.conversation_pins().pinned_ids()
    }

    pub fn move_conversation_to_section(
        &self,
        conv_id: &str,
        conv_type: crate::domain::message::ConversationType,
        section_id: &crate::domain::ids::SectionId,
    ) -> Result<(), crate::services::section_service::SectionError> {
        self.sections()
            .move_conversation_to_section(conv_id, conv_type, section_id)
    }

    pub fn remove_conversation_from_section(
        &self,
        conv_id: &str,
    ) -> Result<(), crate::services::section_service::SectionError> {
        self.sections().remove_conversation_from_section(conv_id)
    }

    /// The name a conversation is shown under — the chat list's name, so a
    /// search hit and its sidebar row agree. A friend DM is channel-free
    /// (keyed by the peer, no `channels` row), so it resolves through the
    /// peer's display name; everything else through its stored metadata.
    pub fn conversation_display_name(
        &self,
        conversation_id: &crate::domain::ids::ChannelId,
        conversation_type: &crate::domain::message::ConversationType,
    ) -> String {
        use crate::domain::message::ConversationType;
        match conversation_type {
            ConversationType::ServerDm => self.display_name(
                &crate::domain::ids::UserId::from_uuid(*conversation_id.as_uuid()),
            ),
            // The stored name of the note-to-self channel is its internal
            // `saved_messages_<uuid>` id, not something to show a person.
            ConversationType::SavedMessages => chatter_i18n::tr("Saved messages"),
            _ => self
                .sections()
                .get_conversation_metadata(&conversation_id.to_string(), conversation_type)
                .ok()
                .flatten()
                .map(|c| c.name)
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| "Unknown".to_string()),
        }
    }

    /// Preview text for a pinned message, resolved per conversation flavor
    /// (anon groups read the unified anon store; everything else the pin
    /// service). Falls back to `[Pinned message]`.
    pub fn pinned_message_preview(
        &self,
        conversation: &crate::state::ActiveConversation,
        msg_id: &crate::domain::ids::MessageId,
    ) -> String {
        use crate::state::ActiveConversation;
        match conversation {
            ActiveConversation::AnonGroup(_) => {
                let anon_id =
                    crate::domain::anon_group::AnonGroupMessageId::from_string(msg_id.to_string());
                self.get_anon_group_message(&anon_id)
                    .and_then(|m| {
                        m.as_text()
                            .filter(|t| !t.is_empty())
                            .map(|t| self.truncate_message_preview(t))
                    })
                    .unwrap_or_else(|| "[Pinned message]".to_string())
            }
            _ => self
                .get_pinned_message(msg_id)
                .map(|d| d.preview)
                .unwrap_or_else(|| "[Pinned message]".to_string()),
        }
    }

    /// Channels to list in the sidebar: pinned first, then MRU; only
    /// Public/Private; anything filed into a custom section is excluded (it
    /// renders inside that folder instead — it used to render in BOTH); and
    /// empty while anon mode hides regular channels. Single source of the
    /// sidebar-inclusion rule.
    pub fn sidebar_channels(&self) -> Vec<crate::domain::channel::Channel> {
        if !self.visible_in_mode(&ConversationType::Channel) {
            return Vec::new();
        }
        use crate::domain::channel::ChannelType;
        // A channel that lives in a folder is not also a loose channel.
        let sectioned = self
            .sections()
            .all_sectioned_conversation_ids()
            .unwrap_or_default();
        let mut channels: Vec<_> = self
            .get_channels_mru()
            .into_iter()
            .filter(|c| matches!(c.channel_type, ChannelType::Public | ChannelType::Private))
            .filter(|c| !sectioned.contains(&c.id.to_string()))
            .collect();
        // Pinned to the top, MRU preserved within each group.
        self.conversation_pins()
            .sort_pinned_first(&mut channels, |c| c.id.to_string());
        let channels = channels;

        // The local AI channel is pinned to the top when local AI is on.
        #[cfg(feature = "jarvis")]
        {
            let mut channels = channels;
            if self.jarvis_channel_enabled() {
                channels.insert(0, self.jarvis_virtual_channel());
            }
            return channels;
        }
        #[cfg(not(feature = "jarvis"))]
        channels
    }

    /// The channel to select on load: first non-SavedMessages channel in MRU
    /// order.
    pub fn first_selectable_channel_id(&self) -> Option<crate::domain::ids::ChannelId> {
        use crate::domain::channel::ChannelType;
        self.get_channels_mru()
            .iter()
            .filter(|c| !c.id.0.is_nil()) // never auto-select the local AI channel
            .find(|c| !matches!(c.channel_type, ChannelType::SavedMessages))
            .map(|c| c.id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{
        channel::{Channel, ChannelType, MemberRole, Membership},
        ids::{ChannelId, UserId},
        message::Message,
    };
    use crate::state::ActiveConversation;
    use crate::storage::repositories::{
        channel_repo::ChannelRepository,
        settings_repo::{SettingsRepository, keys},
    };

    #[tokio::test]
    async fn sidebar_cards_order_pins_badges_and_shield_visibility() {
        let dir = tempfile::tempdir().unwrap();
        let client = ChatterClient::builder()
            .server_url("https://localhost:1")
            .data_dir(dir.path().to_str().unwrap())
            .build()
            .unwrap();
        let me = UserId::new();
        client.auth_state().set_logged_in(me, 1, "Me".into());
        SettingsRepository::new(client.services.database.clone())
            .set_string(keys::CURRENT_USER_ID, &me.to_string())
            .unwrap();

        let ids = || {
            client
                .sidebar_cards()
                .into_iter()
                .map(|card| card.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(), [SAVED_CARD_ID, CHATS_CARD_ID]);
        assert!(
            client
                .list_sections_with_conversations()
                .unwrap()
                .is_empty()
        );

        let repo = ChannelRepository::new(client.services.database.clone());
        let add_channel = |name: &str| {
            let channel = Channel::new(ChannelId::new(), name.into(), ChannelType::Private, me);
            repo.insert(&channel).unwrap();
            repo.insert_membership(&Membership {
                channel_id: channel.id,
                user_id: me,
                role: MemberRole::Owner,
                joined_at: chrono::Utc::now(),
                last_read_message_id: None,
                is_muted: false,
                muted_until: None,
                notification_preference: Default::default(),
            })
            .unwrap();
            let message = Message::new_text(
                channel.id,
                ConversationType::Channel,
                Some(UserId::new()),
                "hello".into(),
                1,
            );
            client.messages().store_message_local(&message).unwrap();
            channel.id
        };
        let pinned = add_channel("Pinned channel").to_string();
        let loose = add_channel("Loose channel").to_string();
        let filed = add_channel("Filed channel");
        let filed_id = filed.to_string();
        assert!(client.set_conversation_pinned(&pinned, true));
        assert!(client.set_conversation_pinned(&filed_id, true));

        let first = client.create_section("First", "📁", None).unwrap();
        let second = client
            .create_section_with(&filed_id, "Second", "📌")
            .unwrap();
        let second_id = second.id.to_string();
        client.reorder_sections(&[second.id, first.id]).unwrap();
        assert_eq!(
            ids(),
            [
                SAVED_CARD_ID,
                CHATS_CARD_ID,
                second_id.as_str(),
                first.id.to_string().as_str()
            ]
        );
        assert!(
            client
                .move_conversation_to_card(&filed_id, &SectionId::new().to_string())
                .is_err()
        );

        let cards = client.sidebar_cards();
        assert_eq!(cards[1].pinned.len(), 1);
        assert_eq!(cards[1].pinned[0].conversation_id, pinned);
        assert_eq!(cards[1].rows.len(), 1);
        assert_eq!(cards[1].rows[0].conversation_id, loose);
        assert_eq!(cards[1].unread, 2);
        // A pinned chat filed in a section sits in that section's strip.
        assert_eq!(cards[2].pinned.len(), 1);
        assert_eq!(cards[2].pinned[0].conversation_id, filed_id);
        assert!(cards[2].rows.is_empty());
        assert_eq!(cards[2].unread, 1);

        client
            .mute_conversation(ActiveConversation::Channel(filed), true)
            .unwrap();
        client.toggle_card_collapsed(&second_id).unwrap();
        client.toggle_card_collapsed(CHATS_CARD_ID).unwrap();
        let cards = client.sidebar_cards();
        assert!(cards[1].collapsed && cards[2].collapsed);
        assert_eq!(cards[2].unread, 0);
        assert_eq!(cards[2].pinned[0].unread, 1);

        #[cfg(feature = "onion")]
        {
            client
                .services
                .grpc_pool
                .set_onion_address(Some(format!("http://{}.onion:443", "a".repeat(56))));
            client.set_anon_mode_enabled(true);
        }
        #[cfg(not(feature = "onion"))]
        client
            .anon_mode
            .store(true, std::sync::atomic::Ordering::Release);
        assert!(client.anon_mode_enabled());
        let cards = client.sidebar_cards();
        assert_eq!(cards[0].id, CHATS_CARD_ID);
        assert!(
            cards
                .iter()
                .all(|card| card.rows.is_empty() && card.pinned.is_empty())
        );

        #[cfg(feature = "onion")]
        client.set_anon_mode_enabled(false);
        #[cfg(not(feature = "onion"))]
        client
            .anon_mode
            .store(false, std::sync::atomic::Ordering::Release);
        client
            .move_conversation_to_card(&filed_id, CHATS_CARD_ID)
            .unwrap();
        let cards = client.sidebar_cards();
        assert!(cards[2].rows.is_empty());
        assert!(
            cards[1]
                .pinned
                .iter()
                .any(|row| row.conversation_id == filed_id)
        );
        assert_eq!(cards[1].unread, 2);
    }

    #[test]
    fn sidebar_cards_short_name_uses_the_bare_dm_display_name() {
        let mut dm = ChatRowSendData::new(ConversationType::AnonDm, "dm", "Ada Lovelace");
        dm.label = crate::ui::sidebar_data::ChatRowLabel::IncomingSecretRequest;
        let dm = SidebarCardRow::from(dm);
        assert_eq!(dm.short_name, "Ada");
        assert_ne!(dm.short_name, dm.name);
        let channel = SidebarCardRow::from(ChatRowSendData::new(
            ConversationType::Channel,
            "channel",
            "Flight Operations",
        ));
        assert_eq!(channel.short_name, "Flight Operations");
    }

    #[tokio::test]
    async fn custom_section_batches_blocked_filter_display_names_and_muted_badges() {
        let dir = tempfile::tempdir().unwrap();
        let client = ChatterClient::builder()
            .server_url("https://localhost:1")
            .data_dir(dir.path().to_str().unwrap())
            .build()
            .unwrap();
        let me = UserId::new();
        client.auth_state().set_logged_in(me, 1, "Me".into());
        SettingsRepository::new(client.services.database.clone())
            .set_string(keys::CURRENT_USER_ID, &me.to_string())
            .unwrap();

        let alice = UserId::new();
        let bob = UserId::new();
        let blocked = UserId::new();

        // Store contact names and a server-side block for `blocked`.
        client.set_contact_name(&alice, "Alice Local").unwrap();
        client.set_contact_name(&bob, "Bob Muted").unwrap();
        let user_repo =
            crate::storage::repositories::UserRepository::new(client.services.database.clone());
        user_repo.ensure_user_exists(&me).unwrap();
        user_repo.ensure_user_exists(&blocked).unwrap();
        user_repo
            .insert_friendship(&crate::domain::user::Friendship {
                requester_id: me,
                addressee_id: blocked,
                status: crate::domain::user::FriendshipStatus::Blocked,
                created_at: chrono::Utc::now(),
            })
            .unwrap();

        for (peer, body, ts) in [
            (alice, "hi from alice", 10u64),
            (bob, "hi from bob", 20u64),
            (blocked, "blocked msg", 30u64),
        ] {
            let msg = Message::new_text(
                ChannelId::from(peer),
                ConversationType::ServerDm,
                Some(peer),
                body.into(),
                ts,
            );
            client.messages().store_message_local(&msg).unwrap();
        }

        let section = client
            .create_section(
                "Friends",
                "★",
                Some((&alice.to_string(), ConversationType::ServerDm)),
            )
            .unwrap();
        client
            .move_conversation_to_section(&bob.to_string(), ConversationType::ServerDm, &section.id)
            .unwrap();
        client
            .move_conversation_to_section(
                &blocked.to_string(),
                ConversationType::ServerDm,
                &section.id,
            )
            .unwrap();

        // Mute Bob so only Alice contributes to the section unread badge.
        client
            .mute_conversation(ActiveConversation::ServerDm { peer_id: bob }, true)
            .unwrap();

        let listed = client.list_sections_with_conversations().unwrap();
        assert_eq!(listed.len(), 1);
        let ids: Vec<&str> = listed[0]
            .conversations
            .iter()
            .map(|c| c.conversation_id.as_str())
            .collect();
        assert!(ids.contains(&alice.to_string().as_str()));
        assert!(ids.contains(&bob.to_string().as_str()));
        assert!(
            !ids.contains(&blocked.to_string().as_str()),
            "blocked ServerDm must be filtered out of custom sections"
        );
        let alice_meta = listed[0]
            .conversations
            .iter()
            .find(|c| c.conversation_id == alice.to_string())
            .unwrap();
        assert_eq!(alice_meta.display_name, "Alice Local");
        assert_eq!(client.section_unread_badge(&listed[0]), 1);

        let cards = client.sidebar_cards();
        let section_card = cards
            .iter()
            .find(|c| c.id == section.id.to_string())
            .unwrap();
        assert_eq!(section_card.unread, 1);
        assert_eq!(section_card.rows.len(), 2);
    }

    #[tokio::test]
    async fn deleting_conversations_in_custom_section_cleans_memberships_and_prefs() {
        use crate::domain::anon_dm::{AnonDm, AnonDmStatus};
        use crate::domain::anon_group::{
            AnonGroup, AnonGroupId, AnonGroupMember, AnonGroupRole, AnonGroupStatus,
        };

        let dir = tempfile::tempdir().unwrap();
        let client = ChatterClient::builder()
            .server_url("https://localhost:1")
            .data_dir(dir.path().to_str().unwrap())
            .build()
            .unwrap();
        let me = UserId::new();
        client.auth_state().set_logged_in(me, 1, "Me".into());
        SettingsRepository::new(client.services.database.clone())
            .set_string(keys::CURRENT_USER_ID, &me.to_string())
            .unwrap();

        let section = client.create_section("Work", "📁", None).unwrap();
        let channel_repo = ChannelRepository::new(client.services.database.clone());

        // 1. Former channel deleted via delete_conversation
        let former_ch = ChannelId::new();
        channel_repo
            .insert(&Channel::new(
                former_ch,
                "Former channel".into(),
                ChannelType::Private,
                me,
            ))
            .unwrap();
        channel_repo.mark_former(&former_ch, true).unwrap();
        client
            .move_conversation_to_section(&former_ch.to_string(), ConversationType::Channel, &section.id)
            .unwrap();
        assert!(client.set_conversation_pinned(&former_ch.to_string(), true));
        client
            .set_conversation_archived(&former_ch.to_string(), true)
            .unwrap();
        client
            .delete_conversation(ActiveConversation::Channel(former_ch))
            .await
            .unwrap();
        assert!(!client.is_conversation_pinned(&former_ch.to_string()));
        assert!(!client.archived_conversation_ids().contains(&former_ch.to_string()));
        assert!(
            client
                .sections()
                .all_sectioned_conversation_ids()
                .unwrap()
                .is_empty()
        );

        // 2. Active channel deleted via confirmed owner deletion (remove_confirmed_deleted_channel)
        let owned_ch = ChannelId::new();
        channel_repo
            .insert(&Channel::new(
                owned_ch,
                "Owned channel".into(),
                ChannelType::Private,
                me,
            ))
            .unwrap();
        client
            .move_conversation_to_section(&owned_ch.to_string(), ConversationType::Channel, &section.id)
            .unwrap();
        assert!(client.set_conversation_pinned(&owned_ch.to_string(), true));
        client
            .set_conversation_archived(&owned_ch.to_string(), true)
            .unwrap();
        channel_repo
            .remove_confirmed_deleted_channel(&owned_ch)
            .unwrap();
        assert!(!client.is_conversation_pinned(&owned_ch.to_string()));
        assert!(!client.archived_conversation_ids().contains(&owned_ch.to_string()));
        assert!(
            client
                .sections()
                .all_sectioned_conversation_ids()
                .unwrap()
                .is_empty()
        );

        // 3. Removed anon group deleted via delete_conversation
        let removed_group_id = AnonGroupId::new();
        let mut removed_group = AnonGroup::from_invite(removed_group_id, "Removed group".into(), me);
        removed_group.status = AnonGroupStatus::Removed;
        client
            .anon_groups()
            .anon_group_repo
            .insert_group(&removed_group)
            .unwrap();
        client
            .move_conversation_to_section(
                &removed_group_id.to_string(),
                ConversationType::AnonGroup,
                &section.id,
            )
            .unwrap();
        assert!(client.set_conversation_pinned(&removed_group_id.to_string(), true));
        client
            .set_conversation_archived(&removed_group_id.to_string(), true)
            .unwrap();
        client
            .delete_conversation(ActiveConversation::AnonGroup(removed_group_id))
            .await
            .unwrap();
        assert!(!client.is_conversation_pinned(&removed_group_id.to_string()));
        assert!(
            !client
                .archived_conversation_ids()
                .contains(&removed_group_id.to_string())
        );

        // 4. Active anon group left via leave_conversation
        let left_group_id = AnonGroupId::new();
        let mut left_group = AnonGroup::from_invite(left_group_id, "Solo group".into(), me);
        left_group.my_role = AnonGroupRole::Owner;
        client
            .anon_groups()
            .anon_group_repo
            .insert_group(&left_group)
            .unwrap();
        client
            .anon_groups()
            .anon_group_repo
            .add_member(&AnonGroupMember::with_mailbox(
                left_group_id,
                me,
                AnonGroupRole::Owner,
                [1u8; 32],
            ))
            .unwrap();
        client
            .move_conversation_to_section(
                &left_group_id.to_string(),
                ConversationType::AnonGroup,
                &section.id,
            )
            .unwrap();
        assert!(client.set_conversation_pinned(&left_group_id.to_string(), true));
        client
            .set_conversation_archived(&left_group_id.to_string(), true)
            .unwrap();
        client
            .leave_conversation(ActiveConversation::AnonGroup(left_group_id))
            .await
            .unwrap();
        assert!(!client.is_conversation_pinned(&left_group_id.to_string()));
        assert!(
            !client
                .archived_conversation_ids()
                .contains(&left_group_id.to_string())
        );

        // 5. Secret chat (AnonDm) ended via delete_conversation
        let mut dm = AnonDm::new_initiated(UserId::new());
        dm.status = AnonDmStatus::Pending;
        client
            .anon_dms()
            .anon_dm_repo()
            .insert_conversation(&dm)
            .unwrap();
        client
            .move_conversation_to_section(&dm.id.to_string(), ConversationType::AnonDm, &section.id)
            .unwrap();
        assert!(client.set_conversation_pinned(&dm.id.to_string(), true));
        client
            .set_conversation_archived(&dm.id.to_string(), true)
            .unwrap();
        client
            .delete_conversation(ActiveConversation::AnonDm(dm.id))
            .await
            .unwrap();
        assert!(!client.is_conversation_pinned(&dm.id.to_string()));
        assert!(!client.archived_conversation_ids().contains(&dm.id.to_string()));

        // 6. ServerDm cleared via delete_conversation
        let peer = UserId::new();
        let msg = Message::new_text(
            ChannelId::from(peer),
            ConversationType::ServerDm,
            Some(peer),
            "bye".into(),
            42,
        );
        client.messages().store_message_local(&msg).unwrap();
        client
            .move_conversation_to_section(&peer.to_string(), ConversationType::ServerDm, &section.id)
            .unwrap();
        assert!(client.set_conversation_pinned(&peer.to_string(), true));
        client
            .set_conversation_archived(&peer.to_string(), true)
            .unwrap();
        client
            .delete_conversation(ActiveConversation::ServerDm { peer_id: peer })
            .await
            .unwrap();
        assert!(!client.is_conversation_pinned(&peer.to_string()));
        assert!(!client.archived_conversation_ids().contains(&peer.to_string()));

        // No zombie rows remain in either section_memberships or sidebar_cards.
        assert!(
            client
                .sections()
                .all_sectioned_conversation_ids()
                .unwrap()
                .is_empty()
        );
        let cards = client.sidebar_cards();
        let work = cards
            .iter()
            .find(|c| c.id == section.id.to_string())
            .unwrap();
        assert!(work.rows.is_empty() && work.pinned.is_empty());
    }

    #[tokio::test]
    async fn orphan_section_memberships_are_filtered_from_sidebar_and_pruned() {
        let dir = tempfile::tempdir().unwrap();
        let client = ChatterClient::builder()
            .server_url("https://localhost:1")
            .data_dir(dir.path().to_str().unwrap())
            .build()
            .unwrap();
        let me = UserId::new();
        client.auth_state().set_logged_in(me, 1, "Me".into());
        SettingsRepository::new(client.services.database.clone())
            .set_string(keys::CURRENT_USER_ID, &me.to_string())
            .unwrap();

        let channel_repo = ChannelRepository::new(client.services.database.clone());
        let live_ch = ChannelId::new();
        channel_repo
            .insert(&Channel::new(
                live_ch,
                "Live channel".into(),
                ChannelType::Private,
                me,
            ))
            .unwrap();
        channel_repo
            .insert_membership(&Membership {
                channel_id: live_ch,
                user_id: me,
                role: MemberRole::Owner,
                joined_at: chrono::Utc::now(),
                last_read_message_id: None,
                is_muted: false,
                muted_until: None,
                notification_preference: Default::default(),
            })
            .unwrap();

        let section = client
            .create_section(
                "Mixed",
                "📁",
                Some((&live_ch.to_string(), ConversationType::Channel)),
            )
            .unwrap();

        // Inject dangling memberships (simulating pre-fix databases).
        let orphan_ch = ChannelId::new().to_string();
        let orphan_group = crate::domain::anon_group::AnonGroupId::new().to_string();
        let orphan_dm = crate::domain::anon_dm::AnonDmId::new().to_string();
        client
            .move_conversation_to_section(&orphan_ch, ConversationType::Channel, &section.id)
            .unwrap();
        client
            .move_conversation_to_section(&orphan_group, ConversationType::AnonGroup, &section.id)
            .unwrap();
        client
            .move_conversation_to_section(&orphan_dm, ConversationType::AnonDm, &section.id)
            .unwrap();
        assert!(client.set_conversation_pinned(&orphan_ch, true));
        client.set_conversation_archived(&orphan_ch, true).unwrap();
        assert!(client.set_conversation_pinned(&orphan_group, true));
        client.set_conversation_archived(&orphan_dm, true).unwrap();

        // all_conversation_keys immediately ignores orphans before pruning runs.
        let keys = client.sections().all_conversation_keys().unwrap();
        assert_eq!(keys.len(), 1);
        assert!(keys.contains(&(live_ch.to_string(), ConversationType::Channel)));

        // Sidebar load filters out all orphan zombies AND self-heals the DB.
        let cards = client.sidebar_cards();
        let card = cards
            .iter()
            .find(|c| c.id == section.id.to_string())
            .unwrap();
        assert!(card.pinned.is_empty());
        assert_eq!(card.rows.len(), 1);
        assert_eq!(card.rows[0].conversation_id, live_ch.to_string());
        assert_eq!(card.rows[0].name, "Live channel");

        // Orphans and their stale pin/archive keys were pruned from SQLite.
        let remaining = client
            .sections()
            .all_sectioned_conversation_ids()
            .unwrap();
        assert_eq!(remaining.len(), 1);
        assert!(remaining.contains(&live_ch.to_string()));
        assert!(!client.is_conversation_pinned(&orphan_ch));
        assert!(!client.is_conversation_pinned(&orphan_group));
        assert!(!client.archived_conversation_ids().contains(&orphan_ch));
        assert!(!client.archived_conversation_ids().contains(&orphan_dm));
    }
}
