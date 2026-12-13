//! V152: message indexes ported from the unreleased recovery migration 143
//! (client `cffbff1de`, `b09432fd2`).
//!
//! That build recorded 143 for a device-inbox receive journal plus these two
//! indexes. Here 143 is verified member mutes, so the runner replaces that
//! foreign row while applying this tree's 143 (`FOREIGN_ROWS` in `mod.rs`) and
//! the indexes take the next free number. The journal is not ported: nothing
//! in this tree reads or writes it, and a table left behind by that build is
//! kept as it is.
//!
//! Each index is dropped first, so a database that already has it from that
//! build ends with exactly this definition.

use super::Migration;

pub struct V152MessageOrderIndexes;

impl Migration for V152MessageOrderIndexes {
    fn version(&self) -> u32 {
        152
    }

    fn description(&self) -> &'static str {
        "Index message lists by conversation and by sender in display order"
    }

    fn up(&self) -> &'static str {
        r#"
        -- list(), latest_thread_reply() and sidebar_latest_batch() order by
        -- (sent_at DESC, sender_id DESC). conversation_id leads because the
        -- sidebar filters by conversation_id IN (...) alone.
        DROP INDEX IF EXISTS idx_messages_conv_type_sent_sender;
        CREATE INDEX idx_messages_conv_type_sent_sender
            ON messages(conversation_id, conversation_type, sent_at DESC, sender_id DESC);

        -- list_by_sender() and the (sender_id, sent_at) lookups.
        DROP INDEX IF EXISTS idx_messages_sender_sent_at_desc;
        CREATE INDEX idx_messages_sender_sent_at_desc
            ON messages(sender_id, sent_at DESC) WHERE sender_id IS NOT NULL;
        "#
    }

    fn down(&self) -> Option<&'static str> {
        Some(
            "DROP INDEX IF EXISTS idx_messages_sender_sent_at_desc;
             DROP INDEX IF EXISTS idx_messages_conv_type_sent_sender;",
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::migrations::{FOREIGN_ROWS, default_migrations};
    use rusqlite::Connection;

    /// Verbatim `up()` of the recovery build's v143.
    const RECOVERY_V143: &str = "CREATE TABLE IF NOT EXISTS device_inbox_receive_journal (
            message_guid TEXT PRIMARY KEY,
            envelope_digest BLOB NOT NULL,
            sender_uuid TEXT NOT NULL,
            sender_device_id INTEGER NOT NULL,
            plaintext BLOB NOT NULL,
            msg_type INTEGER NOT NULL,
            state TEXT NOT NULL DEFAULT 'pending',
            created_at TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_device_inbox_journal_digest
            ON device_inbox_receive_journal(envelope_digest);
        CREATE INDEX IF NOT EXISTS idx_device_inbox_journal_state_created
            ON device_inbox_receive_journal(state, created_at);

        CREATE INDEX IF NOT EXISTS idx_messages_sender_sent_at_desc
            ON messages(sender_id, sent_at DESC) WHERE sender_id IS NOT NULL;
        CREATE INDEX IF NOT EXISTS idx_messages_conv_type_sent_sender
            ON messages(conversation_id, conversation_type, sent_at DESC, sender_id DESC);";

    fn index_sql(conn: &Connection) -> Vec<(String, String)> {
        let mut stmt = conn
            .prepare(
                "SELECT name, sql FROM sqlite_master WHERE type = 'index'
                 AND name IN ('idx_messages_conv_type_sent_sender', 'idx_messages_sender_sent_at_desc')
                 ORDER BY name",
            )
            .unwrap();
        stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    fn plan(conn: &Connection, sql: &str) -> String {
        let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        stmt.query_map([], |r| r.get::<_, String>(3))
            .unwrap()
            .map(Result::unwrap)
            .collect::<Vec<_>>()
            .join(" | ")
    }

    fn fresh() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        default_migrations().run(&conn).unwrap();
        conn
    }

    #[test]
    fn hot_message_lists_use_the_indexes_without_a_sort() {
        let conn = fresh();
        let list = plan(
            &conn,
            "SELECT id FROM messages WHERE conversation_id = 'c' AND conversation_type = 'channel' \
             AND is_deleted = 0 ORDER BY sent_at DESC, sender_id DESC LIMIT 50",
        );
        assert!(
            list.contains("idx_messages_conv_type_sent_sender"),
            "{list}"
        );
        assert!(!list.contains("TEMP B-TREE"), "{list}");

        let sidebar = plan(
            &conn,
            "SELECT m.id, ROW_NUMBER() OVER (PARTITION BY m.conversation_id, m.conversation_type \
             ORDER BY m.sent_at DESC, m.sender_id DESC) FROM messages m \
             WHERE m.conversation_id IN ('a', 'b') AND m.thread_id IS NULL",
        );
        assert!(
            sidebar.contains("idx_messages_conv_type_sent_sender"),
            "{sidebar}"
        );
        assert!(!sidebar.contains("SCAN m"), "{sidebar}");

        let by_sender = plan(
            &conn,
            "SELECT id FROM messages WHERE sender_id = 'u' ORDER BY sent_at DESC LIMIT 20",
        );
        assert!(
            by_sender.contains("idx_messages_sender_sent_at_desc"),
            "{by_sender}"
        );
        assert!(!by_sender.contains("TEMP B-TREE"), "{by_sender}");
    }

    #[test]
    fn recovery_build_database_upgrades_to_this_schema() {
        // A database that ran v001..v142, then the recovery build's v143.
        let conn = Connection::open_in_memory().unwrap();
        let mut base = default_migrations();
        base.migrations.retain(|m| m.version() <= 142);
        base.run(&conn).unwrap();
        conn.execute_batch(RECOVERY_V143).unwrap();
        let (version, description) = FOREIGN_ROWS[0];
        conn.execute(
            "INSERT INTO schema_version (version, description, applied_at) VALUES (?1, ?2, 'test')",
            rusqlite::params![version, description],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO device_inbox_receive_journal VALUES ('g', X'00', 'u', 1, X'01', 1, 'pending', 'now')",
            [],
        )
        .unwrap();

        default_migrations().run(&conn).unwrap();

        // This tree's 143 ran instead of being skipped under the foreign row.
        let current: String = conn
            .query_row(
                "SELECT description FROM schema_version WHERE version = 143",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(current, "Signed member mutes in the verified channel state");
        let muted: i64 = conn
            .query_row(
                "SELECT count(*) FROM pragma_table_info('verified_channel_members') WHERE name = 'muted_until'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(muted, 1);
        // The indexes have this tree's definitions; the journal row is untouched.
        assert_eq!(index_sql(&conn), index_sql(&fresh()));
        let kept: i64 = conn
            .query_row(
                "SELECT count(*) FROM device_inbox_receive_journal",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(kept, 1);

        // Nothing is left to apply.
        let before: i64 = conn
            .query_row("SELECT count(*) FROM schema_version", [], |r| r.get(0))
            .unwrap();
        default_migrations().run(&conn).unwrap();
        let after: i64 = conn
            .query_row("SELECT count(*) FROM schema_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(before, after);
    }

    #[test]
    fn down_removes_and_up_restores_the_indexes() {
        let conn = fresh();
        let expected = index_sql(&conn);
        assert_eq!(expected.len(), 2);
        conn.execute_batch(V152MessageOrderIndexes.down().unwrap())
            .unwrap();
        assert!(index_sql(&conn).is_empty());
        V152MessageOrderIndexes.apply(&conn).unwrap();
        assert_eq!(index_sql(&conn), expected);
    }
}
