//! Semantic search service.
//!
//! Embedding-based search using local AI. Coordinates between the
//! EmbeddingGenerator (Ollama) and VectorStore (SQLite) to provide
//! semantic search for E2E encrypted channels.

use std::collections::HashMap;
use std::sync::Arc;

use crate::ai_protocol::BackendError;
use crate::domain::ids::{MessageId, UserId};
use crate::domain::message::{ConversationType, Message};
use crate::error::ServiceError;
use crate::local_ai::embeddings::EmbeddingGenerator;
use crate::local_ai::ollama::OllamaBackend;
use crate::local_ai::vector_store::{VectorSearchResult, VectorStore};
use crate::services::disappearing::server_dm_timer;
use crate::storage::repositories::vector_repo::{
    EmbeddingSourceType, StoredEmbedding, VectorRepository,
};
use crate::storage::repositories::{EphemeralRepository, MessageRepository, SettingsRepository};

/// Semantic search service for local AI-powered message search.
///
/// This is the primary interface for semantic search operations.
/// It handles:
/// - Embedding generation via Ollama
/// - Vector storage/retrieval via SQLite
/// - Similarity ranking
pub struct SemanticSearchService {
    vector_store: Arc<VectorStore>,
    embedding_gen: Arc<EmbeddingGenerator<OllamaBackend>>,
    /// Optional keyword leg for hybrid retrieval (BM25 over messages_fts).
    keyword: Option<(
        Arc<crate::storage::repositories::SearchIndex>,
        Arc<MessageRepository>,
    )>,
}

impl SemanticSearchService {
    /// Create a new SemanticSearchService.
    pub fn new(
        vector_repo: Arc<VectorRepository>,
        embedding_gen: Arc<EmbeddingGenerator<OllamaBackend>>,
    ) -> Self {
        Self {
            vector_store: Arc::new(VectorStore::new(vector_repo)),
            embedding_gen,
            keyword: None,
        }
    }

    /// Enable the BM25 keyword leg (hybrid retrieval).
    pub fn with_keyword_index(
        mut self,
        search_index: Arc<crate::storage::repositories::SearchIndex>,
        message_repo: Arc<MessageRepository>,
    ) -> Self {
        self.keyword = Some((search_index, message_repo));
        self
    }

    /// Search messages within a channel by semantic similarity.
    ///
    /// Generates an embedding for the query text, then searches stored
    /// message embeddings using cosine similarity.
    pub async fn search_channel(
        &self,
        channel_id: &str,
        query: &str,
        limit: usize,
    ) -> Result<Vec<VectorSearchResult>, ServiceError> {
        let query_embedding = self
            .embedding_gen
            .embed_one(query)
            .await
            .map_err(backend_to_service)?;

        let mut hits = self
            .vector_store
            .search_channel(channel_id, &query_embedding, limit, 0.3)
            .map_err(ServiceError::Storage)?;
        hits.retain(|hit| !self.is_excluded(&hit.source_id));
        Ok(hits)
    }

