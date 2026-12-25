//! V156: Scoped pre-arrival tombstones for linked-device `DeleteForMeSync`.
//!
//! A linked device may receive `DeleteForMeSync` for a Channel or Server DM
//! message before the original message itself finishes syncing. Without a
//! tombstone keyed by `(owner_id, conversation_id, author_id, sent_at)`, the
//! sync event was dropped and the message resurrected when it arrived later.

use super::Migration;

pub struct V156DeleteForMeTombstones;

impl Migration for V156DeleteForMeTombstones {
    fn version(&self) -> u32 {
        156
    }

    fn description(&self) -> &'static str {
        "Scoped pre-arrival tombstones for linked-device delete-for-me sync"
    }

    fn up(&self) -> &'static str {
        r#"
        CREATE TABLE IF NOT EXISTS delete_for_me_tombstones (
            owner_id TEXT NOT NULL,
            conversation_id TEXT NOT NULL,
            author_id TEXT NOT NULL,
            sent_at INTEGER NOT NULL,
            created_at INTEGER NOT NULL,
            PRIMARY KEY (owner_id, conversation_id, author_id, sent_at)
        );
        CREATE INDEX IF NOT EXISTS idx_delete_for_me_tombstones_created_at
            ON delete_for_me_tombstones (created_at);
        "#
    }

    fn down(&self) -> Option<&'static str> {
        Some(
            "DROP INDEX IF EXISTS idx_delete_for_me_tombstones_created_at;
             DROP TABLE IF EXISTS delete_for_me_tombstones;",
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::Database;

    #[test]
    fn v156_migration_creates_and_rolls_back_delete_for_me_tombstones() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("v156.db"), "fixture").unwrap();
        db.run_migrations().unwrap();
        let conn = db.connection().unwrap();

        let table_exists: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'delete_for_me_tombstones')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(table_exists);

        let index_exists: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = 'idx_delete_for_me_tombstones_created_at')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(index_exists);

        conn.execute_batch(V156DeleteForMeTombstones.down().unwrap())
            .unwrap();
        let remaining: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE name IN ('delete_for_me_tombstones', 'idx_delete_for_me_tombstones_created_at')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(remaining, 0);
    }
}
