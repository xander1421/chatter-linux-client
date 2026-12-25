use super::{AnonDmError, AnonDmService};
use crate::domain::anon_dm::AnonDmStatus;

impl AnonDmService {
    /// Our profile key, when the visibility setting shares it with anon
    /// peers (`profile_visibility::anon_shareable_profile_key`).
    pub(crate) fn get_my_profile_key(&self) -> Option<[u8; 32]> {
        crate::services::profile_visibility::anon_shareable_profile_key(&self.settings_repo)
    }

    /// Get our display name from settings.
    pub fn get_my_display_name(&self) -> Option<String> {
        use crate::storage::repositories::settings_keys;
        self.settings_repo
            .get_string(settings_keys::DISPLAY_NAME)
            .ok()
            .flatten()
    }

    /// Get the current user's avatar bytes (if set).
    ///
    /// This is the raw avatar image data stored locally during registration.
    /// Used by UI to display the user's own avatar in the sidebar.
    pub fn get_user_avatar(&self) -> Option<Vec<u8>> {
        use crate::storage::repositories::settings_keys;
        self.settings_repo
            .get_bytes(settings_keys::AVATAR)
            .ok()
            .flatten()
    }

    /// The secret-chat attachment service: every transfer over Tor.
    fn secret_attachments(&self) -> crate::services::AttachmentService {
        crate::services::AttachmentService::new(
            self.attachment_repo.clone(),
            self.grpc_pool.clone(),
        )
        .for_secret_chat()
    }

    /// Our avatar as a pointer to an encrypted upload, sent only alongside a
    /// shared profile key (see [`crate::services::secret_avatar`]).
    pub(crate) async fn my_avatar_pointer(
        &self,
    ) -> Option<chatter_proto::content_v1::AttachmentPointer> {
        let avatar = self.get_user_avatar()?;
        crate::services::secret_avatar::pointer_for(
            &self.settings_repo,
            &self.secret_attachments(),
            &avatar,
        )
        .await
    }

    /// Our avatar's pointer for a secret-chat request, which must not wait on
    /// an upload: a first upload over Tor can take a new hidden-service
    /// circuit and fail after ~10 s (RC108 O3). The cached pointer when this
    /// avatar was uploaded before; otherwise `None`, and the upload runs in
    /// the background so the profile update sent once the peer accepts
    /// (`send_profile_update`) finds it cached.
    pub(crate) fn my_avatar_pointer_without_upload(
        &self,
    ) -> Option<chatter_proto::content_v1::AttachmentPointer> {
        let avatar = self.get_user_avatar()?;
        let cached = crate::services::secret_avatar::cached_pointer(&self.settings_repo, &avatar);
        if cached.is_none() && tokio::runtime::Handle::try_current().is_ok() {
            let (settings, attachments) = (self.settings_repo.clone(), self.secret_attachments());
            tokio::spawn(async move {
                crate::services::secret_avatar::pointer_for(&settings, &attachments, &avatar).await;
            });
        }
        cached
    }

    /// Our avatar's pointer for a secret-chat acceptance, without uploading:
    /// the cached pointer of an earlier upload, and whether an avatar is
    /// owed (we have one that was never uploaded), so the profile update
    /// after acceptance must carry it (RC108 O3, responder side).
    pub(crate) fn my_uploaded_avatar_pointer(
        &self,
    ) -> (Option<chatter_proto::content_v1::AttachmentPointer>, bool) {
        let Some(avatar) = self.get_user_avatar() else {
            return (None, false);
        };
        let cached = crate::services::secret_avatar::cached_pointer(&self.settings_repo, &avatar);
        let owed = cached.is_none();
        (cached, owed)
    }

    /// The avatar a peer's pointer names; `current` is what we hold for them.
    /// `Err` when the fetch failed (worth retrying, see
    /// [`Self::refresh_peer_avatar`]).
    pub(crate) async fn resolve_peer_avatar(
        &self,
        pointer: Option<&chatter_proto::content_v1::AttachmentPointer>,
        current: Option<Vec<u8>>,
    ) -> Result<Option<Vec<u8>>, crate::services::attachment::AttachmentError> {
        crate::services::secret_avatar::resolve(&self.secret_attachments(), pointer, current).await
    }

