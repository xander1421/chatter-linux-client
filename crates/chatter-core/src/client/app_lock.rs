//! App lock facade and the one full local wipe. Logic lives in
//! `services::app_lock` (PIN, timeout, backoff) and `storage::local_wipe`.

use std::collections::HashMap;
use std::sync::{Arc, Weak};

use super::*;
use crate::error::StorageError;
use crate::services::app_lock::{AppLock, AppLockError, AppLockSettings, LockTimeout, UnlockAttempt};

/// Raw OS foreground/focus visibility per `ChatterClient` (keyed by its unique
/// `Arc<AppLock>` allocation, defaulting to `true` before the first platform
/// lifecycle report). Effective `chat_state.app_visible` is
/// `raw_foreground && !app_lock.is_locked()`.
static RAW_APP_FOREGROUND: std::sync::LazyLock<
    parking_lot::Mutex<HashMap<usize, (Weak<AppLock>, bool)>>,
> = std::sync::LazyLock::new(|| parking_lot::Mutex::new(HashMap::new()));

/// What the lock screen does after an attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppUnlock {
    Unlocked,
    /// Wrong PIN; `retry_after_secs` is non-zero when a backoff started.
    Wrong {
        retry_after_secs: u64,
    },
    /// Inside a backoff; nothing was checked.
    Throttled {
        retry_after_secs: u64,
    },
    /// The duress PIN: local data is gone. The platform relaunches into the
    /// fresh-install screen.
    Wiped,
}

impl ChatterClient {
    pub(super) fn set_raw_app_foreground(&self, visible: bool) -> bool {
        let key = Arc::as_ptr(&self.services.app_lock) as usize;
        let weak = Arc::downgrade(&self.services.app_lock);
        let mut map = RAW_APP_FOREGROUND.lock();
        map.retain(|_, (entry, _)| entry.strong_count() > 0);
        let previous = map
            .get(&key)
            .filter(|(entry, _)| Weak::ptr_eq(entry, &weak))
            .map_or(true, |(_, v)| *v);
        map.insert(key, (weak, visible));
        previous
    }

    pub(super) fn is_raw_app_foreground(&self) -> bool {
        let key = Arc::as_ptr(&self.services.app_lock) as usize;
        let weak = Arc::downgrade(&self.services.app_lock);
        let map = RAW_APP_FOREGROUND.lock();
        map.get(&key)
            .filter(|(entry, _)| Weak::ptr_eq(entry, &weak))
            .map_or(true, |(_, v)| *v)
    }

    pub fn app_lock_settings(&self) -> Result<AppLockSettings, StorageError> {
        self.services.app_lock.settings()
    }

    /// Whether the lock screen must cover the app now.
    pub fn app_lock_is_locked(&self) -> bool {
        let locked = self.services.app_lock.is_locked();
        if locked {
            self.chat_state().set_app_visible(false);
        }
        locked
    }

    pub fn lock_app_now(&self) {
        self.services.app_lock.lock_now();
        if self.services.app_lock.is_locked() {
            self.chat_state().set_app_visible(false);
        }
    }

    /// Turn the lock on, or change its PIN (`current` required then).
    pub async fn enable_app_lock(
        &self,
        current: Option<String>,
        pin: String,
        confirm: String,
        timeout: LockTimeout,
    ) -> Result<(), AppLockError> {
        let lock = self.services.app_lock.clone();
        blocking(move || lock.enable(current.as_deref(), &pin, &confirm, timeout)).await
    }

    pub async fn disable_app_lock(&self, current: String) -> Result<(), AppLockError> {
        let lock = self.services.app_lock.clone();
        blocking(move || lock.disable(&current)).await
    }

    pub fn set_app_lock_timeout(&self, timeout: LockTimeout) -> Result<(), AppLockError> {
        self.services.app_lock.set_timeout(timeout)
    }

