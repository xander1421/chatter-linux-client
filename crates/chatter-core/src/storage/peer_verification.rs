use super::KeyStore;
use crate::error::StorageError;
use rusqlite::{Connection, OptionalExtension, params};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(i64)]
pub(crate) enum KtRoute {
    Normal = 0,
    AnonymousTor = 1,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PeerVerification {
    Legacy,
    UnverifiedInbound,
    Verified,
    Rejected,
}

#[derive(Debug)]
pub(crate) struct KtJob {
    pub peer: String,
    pub key: Vec<u8>,
    pub route: KtRoute,
    pub attempts: u32,
    pub archived: bool,
}

pub(crate) enum KtVerdict {
    Verified,
    NotInLog,
    Mismatch(Vec<u8>),
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum KtUpdate {
    Ready,
    Refused,
    Changed,
    Stale,
}

/// A target-specific proof immediately after channel delivery identifies the
/// post's author. Keep verification pending until a separate jittered deadline.
pub(crate) fn receive_key_due_at(
    group_id: Option<&[u8]>,
    is_public: impl FnOnce(&crate::domain::ChannelId) -> bool,
) -> i64 {
    if group_id.is_some_and(|id| {
        crate::domain::ChannelId::try_from_slice(id).is_none_or(|channel| !is_public(&channel))
    }) {
        chrono::Utc::now().timestamp()
            + crate::app::core_services::jittered_delay().as_secs() as i64
    } else {
        0
    }
}

impl KeyStore {
    pub(crate) fn peer_verification(
        &self,
        peer: &str,
        key: &[u8],
    ) -> Result<PeerVerification, StorageError> {
        let value: Option<String> = self
            .db
            .read_connection()?
            .query_row(
                "SELECT state FROM peer_key_transparency WHERE account=?1 AND identity_key=?2",
                params![peer, key],
                |row| row.get(0),
            )
            .optional()?;
        Ok(match value.as_deref() {
            Some("legacy") => PeerVerification::Legacy,
            Some("verified") => PeerVerification::Verified,
            Some("rejected") => PeerVerification::Rejected,
            _ => PeerVerification::UnverifiedInbound,
        })
    }

    pub(super) fn enqueue_kt_in(
        conn: &Connection,
        peer: &str,
        key: &[u8],
        route: KtRoute,
    ) -> Result<bool, StorageError> {
        Self::enqueue_kt_in_at(conn, peer, key, route, 0)
    }

    fn enqueue_kt_in_at(
        conn: &Connection,
        peer: &str,
        key: &[u8],
        route: KtRoute,
        due_at: i64,
    ) -> Result<bool, StorageError> {
        Ok(conn.execute(
            "INSERT OR IGNORE INTO peer_kt_jobs (account,identity_key,route,due_at)
             SELECT ?1,?2,?3,?4 WHERE NOT EXISTS (
                 SELECT 1 FROM peer_key_transparency WHERE account=?1 AND identity_key=?2
                 AND (state='verified' OR (state='rejected' AND NOT EXISTS (
                     SELECT 1 FROM remote_identities WHERE address=?1 AND identity_key=?2
                 )))
             ) AND NOT EXISTS (
                 SELECT 1 FROM pending_identity_changes WHERE peer_user_id=?1
             )",
            params![peer, key, route as i64, due_at],
        )? == 1)
    }

    #[cfg(test)]
    pub(crate) fn enqueue_kt(
        &self,
        peer: &str,
        key: &[u8],
        route: KtRoute,
    ) -> Result<(), StorageError> {
        self.enqueue_kt_at(peer, key, route, 0)
    }

    pub(crate) fn enqueue_kt_at(
        &self,
        peer: &str,
        key: &[u8],
        route: KtRoute,
        due_at: i64,
    ) -> Result<(), StorageError> {
        let conn = self.db.connection()?;
        if Self::enqueue_kt_in_at(&conn, peer, key, route, due_at)? {
            self.notify_kt_work(route);
        }
        Ok(())
    }

    pub(super) fn enqueue_inbound_kt_in(
        conn: &Connection,
        peer: &str,
        key: &[u8],
        route: KtRoute,
        due_at: i64,
    ) -> Result<bool, StorageError> {
        let current: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM remote_identities WHERE address=?1 AND identity_key=?2)
             AND NOT EXISTS(SELECT 1 FROM settings WHERE key='auth.current_user_id' AND value=json_quote(?1))",
            params![peer, key], |row| row.get(0),
        )?;
        if current {
            Self::enqueue_kt_in_at(conn, peer, key, route, due_at)
        } else {
            Ok(false)
        }
    }