    /// Search across all indexed messages.
    pub async fn search_global(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<VectorSearchResult>, ServiceError> {
        let query_embedding = self
            .embedding_gen
            .embed_one(query)
            .await
            .map_err(backend_to_service)?;

        let mut hits = self
            .vector_store
            .search_global(&query_embedding, EmbeddingSourceType::Message, limit, 0.3)
            .map_err(ServiceError::Storage)?;
        hits.retain(|hit| !self.is_excluded(&hit.source_id));
        Ok(hits)
    }

    /// Hybrid retrieval: BM25 keyword leg + vector leg, merged by reciprocal
    /// rank fusion (k=60). Degrades gracefully — either leg may be absent
    /// (no embedding model → keyword-only; no keyword index → vector-only).
    pub async fn search_hybrid(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<VectorSearchResult>, ServiceError> {
        let vector_hits = self.search_global(query, limit).await.unwrap_or_default();

        let keyword_hits: Vec<VectorSearchResult> = match &self.keyword {
            Some((index, messages)) => index
                .search(query, None, limit as u32)
                .map(|results| {
                    results
                        .into_iter()
                        .filter_map(|r| {
                            let msg = searchable_message(messages, &r.message_id)?;
                            let text = msg.as_text()?;
                            Some(VectorSearchResult {
                                source_id: r.message_id.to_string(),
                                source_type: EmbeddingSourceType::Message,
                                channel_id: Some(r.conversation_id.to_string()),
                                content_preview: truncate_utf8_preview(text, 197),
                                score: 0.0, // replaced by RRF below
                            })
                        })
                        .collect()
                })
                .unwrap_or_default(),
            None => Vec::new(),
        };

        Ok(rrf_merge(vector_hits, keyword_hits, limit))
    }

    /// Index a single message: generate embedding and store.
    ///
    /// Skips if the message is already indexed.
    pub async fn index_message(
        &self,
        message_id: &str,
        channel_id: &str,
        content: &str,
    ) -> Result<bool, ServiceError> {
        // Skip if already indexed
        if self
            .vector_store
            .is_indexed(EmbeddingSourceType::Message, message_id)
            .map_err(ServiceError::Storage)?
        {
            return Ok(false);
        }

        // Skip empty/very short messages
        if content.trim().len() < 5 || self.is_excluded_from_index(message_id) {
            return Ok(false);
        }

        let embedding = self
            .embedding_gen
            .embed_one(content)
            .await
            .map_err(backend_to_service)?;
        // Deleted or armed while the embedding ran.
        if self.is_excluded_from_index(message_id) {
            return Ok(false);
        }

        let stored = StoredEmbedding {
            id: uuid::Uuid::new_v4().to_string(),
            source_type: EmbeddingSourceType::Message,
            source_id: message_id.to_string(),
            channel_id: Some(channel_id.to_string()),
            content_preview: truncate_utf8_preview(content, 197),
            embedding,
            model: self.embedding_gen.model().to_string(),
            dimension: self.embedding_gen.dimension(),
        };

        self.vector_store
            .store(stored)
            .map_err(ServiceError::Storage)?;
        Ok(true)
    }

    /// Index multiple messages in batch.
    ///
    /// Returns the number of newly indexed messages.
    pub async fn index_messages_batch(
        &self,
        messages: &[(String, String, String)], // (message_id, channel_id, content)
    ) -> Result<u32, ServiceError> {
        // Filter out already-indexed and too-short messages
        let to_index: Vec<_> = messages
            .iter()
            .filter(|(id, _, content)| {
                content.trim().len() >= 5
                    && !self.is_excluded_from_index(id)
                    && !self
                        .vector_store
                        .is_indexed(EmbeddingSourceType::Message, id)
                        .unwrap_or(true)
            })
            .collect();

        if to_index.is_empty() {
            return Ok(0);
        }

        // Generate embeddings in batch
        let texts: Vec<String> = to_index.iter().map(|(_, _, c)| c.clone()).collect();
        let embeddings = self
            .embedding_gen
            .embed_batch(&texts)
            .await
            .map_err(backend_to_service)?;

        // Build stored embeddings
        let stored: Vec<StoredEmbedding> = to_index
            .iter()
            .zip(embeddings.into_iter())
            // Deleted or armed while the embeddings ran.
            .filter(|((id, _, _), _)| !self.is_excluded_from_index(id))
            .map(|((msg_id, ch_id, content), embedding)| StoredEmbedding {
                id: uuid::Uuid::new_v4().to_string(),
                source_type: EmbeddingSourceType::Message,
                source_id: msg_id.clone(),
                channel_id: Some(ch_id.clone()),
                content_preview: truncate_utf8_preview(content, 197),
                embedding,
                model: self.embedding_gen.model().to_string(),
                dimension: self.embedding_gen.dimension(),
            })
            .collect();

        self.vector_store
            .store_batch(&stored)
            .map_err(ServiceError::Storage)
    }

    /// Whether message rows can be consulted. Without them nothing can tell a
    /// disappearing message apart, so received messages are not indexed.
    pub(crate) fn tracks_messages(&self) -> bool {
        self.keyword.is_some()
    }

    /// Whether message rows are known and rule this message out of results.
    fn is_excluded(&self, message_id: &str) -> bool {
        self.keyword.as_ref().is_some_and(|(_, messages)| {
            message_id
                .parse()
                .ok()
                .and_then(|id| searchable_message(messages, &id))
                .is_none()
        })
    }

    /// Also rules out a DM whose disappearing timer is on: an incoming row is
    /// armed only after its arrival is announced.
    fn is_excluded_from_index(&self, message_id: &str) -> bool {
        self.keyword.as_ref().is_some_and(|(_, messages)| {
            let message = message_id
                .parse()
                .ok()
                .and_then(|id| searchable_message(messages, &id));
            message.is_none_or(|message| {
                message.conversation_type == ConversationType::ServerDm
                    && server_dm_timer(
                        &SettingsRepository::new(messages.db()),
                        &UserId::from_uuid(message.conversation_id.0),
                    ) > 0
            })
        })
    }

    /// Drop one message from the index.
    pub fn remove_message(&self, message_id: &str) -> Result<(), ServiceError> {
        self.vector_store
            .delete(EmbeddingSourceType::Message, message_id)
            .map_err(ServiceError::Storage)
    }

    /// Delete the index for a channel.
    pub fn delete_channel_index(&self, channel_id: &str) -> Result<u32, ServiceError> {
        self.vector_store
            .delete_channel(channel_id)
            .map_err(ServiceError::Storage)
    }

    /// Get indexing statistics.
    pub fn stats(&self, channel_id: Option<&str>) -> Result<IndexStats, ServiceError> {
        let total = self
            .vector_store
            .count_total()
            .map_err(ServiceError::Storage)?;
        let channel_count = match channel_id {
            Some(id) => self
                .vector_store
                .count_channel(id)
                .map_err(ServiceError::Storage)?,
            None => 0,
        };

        Ok(IndexStats {
            total_indexed: total,
            channel_indexed: channel_count,
            model: self.embedding_gen.model().to_string(),
            dimension: self.embedding_gen.dimension(),
        })
    }
}

/// Indexing statistics.
#[derive(Debug)]
pub struct IndexStats {
    pub total_indexed: u32,
    pub channel_indexed: u32,
    pub model: String,
    pub dimension: usize,
}

fn backend_to_service(e: BackendError) -> ServiceError {
    ServiceError::Internal(format!("embedding generation failed: {}", e))
}

/// The stored message, if search may show it: not deleted, not from a secret
/// chat, not disappearing. A failed lookup counts as "may not".
fn searchable_message(messages: &MessageRepository, id: &MessageId) -> Option<Message> {
    let message = messages.get(id).ok().flatten()?;
    let disappearing = !matches!(
        EphemeralRepository::new(messages.db()).get_ttl_seconds(id),
        Ok(None)
    );
    (!message.is_deleted && !message.conversation_type.is_secret_chat() && !disappearing)
        .then_some(message)
}

/// `text`, cut to at most `max` bytes plus "..." on a character boundary.
/// Text the ellipsis would not shorten is kept whole.
fn truncate_utf8_preview(text: &str, max: usize) -> String {
    if text.len() <= max + "...".len() {
        text.to_string()
    } else {
        format!("{}...", &text[..text.floor_char_boundary(max)])
    }
}

/// Reciprocal rank fusion over two ranked lists, deduped by source_id.
/// Standard k=60; score = Σ 1/(k + rank).
fn rrf_merge(
    a: Vec<VectorSearchResult>,
    b: Vec<VectorSearchResult>,
    limit: usize,
) -> Vec<VectorSearchResult> {
    const K: f32 = 60.0;
    let mut merged: Vec<(f32, VectorSearchResult)> = Vec::new();
    let mut index_by_id: HashMap<String, usize> = HashMap::new();

    for list in [a, b] {
        for (rank, hit) in list.into_iter().enumerate() {
            let contribution = 1.0 / (K + rank as f32 + 1.0);
            if let Some(&index) = index_by_id.get(&hit.source_id) {
                merged[index].0 += contribution;
            } else {
                index_by_id.insert(hit.source_id.clone(), merged.len());
                merged.push((contribution, hit));
            }
        }
    }

    merged.sort_by(|x, y| y.0.partial_cmp(&x.0).unwrap_or(std::cmp::Ordering::Equal));
    merged
        .into_iter()
        .take(limit)
        .map(|(score, mut hit)| {
            hit.score = score;
            hit
        })
        .collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn hit(id: &str) -> VectorSearchResult {
        VectorSearchResult {
            source_id: id.to_string(),
            source_type: EmbeddingSourceType::Message,
            channel_id: None,
            content_preview: id.to_string(),
            score: 0.0,
        }
    }

    #[test]
    fn rrf_ranks_dual_leg_hits_first() {
        // "x" appears in both lists → must outrank single-leg items.
        let a = vec![hit("a1"), hit("x"), hit("a3")];
        let b = vec![hit("b1"), hit("x")];
        let merged = rrf_merge(a, b, 10);
        assert_eq!(merged[0].source_id, "x");
        assert_eq!(merged.len(), 4);
        assert!(merged[0].score > merged[1].score);
    }

    #[test]
    fn rrf_respects_limit_and_handles_empty_leg() {
        let a = vec![hit("1"), hit("2"), hit("3")];
        let merged = rrf_merge(a, Vec::new(), 2);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].source_id, "1");
    }

