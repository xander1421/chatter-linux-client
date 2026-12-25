//! Attachment repository.
//!
//! Data access for attachment entities.

use crate::domain::attachment::{
    Attachment, AttachmentStatus, ContentLocation, FileMetadata, Thumbnail,
};
use crate::domain::ids::AttachmentId;
use crate::error::StorageError;
use crate::storage::Database;
use crate::storage::serialization::{db_deserialize, db_serialize};
use chrono::{DateTime, Utc};
use rusqlite::{OptionalExtension, params};
use std::sync::Arc;

/// Let the shared-content index know an attachment's metadata now exists, so
/// any row the message side parked as `'unsorted'` lands in its real tab.
///
/// Best-effort — losing a tile in a media drawer must not fail the insert that
/// makes the attachment itself usable.
fn resolve_shared_content(conn: &rusqlite::Connection, attachment: &Attachment) {
    if let Err(e) =
        super::shared_content_repo::resolve_attachment(conn, &attachment.id, &attachment.metadata)
    {
        tracing::warn!(attachment_id = %attachment.id, error = %e, "shared-content resolve failed");
    }
}

/// Attachment data repository.
pub struct AttachmentRepository {
    db: Arc<Database>,
}

impl AttachmentRepository {
    /// Cache a derived preview without modifying status, paths or encryption material.
    pub fn cache_authenticated_thumbnail(
        &self,
        source: &Attachment,
        bytes: &[u8],
    ) -> Result<bool, StorageError> {
        let conn = self.db.connection()?;
        Ok(conn.execute(
            "UPDATE attachments SET thumbnail_bytes = ?1 WHERE id = ?2 AND encryption_key = ?3 AND encryption_iv = ?4",
            params![bytes, source.id.to_string(), source.encryption_key, source.encryption_iv],
        )? == 1)
    }

    /// Store derived image dimensions with the preview, without reverting a
    /// concurrent transfer status/path update or accepting a replaced key.
    pub fn cache_image_preview(
        &self,
        source: &Attachment,
        bytes: &[u8],
        original: (u32, u32),
        thumbnail: (u32, u32),
    ) -> Result<bool, StorageError> {
        let mut metadata = source.metadata.clone();
        metadata.width = Some(original.0);
        metadata.height = Some(original.1);
        metadata.thumbnail_width = Some(thumbnail.0);
        metadata.thumbnail_height = Some(thumbnail.1);
        metadata.thumbnail = None; // pixels live only in the dedicated BLOB
        let blob = db_serialize(&metadata)?;
        let conn = self.db.connection()?;
        Ok(conn.execute(
            "UPDATE attachments SET thumbnail_bytes = ?1, metadata_blob = ?2 WHERE id = ?3 AND encryption_key = ?4 AND encryption_iv = ?5",
            params![bytes, blob, source.id.to_string(), source.encryption_key, source.encryption_iv],
        )? == 1)
    }

    /// Create a new AttachmentRepository.
    pub fn new(db: Arc<Database>) -> Self {
        Self { db }
    }

    /// Reset any attachments left in `AttachmentStatus::Downloading` (e.g.
    /// after a crash, Android kill, or logout mid-download) so they are never
    /// permanently wedged in the UI.
    ///
    /// Rows whose ciphertext already landed on disk become `Ready`; rows still
    /// `NotDownloaded` return to `Pending`.
    pub fn reset_stale_downloading(&self) -> Result<usize, StorageError> {
        let conn = self.db.connection()?;
        let rows = conn.execute(
            "UPDATE attachments
             SET status = CASE WHEN content_location = ?1 THEN ?2 ELSE ?3 END
             WHERE status = ?4",
            params![
                content_location_to_int(ContentLocation::OnFilesystem),
                status_to_int(AttachmentStatus::Ready),
                status_to_int(AttachmentStatus::Pending),
                status_to_int(AttachmentStatus::Downloading),
            ],
        )?;
        Ok(rows)
    }

    pub(crate) fn channel_uses_private_attachments(
        &self,
        channel: &crate::domain::ChannelId,
    ) -> bool {
        use crate::domain::ChannelType;
        let kind = self.db.read_connection().ok().and_then(|conn| {
            super::channel_repo::ChannelRepository::routing_type_in(&conn, channel)
                .ok()
                .flatten()
        });
        !matches!(kind, Some(ChannelType::Public | ChannelType::SavedMessages))
    }

    pub(crate) fn gif_tokens(&self) -> crate::mailbox::token_manager::TokenManager {
        crate::mailbox::token_manager::TokenManager::new(self.db.clone()).for_gifs()
    }

    pub(crate) fn attachment_tokens(&self) -> crate::mailbox::token_manager::TokenManager {
        crate::mailbox::token_manager::TokenManager::new(self.db.clone()).for_attachments()
    }

    // ========================================================================
    // Attachment CRUD
    // ========================================================================

    /// Insert a new attachment.
    pub fn insert(&self, attachment: &Attachment) -> Result<(), StorageError> {
        let conn = self.db.connection()?;
        // Use bincode for efficient BLOB storage
        let metadata_blob = db_serialize(&attachment.metadata)?;

        // Extract thumbnail bytes for BLOB storage (don't store in metadata)
        let thumbnail_bytes = attachment.metadata.thumbnail.as_deref();

        conn.execute(
            "INSERT INTO attachments (
                id, metadata_blob, status, remote_url,
                encryption_key, encryption_iv, thumbnail_bytes, content_location, created_at,
                secret_chat, private_channel
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                attachment.id.to_string(),
                metadata_blob,
                status_to_int(attachment.status),
                attachment.remote_url,
                attachment.encryption_key,
                attachment.encryption_iv,
                thumbnail_bytes,
                content_location_to_int(attachment.content_location),
                attachment.created_at.to_rfc3339(),
                attachment.secret_chat,
                attachment
                    .private_channel
                    .map(|channel| channel.to_string()),
            ],
        )?;
        resolve_shared_content(&conn, attachment);

