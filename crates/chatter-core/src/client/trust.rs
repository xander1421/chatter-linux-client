use super::*;

/// Consecutive failed own-identity checks before the user is told the log
/// history is unverified.
const OWNER_FAILURE_ALERT: u32 = 3;

/// Persist the failure streak of the own-identity monitor and return its new
/// length. The streak survives restarts: a process killed every few minutes
/// (Android) would otherwise never reach the alert.
fn record_owner_check(
    settings: &crate::storage::repositories::SettingsRepository,
    label: &str,
    ok: bool,
) -> Result<u32, crate::error::StorageError> {
    let key = format!("kt.owner_monitor.failures.{label}");
    if ok {
        settings.delete(&key)?;
        return Ok(0);
    }
    let streak = settings.get::<u32>(&key)?.unwrap_or(0).saturating_add(1);
    settings.set(&key, &streak)?;
    Ok(streak)
}

impl ChatterClient {
    /// The account-wide transparency warning, if any. A block recorded from
    /// our own devices' shared heads clears only after consistent checks on
    /// the route that raised it (`storage::peer_kt_heads`).
    pub fn own_identity_warning(
        &self,
    ) -> Result<Option<OwnIdentityWarning>, crate::error::ServiceError> {
        let Some(owner) = self.auth_snapshot().current_user_id else {
            return Ok(None);
        };
        let owner = owner.to_string();
        let own_block = self
            .signal()
            .key_store
            .peer_kt_block(&owner)
            .map_err(crate::error::ServiceError::Storage)?;
        if own_block.is_some() {
            return Ok(Some(OwnIdentityWarning {
                title: chatter_i18n::tr("Your account’s key directory looks inconsistent."),
                detail: chatter_i18n::tr("Your other devices may be seeing different keys."),
                action: Some(chatter_i18n::tr("View your safety number")),
            }));
        }
        if crate::services::signal::kt_anchor::own_mismatch(
            &self.signal().settings_repo,
            owner.as_bytes(),
        )? {
            return Ok(Some(OwnIdentityWarning {
                title: chatter_i18n::tr(
                    "Your account’s identity key changed in the transparency log",
                ),
                detail: chatter_i18n::tr(
                    "An unexpected key was published for your account. Check your safety number with your contacts.",
                ),
                action: None,
            }));
        }
        // Warn-only: checks for some contacts went unanswered for a day while
        // identified requests verified. Sends are not blocked.
        if self
            .signal()
            .key_store
            .kt_suspect_exists()
            .map_err(crate::error::ServiceError::Storage)?
        {
            return Ok(Some(OwnIdentityWarning {
                title: chatter_i18n::tr("Key directory checks for some contacts keep failing."),
                detail: chatter_i18n::tr(
                    "Your messages still send. Compare safety numbers with your contacts before you trust a new key.",
                ),
                action: Some(chatter_i18n::tr("View your safety number")),
            }));
        }
        Ok(None)
    }