    #[test]
    fn previews_are_cut_on_a_character_boundary() {
        assert_eq!(
            truncate_utf8_preview(&"a".repeat(200), 197),
            "a".repeat(200)
        );
        assert_eq!(
            truncate_utf8_preview(&"a".repeat(201), 197),
            format!("{}...", "a".repeat(197))
        );
        for (wide, kept) in [("🦀", 49), ("界", 65), ("Ж", 98)] {
            // 197 falls inside a character for each width.
            assert_ne!(197 % wide.len(), 0);
            assert_eq!(
                truncate_utf8_preview(&wide.repeat(150), 197),
                format!("{}...", wide.repeat(kept))
            );
        }
    }

    /// A service over a fresh database; the embedder answers from `url`.
    pub(crate) fn service_at(url: &str) -> (Arc<SemanticSearchService>, Arc<MessageRepository>) {
        use crate::local_ai::settings::LocalAISettings;
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(
            crate::storage::Database::open(&dir.path().join("search.db"), "testpass").unwrap(),
        );
        db.run_migrations().unwrap();
        crate::test_tempdir::hold(dir);
        let messages = Arc::new(MessageRepository::new(db.clone()));
        let service = SemanticSearchService::new(
            Arc::new(VectorRepository::new(db.clone())),
            Arc::new(EmbeddingGenerator::new(
                OllamaBackend::new(url, std::time::Duration::from_secs(5)),
                &LocalAISettings::default(),
            )),
        )
        .with_keyword_index(
            Arc::new(crate::storage::repositories::SearchIndex::new(db)),
            messages.clone(),
        );
        (Arc::new(service), messages)
    }

