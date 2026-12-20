//! V155: indexes eliminating idle SQLCipher full-table scans on `messages`
//! (`adopt_proven_unsent_channels`) and `peer_kt_heads` (`due_peer_kt_heads`).

use super::Migration;

pub struct V155IdlePollerIndexes;

impl Migration for V155IdlePollerIndexes {
    fn version(&self) -> u32 {
        155
    }

    fn description(&self) -> &'static str {
        "Add partial failed-sender index on messages and route/due_at index on peer_kt_heads"
    }

    fn up(&self) -> &'static str {
        r#"
        CREATE INDEX IF NOT EXISTS idx_messages_failed_sender
            ON messages(sender_id, sent_at)
            WHERE delivery_status = 'failed' AND is_deleted = 0;
        CREATE INDEX IF NOT EXISTS idx_peer_kt_heads_route_due
            ON peer_kt_heads(route, due_at);
        "#
    }

    fn down(&self) -> Option<&'static str> {
        Some(
            "DROP INDEX IF EXISTS idx_peer_kt_heads_route_due;
             DROP INDEX IF EXISTS idx_messages_failed_sender;",
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::Database;
    use rusqlite::Connection;

    fn plan(conn: &Connection, sql: &str) -> String {
        let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        stmt.query_map([], |r| r.get::<_, String>(3))
            .unwrap()
            .map(Result::unwrap)
            .collect::<Vec<_>>()
            .join(" | ")
    }

    #[test]
    fn v155_migration_creates_idle_poller_indexes_and_plans_use_them() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("v155.db"), "fixture").unwrap();
        db.run_migrations().unwrap();
        let conn = db.connection().unwrap();

        let mut stmt = conn
            .prepare(
                "SELECT name FROM sqlite_master
                 WHERE type = 'index'
                   AND name IN ('idx_messages_failed_sender', 'idx_peer_kt_heads_route_due')
                 ORDER BY name",
            )
            .unwrap();
        let names: Vec<String> = stmt
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            names,
            vec!["idx_messages_failed_sender", "idx_peer_kt_heads_route_due"]
        );

        let failed_plan = plan(
            &conn,
            "SELECT id FROM messages
             WHERE sender_id = 'owner' AND conversation_type = 'channel'
               AND delivery_status = 'failed'
               AND failure_reason = 'Message not submitted'
               AND is_deleted = 0
             ORDER BY sent_at LIMIT 4",
        );
        assert!(
            failed_plan.contains("idx_messages_failed_sender"),
            "expected partial failed-sender index, got: {failed_plan}"
        );
        assert!(
            !failed_plan.contains("TEMP B-TREE"),
            "unexpected temp B-tree sort: {failed_plan}"
        );

        let kt_heads_plan = plan(
            &conn,
            "SELECT account, head, attempts FROM peer_kt_heads
             WHERE route = 0 AND due_at <= 1000 AND checked IS NOT head
             ORDER BY due_at, rowid LIMIT 8",
        );
        assert!(
            kt_heads_plan.contains("idx_peer_kt_heads_route_due"),
            "expected peer_kt_heads route/due_at index, got: {kt_heads_plan}"
        );
        assert!(
            !kt_heads_plan.contains("TEMP B-TREE"),
            "unexpected temp B-tree sort: {kt_heads_plan}"
        );

        conn.execute_batch(V155IdlePollerIndexes.down().unwrap())
            .unwrap();
        let remaining: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type = 'index'
                   AND name IN ('idx_messages_failed_sender', 'idx_peer_kt_heads_route_due')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(remaining, 0);
    }
}