    pub(crate) fn enqueue_inbound_kt(
        &self,
        peer: &str,
        key: &[u8],
        route: KtRoute,
        due_at: i64,
    ) -> Result<(), StorageError> {
        let conn = self.db.connection()?;
        if Self::enqueue_inbound_kt_in(&conn, peer, key, route, due_at)? {
            self.notify_kt_work(route);
        }
        Ok(())
    }

    pub(super) fn enqueue_archived_kt_in(
        conn: &Connection,
        peer: &str,
        pinned: &[u8],
        archived: &[u8],
        route: KtRoute,
        due_at: i64,
    ) -> Result<bool, StorageError> {
        let inserted = conn.execute(
            "INSERT OR IGNORE INTO peer_kt_archived_receives VALUES (?1,?2,?3,?4)",
            params![peer, pinned, archived, route as i64],
        )? == 1;
        if inserted {
            conn.execute(
                "INSERT INTO peer_kt_jobs (account,identity_key,route,archived,due_at)
                 VALUES (?1,?2,?3,1,?4) ON CONFLICT(account,identity_key,route) DO UPDATE SET archived=1",
                params![peer, archived, route as i64, due_at],
            )?;
        }
        Ok(inserted)
    }

    pub(crate) fn enqueue_archived_kt(
        &self,
        peer: &str,
        pinned: &[u8],
        archived: &[u8],
        route: KtRoute,
        due_at: i64,
    ) -> Result<(), StorageError> {
        let mut conn = self.db.connection()?;
        let tx = conn.transaction()?;
        let queued = Self::enqueue_archived_kt_in(&tx, peer, pinned, archived, route, due_at)?;
        tx.commit()?;
        if queued {
            self.notify_kt_work(route);
        }
        Ok(())
    }

    pub(crate) fn has_blocking_kt_job(
        &self,
        peer: &str,
        route: KtRoute,
    ) -> Result<bool, StorageError> {
        const BLOCKING: &str = "SELECT j.account,j.identity_key,j.due_at FROM peer_kt_jobs j
            LEFT JOIN peer_key_transparency k ON k.account=j.account AND k.identity_key=j.identity_key
            WHERE j.account=?1 AND j.archived=0 AND (k.state IS NULL OR k.state='unverified-inbound')";
        let pending: bool = self.db.read_connection()?.query_row(
            &format!("SELECT EXISTS({BLOCKING})"),
            [peer],
            |row| row.get(0),
        )?;
        if pending {
            // An outbound session needs this peer on its selected route. Look
            // up the exact key already queued on another route without popping
            // another bundle. Secret-chat sends only select AnonymousTor.
            let added = self.db.connection()?.execute(
                &format!(
                    "INSERT OR IGNORE INTO peer_kt_jobs (account,identity_key,route,due_at)
                          SELECT account,identity_key,?2,due_at FROM ({BLOCKING})"
                ),
                params![peer, route as i64],
            )?;
            if added > 0 {
                self.notify_kt_work(route);
            }
        }
        Ok(pending)
    }

    pub(crate) fn kt_work(&self, route: KtRoute) -> &tokio::sync::Notify {
        match route {
            KtRoute::Normal => &self.kt_work_normal,
            KtRoute::AnonymousTor => &self.kt_work_tor,
        }
    }

    pub(crate) fn notify_kt_work(&self, route: KtRoute) {
        self.kt_work(route).notify_one();
    }

    pub(crate) fn notify_all_kt_work(&self) {
        self.kt_work_normal.notify_one();
        self.kt_work_tor.notify_one();
    }

    /// Compute the next wakeup duration for the KT verifier on `route` using
    /// the `(route, due_at)` indexes on `peer_kt_jobs` and `peer_kt_heads`.
    /// Returns `idle_fallback` when neither queue has pending rows.
    pub(crate) fn next_kt_wait(
        &self,
        route: KtRoute,
        include_jobs: bool,
        now: i64,
        idle_fallback: std::time::Duration,
    ) -> std::time::Duration {
        let Ok(conn) = self.db.read_connection() else {
            return idle_fallback;
        };
        let route_id = route as i64;
        let next_job: Option<i64> = if include_jobs {
            conn.query_row(
                "SELECT MIN(due_at) FROM peer_kt_jobs WHERE route=?1",
                [route_id],
                |row| row.get(0),
            )
            .ok()
            .flatten()
        } else {
            None
        };
        let next_head: Option<i64> = conn
            .query_row(
                "SELECT MIN(due_at) FROM peer_kt_heads WHERE route=?1 AND checked IS NOT head",
                [route_id],
                |row| row.get(0),
            )
            .ok()
            .flatten();
        let next_due = match (next_job, next_head) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        match next_due {
            Some(due_at) => {
                let secs = (due_at - now).clamp(1, idle_fallback.as_secs() as i64) as u64;
                std::time::Duration::from_secs(secs)
            }
            None => idle_fallback,
        }
    }