    /// Re-check that this conversation still belongs to `peer_id`, is neither
    /// locally nor globally blocked, and still has `pointer` as its current
    /// pending peer avatar. Returns `Ok(Some(current_avatar))` when valid, or
    /// `Ok(None)` when superseded, deleted, or blocked.
    fn current_peer_avatar_if_pending(
        &self,
        conversation_id: &crate::domain::anon_dm::AnonDmId,
        peer_id: &crate::domain::UserId,
        key: &str,
        pointer: &chatter_proto::content_v1::AttachmentPointer,
    ) -> Result<Option<Option<Vec<u8>>>, AnonDmError> {
        let Some(dm) = self.anon_dm_repo.get_conversation(conversation_id)? else {
            return Ok(None);
        };
        if dm.peer_id != *peer_id
            || dm.status == AnonDmStatus::Blocked
            || self.anon_dm_repo.is_user_blocked(peer_id)?
        {
            return Ok(None);
        }
        if crate::services::secret_avatar::pending_peer(&self.settings_repo, key).as_ref()
            != Some(pointer)
        {
            return Ok(None);
        }
        Ok(Some(dm.peer_avatar))
    }

    /// Fetch the avatar a peer's pointer names, after each of `delays` until
    /// a fetch goes through, and store it when it differs from the one we
    /// hold. Returns the new avatar, or `None` when nothing changed (no
    /// conversation with this peer, same avatar, every fetch failed, blocked,
    /// or superseded by a newer pointer). The pointer stays pending until a
    /// fetch goes through, so opening the chat retries it
    /// ([`Self::retry_pending_peer_avatar`]).
    pub(crate) async fn refresh_peer_avatar(
        &self,
        conversation_id: &crate::domain::anon_dm::AnonDmId,
        peer_id: &crate::domain::UserId,
        pointer: &chatter_proto::content_v1::AttachmentPointer,
        delays: &[std::time::Duration],
    ) -> Result<Option<Vec<u8>>, AnonDmError> {
        self.refresh_peer_avatar_with(conversation_id, peer_id, pointer, delays, |p, held| {
            self.resolve_peer_avatar(Some(p), held)
        })
        .await
    }

