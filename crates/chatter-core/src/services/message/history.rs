use super::*;

impl MessageService {
    pub(crate) fn receive_session(
        &self,
    ) -> Result<crate::state::receive_session::ReceiveSession, crate::error::StorageError> {
        let state = self.receive_auth.get().ok_or_else(|| {
            crate::error::StorageError::InvalidData("Receive auth state unavailable".into())
        })?;
        crate::state::receive_session::ReceiveSession::capture(state)
    }

    /// Keep only history rows that are not already visible in the conversation.
    /// A fetched page can overlap the current model after a live delivery.
    pub fn unseen_history_rows<T>(
        rows: impl IntoIterator<Item = T>,
        visible_ids: impl IntoIterator<Item = String>,
        row_id: impl Fn(&T) -> &str,
    ) -> Vec<T> {
        let visible: HashSet<String> = visible_ids.into_iter().collect();
        rows.into_iter()
            .filter(|row| !visible.contains(row_id(row)))
            .collect()
    }

    /// Create a new MessageService with dependencies.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        grpc_pool: Arc<GrpcClientPool>,
        database: Arc<Database>,
        settings_repo: Arc<SettingsRepository>,
        message_repo: Arc<MessageRepository>,
        channel_repo: Arc<ChannelRepository>,
        attachment_repo: Arc<AttachmentRepository>,
        user_repo: Arc<UserRepository>,
        signal_service: Arc<SignalService>,
        group_mailbox_manager: Arc<GroupMailboxManager>,
        pending_dms: Arc<PendingDmRepository>,
        search_index: Arc<SearchIndex>,
        token_manager: Arc<TokenManager>,
        event_bus: crate::events::EventBus,
        ephemeral_service: Arc<EphemeralService>,
        mailbox_manager: Arc<MailboxManager>,
    ) -> Self {
        let shield_mode = signal_service.actor.shield_mode();
        let solicited_resends = SolicitedResends::load(settings_repo.clone());
        Self {
            grpc_pool,
            database,
            settings_repo,
            message_repo,
            channel_repo,
            attachment_repo,
            user_repo,
            signal_service,
            group_mailbox_manager,
            pending_dms,
            search_index,
            token_manager,
            event_bus,
            ephemeral_service,
            mailbox_manager,
            shield_mode,
            protocol_retries: Arc::new(parking_lot::Mutex::new(Some(tokio::task::JoinSet::new()))),
            pending_group_decrypts: Arc::new(parking_lot::Mutex::new(
                std::collections::HashMap::new(),
            )),
            sender_key_requests: Arc::new(
                parking_lot::Mutex::new(std::collections::HashMap::new()),
            ),
            channel_decrypt_failures: Arc::new(parking_lot::Mutex::new(
                std::collections::HashMap::new(),
            )),
            group_retry_requests: Arc::new(parking_lot::Mutex::new(
                std::collections::HashSet::new(),
            )),
            solicited_resends,
            saved_sync_gate: Arc::new(tokio::sync::Mutex::new(())),
            own_devices: Arc::new(tokio::sync::Mutex::new(None)),
            unreached_peer_devices: Arc::new(parking_lot::Mutex::new(
                std::collections::HashSet::new(),
            )),
            retired_peer_devices: Arc::new(parking_lot::Mutex::new(
                std::collections::HashMap::new(),
            )),
            eviction_resends: Arc::new(parking_lot::Mutex::new(std::collections::HashMap::new())),
            receive_auth: Arc::new(std::sync::OnceLock::new()),
            channel_state_sync: Arc::new(parking_lot::RwLock::new(None)),
            group_send_tokens: Default::default(),
            dm_outbox_notify: Arc::new(tokio::sync::Notify::new()),
        }
    }

    /// Get database reference (for internal DM operations).
    pub fn database(&self) -> Arc<Database> {
        self.database.clone()
    }

    // ─────────────────────────────────────────────────────────────────────────────
    // Internal client helpers
    // ─────────────────────────────────────────────────────────────────────────────

    pub(crate) fn message_client(&self) -> MessageClient {
        self.grpc_pool.message_client()
    }

    pub(crate) fn auth_client(&self) -> AuthClient {
        self.grpc_pool.auth_client()
    }

    pub(crate) fn channel_client(&self) -> ChannelClient {
        self.grpc_pool.channel_client()
    }

    // ─────────────────────────────────────────────────────────────────────────────
    // Local repository access methods
    // ─────────────────────────────────────────────────────────────────────────────

    /// Get messages for a channel from local storage.
    /// See `UnifiedMessageRepository::latest_thread_reply`.
    pub fn latest_thread_reply(
        &self,
        channel_id: &ChannelId,
        conversation_type: &ConversationType,
    ) -> Result<Option<Message>, MessageError> {
        self.message_repo
            .latest_thread_reply(channel_id, conversation_type)
            .map_err(MessageError::from)
    }

    pub fn get_messages_local(
        &self,
        channel_id: &ChannelId,
        conversation_type: &ConversationType,
        before: Option<&crate::domain::ids::MessageId>,
        limit: u32,
    ) -> Result<Vec<Message>, MessageError> {
        let messages =
            self.message_repo
                .list_for_channel(channel_id, conversation_type, before, limit)?;
        Ok(self.resolve_stored_quotes(messages))
    }

    /// Re-resolve quote references at load time, including parents received after
    /// the reply. Persist only the resolved reference; retain the quoted snapshot.
    ///
    /// One batched existence check for the whole page, not a query per reply:
    /// `resolve_reply_parent` only repoints a quote when its stored parent is
    /// *missing* (a parent that arrived later, found by timestamp). A reply
    /// whose parent is present keeps its reference unchanged, and anon quotes
    /// never look up at all. So a single `get_many` tells us which replies can
    /// be left alone; only the rare missing-parent ones fall through to the
    /// per-message resolve + persist.
    fn resolve_stored_quotes(&self, mut messages: Vec<Message>) -> Vec<Message> {
        use std::collections::HashSet;

        // Parents that need an existence check: a reply with a stored
        // (parent, author) in a non-anon conversation (anon resolves to the
        // stored parent without a lookup — see resolve_reply_parent).
        let parent_ids: Vec<_> = messages
            .iter()
            .filter(|m| !m.conversation_type.is_anon())
            .filter_map(|m| match (m.reply_to, m.reply_to_author_id) {
                (Some(parent), Some(_)) => Some(parent),
                _ => None,
            })
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();

        let present: HashSet<_> = match self.message_repo.get_many(&parent_ids) {
            Ok(found) => found.into_iter().map(|m| m.id).collect(),
            Err(error) => {
                // Fail open: an empty set sends every reply down the
                // per-message path below — slower, same result.
                tracing::warn!(%error, "batch quote resolution failed; resolving per message");
                HashSet::new()
            }
        };

        for message in &mut messages {
            let (Some(parent), Some(_)) = (message.reply_to, message.reply_to_author_id) else {
                continue;
            };
            // Parent present (or anon): the stored reference already points at
            // it, so there is nothing to repoint. Only a parent missing from
            // this page's batch needs the fallback that can find a later-arrived
            // parent by timestamp and persist the corrected reference.
            if message.conversation_type.is_anon() || present.contains(&parent) {
                continue;
            }
            if let Ok(Some(resolved)) = self.message_repo.resolve_reply_parent(message) {
                if message.reply_to != Some(resolved) {
                    message.reply_to = Some(resolved);
                    if let Err(error) = self
                        .message_repo
                        .update_reply_parent(&message.id, &resolved)
                    {
                        tracing::warn!(%error, "Could not persist resolved quote");
                    }
                }
            }
        }
        messages
    }

    /// Get messages for a channel in chronological order (oldest first).
    ///
    /// Returns messages ready for chat display — no reversal needed by caller.
    pub fn get_messages_local_asc(
        &self,
        channel_id: &ChannelId,
        conversation_type: &ConversationType,
        before: Option<&crate::domain::ids::MessageId>,
        limit: u32,
    ) -> Result<Vec<Message>, MessageError> {
        let messages =
            self.message_repo
                .list_for_channel_asc(channel_id, conversation_type, before, limit)?;
        Ok(self.resolve_stored_quotes(messages))
    }

    /// One page of history older than `before`, oldest first. Empty when
    /// there is nothing older.
    pub fn get_older_messages_local_asc(
        &self,
        channel_id: &ChannelId,
        conversation_type: &ConversationType,
        before: &crate::domain::ids::MessageId,
        page_size: u32,
    ) -> Result<Vec<Message>, MessageError> {
        let page = self.message_repo.list_for_channel_asc(
            channel_id,
            conversation_type,
            Some(before),
            page_size,
        )?;
        Ok(self.resolve_stored_quotes(page))
    }

    /// Reload the discarded newer end of a retained history window.
    pub fn get_newer_messages_local_asc(
        &self,
        channel_id: &ChannelId,
        conversation_type: &ConversationType,
        after: &crate::domain::ids::MessageId,
        page_size: u32,
    ) -> Result<Vec<Message>, MessageError> {
        let page = self.message_repo.list_newer_for_channel_asc(
            channel_id,
            conversation_type,
            after,
            page_size,
        )?;
        Ok(self.resolve_stored_quotes(page))
    }

    /// The conversation's rows from `target` to the newest, oldest first —
    /// the list a jump to a message older than what is loaded installs (a
    /// search hit, a quote, a pin). Cursor pages stay at or below 200 rows;
    /// the target and nearby newer rows form the replacement page. It is cut
    /// so `target` is the first row: the list lands on row 0 exactly,
    /// where a seek into a virtualized list only lands on an estimate that
    /// keeps moving as rows materialize. Older rows page in above it.
    ///
    /// Empty when `target` is not a message of this conversation's main list
    /// — never the whole history for a target that is not in it.
    pub fn get_messages_local_reaching(
        &self,
        channel_id: &ChannelId,
        conversation_type: &ConversationType,
        target: &crate::domain::ids::MessageId,
        page_size: u32,
    ) -> Result<Vec<Message>, MessageError> {
        let Some(target) = self.message_repo.get(target)?.filter(|m| {
            m.conversation_id == *channel_id
                && m.conversation_type == *conversation_type
                && m.thread_id.is_none()
        }) else {
            return Ok(Vec::new());
        };
        let page = crate::domain::message::newest_window_reaching(
            target.sent_at,
            page_size,
            |before, limit| {
                self.message_repo
                    .list_for_channel_asc(channel_id, conversation_type, before, limit)
            },
        )?;
        let page = page.into_iter().skip_while(|m| m.id != target.id).collect();
        Ok(self.resolve_stored_quotes(page))
    }

    /// Reply count per thread root for a conversation (drives the "N replies"
    /// indicator on root bubbles).
    pub fn thread_reply_counts(
        &self,
        channel_id: &ChannelId,
        conversation_type: &ConversationType,
    ) -> Result<std::collections::HashMap<crate::domain::ids::MessageId, u32>, MessageError> {
        self.message_repo
            .reply_counts_for_channel(channel_id, conversation_type)
            .map_err(MessageError::from)
    }

    /// Get sent_at timestamps of messages from a specific peer in a conversation.
    ///
    /// Used for sending read receipts — returns the peer's message timestamps
    /// so the caller can acknowledge them without filtering in the UI layer.
    pub fn get_peer_message_timestamps(
        &self,
        channel_id: &ChannelId,
        conversation_type: &ConversationType,
        peer_id: &UserId,
        limit: u32,
    ) -> Result<Vec<u64>, MessageError> {
        self.message_repo
            .get_timestamps_from_sender(channel_id, conversation_type, peer_id, limit)
            .map_err(MessageError::from)
    }

    /// Get a message by sender ID and sent timestamp (Signal-style lookup).
    pub fn get_by_sender_timestamp(
        &self,
        sender_id: &UserId,
        sent_at: u64,
    ) -> Result<Option<Message>, MessageError> {
        self.message_repo
            .get_by_sender_timestamp(sender_id, sent_at)
            .map_err(MessageError::from)
    }

    /// Get a message by ID from local storage.
    pub fn get_message_local(
        &self,
        message_id: &crate::domain::ids::MessageId,
    ) -> Result<Option<Message>, MessageError> {
        Ok(self
            .resolve_stored_quotes(self.message_repo.get(message_id)?.into_iter().collect())
            .pop())
    }

    pub fn get_messages_by_ids_local(
        &self,
        ids: &[crate::domain::ids::MessageId],
    ) -> Result<Vec<Message>, MessageError> {
        self.message_repo
            .get_many(ids)
            .map(|messages| self.resolve_stored_quotes(messages))
            .map_err(MessageError::from)
    }

    /// Whether the parent message a reply quotes is missing or deleted.
    ///
    /// Signal-Desktop parity: a reply keeps its quoted snapshot even after the
    /// original is gone, but renders an "Original message not found" warning.
    /// Returns `true` when the parent row is absent from local storage or is a
    /// soft-delete tombstone (`is_deleted == true`). On a storage error we fall
    /// back to `false` so transient failures never produce a spurious warning.
    pub fn reply_parent_missing(&self, parent: &crate::domain::ids::MessageId) -> bool {
        match self.message_repo.get(parent) {
            Ok(Some(msg)) => msg.is_deleted,
            Ok(None) => true,
            Err(_) => false,
        }
    }

    /// Search messages using full-text search index.
    ///
    /// Returns search results with message IDs and channel IDs.
    /// Use `get_message_local` to fetch full message details.
    pub fn search_local(
        &self,
        query: &str,
        channel_id: Option<&ChannelId>,
        limit: u32,
    ) -> Result<Vec<SearchResult>, MessageError> {
        self.search_index
            .search(query, channel_id, limit)
            .map_err(MessageError::from)
    }

    pub fn search_local_scoped(
        &self,
        query: &str,
        sender: Option<&str>,
        conversation: Option<&str>,
        since: Option<i64>,
        until: Option<i64>,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<SearchResult>, MessageError> {
        self.search_index
            .search_scoped(query, sender, conversation, since, until, limit, offset)
            .map_err(MessageError::from)
    }

    /// Get thread replies from local storage.
    pub fn list_for_thread(
        &self,
        thread_root_id: &crate::domain::ids::MessageId,
        before: Option<&crate::domain::ids::MessageId>,
        limit: u32,
    ) -> Result<Vec<Message>, MessageError> {
        self.message_repo
            .list_for_thread(thread_root_id, before, limit)
            .map(|messages| self.resolve_stored_quotes(messages))
            .map_err(MessageError::from)
    }

    /// Number of replies in a thread (local storage).
    pub fn count_for_thread(
        &self,
        thread_root_id: &crate::domain::ids::MessageId,
    ) -> Result<u32, MessageError> {
        self.message_repo
            .count_for_thread(thread_root_id)
            .map_err(MessageError::from)
    }

    /// Whether `sender` has replied in the thread under `thread_root_id`.
    pub fn has_thread_reply_from(
        &self,
        thread_root_id: &crate::domain::ids::MessageId,
        sender: &crate::domain::UserId,
    ) -> Result<bool, MessageError> {
        self.message_repo
            .has_thread_reply_from(thread_root_id, sender)
            .map_err(MessageError::from)
    }

    /// Update a message in local storage.
    pub fn update_message(&self, message: &Message) -> Result<(), MessageError> {
        self.message_repo
            .update(message)
            .map_err(MessageError::from)
    }

    /// Get pinned messages for a channel from local storage.
    pub fn get_pinned_messages_local(
        &self,
        channel_id: &ChannelId,
        conversation_type: &ConversationType,
    ) -> Result<Vec<Message>, MessageError> {
        self.message_repo
            .list_pinned_all(channel_id, conversation_type)
            .map(|messages| self.resolve_stored_quotes(messages))
            .map_err(MessageError::from)
    }
}