    /// A sealed inbox message can commit its identity before the plaintext
    /// classifies the route. After a crash, recover those keys over Tor.
    pub(crate) fn recover_kt_jobs(&self, owner: &str) -> Result<(), StorageError> {
        self.db.connection()?.execute(
            "INSERT OR IGNORE INTO peer_kt_jobs (account,identity_key,route)
             SELECT k.account,k.identity_key,?2 FROM peer_key_transparency k
               JOIN remote_identities r ON r.address=k.account AND r.identity_key=k.identity_key
             WHERE k.state IN ('unverified-inbound','rejected') AND k.account!=?1
             AND NOT EXISTS (SELECT 1 FROM peer_kt_jobs j
                WHERE j.account=k.account AND j.identity_key=k.identity_key)
             AND NOT EXISTS (SELECT 1 FROM pending_identity_changes p WHERE p.peer_user_id=k.account)",
            params![owner, KtRoute::AnonymousTor as i64],
        )?;
        Ok(())
    }

    pub(crate) fn due_kt_jobs(&self, route: KtRoute, now: i64) -> Result<Vec<KtJob>, StorageError> {
        let conn = self.db.read_connection()?;
        let mut query = conn.prepare(
            "SELECT account,identity_key,attempts,archived FROM peer_kt_jobs
             WHERE route=?1 AND due_at<=?2 ORDER BY due_at,rowid LIMIT 8",
        )?;
        Ok(query
            .query_map(params![route as i64, now], |row| {
                Ok(KtJob {
                    peer: row.get(0)?,
                    key: row.get(1)?,
                    route,
                    attempts: row.get(2)?,
                    archived: row.get(3)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?)
    }

    pub(crate) fn delay_kt_job(&self, job: &KtJob, now: i64) -> Result<(), StorageError> {
        let attempts = job.attempts.saturating_add(1).min(8);
        let delay = (2_i64 << attempts).min(300);
        self.db.connection()?.execute(
            "UPDATE peer_kt_jobs SET attempts=?4,due_at=?5
             WHERE account=?1 AND identity_key=?2 AND route=?3",
            params![job.peer, job.key, job.route as i64, attempts, now + delay],
        )?;
        Ok(())
    }

    pub(crate) fn complete_kt_job(
        &self,
        owner: &str,
        job: &KtJob,
        verdict: KtVerdict,
    ) -> Result<KtUpdate, StorageError> {
        let mut conn = self.db.connection()?;
        let tx = conn.transaction()?;
        let valid: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM peer_kt_jobs WHERE account=?1 AND identity_key=?2 AND route=?3)
             AND EXISTS(SELECT 1 FROM settings WHERE key='auth.current_user_id' AND value=?4)",
            params![job.peer, job.key, job.route as i64, serde_json::to_string(owner)
                .map_err(|e| StorageError::InvalidData(e.to_string()))?],
            |row| row.get(0),
        )?;
        if !valid {
            return Ok(KtUpdate::Stale);
        }
        let stored: Option<Vec<u8>> = tx
            .query_row(
                "SELECT identity_key FROM remote_identities WHERE address=?1",
                [&job.peer],
                |row| row.get(0),
            )
            .optional()?;
        let already_changed: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM pending_identity_changes WHERE peer_user_id=?1)",
            [&job.peer],
            |row| row.get(0),
        )?;
        let set_state = |key: &[u8], state: &str| -> Result<(), StorageError> {
            tx.execute(
                "INSERT INTO peer_key_transparency VALUES (?1,?2,?3)
                 ON CONFLICT(account,identity_key) DO UPDATE SET state=excluded.state",
                params![job.peer, key, state],
            )?;
            Ok(())
        };
        let verified_key = match &verdict {
            KtVerdict::Verified => Some(job.key.as_slice()),
            KtVerdict::Mismatch(actual) => Some(actual.as_slice()),
            KtVerdict::NotInLog => None,
        };
        let mut update = if already_changed {
            KtUpdate::Stale
        } else if let Some(verified) = verified_key {
            set_state(verified, "verified")?;
            if verified != job.key && !job.archived {
                set_state(&job.key, "rejected")?;
            }
            if stored.as_deref().is_some_and(|old| old != verified) {
                tx.execute(
                    "INSERT INTO pending_identity_changes
                     (peer_user_id,new_identity_key,source,device_id,first_seen_at)
                     VALUES (?1,?2,?3,0,?4)",
                    params![
                        job.peer,
                        verified,
                        crate::error::IdentityChangeSource::ServerClaimed.as_db_str(),
                        chrono::Utc::now().to_rfc3339()
                    ],
                )?;
                KtUpdate::Changed
            } else if verified == job.key {
                KtUpdate::Ready
            } else if job.archived {
                KtUpdate::Stale
            } else {
                KtUpdate::Refused
            }
        } else {
            // KT Search's NotFound is unsigned. Keep the existing trust
            // decision and the durable job, including for grandfathered pins.
            tx.execute(
                "UPDATE peer_kt_jobs SET attempts=8,due_at=?4
                 WHERE account=?1 AND identity_key=?2 AND route=?3",
                params![
                    job.peer,
                    job.key,
                    job.route as i64,
                    chrono::Utc::now().timestamp() + 300
                ],
            )?;
            tx.commit()?;
            return Ok(KtUpdate::Stale);
        };
        if already_changed || update == KtUpdate::Changed {
            tx.execute("DELETE FROM peer_kt_jobs WHERE account=?1", [&job.peer])?;
        } else {
            tx.execute(
                "DELETE FROM peer_kt_jobs WHERE account=?1 AND identity_key=?2",
                params![job.peer, job.key],
            )?;
        }
        if !already_changed && update == KtUpdate::Refused && stored.as_deref() == verified_key {
            // The offered bundle was wrong. A job for the genuine stored identity
            // can now wake its own callers without re-querying.
            tx.execute(
                "DELETE FROM peer_kt_jobs WHERE account=?1 AND identity_key=?2",
                params![job.peer, verified_key],
            )?;
            update = KtUpdate::Ready;
        }
        tx.commit()?;
        Ok(update)
    }

