//! Migration v157: Normalize `anon_dm_blocked_users.user_id` from legacy BLOB to canonical TEXT.
//!
//! `v026_blocking_rate_limits` declared `anon_dm_blocked_users.user_id TEXT NOT NULL UNIQUE`,
//! and `message_modifier_repo::may_modify` / `unified_message_repo::reactions` query it as
//! canonical hyphenated TEXT UUID strings, but `AnonDmRepository` historically bound raw
//! 16-byte `BLOB` values. Because SQLite never matches `BLOB = TEXT`, global anon-DM blocks
//! were invisible to SQL authorization checks.

use rusqlite::{Connection, OptionalExtension, params};

use super::Migration;
use crate::error::StorageError;

pub struct V157AnonDmBlockedUsersText;

impl Migration for V157AnonDmBlockedUsersText {
    fn version(&self) -> u32 {
        157
    }

    fn description(&self) -> &'static str {
        "Convert legacy BLOB user_id values in anon_dm_blocked_users to canonical TEXT UUIDs"
    }

    fn up(&self) -> &'static str {
        ""
    }

    fn apply(&self, conn: &Connection) -> Result<(), StorageError> {
        let mut stmt = conn.prepare(
            "SELECT id, user_id, reason, display_name
             FROM anon_dm_blocked_users
             WHERE typeof(user_id) = 'blob'",
        )?;
        let legacy_rows: Vec<(String, Vec<u8>, Option<String>, Option<String>)> = stmt
            .query_map([], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        drop(stmt);

        for (id, bytes, reason, display_name) in legacy_rows {
            let Ok(uuid) = uuid::Uuid::from_slice(&bytes) else {
                // Corrupt non-16-byte BLOB cannot match any valid UserId; drop it cleanly.
                conn.execute("DELETE FROM anon_dm_blocked_users WHERE id = ?1", [&id])?;
                continue;
            };
            let canonical = uuid.to_string();
            let existing_text_id: Option<String> = conn
                .query_row(
                    "SELECT id FROM anon_dm_blocked_users
                     WHERE user_id = ?1 AND typeof(user_id) = 'text'",
                    [&canonical],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(existing_id) = existing_text_id {
                // Merge optional metadata into the canonical TEXT row and remove the duplicate BLOB row.
                conn.execute(
                    "UPDATE anon_dm_blocked_users
                     SET reason = COALESCE(reason, ?2),
                         display_name = COALESCE(display_name, ?3)
                     WHERE id = ?1",
                    params![existing_id, reason, display_name],
                )?;
                conn.execute("DELETE FROM anon_dm_blocked_users WHERE id = ?1", [&id])?;
            } else {
                conn.execute(
                    "UPDATE anon_dm_blocked_users SET user_id = ?1 WHERE id = ?2",
                    params![canonical, id],
                )?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::ids::UserId;
    use crate::storage::Database;

    #[test]
    fn v157_converts_legacy_blob_rows_and_deduplicates_against_text_rows() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("v157.db"), "fixture").unwrap();
        db.run_migrations().unwrap();
        let conn = db.connection().unwrap();

        let legacy_only = UserId::new();
        let duplicated = UserId::new();
        let already_text = UserId::new();

        // Seed a legacy BLOB-only row, a duplicate (BLOB + TEXT) pair, and a clean TEXT row.
        conn.execute(
            "INSERT INTO anon_dm_blocked_users (id, user_id, blocked_at, reason, display_name)
             VALUES (?1, ?2, '2026-01-01T00:00:00Z', 'spam', 'Legacy Peer')",
            params!["row-legacy", legacy_only.as_bytes().as_slice()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO anon_dm_blocked_users (id, user_id, blocked_at, reason, display_name)
             VALUES (?1, ?2, '2026-01-01T00:00:00Z', NULL, NULL)",
            params!["row-dup-text", duplicated.to_string()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO anon_dm_blocked_users (id, user_id, blocked_at, reason, display_name)
             VALUES (?1, ?2, '2026-01-01T00:00:00Z', 'legacy-reason', 'Dup Name')",
            params!["row-dup-blob", duplicated.as_bytes().as_slice()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO anon_dm_blocked_users (id, user_id, blocked_at, reason, display_name)
             VALUES (?1, ?2, '2026-01-01T00:00:00Z', 'kept', 'Text Peer')",
            params!["row-text", already_text.to_string()],
        )
        .unwrap();

        // Re-apply migration directly to verify conversion + idempotency.
        V157AnonDmBlockedUsersText.apply(&conn).unwrap();
        V157AnonDmBlockedUsersText.apply(&conn).unwrap();

        let blob_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM anon_dm_blocked_users WHERE typeof(user_id) = 'blob'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(blob_count, 0, "all BLOB user_ids must be converted to TEXT");

        let (kind, name): (String, Option<String>) = conn
            .query_row(
                "SELECT typeof(user_id), display_name FROM anon_dm_blocked_users WHERE user_id = ?1",
                [legacy_only.to_string()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(kind, "text");
        assert_eq!(name.as_deref(), Some("Legacy Peer"));

        let (dup_reason, dup_name): (Option<String>, Option<String>) = conn
            .query_row(
                "SELECT reason, display_name FROM anon_dm_blocked_users WHERE user_id = ?1",
                [duplicated.to_string()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(dup_reason.as_deref(), Some("legacy-reason"));
        assert_eq!(dup_name.as_deref(), Some("Dup Name"));

        let total: i64 = conn
            .query_row("SELECT COUNT(*) FROM anon_dm_blocked_users", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(total, 3);
    }
}