/// Keep three pages around the viewport. Protect unread/search/selection rows;
/// if their span exceeds the budget, correctness takes precedence until that
/// interaction ends. The UI owns notifications, core owns retention policy.
pub fn retained_history_range(
    count: usize,
    first: usize,
    last: usize,
    protected: &[usize],
) -> std::ops::Range<usize> {
    let budget = crate::config::MESSAGE_PAGE_SIZE as usize * 3;
    if count <= budget {
        return 0..count;
    }
    let mut lo = first.saturating_sub(8).min(count);
    let mut hi = last.saturating_add(9).min(count).max(lo);
    for &index in protected.iter().filter(|&&index| index < count) {
        lo = lo.min(index);
        hi = hi.max(index + 1);
    }
    let keep = budget.max(hi - lo).min(count);
    let start = lo
        .saturating_sub((keep.saturating_sub(hi - lo)) / 2)
        .min(count - keep);
    start..start + keep
}

#[cfg(test)]
mod retained_window_tests {
    use super::retained_history_range;
    #[test]
    fn viewport_unread_and_selection_anchors_survive_window_pressure() {
        assert_eq!(retained_history_range(90, 0, 20, &[]), 0..90);
        let window = retained_history_range(1000, 400, 420, &[]);
        assert_eq!(window.len(), 150);
        assert!(window.start <= 392 && window.end >= 429);
        let window = retained_history_range(1000, 900, 920, &[10, 950]);
        assert!(window.contains(&10) && window.contains(&950));
        assert!(window.start <= 892 && window.end >= 929);
        assert_eq!(retained_history_range(1000, 990, 999, &[]).end, 1000);
    }
}
