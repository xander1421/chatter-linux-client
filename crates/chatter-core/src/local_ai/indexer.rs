//! Message indexer.
//!
//! Background service that auto-indexes messages for semantic search.
//! Listens for new messages and generates embeddings via the local AI
//! backend (Ollama). Designed for E2E encrypted channels where the
//! server cannot perform search.

use std::sync::Arc;

use tokio::sync::{broadcast, mpsc};

use crate::inbox::handlers::DomainEvent;
use crate::services::semantic_search::SemanticSearchService;

/// Batch size for embedding generation.
const INDEX_BATCH_SIZE: usize = 20;

/// A message to be indexed.
#[derive(Debug, Clone)]
pub struct IndexableMessage {
    pub message_id: String,
    pub channel_id: String,
    pub content: String,
}

/// Work for the background loop. Removals share the queue with additions, so
/// a deletion cannot overtake the message it deletes.
enum IndexJob {
    Index(IndexableMessage),
    Remove(String),
}

/// Message indexer that processes incoming messages in batches.
///
/// Receives messages via a channel and indexes them asynchronously
/// using the SemanticSearchService. Batches messages to reduce
/// the number of Ollama API calls.
pub struct MessageIndexer {
    tx: mpsc::Sender<IndexJob>,
    tracks_messages: bool,
}

impl MessageIndexer {
    /// Spawn a new MessageIndexer background task.
    ///
    /// Returns the indexer handle (for sending messages) and a JoinHandle
    /// for the background task.
    pub fn spawn(
        search_service: Arc<SemanticSearchService>,
    ) -> (Self, tokio::task::JoinHandle<()>) {
        let (tx, rx) = mpsc::channel(500);
        let tracks_messages = search_service.tracks_messages();

        let handle = tokio::spawn(indexer_loop(rx, search_service));

        (
            Self {
                tx,
                tracks_messages,
            },
            handle,
        )
    }

    /// Submit a message for indexing.
    ///
    /// Non-blocking — returns immediately. If the indexer is overloaded
    /// (buffer full), the message is silently dropped.
    pub fn submit(&self, message: IndexableMessage) {
        // Use try_send to avoid blocking the caller
        let _ = self.tx.try_send(IndexJob::Index(message));
    }

    /// Check if the indexer channel is still open.
    pub fn is_active(&self) -> bool {
        !self.tx.is_closed()
    }

    /// Spawn a listener that forwards `DomainEvent::MessageReceived` events
    /// to this indexer.
    ///
    /// Extracts plaintext from received messages and submits them for indexing.
    /// Encrypted, system, and call messages are silently skipped, as are
    /// secret-chat and deleted ones. The search service rules out disappearing
    /// messages from their stored rows; without rows nothing is indexed here.
    /// Deleted messages leave the index.
    pub fn subscribe_events(
        &self,
        mut domain_rx: broadcast::Receiver<DomainEvent>,
    ) -> tokio::task::JoinHandle<()> {
        let tx = self.tx.clone();
        let tracks_messages = self.tracks_messages;

        tokio::spawn(async move {
            loop {
                match domain_rx.recv().await {
                    Ok(DomainEvent::MessageReceived { message }) => {
                        if !tracks_messages
                            || message.is_deleted
                            || message.conversation_type.is_secret_chat()
                        {
                            continue;
                        }
                        // Extract indexable text (plain, mixed-text, or AI-generated)
                        if let Some(text) = message.as_text() {
                            if text.trim().len() >= 5 {
                                let _ = tx.try_send(IndexJob::Index(IndexableMessage {
                                    message_id: message.id.0.to_string(),
                                    channel_id: message.conversation_id.0.to_string(),
                                    content: text.to_string(),
                                }));
                            }
                        }
                    }
                    Ok(
                        DomainEvent::MessageDeleted { message_id, .. }
                        | DomainEvent::DeleteForMeSync {
                            target_message_id: message_id,
                            ..
                        },
                    ) => {
                        // Waits for room: a dropped removal would keep the text.
                        let _ = tx.send(IndexJob::Remove(message_id.0.to_string())).await;
                    }
                    Ok(_) => { /* ignore other events */ }
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        tracing::warn!(
                            skipped = n,
                            "MessageIndexer lagged — some messages may not be indexed"
                        );
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        tracing::debug!("MessageIndexer event listener stopping — bus closed");
                        break;
                    }
                }
            }
        })
    }
}

