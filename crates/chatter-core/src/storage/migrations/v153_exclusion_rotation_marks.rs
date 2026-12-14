//! V153: a pending sender-key rotation for every channel that already has
//! an unsigned exclusion.
//!
//! `VerifiedMembershipRepository::exclude` now stores the exclusion and the
//! rotation mark in one transaction. An exclusion stored before that may have
//! lost its mark (a separate write that could fail, or be consumed before the
//! exclusion committed), and the excluded member may still hold our current
//! key. One extra rotation per such channel retires it. A mark already
//! pending is kept as it is. The value is a fresh token, as
//! `SettingsRepository::mark_sender_key_rotation` writes.

use super::Migration;

pub struct V153ExclusionRotationMarks;

impl Migration for V153ExclusionRotationMarks {
    fn version(&self) -> u32 {
        153
    }

    fn description(&self) -> &'static str {
        "Mark sender-key rotation for channels with unsigned exclusions"
    }

    fn up(&self) -> &'static str {
        r#"
        INSERT INTO settings (key, value, updated_at)
        SELECT 'sender_key_rotation_needed:' || channel_id,
               json_quote(lower(hex(randomblob(16)))),
               strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
        FROM (SELECT DISTINCT channel_id FROM verified_channel_exclusions)
        WHERE true
        ON CONFLICT(key) DO NOTHING;
        "#
    }
}

#[cfg(test)]
mod tests {
    use crate::storage::migrations::default_migrations;
    use rusqlite::{Connection, params};

    fn mark(conn: &Connection, channel: &str) -> Option<String> {
        conn.query_row(
            "SELECT value FROM settings WHERE key = 'sender_key_rotation_needed:' || ?1",
            params![channel],
            |r| r.get(0),
        )
        .ok()
    }

    #[test]
    fn upgrade_marks_every_channel_with_an_old_exclusion_once() {
        let conn = Connection::open_in_memory().unwrap();
        let mut base = default_migrations();
        base.migrations.retain(|m| m.version() <= 152);
        base.run(&conn).unwrap();
        // Only the exclusions matter here: leave out the verified state
        // rows they reference.
        conn.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
        let (two, one, none, marked) = (
            "00000000-0000-4000-8000-000000000001",
            "00000000-0000-4000-8000-000000000002",
            "00000000-0000-4000-8000-000000000003",
            "00000000-0000-4000-8000-000000000004",
        );
        for (channel, user) in [
            (two, "00000000-0000-4000-8000-0000000000a1"),
            (two, "00000000-0000-4000-8000-0000000000a2"),
            (one, "00000000-0000-4000-8000-0000000000a1"),
            (marked, "00000000-0000-4000-8000-0000000000a1"),
        ] {
            conn.execute(
                "INSERT INTO verified_channel_exclusions (channel_id, user_id) VALUES (?1, ?2)",
                params![channel, user],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO settings (key, value, updated_at) VALUES (?1, '\"1\"', 'then')",
            params![format!("sender_key_rotation_needed:{marked}")],
        )
        .unwrap();

        default_migrations().run(&conn).unwrap();

        for channel in [two, one] {
            let value = mark(&conn, channel).expect("an excluded channel is marked");
            let token: String =
                serde_json::from_str(&value).expect("a JSON string, as settings store");
            assert_eq!(token.len(), 32);
        }
        assert_ne!(mark(&conn, two), mark(&conn, one), "a token per channel");
        assert_eq!(mark(&conn, none), None, "no exclusion, no rotation");
        assert_eq!(
            mark(&conn, marked).as_deref(),
            Some("\"1\""),
            "a pending mark is kept"
        );
        let marks: i64 = conn
            .query_row(
                "SELECT count(*) FROM settings WHERE key LIKE 'sender_key_rotation_needed:%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(marks, 3);
    }
}