    pub(super) fn spawn_own_identity_monitor(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        use crate::error::ServiceError;
        use crate::network::grpc::client_pool::TransportMode;
        use crate::services::signal::kt_anchor;
        use std::time::Duration;

        let client = self.clone();
        let session = self.auth_snapshot();
        tokio::spawn(async move {
            let Some(user_id) = session.current_user_id else {
                return;
            };
            let label = user_id.to_string();
            let mut streams = crate::network::connection::subscribe_streams_active();
            let mut last_mismatch = None;
            let mut alerted = false;
            while client.session_revision() == session.session_revision {
                if !crate::network::connection::await_foreground(&mut streams).await {
                    return;
                }
                let check = async {
                    let expected = client.signal().get_identity_public_key().await?;
                    let pool = &client.services.grpc_pool;
                    let deadline = match pool.transport_mode() {
                        TransportMode::Direct => kt_anchor::PIN_RPC_DEADLINE,
                        TransportMode::Onion => kt_anchor::TOR_RPC_DEADLINE,
                    };
                    // The label names our account. Use the account's transport,
                    // which keeps it off the isolated anonymous circuit.
                    let mut auth = pool.auth_client();
                    Ok::<_, ServiceError>(
                        kt_anchor::monitor_own(
                            auth.key_transparency_client(),
                            &client.signal().settings_repo,
                            &label,
                            &expected,
                            deadline,
                        )
                        .await?,
                    )
                };
                let result = check.await;
                if client.session_revision() != session.session_revision {
                    return;
                }
                let delay = match result {
                    Ok(mismatch) => {
                        alerted = false;
                        if let Err(error) =
                            record_owner_check(&client.signal().settings_repo, &label, true)
                        {
                            tracing::warn!(%error, "Could not clear the transparency failure streak");
                        }
                        if last_mismatch != Some(mismatch) {
                            last_mismatch = Some(mismatch);
                            client
                                .event_bus()
                                .emit_domain(DomainEvent::OwnIdentityChanged { user_id });
                        }
                        Duration::from_secs(60 * 60)
                    }
                    Err(error) => {
                        // A settings failure alerts too: the streak can no
                        // longer be counted, so the history is not vouched for.
                        let consecutive_failures =
                            record_owner_check(&client.signal().settings_repo, &label, false)
                                .unwrap_or(u32::MAX);
                        tracing::warn!(%error, consecutive_failures, "Own identity transparency check failed");
                        if consecutive_failures >= OWNER_FAILURE_ALERT && !alerted {
                            alerted = true;
                            client
                                .event_bus()
                                .emit_domain(DomainEvent::KeyTransparencyHistoryUnverified);
                        }
                        Duration::from_secs(5 * 60)
                    }
                };
                tokio::time::sleep(delay).await;
            }
        })
    }

    // ── Safety number verification ────────────────────────────────────

    /// Get the safety number for a peer (60-digit numeric fingerprint).
    ///
    /// Both users see the same number when their identity keys match.
    /// Returns a formatted string with 12 groups of 5 digits.
    pub async fn get_safety_number(
        &self,
        peer_user_id: &crate::domain::ids::UserId,
    ) -> Result<String, ClientError> {
        let local_user_id = self
            .services
            .auth_state
            .get()
            .current_user_id
            .as_ref()
            .ok_or_else(|| ClientError::Validation(chatter_i18n::tr("Not logged in").into()))?
            .to_string();

        let safety_number = self
            .services
            .signal_service
            .generate_safety_number(&local_user_id, &peer_user_id.to_string())
            .await
            .map_err(|e| ClientError::Validation(e.to_string()))?;

        Ok(safety_number)
    }

    /// Check if a peer has been marked as verified.
    pub fn is_peer_verified(
        &self,
        peer_user_id: &crate::domain::ids::UserId,
    ) -> Result<bool, ClientError> {
        self.services
            .signal_service
            .is_peer_verified(&peer_user_id.to_string())
            .map_err(|e| ClientError::Validation(e.to_string()))
    }

    fn verification_owner(&self, revision: u64) -> Result<crate::domain::ids::UserId, ClientError> {
        let session = self.auth_snapshot();
        if let (Some(owner), Some(device)) = (session.current_user_id, session.device_id)
            && session.session_revision == revision
            && self.is_logged_in()
            && self.current_user() == Some((owner, device))
        {
            return Ok(owner);
        }
        Err(ClientError::Validation(
            "Verification session changed".into(),
        ))
    }