    async fn refresh_peer_avatar_with<'a, F, Fut>(
        &'a self,
        conversation_id: &crate::domain::anon_dm::AnonDmId,
        peer_id: &crate::domain::UserId,
        pointer: &'a chatter_proto::content_v1::AttachmentPointer,
        delays: &[std::time::Duration],
        mut fetch: F,
    ) -> Result<Option<Vec<u8>>, AnonDmError>
    where
        F: FnMut(
            &'a chatter_proto::content_v1::AttachmentPointer,
            Option<Vec<u8>>,
        ) -> Fut,
        Fut: std::future::Future<
            Output = Result<Option<Vec<u8>>, crate::services::attachment::AttachmentError>,
        >,
    {
        match self.anon_dm_repo.get_conversation(conversation_id)? {
            Some(dm)
                if dm.peer_id == *peer_id
                    && dm.status != AnonDmStatus::Blocked
                    && !self.anon_dm_repo.is_user_blocked(peer_id)? => {}
            _ => return Ok(None),
        }
        let key = conversation_id.to_string();
        crate::services::secret_avatar::set_pending_peer(&self.settings_repo, &key, pointer);

        for delay in delays {
            tokio::time::sleep(*delay).await;
            let Some(held) =
                self.current_peer_avatar_if_pending(conversation_id, peer_id, &key, pointer)?
            else {
                return Ok(None);
            };
            match fetch(pointer, held).await {
                Ok(avatar) => {
                    // Re-check after the async fetch completes: a newer pointer
                    // or a block could have landed while the fetch was in flight.
                    if self
                        .current_peer_avatar_if_pending(conversation_id, peer_id, &key, pointer)?
                        .is_none()
                    {
                        return Ok(None);
                    }
                    crate::services::secret_avatar::clear_pending_peer(
                        &self.settings_repo,
                        &key,
                        Some(pointer),
                    );
                    return match avatar {
                        Some(avatar) => self.store_peer_avatar(conversation_id, peer_id, avatar),
                        None => Ok(None),
                    };
                }
                Err(e) => {
                    tracing::warn!(error = %e, "Secret-chat avatar fetch failed; will retry");
                }
            }
        }
        Ok(None)
    }

    /// One more fetch of a peer avatar that has not come through yet (the
    /// chat was opened). The new avatar, or `None` when nothing was pending
    /// or this fetch failed too (it stays pending).
    pub(crate) async fn retry_pending_peer_avatar(
        &self,
        conversation_id: &crate::domain::anon_dm::AnonDmId,
    ) -> Result<Option<Vec<u8>>, AnonDmError> {
        let Some(pointer) = crate::services::secret_avatar::pending_peer(
            &self.settings_repo,
            &conversation_id.to_string(),
        ) else {
            return Ok(None);
        };
        let Some(dm) = self.anon_dm_repo.get_conversation(conversation_id)? else {
            return Ok(None);
        };
        self.refresh_peer_avatar(
            conversation_id,
            &dm.peer_id,
            &pointer,
            &[std::time::Duration::ZERO],
        )
        .await
    }

    /// Store `avatar` as the peer's when it is new. Re-reads the row (a fetch
    /// takes a while) and writes the avatar column alone, so no other writer's
    /// snapshot is replaced. Refuses to write for blocked peers. Returns the
    /// avatar when it changed.
    pub(crate) fn store_peer_avatar(
        &self,
        conversation_id: &crate::domain::anon_dm::AnonDmId,
        peer_id: &crate::domain::UserId,
        avatar: Vec<u8>,
    ) -> Result<Option<Vec<u8>>, AnonDmError> {
        match self.anon_dm_repo.get_conversation(conversation_id)? {
            Some(dm)
                if dm.peer_id == *peer_id
                    && dm.status != AnonDmStatus::Blocked
                    && !self.anon_dm_repo.is_user_blocked(peer_id)?
                    && dm.peer_avatar.as_ref() != Some(&avatar) =>
            {
                self.anon_dm_repo
                    .set_peer_avatar(conversation_id, &avatar)?;
                Ok(Some(avatar))
            }
            _ => Ok(None),
        }
    }

    /// Get our Signal Protocol identity key.
    pub(crate) fn get_my_identity_key(&self) -> Result<[u8; 33], AnonDmError> {
        use crate::storage::repositories::settings_keys;

        // Get identity key from settings
        let key_bytes = self
            .settings_repo
            .get_bytes(settings_keys::IDENTITY_KEY_PUBLIC)
            .map_err(|e| AnonDmError::CryptoError(e.to_string()))?
            .ok_or(AnonDmError::NotLoggedIn)?;

        if key_bytes.len() != 33 {
            return Err(AnonDmError::CryptoError(format!(
                "Invalid identity key length: {}",
                key_bytes.len()
            )));
        }

        let mut key = [0u8; 33];
        key.copy_from_slice(&key_bytes);
        Ok(key)
    }

    /// Generate random padding to reach a target size.
    ///
    /// Delegates to the centralized NDSS '21 padding in `gateway::builders`.
    pub(crate) fn generate_padding(boundary: usize) -> Vec<u8> {
        crate::services::gateway::builders::generate_padding(boundary)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::ChatterClient;
    use crate::domain::anon_dm::AnonDm;
    use crate::domain::ids::UserId;
    use crate::services::attachment::AttachmentError;
    use chatter_proto::content_v1::AttachmentPointer;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    fn test_client() -> (tempfile::TempDir, std::sync::Arc<ChatterClient>) {
        let dir = tempfile::tempdir().unwrap();
        let client = ChatterClient::builder()
            .server_url("https://localhost:1")
            .data_dir(dir.path().to_str().unwrap())
            .build()
            .unwrap();
        (dir, client)
    }

    fn pointer(key: &str, hash: &str) -> AttachmentPointer {
        AttachmentPointer {
            cdn_key: key.into(),
            plaintext_size: 4,
            plaintext_hash: hash.into(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn refresh_peer_avatar_aborts_when_superseded_and_never_overwrites_newer_avatar() {
        let (_dir, client) = test_client();
        let svc = client.anon_dms();
        let peer = UserId::new();
        let mut dm = AnonDm::new_initiated(peer);
        let dm_id = dm.id;
        dm.status = AnonDmStatus::Active;
        svc.anon_dm_repo.insert_conversation(&dm).unwrap();

        let stale_ptr = pointer("old-key", "old-hash");
        let newer_ptr = pointer("new-key", "new-hash");
        let newer_avatar = vec![0xAA, 0xBB, 0xCC, 0xDD];
        let stale_avatar = vec![0x01, 0x02, 0x03, 0x04];

        // 1. Superseded between retry attempts: aborts before attempt #2 without fetching again.
        let attempts = AtomicUsize::new(0);
        let result = svc
            .refresh_peer_avatar_with(
                &dm_id,
                &peer,
                &stale_ptr,
                &[Duration::ZERO, Duration::ZERO, Duration::ZERO],
                |_, _| {
                    let n = attempts.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        // A newer pointer supersedes `stale_ptr` and installs `newer_avatar`.
                        crate::services::secret_avatar::set_pending_peer(
                            &svc.settings_repo,
                            &dm_id.to_string(),
                            &newer_ptr,
                        );
                        svc.anon_dm_repo
                            .set_peer_avatar(&dm_id, &newer_avatar)
                            .unwrap();
                    }
                    let stale_avatar = stale_avatar.clone();
                    async move {
                        if n == 0 {
                            Err(AttachmentError::NetworkError("flaky circuit".into()))
                        } else {
                            Ok(Some(stale_avatar))
                        }
                    }
                },
            )
            .await
            .unwrap();
        assert_eq!(result, None);
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            1,
            "superseded retry loop must abort before making another fetch"
        );
        assert_eq!(
            svc.anon_dm_repo
                .get_conversation(&dm_id)
                .unwrap()
                .unwrap()
                .peer_avatar
                .as_deref(),
            Some(newer_avatar.as_slice()),
            "newer avatar must not be overwritten by superseded retry"
        );

        // 2. Superseded while a fetch is already in flight: stale fetched bytes are discarded.
        let result = svc
            .refresh_peer_avatar_with(
                &dm_id,
                &peer,
                &stale_ptr,
                &[Duration::ZERO],
                |_, _| {
                    crate::services::secret_avatar::set_pending_peer(
                        &svc.settings_repo,
                        &dm_id.to_string(),
                        &newer_ptr,
                    );
                    let stale_avatar = stale_avatar.clone();
                    async move { Ok(Some(stale_avatar)) }
                },
            )
            .await
            .unwrap();
        assert_eq!(result, None);
        assert_eq!(
            svc.anon_dm_repo
                .get_conversation(&dm_id)
                .unwrap()
                .unwrap()
                .peer_avatar
                .as_deref(),
            Some(newer_avatar.as_slice()),
            "in-flight stale fetch must not overwrite newer avatar"
        );
    }

    #[tokio::test]
    async fn refresh_peer_avatar_aborts_and_store_refuses_for_blocked_peers() {
        let (_dir, client) = test_client();
        let svc = client.anon_dms();
        let peer = UserId::new();
        let mut dm = AnonDm::new_initiated(peer);
        let dm_id = dm.id;
        dm.status = AnonDmStatus::Active;
        svc.anon_dm_repo.insert_conversation(&dm).unwrap();

        let ptr = pointer("blocked-key", "blocked-hash");
        let attempts = AtomicUsize::new(0);
        let result = svc
            .refresh_peer_avatar_with(
                &dm_id,
                &peer,
                &ptr,
                &[Duration::ZERO, Duration::ZERO],
                |_, _| {
                    let n = attempts.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        // Peer gets blocked while retry is pending.
                        svc.anon_dm_repo
                            .update_status(&dm_id, AnonDmStatus::Blocked)
                            .unwrap();
                    }
                    async { Err(AttachmentError::NetworkError("retryable".into())) }
                },
            )
            .await
            .unwrap();
        assert_eq!(result, None);
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            1,
            "must stop fetching immediately once peer conversation is blocked"
        );
        assert_eq!(
            svc.store_peer_avatar(&dm_id, &peer, vec![9, 9, 9]).unwrap(),
            None,
            "store_peer_avatar must refuse blocked conversations"
        );

        // Even if conversation is Active, globally blocking the peer stops fetch & store.
        svc.anon_dm_repo
            .update_status(&dm_id, AnonDmStatus::Active)
            .unwrap();
        svc.anon_dm_repo.block_user(&peer, None).unwrap();
        let blocked_attempts = AtomicUsize::new(0);
        let result = svc
            .refresh_peer_avatar_with(&dm_id, &peer, &ptr, &[Duration::ZERO], |_, _| {
                blocked_attempts.fetch_add(1, Ordering::SeqCst);
                async { Ok(Some(vec![1, 2, 3])) }
            })
            .await
            .unwrap();
        assert_eq!(result, None);
        assert_eq!(blocked_attempts.load(Ordering::SeqCst), 0);
        assert_eq!(
            svc.store_peer_avatar(&dm_id, &peer, vec![9, 9, 9]).unwrap(),
            None
        );
    }
}