    /// Set the duress PIN. It must differ from the lock PIN and from the
    /// account (SVR/registration) PIN; the latter is checked against this
    /// device's local PIN fingerprint, so it is enforced only where that
    /// fingerprint exists (a device that has proven the PIN once).
    pub async fn set_duress_pin(
        &self,
        current: String,
        duress: String,
        confirm: String,
    ) -> Result<(), AppLockError> {
        let lock = self.services.app_lock.clone();
        let link = self.link_device().clone();
        blocking(move || {
            lock.set_duress_pin(&current, &duress, &confirm, |candidate| {
                link.verify_pin(candidate)
                    != crate::services::link_device_service::PinVerification::Match
            })
        })
        .await
    }

    pub async fn clear_duress_pin(&self, current: String) -> Result<(), AppLockError> {
        let lock = self.services.app_lock.clone();
        blocking(move || lock.clear_duress_pin(&current)).await
    }

    /// One attempt from the lock screen. The duress PIN runs the full local
    /// wipe before this returns; until then the caller shows the same
    /// "checking" state as for any attempt.
    pub async fn unlock_app(self: &Arc<Self>, pin: String) -> Result<AppUnlock, AppLockError> {
        let lock = self.services.app_lock.clone();
        let attempt = blocking(move || lock.attempt_unlock(&pin)).await?;
        Ok(match attempt {
            UnlockAttempt::Unlocked => {
                if self.is_raw_app_foreground() && !self.services.app_lock.is_locked() {
                    let was_visible = self.chat_state().set_app_visible(true);
                    if !was_visible {
                        let presence = Arc::clone(self);
                        tokio::spawn(async move { presence.record_presence_activity().await });
                        let active = self.chat_state().active_conversation();
                        if active.is_active() {
                            let client = Arc::clone(self);
                            tokio::spawn(async move {
                                if let Err(e) = client.conversation(active).mark_as_read().await {
                                    tracing::debug!(error = %e, "mark-read on unlock failed");
                                }
                            });
                        }
                    }
                }
                AppUnlock::Unlocked
            }
            UnlockAttempt::Wrong { retry_after } => AppUnlock::Wrong {
                retry_after_secs: retry_after.map_or(0, |d| d.as_secs().max(1)),
            },
            UnlockAttempt::Throttled { retry_after } => AppUnlock::Throttled {
                retry_after_secs: retry_after.as_secs().max(1),
            },
            UnlockAttempt::Duress => {
                if let Err(error) = self.full_local_wipe().await {
                    // The keys go first, so a later step failing still leaves
                    // the data unreadable. Relaunch regardless.
                    tracing::error!(%error, "full local wipe finished with an error");
                }
                AppUnlock::Wiped
            }
        })
    }

    /// Destroy everything this install holds locally: keys first, then the
    /// mesh, then every row and file (`storage::local_wipe` lists the
    /// stores). The account stays on the server. The process must relaunch
    /// afterwards; this client is unusable.
    ///
    /// The single full wipe: the duress PIN is its caller.
    pub async fn full_local_wipe(&self) -> Result<(), StorageError> {
        // Nothing may write back: stop every session task first. No offline
        // presence is published (no network round trip before the wipe).
        {
            let _lifecycle = self.auth_lifecycle_lock.lock().await;
            self.auth_state().invalidate_session();
            self.shutdown_session(self.auth_state().get().session_revision, false)
                .await;
        }
        self.clear_composer_session();
        let directories = self.directories().clone();
        let database = self.services.database.clone();

        let mut result = crate::storage::local_wipe::destroy_keys(&directories);
        #[cfg(feature = "mesh")]
        if let Err(error) = self.mesh().panic_wipe() {
            tracing::error!(%error, "mesh panic wipe failed during the full wipe");
            result = result.and(Err(StorageError::InvalidData(format!(
                "mesh wipe: {error}"
            ))));
        }
        let rows_and_files = tokio::task::spawn_blocking(move || {
            crate::storage::local_wipe::wipe_rows_and_files(&database, &directories)
        })
        .await
        .map_err(|e| StorageError::InvalidData(format!("wipe task: {e}")))?;
        result = result.and(rows_and_files);
        tracing::warn!("full local wipe done");
        result
    }
}