    /// Verify the safety number shown to the user, conditional on the same peer key
    /// still being pinned when the verification is written.
    pub async fn verify_peer_safety_number(
        &self,
        peer_user_id: &crate::domain::ids::UserId,
        revision: u64,
        expected_safety_number: &str,
    ) -> Result<(), ClientError> {
        use crate::crypto::signal::SessionManager;
        use libsignal_protocol::IdentityKey;

        let _guard = self.auth_lifecycle_lock.lock().await;
        let local = self.verification_owner(revision)?;
        let changed = || ClientError::Validation("Peer safety number changed".into());
        let peer = peer_user_id.to_string();
        let key = self
            .signal()
            .get_peer_identity(&peer)
            .map_err(|error| ClientError::Validation(error.to_string()))?
            .ok_or_else(changed)?;
        let local_key = self
            .signal()
            .get_identity_public_key()
            .await
            .map_err(|error| ClientError::Validation(error.to_string()))?;
        let decode = |bytes: &[u8]| {
            IdentityKey::decode(bytes)
                .map_err(|_| ClientError::Validation("Invalid identity key".into()))
        };
        let safety_number = SessionManager::generate_fingerprint(
            &local.to_string(),
            &decode(&local_key)?,
            &peer,
            &decode(&key)?,
        )
        .map_err(|error| ClientError::Validation(error.to_string()))?;
        if safety_number != expected_safety_number {
            return Err(changed());
        }
        self.verification_owner(revision)?;
        // Check the pin and the same trust gates as outbound Signal traffic
        // in the write itself. A key change can race the fingerprint calculation.
        let db_error = |_| ClientError::Validation("Could not save peer verification".into());
        let conn = self.services.database.connection().map_err(|_| {
            ClientError::Validation("Could not open peer verification store".into())
        })?;
        let written = conn.execute(
            "INSERT INTO peer_verification (peer_user_id, safety_number, is_verified, verified_at)
             SELECT ?1, ?2, 1, ?3
             WHERE EXISTS (SELECT 1 FROM remote_identities WHERE address = ?1 AND identity_key = ?4)
               AND NOT EXISTS (SELECT 1 FROM pending_identity_changes WHERE peer_user_id = ?1)
               AND NOT EXISTS (SELECT 1 FROM peer_kt_split_views
                               WHERE account = ?1 AND kind IN ('split', 'unverified'))
               AND EXISTS (SELECT 1 FROM peer_key_transparency
                           WHERE account = ?1 AND identity_key = ?4 AND state IN ('verified', 'legacy'))
             ON CONFLICT(peer_user_id) DO UPDATE SET safety_number = excluded.safety_number,
                 is_verified = excluded.is_verified, verified_at = excluded.verified_at",
            rusqlite::params![peer, expected_safety_number, chrono::Utc::now().to_rfc3339(), key],
        ).map_err(db_error)?;
        if written == 0 {
            return Err(changed());
        }
        Ok(())
    }

    /// Remove verification only in the session that displayed the number.
    pub async fn mark_peer_unverified(
        &self,
        peer_user_id: &crate::domain::ids::UserId,
        revision: u64,
    ) -> Result<(), ClientError> {
        let _guard = self.auth_lifecycle_lock.lock().await;
        self.verification_owner(revision)?;
        self.signal()
            .key_store
            .unverify_peer(&peer_user_id.to_string())
            .map_err(|error| ClientError::Validation(error.to_string()))
    }

    /// Whether this peer has an identity change waiting on the user's decision,
    /// and whether the peer was cryptographically attributed when it surfaced.
    ///
    /// `Some(attributed)` means the conversation is wedged in both directions.
    /// `attributed == false` means the peer id came from server-supplied
    /// envelope metadata and nothing proved it — the UI MUST NOT present that
    /// as "X's safety number changed" (see
    /// [`crate::error::IdentityChangeSource`]).
    ///
    /// The key itself deliberately does not leave core. The UI has no use for
    /// it, and keeping it here is what lets `accept_peer_identity_change` below
    /// take no key argument at all.
    pub fn pending_identity_change(
        &self,
        peer_user_id: &crate::domain::ids::UserId,
    ) -> Result<Option<bool>, ClientError> {
        self.services
            .signal_service
            .pending_identity_change(&peer_user_id.to_string())
            .map(|opt| opt.map(|(_key, source)| source.is_authenticated()))
            .map_err(|e| ClientError::Validation(e.to_string()))
    }

    /// The prompt to put in front of the user for a parked identity change, or
    /// `None` when the conversation is fine.
    ///
    /// The wording lives here, not in `chatter-ui`, because the choice it makes
    /// is a security claim and not a style one: whether the peer may be NAMED.
    /// The display name is resolved here too, and only READ when the change was
    /// cryptographically attributed — an unattributed one stays anonymous,
    /// because the only thing that tied that name to this key was the server.
    pub fn identity_change_prompt(
        &self,
        peer_user_id: &crate::domain::ids::UserId,
    ) -> Result<Option<IdentityChangePrompt>, ClientError> {
        if let Some(attributed) = self.pending_identity_change(peer_user_id)? {
            return Ok(Some(IdentityChangePrompt::new(
                attributed,
                &self.display_name(peer_user_id),
            )));
        }
        use crate::storage::peer_kt_heads::KtBlock;
        let block = self
            .services
            .signal_service
            .key_store
            .peer_kt_block(&peer_user_id.to_string())
            .map_err(|e| ClientError::Validation(e.to_string()))?;
        Ok(block.map(|block| match block {
            KtBlock::Split => IdentityChangePrompt::split_view(),
            KtBlock::Unverified => IdentityChangePrompt::unverified_view(),
        }))
    }