    #[cfg(test)]
    pub(crate) fn mark_peer_verified(&self, peer: &str, key: &[u8]) -> Result<(), StorageError> {
        self.db.connection()?.execute(
            "INSERT INTO peer_key_transparency VALUES (?1,?2,'verified')
             ON CONFLICT(account,identity_key) DO UPDATE SET state='verified'",
            params![peer, key],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod receive_schedule_tests {
    use super::*;

    #[test]
    fn a_received_group_identity_is_due_independently_of_delivery() {
        let channel = crate::domain::ChannelId::new();
        let now = chrono::Utc::now().timestamp();
        let due = receive_key_due_at(Some(channel.as_bytes()), |_| false);
        assert!((now + 300..=now + 901).contains(&due));
        assert_eq!(
            receive_key_due_at(Some(channel.as_bytes()), |id| *id == channel),
            0
        );
        assert_eq!(receive_key_due_at(None, |_| false), 0);
    }

    #[tokio::test]
    async fn next_kt_wait_returns_idle_fallback_and_peer_head_wakes_route_notify() {
        use crate::storage::Database;
        use std::sync::Arc;
        use std::time::Duration;

        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Database::open(&dir.path().join("kt-wait.db"), "fixture").unwrap());
        db.run_migrations().unwrap();
        let store = KeyStore::new(db);
        let idle = Duration::from_secs(60);
        let now = 1_000_000i64;

        assert_eq!(store.next_kt_wait(KtRoute::Normal, true, now, idle), idle);

        // Recording a contact head notifies the matching route immediately and
        // bounds next_kt_wait to its due time.
        store
            .record_peer_kt_head("peer-1", KtRoute::Normal, b"head-bytes", now + 15)
            .unwrap();
        tokio::time::timeout(
            Duration::from_millis(200),
            store.kt_work(KtRoute::Normal).notified(),
        )
        .await
        .expect("record_peer_kt_head must wake the route's KT worker");
        assert_eq!(
            store.next_kt_wait(KtRoute::Normal, true, now, idle),
            Duration::from_secs(15)
        );
        assert_eq!(
            store.next_kt_wait(KtRoute::AnonymousTor, true, now, idle),
            idle
        );
    }
}
