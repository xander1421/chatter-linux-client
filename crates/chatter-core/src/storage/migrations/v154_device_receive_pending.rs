//! V154: decrypted primary device-inbox content kept until its envelope is
//! acknowledged (H14).
//!
//! `KeyStore::commit_device_receive` writes a row in the same transaction as
//! the ratchet step that produced it. `storage::device_receive_pending` owns
//! every read and delete.
//!
//! The recovery build's `device_inbox_receive_journal` (client `cffbff1de`) is
//! a different table. Nothing here reads it, and none of its content is
//! imported: it was never bound to an account, a device or a timestamp.

use super::Migration;

pub struct V154DeviceReceivePending;

impl Migration for V154DeviceReceivePending {
    fn version(&self) -> u32 {
        154
    }

    fn description(&self) -> &'static str {
        "Keep decrypted device-inbox content with its ratchet step until acknowledged"
    }

    fn up(&self) -> &'static str {
        r#"
        CREATE TABLE device_receive_pending (
            message_guid TEXT NOT NULL
                CHECK(length(message_guid) BETWEEN 1 AND 256),
            local_account TEXT NOT NULL,
            local_device INTEGER NOT NULL CHECK(local_device BETWEEN 1 AND 127),
            server_timestamp_ns INTEGER NOT NULL CHECK(server_timestamp_ns > 0),
            digest BLOB NOT NULL CHECK(length(digest) = 32),
            sender TEXT NOT NULL,
            sender_device INTEGER NOT NULL CHECK(sender_device BETWEEN 1 AND 127),
            message_type INTEGER NOT NULL CHECK(message_type IN (2, 3)),
            content BLOB NOT NULL CHECK(length(content) BETWEEN 1 AND 65536),
            created_at INTEGER NOT NULL,
            PRIMARY KEY (local_account, local_device, message_guid)
        ) WITHOUT ROWID;
        CREATE INDEX idx_device_receive_pending_owner_created
            ON device_receive_pending(local_account, local_device, created_at);
        "#
    }

    fn down(&self) -> Option<&'static str> {
        Some(
            "DROP INDEX IF EXISTS idx_device_receive_pending_owner_created;
             DROP TABLE IF EXISTS device_receive_pending;",
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::Database;

    #[test]
    fn v154_migration_enforces_composite_pk_owner_index_and_clean_down() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("v154.db"), "fixture").unwrap();
        db.run_migrations().unwrap();
        let conn = db.connection().unwrap();

        let mut stmt = conn
            .prepare(
                "SELECT name, pk FROM pragma_table_info('device_receive_pending')
                 WHERE pk > 0 ORDER BY pk",
            )
            .unwrap();
        let pk_cols: Vec<String> = stmt
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            pk_cols,
            vec!["local_account", "local_device", "message_guid"]
        );

        let plan: String = conn
            .query_row(
                "EXPLAIN QUERY PLAN
                 SELECT count(*) FROM device_receive_pending
                 WHERE local_account = 'a' AND local_device = 1 AND created_at >= 0",
                [],
                |r| r.get(3),
            )
            .unwrap();
        assert!(
            plan.contains("idx_device_receive_pending_owner_created"),
            "expected owner+created index, got plan: {plan}"
        );

        let down_sql = V154DeviceReceivePending.down().unwrap();
        conn.execute_batch(down_sql).unwrap();
        let exists: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name = 'device_receive_pending')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(!exists);
    }
}