/// Argon2id (128 MiB, ~0.5 s) off the async workers.
async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, AppLockError> + Send + 'static,
) -> Result<T, AppLockError> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| AppLockError::Kdf(format!("app lock task: {e}")))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::ids::{ChannelId, UserId};
    use crate::domain::message::{ConversationType, Message};
    use crate::state::ActiveConversation;

    #[tokio::test]
    async fn app_lock_gates_chat_visibility_presence_and_mark_read() {
        let dir = tempfile::tempdir().unwrap();
        let client = ChatterClient::builder()
            .server_url("https://localhost:1")
            .data_dir(dir.path().to_str().unwrap())
            .build()
            .unwrap();

        // Enable app lock with Immediate timeout.
        client
            .enable_app_lock(
                None,
                "123456".into(),
                "123456".into(),
                LockTimeout::Immediate,
            )
            .await
            .unwrap();

        // Open an active channel containing an unread message.
        let channel = ChannelId::new();
        let peer = UserId::new();
        let mut msg = Message::new_text(
            channel,
            ConversationType::Channel,
            Some(peer),
            "secret unread".into(),
            100,
        );
        msg.is_read = false;
        client.messages().message_repo.insert(&msg).unwrap();
        client
            .chat_state()
            .set_active_conversation(ActiveConversation::Channel(channel));
        client.set_app_visible(true);
        assert!(client.is_app_visible());

        // 1. Locking while foreground immediately hides effective chat visibility.
        client.lock_app_now();
        assert!(client.app_lock_is_locked());
        assert!(
            !client.is_app_visible(),
            "lock_app_now must set chat_state.app_visible = false"
        );

        // 2. Background -> foreground while locked must keep app_visible = false
        //    and MUST NOT mark the active conversation read.
        client.set_app_visible(false);
        client.set_app_visible(true);
        tokio::task::yield_now().await;
        assert!(
            !client.is_app_visible(),
            "returning to foreground while locked must keep chat_state.app_visible = false"
        );
        assert!(
            !client
                .messages()
                .message_repo
                .get(&msg.id)
                .unwrap()
                .unwrap()
                .is_read,
            "unread message must not be marked read while locked"
        );

        // 3. Unlocking while in foreground restores chat_state.app_visible = true
        //    and triggers catch-up mark_as_read.
        let outcome = client.unlock_app("123456".into()).await.unwrap();
        assert_eq!(outcome, AppUnlock::Unlocked);
        assert!(
            client.is_app_visible(),
            "unlocking in foreground must restore chat_state.app_visible = true"
        );
        // Wait briefly for the spawned mark_as_read catch-up task.
        for _ in 0..40 {
            if client
                .messages()
                .message_repo
                .get(&msg.id)
                .unwrap()
                .unwrap()
                .is_read
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            client
                .messages()
                .message_repo
                .get(&msg.id)
                .unwrap()
                .unwrap()
                .is_read,
            "unlocking in foreground must catch up mark_as_read for active conversation"
        );

        // 4. Locking + backgrounding -> unlocking while backgrounded must NOT set app_visible = true
        //    or mark another unread message read.
        let mut msg2 = Message::new_text(
            channel,
            ConversationType::Channel,
            Some(peer),
            "second unread".into(),
            200,
        );
        msg2.is_read = false;
        client.messages().message_repo.insert(&msg2).unwrap();
        client.set_app_visible(false);
        assert!(client.app_lock_is_locked());
        assert!(!client.is_app_visible());
        let outcome = client.unlock_app("123456".into()).await.unwrap();
        assert_eq!(outcome, AppUnlock::Unlocked);
        tokio::task::yield_now().await;
        assert!(
            !client.is_app_visible(),
            "unlocking while not in foreground must keep chat_state.app_visible = false"
        );
        assert!(
            !client
                .messages()
                .message_repo
                .get(&msg2.id)
                .unwrap()
                .unwrap()
                .is_read,
            "unlocking while backgrounded must not mark unread messages read"
        );
    }
}
