use super::*;

impl ChatterClient {
    /// Local global search excludes device-bound secret chats even though
    /// their rows remain in the sidebar in either mode. Returns matching
    /// regular messages, best match first.
    pub fn search_messages_visible(
        &self,
        query: &str,
        limit: u32,
    ) -> Vec<crate::domain::message::Message> {
        let request =
            crate::services::search::SearchQuery::from_controls(query, "all", "relevance", "all");
        self.search_messages_visible_page(&request, limit, 0).0
    }

    pub(crate) fn search_messages_visible_page(
        &self,
        request: &crate::services::search::SearchQuery,
        limit: u32,
        offset: u32,
    ) -> (Vec<crate::domain::message::Message>, usize) {
        let joined_channels: std::collections::HashSet<_> = self
            .list_channels()
            .unwrap_or_default()
            .into_iter()
            .map(|channel| channel.id)
            .collect();
        let hits = match self.messages().search_local_scoped(
            &request.text,
            request.from.as_deref(),
            request.in_chat.as_deref(),
            request
                .since
                .as_ref()
                .and_then(|date| date.timestamp_nanos_opt()),
            request
                .until
                .as_ref()
                .and_then(|date| date.timestamp_nanos_opt()),
            limit,
            offset,
        ) {
            Ok(hits) => hits,
            Err(e) => {
                tracing::error!("Search failed: {}", e);
                return (Vec::new(), 0);
            }
        };
        let fetched = hits.len();
        let ids = hits.iter().map(|hit| hit.message_id).collect::<Vec<_>>();
        let messages = match self.messages().get_messages_by_ids_local(&ids) {
            Ok(messages) => messages,
            Err(error) => {
                tracing::error!(%error, "Search hydration failed");
                return (Vec::new(), 0);
            }
        };
        let mut by_id = messages
            .into_iter()
            .map(|msg| (msg.id, msg))
            .collect::<std::collections::HashMap<_, _>>();
        let visible = hits
            .into_iter()
            .filter_map(|hit| by_id.remove(&hit.message_id))
            .filter(|msg| {
                !msg.conversation_type.is_secret_chat()
                    && self.visible_in_mode(&msg.conversation_type)
                    && (msg.conversation_type != crate::domain::message::ConversationType::Channel
                        || joined_channels.contains(&msg.conversation_id))
                    && !self.is_blocked_conversation(
                        &msg.conversation_type,
                        &msg.conversation_id.to_string(),
                    )
            })
            .collect();
        (visible, fetched)
    }

