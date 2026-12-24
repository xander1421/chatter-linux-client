//! Storage-specific errors.
//!
//! Errors related to database, migration, and storage operations.

use thiserror::Error;

/// Storage layer error types.
#[derive(Debug, Error)]
pub enum StorageError {
    /// Database operation failure.
    #[error("Database error: {0}")]
    Database(#[from] rusqlite::Error),

    /// Connection pool exhaustion or creation failure.
    #[error("Connection pool error: {0}")]
    ConnectionPool(String),

    /// Migration execution failure.
    #[error("Migration error: {0}")]
    Migration(String),

    /// Entity not found.
    #[error("Not found: {0}")]
    NotFound(String),

    /// Data corruption or serialization issues.
    #[error("Invalid data: {0}")]
    InvalidData(String),

    /// A channel row names a stored message but disagrees on who sent it,
    /// where or when. Permanent: fetching the row again cannot change it.
    #[error("Channel dedup identity mismatch")]
    ChannelIdentityConflict,

    /// Only the current history backup payload can be restored.
    #[error("Unsupported backup payload version {found} (expected {expected})")]
    UnsupportedBackupVersion { found: u32, expected: u32 },

    /// SQLCipher encryption/decryption failure.
    #[error("Encryption error: {0}")]
    Encryption(String),

    /// The device receive journal is full. Nothing was decrypted, so the
    /// envelope stays on the server; it is held back, never drained
    /// (`storage::device_receive_pending`).
    #[error("device receive journal is full; envelope kept on the server")]
    ReceiveJournalFull,
}