        Ok(())
    }

    /// Get an attachment by ID.
    pub fn get(&self, id: &AttachmentId) -> Result<Option<Attachment>, StorageError> {
        let conn = self.db.read_connection()?;
        let mut stmt = conn.prepare(
            "SELECT id, metadata_blob, status, remote_url,
                    encryption_key, encryption_iv, thumbnail_bytes, content_location, created_at,
                    secret_chat, private_channel
             FROM attachments WHERE id = ?1",
        )?;

        let result = stmt.query_row(params![id.to_string()], row_to_attachment);

        match result {
            Ok(attachment) => Ok(Some(attachment?)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(StorageError::Database(e)),
        }
    }

    /// Get encrypted content for an attachment.
    ///
    /// Returns the encrypted ciphertext blob for decryption in memory.
    /// Returns None if content is not stored in database (needs CDN download).
    pub fn get_encrypted_content(
        &self,
        id: &AttachmentId,
    ) -> Result<Option<Vec<u8>>, StorageError> {
        let conn = self.db.read_connection()?;
        let mut stmt = conn.prepare(
            "SELECT encrypted_content FROM attachments WHERE id = ?1 AND content_location = 1",
        )?;

        let result = stmt.query_row(params![id.to_string()], |row| {
            let content: Option<Vec<u8>> = row.get(0)?;
            Ok(content)
        });

        match result {
            Ok(content) => Ok(content),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(StorageError::Database(e)),
        }
    }

    // ========================================================================
    // Filesystem-based storage methods
    // ========================================================================

    /// Insert an attachment with file path (filesystem storage).
    ///
    /// This stores the encrypted content on the filesystem instead of in the
    /// database BLOB. Used for large files (videos, large images) to avoid
    /// memory pressure from SQLite BLOB operations.
    pub fn insert_with_file_path(
        &self,
        attachment: &Attachment,
        file_path: &std::path::Path,
    ) -> Result<(), StorageError> {
        let conn = self.db.connection()?;
        let metadata_blob = db_serialize(&attachment.metadata)?;
        let thumbnail_bytes = attachment.metadata.thumbnail.as_deref();

        conn.execute(
            "INSERT INTO attachments (
                id, metadata_blob, status, remote_url,
                encryption_key, encryption_iv, thumbnail_bytes,
                file_path, content_location, created_at, secret_chat, private_channel
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                attachment.id.to_string(),
                metadata_blob,
                status_to_int(attachment.status),
                attachment.remote_url,
                attachment.encryption_key,
                attachment.encryption_iv,
                thumbnail_bytes,
                file_path.to_string_lossy().to_string(),
                content_location_to_int(ContentLocation::OnFilesystem),
                attachment.created_at.to_rfc3339(),
                attachment.secret_chat,
                attachment
                    .private_channel
                    .map(|channel| channel.to_string()),
            ],
        )?;
        resolve_shared_content(&conn, attachment);

        Ok(())
    }

    /// Get the file path for an attachment stored on filesystem.
    ///
    /// Returns None if the attachment doesn't exist or isn't stored on filesystem.
    pub fn get_file_path(&self, id: &AttachmentId) -> Result<Option<String>, StorageError> {
        let conn = self.db.read_connection()?;
        let mut stmt = conn
            .prepare("SELECT file_path FROM attachments WHERE id = ?1 AND content_location = 2")?;

        let result = stmt.query_row(params![id.to_string()], |row| {
            let path: Option<String> = row.get(0)?;
            Ok(path)
        });

        match result {
            Ok(path) => Ok(path),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(StorageError::Database(e)),
        }
    }

    /// Store file path for an existing attachment.
    ///
    /// Updates the attachment with the filesystem path and marks
    /// content_location as OnFilesystem.
    pub fn store_file_path(
        &self,
        id: &AttachmentId,
        file_path: &std::path::Path,
    ) -> Result<(), StorageError> {
        let conn = self.db.connection()?;

        // Set file_path, content_location AND status atomically
        let rows = conn.execute(
            "UPDATE attachments SET
                file_path = ?1,
                content_location = ?2,
                status = ?3
             WHERE id = ?4",
            params![
                file_path.to_string_lossy().to_string(),
                content_location_to_int(ContentLocation::OnFilesystem),
                status_to_int(AttachmentStatus::Ready),
                id.to_string(),
            ],
        )?;

        if rows == 0 {
            return Err(StorageError::NotFound(format!(
                "Attachment {} not found",
                id
            )));
        }

        Ok(())
    }

    /// Whether any stored message still carries this attachment. A forward
    /// reuses the original's attachment id, so deleting one conversation's
    /// messages does not make its attachments unreferenced. Answered from
    /// `shared_content`, which indexes every message attachment on insert and
    /// loses its rows with the message (FK cascade).
    pub fn is_referenced_by_message(&self, id: &AttachmentId) -> Result<bool, StorageError> {
        let conn = self.db.read_connection()?;
        let found = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM shared_content WHERE attachment_id = ?1)",
            params![id.to_string()],
            |row| row.get::<_, bool>(0),
        )?;
        Ok(found)
    }

    /// Store a row built from a received pointer, or — when the row already
    /// exists (the CDN key was seen before, or a concurrent receipt won the
    /// insert) — raise its secret-chat mark to `MAX(existing, new)`, in one
    /// transaction. The mark is monotonic: an ordinary receipt never clears
    /// a secret one, and a secret receipt that loses the insert race still
    /// marks the winner's row. Returns whether this call inserted the row.
    pub fn insert_or_raise_secret(&self, attachment: &Attachment) -> Result<bool, StorageError> {
        self.insert_or_raise_secret_admitted(attachment, None)
    }

    pub(crate) fn insert_or_raise_secret_admitted(
        &self,
        attachment: &Attachment,
        session: Option<&crate::state::receive_session::ReceiveSession>,
    ) -> Result<bool, StorageError> {
        let conn = self.db.connection()?;
        let tx = conn.unchecked_transaction()?;
        if let Some(session) = session {
            session.check_owner(&tx)?;
        }
        let metadata_blob = db_serialize(&attachment.metadata)?;
        let secret = attachment.secret_chat;
        let inserted = tx.execute(
            "INSERT INTO attachments (
                id, metadata_blob, status, remote_url,
                encryption_key, encryption_iv, thumbnail_bytes, content_location, created_at,
                secret_chat, private_channel
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
            ON CONFLICT(id) DO NOTHING",
            params![
                attachment.id.to_string(),
                metadata_blob,
                status_to_int(attachment.status),
                attachment.remote_url,
                attachment.encryption_key,
                attachment.encryption_iv,
                attachment.metadata.thumbnail.as_deref(),
                content_location_to_int(attachment.content_location),
                attachment.created_at.to_rfc3339(),
                secret,
                attachment
                    .private_channel
                    .map(|channel| channel.to_string()),
            ],
        )? == 1;
        if inserted {
            resolve_shared_content(&tx, attachment);
        } else {
            let rows = tx.execute(
                "UPDATE attachments SET secret_chat = MAX(secret_chat, ?2),
                    private_channel = COALESCE(private_channel, ?3)
                 WHERE id = ?1",
                params![
                    attachment.id.to_string(),
                    secret,
                    attachment
                        .private_channel
                        .map(|channel| channel.to_string())
                ],
            )?;
            if rows != 1 {
                return Err(StorageError::NotFound(format!(
                    "Attachment {}",
                    attachment.id
                )));
            }
        }
        if let Some(session) = session {
            session.check()?;
        }
        tx.commit()?;
        Ok(inserted)
    }

    /// Update an existing attachment.
    pub fn update(&self, attachment: &Attachment) -> Result<(), StorageError> {
        let conn = self.db.connection()?;
        // Use bincode for efficient BLOB storage
        let metadata_blob = db_serialize(&attachment.metadata)?;

        // Extract thumbnail bytes for BLOB storage
        let thumbnail_bytes = attachment.metadata.thumbnail.as_deref();

        let rows = conn.execute(
            "UPDATE attachments SET
                metadata_blob = ?1, status = ?2, remote_url = ?3,
                encryption_key = ?4, encryption_iv = ?5, thumbnail_bytes = ?6,
                content_location = ?7
             WHERE id = ?8",
            params![
                metadata_blob,
                status_to_int(attachment.status),
                attachment.remote_url,
                attachment.encryption_key,
                attachment.encryption_iv,
                thumbnail_bytes,
                content_location_to_int(attachment.content_location),
                attachment.id.to_string(),
            ],
        )?;

        if rows == 0 {
            return Err(StorageError::NotFound(format!(
                "Attachment {} not found",
                attachment.id
            )));
        }

        Ok(())
    }

    /// Delete an attachment by ID.
    pub fn delete(&self, id: &AttachmentId) -> Result<(), StorageError> {
        let conn = self.db.connection()?;
        let rows = conn.execute(
            "DELETE FROM attachments WHERE id = ?1",
            params![id.to_string()],
        )?;

        if rows == 0 {
            return Err(StorageError::NotFound(format!(
                "Attachment {} not found",
                id
            )));
        }

        Ok(())
    }

    /// After a conversation's messages are deleted: remove each of `ids` that
    /// no remaining message carries (a forward shares the id), row and
    /// encrypted file both.
    pub fn delete_unreferenced(&self, ids: &[AttachmentId]) -> Result<(), StorageError> {
        {
            let conn = self.db.connection()?;
            for id in ids {
                conn.execute(
                    "INSERT OR IGNORE INTO attachment_cleanup_queue (attachment_id) VALUES (?1)",
                    params![id.to_string()],
                )?;
            }
        }
        Self::retry_pending_cleanup(&self.db)
    }

    /// Retry work retained before a message row was removed. A failed file
    /// removal leaves both the attachment row and its queue entry intact.
    pub(crate) fn retry_pending_cleanup(db: &Database) -> Result<(), StorageError> {
        let ids: Vec<String> = {
            let conn = db.connection()?;
            let mut stmt = conn.prepare("SELECT attachment_id FROM attachment_cleanup_queue")?;
            let rows = stmt.query_map([], |row| row.get(0))?;
            rows.collect::<Result<_, _>>()?
        };
        let mut first_error = None;
        for id in ids {
            if let Err(error) = Self::cleanup_queued(db, &id) {
                tracing::warn!(attachment_id = %id, %error, "attachment cleanup deferred");
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    fn cleanup_queued(db: &Database, id: &str) -> Result<(), StorageError> {
        Self::cleanup_queued_with(db, id, remove_owned_attachment_file)
    }

    fn cleanup_queued_with<F>(db: &Database, id: &str, mut remove_file: F) -> Result<(), StorageError>
    where
        F: FnMut(&std::path::Path) -> std::io::Result<()>,
    {
        const PENDING_FILE_PREFIX: &str = "file:";

        if let Some(path) = id.strip_prefix(PENDING_FILE_PREFIX) {
            return Self::unlink_claimed_file_with(db, path, id, &mut remove_file);
        }

        // Atomically verify unreferenced status and delete the attachment row
        // (and its thumbnail row) inside a single transaction FIRST, recording
        // any claimed file paths in `attachment_cleanup_queue` before releasing
        // the DB lock. This closes the TOCTOU window where a concurrent forward
        // inserts into `shared_content` after the reference check and before
        // file deletion, while preserving file paths for retry if unlinking
        // fails or the process crashes after commit.
        let claimed_paths: Vec<String> = {
            let conn = db.connection()?;
            let tx = conn.unchecked_transaction()?;
            let thumbnail_path: Option<String> = tx
                .query_row(
                    "SELECT local_path FROM thumbnails WHERE attachment_id = ?1",
                    [id],
                    |row| row.get(0),
                )
                .optional()?;
            let deleted_file_path: Option<Option<String>> = tx
                .query_row(
                    "DELETE FROM attachments
                     WHERE id = ?1
                       AND NOT EXISTS (SELECT 1 FROM shared_content WHERE attachment_id = ?1)
                     RETURNING file_path",
                    [id],
                    |row| row.get(0),
                )
                .optional()?;
            let mut paths = Vec::new();
            if let Some(file_path) = deleted_file_path {
                tx.execute("DELETE FROM thumbnails WHERE attachment_id = ?1", [id])?;
                for path in [file_path, thumbnail_path].into_iter().flatten() {
                    if !path.is_empty() {
                        let entry = format!("{PENDING_FILE_PREFIX}{path}");
                        tx.execute(
                            "INSERT OR IGNORE INTO attachment_cleanup_queue (attachment_id) VALUES (?1)",
                            [entry.as_str()],
                        )?;
                        paths.push(path);
                    }
                }
            }
            tx.execute(
                "DELETE FROM attachment_cleanup_queue WHERE attachment_id = ?1",
                [id],
            )?;
            tx.commit()?;
            paths
        };

        let mut first_error = None;
        for path in claimed_paths {
            let entry = format!("{PENDING_FILE_PREFIX}{path}");
            if let Err(error) = Self::unlink_claimed_file_with(db, &path, &entry, &mut remove_file)
                && first_error.is_none()
            {
                first_error = Some(error);
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    fn unlink_claimed_file_with<F>(
        db: &Database,
        path: &str,
        queue_entry: &str,
        remove_file: &mut F,
    ) -> Result<(), StorageError>
    where
        F: FnMut(&std::path::Path) -> std::io::Result<()>,
    {
        // Guard retries: if a live attachment or thumbnail now owns this path,
        // never unlink it; just clear the stale retry entry.
        let still_owned: bool = {
            let conn = db.connection()?;
            conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM attachments WHERE file_path = ?1)
                     OR EXISTS(SELECT 1 FROM thumbnails WHERE local_path = ?1)",
                [path],
                |row| row.get(0),
            )?
        };
        if still_owned {
            db.connection()?.execute(
                "DELETE FROM attachment_cleanup_queue WHERE attachment_id = ?1",
                [queue_entry],
            )?;
            return Ok(());
        }

        match remove_file(std::path::Path::new(path)) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(StorageError::InvalidData(format!(
                    "Attachment file cleanup failed: {error}"
                )));
            }
        }

        db.connection()?.execute(
            "DELETE FROM attachment_cleanup_queue WHERE attachment_id = ?1",
            [queue_entry],
        )?;
        Ok(())
    }

    // ========================================================================
    // Queries
    // ========================================================================

    // ========================================================================
    // Thumbnail operations
    // ========================================================================

    /// Get thumbnail for an attachment.
    pub fn get_thumbnail(
        &self,
        attachment_id: &AttachmentId,
    ) -> Result<Option<Thumbnail>, StorageError> {
        let conn = self.db.read_connection()?;
        let mut stmt = conn.prepare(
            "SELECT attachment_id, local_path, width, height, created_at
             FROM thumbnails WHERE attachment_id = ?1",
        )?;

        let result = stmt.query_row(params![attachment_id.to_string()], row_to_thumbnail);

        match result {
            Ok(thumbnail) => Ok(Some(thumbnail?)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(StorageError::Database(e)),
        }
    }

    /// Insert or update a thumbnail.
    pub fn upsert_thumbnail(&self, thumbnail: &Thumbnail) -> Result<(), StorageError> {
        let conn = self.db.connection()?;

        conn.execute(
            "INSERT INTO thumbnails (attachment_id, local_path, width, height, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(attachment_id) DO UPDATE SET
                 local_path = excluded.local_path,
                 width = excluded.width,
                 height = excluded.height,
                 created_at = excluded.created_at",
            params![
                thumbnail.attachment_id.to_string(),
                thumbnail.local_path,
                thumbnail.width,
                thumbnail.height,
                thumbnail.created_at.to_rfc3339(),
            ],
        )?;

        Ok(())
    }

    /// Delete a thumbnail.
    pub fn delete_thumbnail(&self, attachment_id: &AttachmentId) -> Result<(), StorageError> {
        let conn = self.db.connection()?;
        conn.execute(
            "DELETE FROM thumbnails WHERE attachment_id = ?1",
            params![attachment_id.to_string()],
        )?;
        // Don't error if not found - idempotent delete
        Ok(())
    }
}

// ============================================================================
// Helper functions
// ============================================================================

/// Convert AttachmentStatus to integer for database storage.
fn status_to_int(status: AttachmentStatus) -> i32 {
    match status {
        AttachmentStatus::Pending => 0,
        AttachmentStatus::Uploading => 1,
        AttachmentStatus::Downloading => 6,
        AttachmentStatus::Processing => 2,
        AttachmentStatus::Ready => 3,
        AttachmentStatus::Failed => 4,
        AttachmentStatus::Expired => 5,
    }
}

/// Convert integer to AttachmentStatus.
fn int_to_status(value: i32) -> AttachmentStatus {
    match value {
        0 => AttachmentStatus::Pending,
        1 => AttachmentStatus::Uploading,
        2 => AttachmentStatus::Processing,
        3 => AttachmentStatus::Ready,
        4 => AttachmentStatus::Failed,
        5 => AttachmentStatus::Expired,
        6 => AttachmentStatus::Downloading,
        _ => AttachmentStatus::Pending, // Default fallback
    }
}

/// Convert ContentLocation to integer for database storage.
fn content_location_to_int(location: ContentLocation) -> i32 {
    match location {
        ContentLocation::NotDownloaded => 0,
        ContentLocation::OnFilesystem => 2,
    }
}

/// Convert integer to ContentLocation.
fn int_to_content_location(value: i32) -> ContentLocation {
    match value {
        2 => ContentLocation::OnFilesystem,
        _ => ContentLocation::NotDownloaded,
    }
}

/// Parse an RFC3339 datetime string, falling back to now if invalid.
fn parse_datetime(s: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(s)
        .map(|dt| dt.with_timezone(&Utc))
        .unwrap_or_else(|_| Utc::now())
}

/// Convert a database row to Attachment.
fn row_to_attachment(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<Result<Attachment, StorageError>> {
    let id_str: String = row.get(0)?;
    // Read from BLOB column (bincode serialized)
    let metadata_blob: Vec<u8> = row.get(1)?;
    let status_int: i32 = row.get(2)?;
    let remote_url: Option<String> = row.get(3)?;
    let encryption_key: Option<Vec<u8>> = row.get(4)?;
    let encryption_iv: Option<Vec<u8>> = row.get(5)?;
    let thumbnail_bytes: Option<Vec<u8>> = row.get(6)?;
    let content_location_int: i32 = row.get(7).unwrap_or(0); // Default to NotDownloaded for old rows
    let created_at_str: String = row.get(8)?;
    let secret_chat: bool = row.get(9)?;
    let private_channel: Option<String> = row.get(10)?;

    let id: AttachmentId = match id_str.parse() {
        Ok(id) => id,
        Err(e) => {
            return Ok(Err(StorageError::InvalidData(format!(
                "Invalid attachment ID: {}",
                e
            ))));
        }
    };

    // Deserialize BLOB field from bincode
    let mut metadata: FileMetadata = match db_deserialize(&metadata_blob) {
        Ok(m) => m,
        Err(e) => return Ok(Err(e)),
    };

    // Load thumbnail bytes from BLOB column (more efficient than metadata)
    metadata.thumbnail = thumbnail_bytes;

    let private_channel = match private_channel.map(|id| id.parse()).transpose() {
        Ok(channel) => channel,
        Err(_) => {
            return Ok(Err(StorageError::InvalidData(
                "Invalid private attachment channel".into(),
            )));
        }
    };
    Ok(Ok(Attachment {
        id,
        metadata,
        status: int_to_status(status_int),
        content_location: int_to_content_location(content_location_int),
        remote_url,
        encryption_key,
        encryption_iv,
        created_at: parse_datetime(&created_at_str),
        secret_chat,
        private_channel,
    }))
}

/// Convert a database row to Thumbnail.
fn row_to_thumbnail(row: &rusqlite::Row<'_>) -> rusqlite::Result<Result<Thumbnail, StorageError>> {
    let attachment_id_str: String = row.get(0)?;
    let local_path: String = row.get(1)?;
    let width: u32 = row.get(2)?;
    let height: u32 = row.get(3)?;
    let created_at_str: String = row.get(4)?;

    let attachment_id: AttachmentId = match attachment_id_str.parse() {
        Ok(id) => id,
        Err(e) => {
            return Ok(Err(StorageError::InvalidData(format!(
                "Invalid attachment ID: {}",
                e
            ))));
        }
    };

    Ok(Ok(Thumbnail {
        attachment_id,
        local_path,
        width,
        height,
        created_at: parse_datetime(&created_at_str),
    }))
}

/// Remove a file this device stored under its attachments directory. A path
/// anywhere else (an imported backup row, a tampered database) is refused and
/// reported as `NotFound`, so callers drop the row and never touch the file.
pub(crate) fn remove_owned_attachment_file(path: &std::path::Path) -> std::io::Result<()> {
    remove_file_within(&crate::services::attachment::attachments_dir(), path)
}

fn remove_file_within(dir: &std::path::Path, path: &std::path::Path) -> std::io::Result<()> {
    // canonicalize resolves `..` and symlinks, so neither can step outside.
    let parent = path.parent().map(std::path::Path::canonicalize);
    let inside = match (dir.canonicalize(), parent, path.file_name()) {
        (Ok(dir), Some(Ok(parent)), Some(_)) => parent.starts_with(&dir),
        _ => false,
    };
    if !inside {
        tracing::warn!("attachment cleanup refused a path outside the attachments directory");
        return Err(std::io::ErrorKind::NotFound.into());
    }
    std::fs::remove_file(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::serialization::{db_deserialize, db_serialize};

    // ========================================================================
    // FileMetadata bincode serialization tests
    // ========================================================================

    #[test]
    fn test_bincode_file_metadata_roundtrip() {
        let metadata = FileMetadata {
            name: "test_image.jpg".to_string(),
            mime_type: "image/jpeg".to_string(),
            size: 1024 * 1024, // 1MB
            sha256: vec![0u8; 32],
            chunk_size: 0,
            width: Some(1920),
            height: Some(1080),
            duration_seconds: None,
            waveform_samples: None,
            thumbnail: None,
            thumbnail_width: None,
            thumbnail_height: None,
            thumbnail_cdn_key: None,
            thumbnail_key: None,
            thumbnail_digest: None,
            thumbnail_plaintext_size: None,
        };

        let blob = db_serialize(&metadata).unwrap();
        let deserialized: FileMetadata = db_deserialize(&blob).unwrap();

        assert_eq!(metadata.name, deserialized.name);
        assert_eq!(metadata.mime_type, deserialized.mime_type);
        assert_eq!(metadata.size, deserialized.size);
        assert_eq!(metadata.width, deserialized.width);
        assert_eq!(metadata.height, deserialized.height);
        assert_eq!(metadata.duration_seconds, deserialized.duration_seconds);
    }

    #[test]
    fn test_bincode_file_metadata_video() {
        let metadata = FileMetadata {
            name: "video.mp4".to_string(),
            mime_type: "video/mp4".to_string(),
            size: 50 * 1024 * 1024, // 50MB
            sha256: vec![0u8; 32],
            chunk_size: 0,
            width: Some(1920),
            height: Some(1080),
            duration_seconds: Some(120.0), // 2 minutes
            waveform_samples: None,
            thumbnail: None,
            thumbnail_width: None,
            thumbnail_height: None,
            thumbnail_cdn_key: None,
            thumbnail_key: None,
            thumbnail_digest: None,
            thumbnail_plaintext_size: None,
        };

        let blob = db_serialize(&metadata).unwrap();
        let deserialized: FileMetadata = db_deserialize(&blob).unwrap();

        assert_eq!(metadata.duration_seconds, deserialized.duration_seconds);
    }

    #[test]
    fn test_bincode_file_metadata_audio() {
        let metadata = FileMetadata {
            name: "audio.mp3".to_string(),
            mime_type: "audio/mpeg".to_string(),
            size: 5 * 1024 * 1024, // 5MB
            sha256: vec![0u8; 32],
            chunk_size: 0,
            width: None,
            height: None,
            duration_seconds: Some(180.0), // 3 minutes
            waveform_samples: Some(vec![50u8; 32]),
            thumbnail: None,
            thumbnail_width: None,
            thumbnail_height: None,
            thumbnail_cdn_key: None,
            thumbnail_key: None,
            thumbnail_digest: None,
            thumbnail_plaintext_size: None,
        };

        let blob = db_serialize(&metadata).unwrap();
        let deserialized: FileMetadata = db_deserialize(&blob).unwrap();

        assert_eq!(metadata.name, deserialized.name);
        assert_eq!(metadata.width, deserialized.width);
        assert_eq!(metadata.height, deserialized.height);
    }

    #[test]
    fn test_bincode_file_metadata_document() {
        let metadata = FileMetadata {
            name: "document.pdf".to_string(),
            mime_type: "application/pdf".to_string(),
            size: 2 * 1024 * 1024, // 2MB
            sha256: vec![0u8; 32],
            chunk_size: 0,
            width: None,
            height: None,
            duration_seconds: None,
            waveform_samples: None,
            thumbnail: None,
            thumbnail_width: None,
            thumbnail_height: None,
            thumbnail_cdn_key: None,
            thumbnail_key: None,
            thumbnail_digest: None,
            thumbnail_plaintext_size: None,
        };

        let blob = db_serialize(&metadata).unwrap();
        let deserialized: FileMetadata = db_deserialize(&blob).unwrap();

        assert_eq!(metadata.name, deserialized.name);
        assert_eq!(metadata.mime_type, deserialized.mime_type);
    }

    // ========================================================================
    // Size comparison tests
    // ========================================================================

    #[test]
    fn test_bincode_smaller_than_json_for_metadata() {
        let metadata = FileMetadata {
            name: "test_image_with_a_very_long_filename_that_is_realistic.jpg".to_string(),
            mime_type: "image/jpeg".to_string(),
            size: 1024 * 1024,
            sha256: vec![0u8; 32],
            chunk_size: 0,
            width: Some(1920),
            height: Some(1080),
            duration_seconds: None,
            waveform_samples: None,
            thumbnail: None,
            thumbnail_width: None,
            thumbnail_height: None,
            thumbnail_cdn_key: None,
            thumbnail_key: None,
            thumbnail_digest: None,
            thumbnail_plaintext_size: None,
        };

        let bincode_size = db_serialize(&metadata).unwrap().len();
        let json_size = serde_json::to_vec(&metadata).unwrap().len();

        assert!(
            bincode_size < json_size,
            "Bincode should be smaller than JSON"
        );
    }

    // ========================================================================
    // Unicode filename tests
    // ========================================================================

    #[test]
    fn test_bincode_unicode_filename() {
        let metadata = FileMetadata {
            name: "文档_日本語_한국어.pdf".to_string(),
            mime_type: "application/pdf".to_string(),
            size: 1024,
            sha256: vec![0u8; 32],
            chunk_size: 0,
            width: None,
            height: None,
            duration_seconds: None,
            waveform_samples: None,
            thumbnail: None,
            thumbnail_width: None,
            thumbnail_height: None,
            thumbnail_cdn_key: None,
            thumbnail_key: None,
            thumbnail_digest: None,
            thumbnail_plaintext_size: None,
        };

        let blob = db_serialize(&metadata).unwrap();
        let deserialized: FileMetadata = db_deserialize(&blob).unwrap();

        assert_eq!(metadata.name, deserialized.name);
    }

    #[test]
    fn test_bincode_emoji_filename() {
        let metadata = FileMetadata {
            name: "photo_📷_🎉.jpg".to_string(),
            mime_type: "image/jpeg".to_string(),
            size: 1024,
            sha256: vec![0u8; 32],
            chunk_size: 0,
            width: Some(640),
            height: Some(480),
            duration_seconds: None,
            waveform_samples: None,
            thumbnail: None,
            thumbnail_width: None,
            thumbnail_height: None,
            thumbnail_cdn_key: None,
            thumbnail_key: None,
            thumbnail_digest: None,
            thumbnail_plaintext_size: None,
        };

        let blob = db_serialize(&metadata).unwrap();
        let deserialized: FileMetadata = db_deserialize(&blob).unwrap();

        assert_eq!(metadata.name, deserialized.name);
    }

    // ========================================================================
    // Edge case tests
    // ========================================================================

    #[test]
    fn test_bincode_large_file_size() {
        let metadata = FileMetadata {
            name: "large_video.mp4".to_string(),
            mime_type: "video/mp4".to_string(),
            size: u64::MAX, // Maximum possible file size
            sha256: vec![0u8; 32],
            chunk_size: 0,
            width: Some(3840),
            height: Some(2160),
            duration_seconds: Some(f64::MAX),
            waveform_samples: None,
            thumbnail: None,
            thumbnail_width: None,
            thumbnail_height: None,
            thumbnail_cdn_key: None,
            thumbnail_key: None,
            thumbnail_digest: None,
            thumbnail_plaintext_size: None,
        };

        let blob = db_serialize(&metadata).unwrap();
        let deserialized: FileMetadata = db_deserialize(&blob).unwrap();

        assert_eq!(metadata.size, deserialized.size);
        assert_eq!(metadata.duration_seconds, deserialized.duration_seconds);
    }

    #[test]
    fn test_bincode_empty_filename() {
        let metadata = FileMetadata {
            name: "".to_string(),
            mime_type: "application/octet-stream".to_string(),
            size: 0,
            sha256: vec![],
            chunk_size: 0,
            width: None,
            height: None,
            duration_seconds: None,
            waveform_samples: None,
            thumbnail: None,
            thumbnail_width: None,
            thumbnail_height: None,
            thumbnail_cdn_key: None,
            thumbnail_key: None,
            thumbnail_digest: None,
            thumbnail_plaintext_size: None,
        };

        let blob = db_serialize(&metadata).unwrap();
        let deserialized: FileMetadata = db_deserialize(&blob).unwrap();

        assert_eq!(metadata.name, deserialized.name);
        assert_eq!(metadata.size, deserialized.size);
    }

    // ========================================================================
    // Error handling tests
    // ========================================================================

    #[test]
    fn test_bincode_invalid_metadata_blob() {
        let invalid_blob = vec![0xFF, 0x00, 0xFF, 0x00];

        let result: Result<FileMetadata, _> = db_deserialize(&invalid_blob);
        assert!(result.is_err());
    }

    #[test]
    fn test_bincode_truncated_metadata_blob() {
        let metadata = FileMetadata {
            name: "test.jpg".to_string(),
            mime_type: "image/jpeg".to_string(),
            size: 1024,
            sha256: vec![0u8; 32],
            chunk_size: 0,
            width: Some(640),
            height: Some(480),
            duration_seconds: None,
            waveform_samples: None,
            thumbnail: None,
            thumbnail_width: None,
            thumbnail_height: None,
            thumbnail_cdn_key: None,
            thumbnail_key: None,
            thumbnail_digest: None,
            thumbnail_plaintext_size: None,
        };

        let mut blob = db_serialize(&metadata).unwrap();
        blob.truncate(blob.len() / 2);

        let result: Result<FileMetadata, _> = db_deserialize(&blob);
        assert!(result.is_err());
    }

    /// Cleanup deletes only inside the attachments directory: an absolute
    /// path elsewhere, a `..` escape and a symlinked parent are all refused.
    #[test]
    fn cleanup_refuses_paths_outside_the_attachments_dir() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("attachments");
        std::fs::create_dir(&dir).unwrap();
        let victim = root.path().join("victim.txt");
        std::fs::write(&victim, b"keep").unwrap();
        let owned = dir.join("a.enc");
        std::fs::write(&owned, b"x").unwrap();

        let refused = |path: &std::path::Path| {
            remove_file_within(&dir, path).map_err(|e| e.kind())
                == Err(std::io::ErrorKind::NotFound)
        };
        assert!(refused(&victim));
        assert!(refused(&dir.join("..").join("victim.txt")));
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.path(), dir.join("up")).unwrap();
            assert!(refused(&dir.join("up").join("victim.txt")));
        }
        assert!(victim.exists(), "a file outside the directory survives");

        remove_file_within(&dir, &owned).unwrap();
        assert!(!owned.exists(), "an owned attachment is removed");
    }

    #[test]
    fn reset_stale_downloading_recovers_wedged_rows_without_touching_others() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Database::open(&dir.path().join("stale_dl.db"), "testpass").unwrap());
        db.run_migrations().unwrap();
        let repo = AttachmentRepository::new(db);

        let mut stuck_remote = Attachment::new(
            AttachmentId::new(),
            FileMetadata::new("photo.jpg".into(), "image/jpeg".into(), 1024),
        );
        stuck_remote.status = AttachmentStatus::Downloading;
        stuck_remote.content_location = ContentLocation::NotDownloaded;
        stuck_remote.remote_url = Some("cdn-key-remote".into());
        repo.insert(&stuck_remote).unwrap();

        let mut stuck_local = Attachment::new(
            AttachmentId::new(),
            FileMetadata::new("video.mp4".into(), "video/mp4".into(), 2048),
        );
        stuck_local.status = AttachmentStatus::Downloading;
        stuck_local.content_location = ContentLocation::OnFilesystem;
        stuck_local.remote_url = Some("cdn-key-local".into());
        repo.insert(&stuck_local).unwrap();

        let mut already_ready = Attachment::new(
            AttachmentId::new(),
            FileMetadata::new("doc.pdf".into(), "application/pdf".into(), 512),
        );
        already_ready.status = AttachmentStatus::Ready;
        already_ready.content_location = ContentLocation::OnFilesystem;
        repo.insert(&already_ready).unwrap();

        let mut failed = Attachment::new(
            AttachmentId::new(),
            FileMetadata::new("bad.bin".into(), "application/octet-stream".into(), 64),
        );
        failed.status = AttachmentStatus::Failed;
        failed.content_location = ContentLocation::NotDownloaded;
        repo.insert(&failed).unwrap();

        let reset = repo.reset_stale_downloading().unwrap();
        assert_eq!(reset, 2);

        assert_eq!(
            repo.get(&stuck_remote.id).unwrap().unwrap().status,
            AttachmentStatus::Pending
        );
        assert_eq!(
            repo.get(&stuck_local.id).unwrap().unwrap().status,
            AttachmentStatus::Ready
        );
        assert_eq!(
            repo.get(&already_ready.id).unwrap().unwrap().status,
            AttachmentStatus::Ready
        );
        assert_eq!(
            repo.get(&failed.id).unwrap().unwrap().status,
            AttachmentStatus::Failed
        );

        // Idempotent second call resets 0 rows.
        assert_eq!(repo.reset_stale_downloading().unwrap(), 0);
    }

    #[test]
    fn cleanup_queued_claims_row_before_unlinking_and_preserves_path_for_retry() {
        use crate::domain::ids::{ChannelId, UserId};
        use crate::domain::message::{ConversationType, Message, MessageContent, MixedContent};
        use crate::storage::repositories::UnifiedMessageRepository;

        let dir = tempfile::tempdir().unwrap();
        let att_dir = dir.path().join("attachments");
        std::fs::create_dir_all(&att_dir).unwrap();
        let db = Arc::new(Database::open(&dir.path().join("cleanup_toctou.db"), "fixture").unwrap());
        db.run_migrations().unwrap();
        let repo = AttachmentRepository::new(db.clone());
        let msgs = UnifiedMessageRepository::new(db.clone());

        // 1. Referenced attachment: atomic DELETE returns no row, file is NOT touched.
        let kept_id = AttachmentId::new();
        let kept_path = att_dir.join(format!("{kept_id}.enc"));
        std::fs::write(&kept_path, b"kept").unwrap();
        let kept_att = Attachment::new(
            kept_id,
            FileMetadata::new("kept.jpg".into(), "image/jpeg".into(), 4),
        );
        repo.insert_with_file_path(&kept_att, &kept_path).unwrap();
        let mut msg = Message::new_text(
            ChannelId::new(),
            ConversationType::Channel,
            Some(UserId::new()),
            String::new(),
            100,
        );
        msg.content = MessageContent::Mixed(MixedContent::attachments_only(vec![kept_id]));
        msg.attachments = vec![kept_id];
        msgs.insert(&msg).unwrap();
        db.connection()
            .unwrap()
            .execute(
                "INSERT OR IGNORE INTO attachment_cleanup_queue (attachment_id) VALUES (?1)",
                [kept_id.to_string()],
            )
            .unwrap();

        let mut unlinked = Vec::new();
        AttachmentRepository::cleanup_queued_with(&db, &kept_id.to_string(), |p| {
            unlinked.push(p.to_path_buf());
            Ok(())
        })
        .unwrap();
        assert!(unlinked.is_empty(), "referenced file must never be unlinked");
        assert!(repo.get(&kept_id).unwrap().is_some());
        assert!(kept_path.exists());

        // 2. Unreferenced attachment whose unlink fails transiently:
        //    row is atomically deleted BEFORE unlink runs, file path is preserved
        //    in `attachment_cleanup_queue` on error, and retry removes the file and
        //    clears the queue entry.
        let orphan_id = AttachmentId::new();
        let orphan_path = att_dir.join(format!("{orphan_id}.enc"));
        let thumb_path = att_dir.join(format!("{orphan_id}.thumb"));
        std::fs::write(&orphan_path, b"orphan").unwrap();
        std::fs::write(&thumb_path, b"thumb").unwrap();
        let orphan_att = Attachment::new(
            orphan_id,
            FileMetadata::new("orphan.jpg".into(), "image/jpeg".into(), 6),
        );
        repo.insert_with_file_path(&orphan_att, &orphan_path)
            .unwrap();
        repo.upsert_thumbnail(&Thumbnail {
            attachment_id: orphan_id,
            local_path: thumb_path.to_string_lossy().into_owned(),
            width: 64,
            height: 64,
            created_at: chrono::Utc::now(),
        })
        .unwrap();
        db.connection()
            .unwrap()
            .execute(
                "INSERT OR IGNORE INTO attachment_cleanup_queue (attachment_id) VALUES (?1)",
                [orphan_id.to_string()],
            )
            .unwrap();

        // Fail the main file unlink while letting thumbnail unlink succeed; verify
        // inside the remove callback that the DB row is ALREADY gone (atomic claim).
        let err = AttachmentRepository::cleanup_queued_with(&db, &orphan_id.to_string(), |p| {
            assert!(
                repo.get(&orphan_id).unwrap().is_none(),
                "attachment row must be atomically deleted before unlinking files"
            );
            if p == orphan_path {
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "transient busy",
                ))
            } else {
                remove_file_within(&att_dir, p)
            }
        });
        assert!(err.is_err());
        assert!(!thumb_path.exists(), "succeeded thumbnail unlink must complete");
        assert!(orphan_path.exists(), "failed file stays on disk until retry");

        let pending_entries: Vec<String> = {
            let conn = db.connection().unwrap();
            let mut stmt = conn
                .prepare("SELECT attachment_id FROM attachment_cleanup_queue")
                .unwrap();
            stmt.query_map([], |r| r.get(0))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };
        assert_eq!(
            pending_entries,
            vec![format!("file:{}", orphan_path.to_string_lossy())],
            "failed unlink path must be preserved in queue for retry"
        );

        // Retry succeeds and clears the queue entry cleanly.
        AttachmentRepository::cleanup_queued_with(&db, &pending_entries[0], |p| {
            remove_file_within(&att_dir, p)
        })
        .unwrap();
        assert!(!orphan_path.exists());
        let remaining: i64 = db
            .connection()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM attachment_cleanup_queue", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(remaining, 0);
    }
}