    /// Jump-to / quick-switcher rows for `query`, ranked by the core rule
    /// (`services::search::filter_conversations`). Built from the same
    /// mode-filtered sources the sidebar renders — loose rows AND folder rows.
    /// Secret chats stay in the sidebar, but their names must not appear in
    /// the regular global search palette.
    ///
    /// `conv_type` uses the palette's vocabulary: "channel", "dm", "anon_dm",
    /// "private_group", "saved_messages" (id is the sentinel
    /// "saved-messages"), "mesh".
    pub fn quick_switcher_entries(
        &self,
        query: &str,
    ) -> Vec<crate::services::quick_switcher::QuickSwitcherEntry> {
        use crate::domain::message::ConversationType as CT;
        use crate::services::quick_switcher::QuickSwitcherEntry;

        let stats = self
            .services
            .conversation_repo
            .conversation_stats()
            .unwrap_or_default();
        let unread = |id: &str, kind: CT| {
            stats
                .get(&(id.to_string(), kind))
                .map_or(0, |s| s.unread_count)
        };
        let entry =
            |id: String, name: String, conv_type: &str, presence: String, unread_count: u32| {
                QuickSwitcherEntry {
                    id,
                    name,
                    conv_type: conv_type.to_string(),
                    presence_status: presence,
                    unread_count: i32::try_from(unread_count).unwrap_or(i32::MAX),
                    private_channel: false,
                }
            };

        let mut entries = Vec::new();
        if !self.anon_mode_enabled() {
            entries.push(entry(
                "saved-messages".into(),
                chatter_i18n::tr("Saved messages"),
                "saved_messages",
                String::new(),
                0,
            ));
        }
        for dm in self.list_dm_sidebar() {
            if dm.is_anon_dm() {
                continue;
            }
            entries.push(entry(
                dm.id,
                dm.display_name,
                "dm",
                dm.presence_status,
                dm.unread_count,
            ));
        }
        let private = |channel: &crate::domain::channel::Channel| {
            channel.channel_type == crate::domain::channel::ChannelType::Private
        };
        for channel in self.sidebar_channels() {
            let id = channel.id.to_string();
            let count = unread(&id, channel.conversation_type());
            let private_channel = private(&channel);
            entries.push(QuickSwitcherEntry {
                private_channel,
                ..entry(id, channel.name, "channel", String::new(), count)
            });
        }
        for section in self.list_sections_with_conversations().unwrap_or_default() {
            for conv in section.conversations {
                if conv.conversation_type.is_secret_chat() {
                    continue;
                }
                let kind = match conv.conversation_type {
                    CT::Channel => "channel",
                    CT::ServerDm => "dm",
                    CT::AnonDm => "anon_dm",
                    CT::AnonGroup => "private_group",
                    CT::Mesh | CT::MeshDm => "mesh",
                    // Saved Messages has its own row.
                    CT::SavedMessages => continue,
                };
                let private_channel = kind == "channel"
                    && conv
                        .conversation_id
                        .parse()
                        .ok()
                        .and_then(|id| self.get_channel_local(&id))
                        .is_some_and(|channel| private(&channel));
                entries.push(QuickSwitcherEntry {
                    private_channel,
                    ..entry(
                        conv.conversation_id,
                        conv.display_name,
                        kind,
                        String::new(),
                        conv.unread_count,
                    )
                });
            }
        }
        #[cfg(feature = "mesh")]
        let sectioned = self
            .sections()
            .all_sectioned_conversation_ids()
            .unwrap_or_default();
        #[cfg(feature = "mesh")]
        for conv in self.mesh_conversations().unwrap_or_default() {
            // Foldered rows came from the section loop; unresolvable ones
            // would open nothing.
            if sectioned.contains(&conv.id) || self.mesh_conversation_for(&conv.id).is_none() {
                continue;
            }
            entries.push(entry(
                conv.id,
                conv.name,
                "mesh",
                String::new(),
                conv.unread_count,
            ));
        }

        crate::services::search::filter_conversations(query, entries)
    }

    /// Where a message search hit opens, as the `(conv_type, id)` pair a
    /// [`Self::quick_switcher_entries`] row for its conversation carries — so
    /// a message hit and a conversation hit open through one path. A friend
    /// DM's `conversation_id` is the peer (the DM row's id); Saved Messages
    /// opens by its sentinel.
    pub fn search_hit_target(
        &self,
        msg: &crate::domain::message::Message,
    ) -> (&'static str, String) {
        use crate::domain::message::ConversationType as CT;
        let kind = match msg.conversation_type {
            CT::Channel => "channel",
            CT::ServerDm => "dm",
            CT::AnonDm => "anon_dm",
            CT::AnonGroup => "private_group",
            CT::SavedMessages => return ("saved_messages", "saved-messages".to_string()),
            CT::Mesh | CT::MeshDm => "mesh",
        };
        (kind, msg.conversation_id.to_string())
    }