    pub(crate) fn text_message(kind: ConversationType, text: &str) -> Message {
        static SENT_AT: std::sync::atomic::AtomicU64 =
            std::sync::atomic::AtomicU64::new(1_700_000_000_000_000_000);
        Message::new_text(
            crate::domain::ids::ChannelId::new(),
            kind,
            Some(UserId::new()),
            text.to_string(),
            SENT_AT.fetch_add(1_000_000, std::sync::atomic::Ordering::Relaxed),
        )
    }

    /// An embedder that maps every text to the same vector.
    pub(crate) async fn embedder() -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut request = Vec::new();
                loop {
                    let mut chunk = [0; 4096];
                    let read = socket.read(&mut chunk).await.unwrap();
                    request.extend_from_slice(&chunk[..read]);
                    let text = String::from_utf8_lossy(&request).to_lowercase();
                    let complete = text.split_once("\r\n\r\n").is_some_and(|(head, body)| {
                        head.lines()
                            .find_map(|line| line.strip_prefix("content-length: "))
                            .is_some_and(|len| body.len() >= len.trim().parse::<usize>().unwrap())
                    });
                    if complete || read == 0 {
                        break;
                    }
                }
                let body = serde_json::json!({ "embeddings": vec![[1.0, 0.0]; 20] }).to_string();
                let reply = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(reply.as_bytes()).await.unwrap();
            }
        });
        url
    }

    #[tokio::test]
    async fn search_hides_deleted_secret_and_disappearing_messages_in_both_legs() {
        // Keyword leg alone, then with a vector leg holding rows indexed
        // before these exclusions existed.
        for with_vectors in [false, true] {
            let url = if with_vectors {
                embedder().await
            } else {
                "http://127.0.0.1:1".to_string()
            };
            let (service, messages) = service_at(&url);
            let shown = text_message(
                ConversationType::Channel,
                &format!("needle {}", "🦀".repeat(80)),
            );
            let mut deleted = text_message(ConversationType::Channel, "needle deleted");
            deleted.is_deleted = true;
            let secret = text_message(ConversationType::AnonDm, "needle secret");
            let disappearing = text_message(ConversationType::Channel, "needle disappearing");
            for message in [&shown, &deleted, &secret, &disappearing] {
                messages.insert(message).unwrap();
                if with_vectors {
                    service
                        .vector_store
                        .store(StoredEmbedding {
                            id: uuid::Uuid::new_v4().to_string(),
                            source_type: EmbeddingSourceType::Message,
                            source_id: message.id.to_string(),
                            channel_id: Some(message.conversation_id.to_string()),
                            content_preview: "needle".into(),
                            embedding: vec![1.0, 0.0],
                            model: "test".into(),
                            dimension: 2,
                        })
                        .unwrap();
                }
            }
            EphemeralRepository::new(messages.db())
                .insert_armed(&disappearing.id, 3600)
                .unwrap();
            if with_vectors {
                assert_eq!(service.search_global("needle", 10).await.unwrap().len(), 1);
            }
            let hits = service.search_hybrid("needle", 10).await.unwrap();
            let ids: Vec<_> = hits.iter().map(|hit| hit.source_id.clone()).collect();
            assert_eq!(ids, [shown.id.to_string()]);
        }
    }
}