    /// Accept the peer's new identity key, unwedging the conversation in both
    /// directions. Returns the number of stale sessions dropped.
    ///
    /// **A trust decision. Only ever call this from an explicit user action** —
    /// a reinstall and an active MITM are indistinguishable from here.
    ///
    /// Takes no key: it reads the parked one, so the UI cannot accept a key the
    /// user was never shown, and a server that swaps a fresh key in behind the
    /// prompt still gets refused by
    /// [`crate::services::SignalService::accept_peer_identity_change`]'s own
    /// match check. Errors with `Validation` when nothing is pending, because
    /// an accept with no prompt behind it is a bug, not a no-op.
    pub fn accept_peer_identity_change(
        &self,
        peer_user_id: &crate::domain::ids::UserId,
    ) -> Result<u32, ClientError> {
        let pending = self
            .services
            .signal_service
            .pending_identity_change(&peer_user_id.to_string())
            .map_err(|e| ClientError::Validation(e.to_string()))?;
        // The prompt shows a key change before a split view, so each accept
        // answers the prompt the user is looking at.
        let Some((new_identity_key, _source)) = pending else {
            let cleared = self
                .services
                .signal_service
                .key_store
                .accept_peer_kt_block(&peer_user_id.to_string())
                .map_err(|e| ClientError::Validation(e.to_string()))?;
            if !cleared {
                return Err(ClientError::Validation(
                    chatter_i18n::tr("no identity change is pending for this peer").into(),
                ));
            }
            tracing::warn!(peer = %peer_user_id, "ACCEPTED a conversation blocked by a key transparency check");
            self.event_bus()
                .emit_domain(crate::events::DomainEvent::PeerKeyVerificationUpdated {
                    peer_user_id: *peer_user_id,
                });
            return Ok(0);
        };

        let dropped = self
            .services
            .signal_service
            .accept_peer_identity_change(
                peer_user_id,
                &new_identity_key,
                &self.services.channel_repo,
            )
            .map_err(|e| ClientError::Validation(e.to_string()))?;
        self.event_bus()
            .emit_domain(crate::events::DomainEvent::PeerKeyVerificationUpdated {
                peer_user_id: *peer_user_id,
            });
        Ok(dropped)
    }

    /// Compute the local Signal identity fingerprint (displayed in settings /
    /// safety-number flows).
    pub async fn my_identity_fingerprint(&self) -> Result<String, crate::error::ServiceError> {
        self.signal().get_identity_fingerprint().await
    }
}

#[cfg(test)]
mod owner_monitor_tests {
    use super::{OWNER_FAILURE_ALERT, record_owner_check};
    use crate::storage::{Database, repositories::SettingsRepository};
    use std::sync::Arc;

    #[test]
    fn failure_streak_survives_a_restart_and_resets_on_success() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("trust.db");
        let open = || {
            let db = Database::open(&path, "trust tests").unwrap();
            db.run_migrations().unwrap();
            SettingsRepository::new(Arc::new(db))
        };
        {
            let settings = open();
            assert_eq!(record_owner_check(&settings, "owner", false).unwrap(), 1);
            assert_eq!(record_owner_check(&settings, "owner", false).unwrap(), 2);
        }
        // A fresh process continues the streak and reaches the alert.
        let settings = open();
        assert_eq!(
            record_owner_check(&settings, "owner", false).unwrap(),
            OWNER_FAILURE_ALERT
        );
        assert_eq!(record_owner_check(&settings, "other", false).unwrap(), 1);
        assert_eq!(record_owner_check(&settings, "owner", true).unwrap(), 0);
        assert_eq!(record_owner_check(&settings, "owner", false).unwrap(), 1);
    }
}