/// Background loop that batches and indexes messages.
async fn indexer_loop(
    mut rx: mpsc::Receiver<IndexJob>,
    search_service: Arc<SemanticSearchService>,
) {
    let mut jobs: Vec<IndexJob> = Vec::with_capacity(INDEX_BATCH_SIZE);

    // Waits for the first job, then takes whatever else is pending.
    while rx.recv_many(&mut jobs, INDEX_BATCH_SIZE).await > 0 {
        let mut messages: Vec<(String, String, String)> = Vec::new();
        let mut removed: Vec<String> = Vec::new();
        for job in jobs.drain(..) {
            match job {
                IndexJob::Index(m) => messages.push((m.message_id, m.channel_id, m.content)),
                IndexJob::Remove(id) => removed.push(id),
            }
        }
        messages.retain(|(id, _, _)| !removed.contains(id));

        match search_service.index_messages_batch(&messages).await {
            Ok(count) => {
                if count > 0 {
                    tracing::debug!(count, "Indexed messages for semantic search");
                }
            }
            Err(e) => {
                tracing::warn!("Failed to index messages: {}", e);
                // Don't crash on indexing failure — it's best-effort
            }
        }
        for id in removed {
            if let Err(error) = search_service.remove_message(&id) {
                tracing::warn!(%error, "Failed to remove a deleted message from the index");
            }
        }
    }

    tracing::info!("Message indexer shut down");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::ids::UserId;
    use crate::domain::message::ConversationType;
    use crate::services::disappearing::change_server_dm_timer;
    use crate::services::semantic_search::tests::{embedder, service_at, text_message};
    use crate::storage::repositories::{EphemeralRepository, SettingsRepository};

    async fn wait_for_count(search: &SemanticSearchService, expected: u32) {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while search.stats(None).unwrap().total_indexed != expected {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("index count");
    }

    #[tokio::test]
    async fn only_lasting_messages_are_indexed_and_deletion_removes_them() {
        let (search, messages) = service_at(&embedder().await);
        let (indexer, _worker) = MessageIndexer::spawn(search.clone());
        let (events, rx) = broadcast::channel(16);
        let _listener = indexer.subscribe_events(rx);
        let emit = |message: &crate::domain::message::Message| {
            events
                .send(DomainEvent::MessageReceived {
                    message: message.clone(),
                })
                .unwrap();
        };

        let secret = text_message(ConversationType::AnonDm, "secret chat text");
        let armed = text_message(ConversationType::Channel, "disappearing channel text");
        messages.insert(&armed).unwrap();
        EphemeralRepository::new(messages.db())
            .insert_armed(&armed.id, 3600)
            .unwrap();
        // Announced before its own row is armed; the DM's timer is on.
        let timed_dm = text_message(ConversationType::ServerDm, "disappearing dm text");
        change_server_dm_timer(
            &SettingsRepository::new(messages.db()),
            &messages,
            &UserId::from_uuid(timed_dm.conversation_id.0),
            &UserId::new(),
            30,
            crate::util::time::TimestampNanos::now().as_u64(),
        )
        .unwrap();
        // Multi-byte text over the preview limit goes last: once it is in,
        // the ones before it have been handled.
        let lasting = text_message(ConversationType::Channel, &"🦀".repeat(80));
        for message in [&secret, &timed_dm, &lasting] {
            messages.insert(message).unwrap();
        }
        for message in [&secret, &armed, &timed_dm, &lasting] {
            emit(message);
        }
        wait_for_count(&search, 1).await;
        let hits = search.search_global("anything", 10).await.unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].source_id, lasting.id.to_string());

        events
            .send(DomainEvent::MessageDeleted {
                message_id: lasting.id,
                author_id: UserId::new(),
                channel_id: Some(lasting.conversation_id),
                target_sent_timestamp: lasting.sent_at,
            })
            .unwrap();
        wait_for_count(&search, 0).await;
    }
}