    /// Enriched mention suggestion — everything the composer autocomplete
    /// needs without having to N+1 fetch profiles from the UI layer.
    ///
    /// Only a server channel asks the server for its members, and never in
    /// Shield: the id of a secret chat, private group or DM must not reach it,
    /// so those resolve from this device's own rows.
    pub async fn search_mention_suggestions(
        &self,
        conversation: &ActiveConversation,
        query: &str,
    ) -> Vec<MentionSuggestionInfo> {
        let query_lower = query.to_lowercase();
        let local: Vec<(crate::domain::ids::UserId, String, Option<Vec<u8>>)> = match conversation {
            ActiveConversation::Channel(id) => {
                let kind = conversation.conversation_type(&self.channels().channel_repo);
                if self.anon_mode_enabled() || kind != Some(ConversationType::Channel) {
                    return Vec::new();
                }
                return self.channel_mention_suggestions(id, &query_lower).await;
            }
            ActiveConversation::ServerDm { peer_id } => vec![(
                *peer_id,
                self.display_name(peer_id),
                self.user_avatar(peer_id),
            )],
            ActiveConversation::AnonDm(id) => self
                .get_anon_dm_conversation(id)
                .map(|dm| {
                    let (name, avatar) = (self.anon_dm_peer_name(&dm), self.anon_dm_avatar(&dm));
                    (dm.peer_id, name, avatar)
                })
                .into_iter()
                .collect(),
            ActiveConversation::AnonGroup(id) => self
                .get_anon_group_members(id)
                .into_iter()
                .map(|member| {
                    let name = self.display_name_in(
                        &ConversationType::AnonGroup,
                        &(*id).into(),
                        &member.user_id,
                    );
                    let avatar = self.get_anon_group_member_avatar(id, &member.user_id);
                    (member.user_id, name, avatar)
                })
                .collect(),
            ActiveConversation::None => return Vec::new(),
        };
        // "@here" and "@all" mean nothing with a single other person.
        let mut out = if matches!(conversation, ActiveConversation::AnonGroup(_)) {
            broadcast_suggestions(&query_lower)
        } else {
            Vec::new()
        };
        let me = self.session_current_user_id();
        out.extend(
            local
                .into_iter()
                .filter(|(id, name, _)| {
                    Some(id) != me.as_ref() && mention_name_matches(name, &query_lower)
                })
                .map(|(id, name, avatar_bytes)| MentionSuggestionInfo {
                    id: id.to_string(),
                    name,
                    kind: MentionSuggestionKind::User,
                    avatar_bytes,
                }),
        );
        out.truncate(8);
        out
    }

    async fn channel_mention_suggestions(
        &self,
        channel_id: &crate::domain::ids::ChannelId,
        query_lower: &str,
    ) -> Vec<MentionSuggestionInfo> {
        let mut out = broadcast_suggestions(query_lower);

        let members = match self.channels().get_channel_members(channel_id, 50, 0).await {
            Ok(m) => m,
            Err(e) => {
                tracing::warn!(error = %e, "search_mention_suggestions: members fetch failed");
                return out;
            }
        };

        // Cap the per-member profile fetch to the first 20 members and short-
        // circuit once we have enough matches. UI cap is 8 total. You never
        // mention yourself, so you are not offered.
        let me = self.session_current_user_id();
        for member in members
            .into_iter()
            .filter(|m| Some(&m.user_id) != me.as_ref())
            .take(20)
        {
            // Shield may have been switched on while an earlier fetch ran.
            if out.len() >= 8 || self.anon_mode_enabled() {
                break;
            }
            let profile = match self.users().get_user_profile(&member.user_id).await {
                Ok(p) => p,
                Err(e) => {
                    tracing::debug!(
                        user = %member.user_id,
                        error = %e,
                        "search_mention_suggestions: profile fetch failed, falling back to id"
                    );
                    continue;
                }
            };
            let display_name = if profile.display_name.is_empty() {
                member.user_id.to_string()
            } else {
                profile.display_name.clone()
            };
            if mention_name_matches(&display_name, query_lower) {
                out.push(MentionSuggestionInfo {
                    id: member.user_id.to_string(),
                    name: display_name,
                    kind: MentionSuggestionKind::User,
                    avatar_bytes: profile.avatar_bytes,
                });
            }
        }

        out.truncate(8);
        out
    }
}

