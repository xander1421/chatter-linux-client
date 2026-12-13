//! Several incompatible mesh schemas shipped under version 56.

use super::Migration;
use crate::error::StorageError;
use rusqlite::Connection;

pub struct V151MeshIdentityUpgrade;

impl Migration for V151MeshIdentityUpgrade {
    fn version(&self) -> u32 {
        151
    }

    fn description(&self) -> &'static str {
        "Upgrade mesh broadcast epochs and separate private group keys"
    }

    fn up(&self) -> &'static str {
        r#"
        CREATE TABLE IF NOT EXISTS mesh_identity_epochs (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            static_secret BLOB NOT NULL CHECK (length(static_secret) = 32),
            signing_secret BLOB NOT NULL CHECK (length(signing_secret) = 32),
            started_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS mesh_private_group_identity (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            static_secret BLOB NOT NULL CHECK (length(static_secret) = 32),
            signing_secret BLOB NOT NULL CHECK (length(signing_secret) = 32)
        );
        "#
    }

    fn apply(&self, conn: &Connection) -> Result<(), StorageError> {
        let has_retirement: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('mesh_identity_epochs')
                           WHERE name = 'retired_at')",
            [],
            |row| row.get(0),
        )?;
        conn.pragma_update(None, "secure_delete", true)?;
        if has_retirement {
            conn.execute_batch("ALTER TABLE mesh_identity_epochs RENAME TO mesh_epochs_v056;")?;
        }
        conn.execute_batch(self.up())?;
        if has_retirement {
            // id = 1 may already be retired. A NULL start reserved an unused
            // pair; zero lets the normal rotation check expire it immediately.
            conn.execute_batch(
                "INSERT INTO mesh_identity_epochs (id, static_secret, signing_secret, started_at)
                 SELECT 1, static_secret, signing_secret, COALESCE(started_at, 0)
                 FROM mesh_epochs_v056 WHERE retired_at IS NULL;
                 DROP TABLE mesh_epochs_v056;",
            )?;
        }
        // The pre-epoch singleton signed public announces. Retire it so
        // wipe covers all remaining secrets. The store creates missing keys
        // independently on demand. There is no safe downgrade after retirement.
        conn.execute_batch("DROP TABLE IF EXISTS mesh_identity;")?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::migrations::{MigrationRunner, V056MeshIdentity, default_migrations};

    fn runner() -> MigrationRunner {
        let mut runner = default_migrations();
        runner
            .migrations
            .retain(|m| matches!(m.version(), 56 | 151));
        runner
    }

    fn installed(sql: &str) -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        MigrationRunner::new().run(&conn).unwrap();
        conn.execute_batch("INSERT INTO schema_version VALUES (56, 'legacy', 'test');")
            .unwrap();
        conn.execute_batch(sql).unwrap();
        conn
    }

    fn check(conn: &Connection, condition: &str) {
        assert!(
            conn.query_row(&format!("SELECT {condition}"), [], |r| r.get::<_, bool>(0))
                .unwrap(),
            "{condition}"
        );
    }

    #[test]
    fn fresh_and_pre_epoch_start_with_independent_empty_stores() {
        for conn in [
            Connection::open_in_memory().unwrap(),
            installed("CREATE TABLE mesh_identity(id INTEGER PRIMARY KEY, static_secret BLOB, signing_secret BLOB, created_at TEXT);
                       INSERT INTO mesh_identity VALUES (1, randomblob(32), randomblob(32), 'test');"),
        ] {
            runner().run(&conn).unwrap();
            check(&conn, "NOT EXISTS(SELECT 1 FROM mesh_identity_epochs)
                      AND NOT EXISTS(SELECT 1 FROM mesh_private_group_identity)
                      AND NOT EXISTS(SELECT 1 FROM sqlite_master WHERE name = 'mesh_identity')
                      AND EXISTS(SELECT 1 FROM schema_version WHERE version = 151)");
        }
    }

    #[test]
    fn current_and_epochs_only_preserve_keys_on_replay() {
        for private in [false, true] {
            let conn = installed(V056MeshIdentity.up());
            conn.execute_batch(
                "INSERT INTO mesh_identity_epochs VALUES (1, randomblob(32), randomblob(32), 42);
                                CREATE TABLE expected_epoch AS SELECT * FROM mesh_identity_epochs;",
            )
            .unwrap();
            if private {
                conn.execute_batch("INSERT INTO mesh_private_group_identity VALUES (1, randomblob(32), randomblob(32));
                                    CREATE TABLE expected_private AS SELECT * FROM mesh_private_group_identity;").unwrap();
            } else {
                conn.execute_batch("DROP TABLE mesh_private_group_identity;")
                    .unwrap();
            }
            runner().run(&conn).unwrap();
            runner().run(&conn).unwrap();
            V151MeshIdentityUpgrade.apply(&conn).unwrap();
            check(
                &conn,
                "EXISTS(SELECT * FROM expected_epoch INTERSECT SELECT * FROM mesh_identity_epochs)",
            );
            if private {
                check(
                    &conn,
                    "EXISTS(SELECT * FROM expected_private INTERSECT SELECT * FROM mesh_private_group_identity)",
                );
            } else {
                check(
                    &conn,
                    "NOT EXISTS(SELECT 1 FROM mesh_private_group_identity)",
                );
            }
        }
    }

    #[test]
    fn retirement_upgrade_rolls_back_then_retries() {
        let conn = installed(
            "CREATE TABLE mesh_identity_epochs(id INTEGER PRIMARY KEY, static_secret BLOB, signing_secret BLOB, started_at INTEGER, retired_at INTEGER);
             CREATE UNIQUE INDEX mesh_current_identity ON mesh_identity_epochs ((1)) WHERE retired_at IS NULL;
             INSERT INTO mesh_identity_epochs VALUES (1, randomblob(32), randomblob(32), 11, 12),
                                                     (7, randomblob(32), randomblob(32), NULL, NULL);
             CREATE TABLE expected AS SELECT 1, static_secret, signing_secret, 0 FROM mesh_identity_epochs WHERE id = 7;
             CREATE TRIGGER fail_stamp BEFORE INSERT ON schema_version WHEN NEW.version = 151
             BEGIN SELECT RAISE(ABORT, 'fixture'); END;",
        );
        assert!(runner().run(&conn).is_err());
        check(
            &conn,
            "(SELECT count(*) FROM mesh_identity_epochs WHERE retired_at IS NOT NULL) = 1
                     AND NOT EXISTS(SELECT 1 FROM schema_version WHERE version = 151)",
        );
        conn.execute_batch("DROP TRIGGER fail_stamp;").unwrap();
        runner().run(&conn).unwrap();
        check(
            &conn,
            "EXISTS(SELECT * FROM expected INTERSECT SELECT * FROM mesh_identity_epochs)
                     AND NOT EXISTS(SELECT 1 FROM mesh_private_group_identity)",
        );
        assert!(V151MeshIdentityUpgrade.down().is_none());
    }
}