/// Broadcast mentions always surface first while they fuzzy-match.
fn broadcast_suggestions(query_lower: &str) -> Vec<MentionSuggestionInfo> {
    let mut out = Vec::new();
    if "here".starts_with(query_lower) {
        out.push(MentionSuggestionInfo {
            id: "here".into(),
            name: "here".into(),
            kind: MentionSuggestionKind::Here,
            avatar_bytes: None,
        });
    }
    if "all".starts_with(query_lower) || "everyone".starts_with(query_lower) {
        out.push(MentionSuggestionInfo {
            id: "all".into(),
            name: "all".into(),
            kind: MentionSuggestionKind::All,
            avatar_bytes: None,
        });
    }
    out
}

/// Names only: matching the hex user id made "@a" or "@4" list nearly every
/// member. A word of the name starts with the query, as Signal and Telegram
/// match: "@h" offers Hotel, not every name holding an h.
fn mention_name_matches(name: &str, query_lower: &str) -> bool {
    let name = name.to_lowercase();
    name.starts_with(query_lower)
        || name
            .split_whitespace()
            .any(|word| word.starts_with(query_lower))
}

#[cfg(test)]
mod mention_tests {
    use super::*;
    use crate::domain::anon_dm::{AnonDm, AnonDmStatus};
    use crate::domain::ids::{ChannelId, UserId};

    fn client() -> (tempfile::TempDir, std::sync::Arc<ChatterClient>) {
        static MOCK_KEYRING: std::sync::Once = std::sync::Once::new();
        MOCK_KEYRING.call_once(|| {
            keyring::set_default_store(crate::system::keyring::test_credential_store());
        });
        let dir = tempfile::tempdir().unwrap();
        let client = ChatterClient::builder()
            .server_url("https://localhost:1")
            .data_dir(dir.path().to_str().unwrap())
            .build()
            .unwrap();
        (dir, client)
    }

    /// The server is unreachable here, so a peer that is offered came from
    /// this device; and a 1:1 chat has no one to broadcast to.
    #[tokio::test]
    async fn direct_chats_suggest_only_the_peer_from_local_rows() {
        let (_dir, client) = client();
        let peer = UserId::new();
        let mut dm = AnonDm::new_initiated(peer);
        dm.status = AnonDmStatus::Active;
        dm.peer_display_name = Some("Hotel Alice".into());
        client
            .anon_dms()
            .anon_dm_repo()
            .insert_conversation(&dm)
            .unwrap();
        for conversation in [
            ActiveConversation::AnonDm(dm.id),
            ActiveConversation::ServerDm { peer_id: peer },
        ] {
            let found = client.search_mention_suggestions(&conversation, "").await;
            assert_eq!(found.len(), 1, "{conversation:?}");
            assert_eq!(found[0].id, peer.to_string());
            assert_eq!(found[0].kind, MentionSuggestionKind::User);
        }
        let secret = ActiveConversation::AnonDm(dm.id);
        assert_eq!(
            client.search_mention_suggestions(&secret, "ali").await[0].name,
            "Hotel Alice"
        );
        // "@h" and "@a" would offer here / all in a channel.
        assert_eq!(
            client.search_mention_suggestions(&secret, "h").await.len(),
            1
        );
        assert!(
            client
                .search_mention_suggestions(&ActiveConversation::None, "")
                .await
                .is_empty()
        );
    }

    #[tokio::test]
    async fn shield_offers_nothing_for_a_server_channel() {
        let (_dir, client) = client();
        let channel = ActiveConversation::Channel(ChannelId::new());
        // Outside Shield the broadcasts surface even when the fetch fails.
        assert_eq!(
            client.search_mention_suggestions(&channel, "").await.len(),
            2
        );
        client
            .anon_mode
            .store(true, std::sync::atomic::Ordering::Release);
        assert!(
            client
                .search_mention_suggestions(&channel, "")
                .await
                .is_empty()
        );
    }
}
