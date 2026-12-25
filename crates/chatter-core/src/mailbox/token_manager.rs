//! Token manager for blind-signed mailbox tokens.
//!
//! Manages the full lifecycle of Chaum blind signature tokens:
//! - Fetching server's RSA public key
//! - Generating ephemeral Ed25519 keypairs
//! - Blinding keys for server signing
//! - Unblinding signatures to create usable tokens
//! - Storing tokens securely in SQLCipher
//!
//! Tokens create ephemeral mailboxes and pay for anonymous sends, drawn from a
//! server-owned daily budget (the server is the only quota authority; see
//! `grant_error`).

use std::sync::Arc;

use chatter_proto::mailbox_v1::GetBlindSignaturePublicKeyResponse;
use chrono::Utc;
use ed25519_dalek::{SigningKey, VerifyingKey};
use prost::Message;
use rusqlite::OptionalExtension;
use uuid::Uuid;

use crate::error::MailboxError;
use crate::mailbox::blind_signature::{ServerPublicKey, blind_key, unblind};
use crate::network::grpc::{AnonymousKtClient, GrpcClientPool, MailboxClient};
use crate::storage::Database;
use crate::storage::repositories::SettingsRepository;

/// Default number of mailbox tokens to request at once.
pub const DEFAULT_TOKEN_REQUEST_COUNT: u32 = 5;

/// Request more mailbox tokens when below this threshold.
pub const MIN_TOKEN_THRESHOLD: u32 = 2;

/// Most tokens one GetMailboxTokens request may ask for (proto `lte: 10`).
pub const MAX_TOKENS_PER_REQUEST: u32 = 10;

/// A ready-to-use mailbox token.
///
/// Contains the ephemeral Ed25519 keypair and its blind signature.
/// The signature proves the right to create an ephemeral mailbox.
#[derive(zeroize::ZeroizeOnDrop)]
pub struct MailboxToken {
    /// Unique token identifier.
    #[zeroize(skip)]
    pub id: String,
    /// Ed25519 public key (32 bytes).
    #[zeroize(skip)]
    pub public_key: Vec<u8>,
    /// Ed25519 private key (64 bytes) for signing challenges.
    pub private_key: Vec<u8>,
    /// Unblinded RSA signature over the public key.
    pub signature: Vec<u8>,
}

fn credential_error(error: MailboxError) -> crate::error::NetworkError {
    match error {
        MailboxError::NoTokensAvailable => {
            crate::error::NetworkError::AnonymousCredentialsUnavailable
        }
        other => crate::error::NetworkError::ServerError(other.to_string()),
    }
}

/// Map a GetMailboxTokens failure. The server is the only authority on the
/// daily token budget; it answers ResourceExhausted once that budget is
/// spent. The client used to keep its own counter with a hard-coded ceiling
/// against a server budget of 48 + 2/conversation, so the two disagreed
/// (OPEN-ITEMS §120).
fn grant_error(e: crate::error::NetworkError) -> MailboxError {
    match e {
        crate::error::NetworkError::MailboxQuotaExceeded => {
            tracing::debug!("TokenManager: server reports daily token quota exhausted");
            MailboxError::QuotaExhausted
        }
        e => {
            tracing::error!("TokenManager: get_mailbox_tokens failed: {}", e);
            MailboxError::Network(e.to_string())
        }
    }
}

/// Seconds to wait, from `now` in Unix seconds, before asking again once the
/// server reports a spent daily grant. An hour at most, so a grant that grew
/// with new conversations is noticed; less when the UTC day turns sooner and
/// renews the grant. The half minute allows for a clock ahead of the server's.
pub(crate) fn quota_pause_secs(now: i64) -> i64 {
    const DAY: i64 = 86_400;
    (DAY - now.rem_euclid(DAY) + 30).min(3600)
}

// Hold the cached manifest stable across fetch, verification and replacement.
static MANIFEST_REFRESH: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Minimum remaining validity (1 hour, in nanoseconds) required before a cached
/// key is reused without attempting a manifest refresh.
const MIN_CACHED_KEY_TTL_NS: u64 = 3_600_000_000_000;

/// Freshness of the locally cached blind-signature key manifest.
enum CachedManifestState {
    /// `manifest.current` is still active and has > 1h TTL remaining.
    Fresh(ServerPublicKey),
    /// `manifest.next_key` has been promoted (`now >= next.valid_from`): still
    /// cryptographically authenticated and usable if a refresh hits a transient
    /// network error, but the manifest must be refetched so the client tracks
    /// the server's 24h rotation stride instead of riding `next_key` for 47h.
    PromotedFallback(ServerPublicKey),
    /// Missing, invalid, or within 1h of expiry.
    NeedsRefresh,
}

fn classify_cached_key(key: ServerPublicKey, now: u64) -> CachedManifestState {
    if !key.is_valid_at(now) || key.valid_until.saturating_sub(now) <= MIN_CACHED_KEY_TTL_NS {
        return CachedManifestState::NeedsRefresh;
    }
    if key.is_promoted() {
        CachedManifestState::PromotedFallback(key)
    } else {
        CachedManifestState::Fresh(key)
    }
}

fn resolve_refresh_result(
    fetch: Result<ServerPublicKey, MailboxError>,
    promoted_fallback: Option<ServerPublicKey>,
    now: u64,
) -> Result<ServerPublicKey, MailboxError> {
    match fetch {
        Ok(key) => Ok(key),
        Err(err @ MailboxError::Network(_)) => {
            if let Some(fallback) = promoted_fallback
                && fallback.is_valid_at(now)
                && fallback.valid_until.saturating_sub(now) > MIN_CACHED_KEY_TTL_NS
            {
                tracing::warn!(
                    error = %err,
                    key_id = %fallback.key_id,
                    "TokenManager: manifest refresh failed transiently; using authenticated promoted next_key"
                );
                return Ok(fallback);
            }
            Err(err)
        }
        Err(err) => Err(err),
    }
}

// The current RPC supplies a single manifest. An unknown, later current key
// must pass the same inclusion and pinned-head checks as a first fetch.
fn manifest_skipped_rotation(
    cached: &GetBlindSignaturePublicKeyResponse,
    offered: &GetBlindSignaturePublicKeyResponse,
) -> Result<bool, MailboxError> {
    // A fresh proof can cover the same schedule. Neither window is renewable.
    if offered.key_id == cached.key_id
        && offered.public_key == cached.public_key
        && offered.valid_from == cached.valid_from
        && offered.valid_until == cached.valid_until
        && offered.next_key == cached.next_key
    {
        return Ok(false);
    }
    if let (Some(next), Some(future)) = (&cached.next_key, &offered.next_key) {
        // Rotation mints fresh keys. Do not reintroduce either cached key under a new ID.
        let fresh = |id: &str, der: &[u8]| {
            id != cached.key_id
                && id != next.key_id
                && der != cached.public_key
                && der != next.public_key
        };
        if fresh(&future.key_id, &future.public_key) {
            if offered.key_id == next.key_id
                && offered.public_key == next.public_key
                && offered.valid_from == next.valid_from
                && offered.valid_until == next.valid_until
            {
                return Ok(false);
            }
            if offered.valid_from > next.valid_from && fresh(&offered.key_id, &offered.public_key) {
                return Ok(true);
            }
        }
    }
    tracing::warn!(target: "token_manifest::continuity", "manifest verification failed");
    Err(MailboxError::InvalidServerKey(
        "manifest current key contradicts the cached rotation schedule".into(),
    ))
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub(crate) enum CredentialPurpose {
    Mailbox = 0,
    Attachment = 1,
    Gif = 2,
}

/// Token manager for blind-signed mailbox tokens.
///
/// Handles the complete token lifecycle from server key retrieval through
/// token usage. Stores all state in encrypted SQLCipher database.
pub struct TokenManager {
    /// Database connection for token storage.
    db: Arc<Database>,
    purpose: CredentialPurpose,
}

impl TokenManager {
    /// Create a new TokenManager.
    ///
    /// # Arguments
    ///
    /// * `db` - Shared database connection
    pub fn new(db: Arc<Database>) -> Self {
        Self {
            db,
            purpose: CredentialPurpose::Mailbox,
        }
    }

    pub(crate) fn for_attachments(&self) -> Self {
        Self {
            db: self.db.clone(),
            purpose: CredentialPurpose::Attachment,
        }
    }

    pub(crate) fn for_gifs(&self) -> Self {
        Self {
            db: self.db.clone(),
            purpose: CredentialPurpose::Gif,
        }
    }

    fn manifest_key(&self) -> &'static str {
        match self.purpose {
            CredentialPurpose::Mailbox => "mailbox.libsignal_key_manifest",
            CredentialPurpose::Attachment => "attachment.libsignal_key_manifest",
            CredentialPurpose::Gif => "gif.libsignal_key_manifest",
        }
    }

    fn verify_purpose(
        &self,
        manifest: &GetBlindSignaturePublicKeyResponse,
    ) -> Result<(), MailboxError> {
        let purpose = match (manifest.attachment, manifest.gif) {
            (false, false) => Some(CredentialPurpose::Mailbox),
            (true, false) => Some(CredentialPurpose::Attachment),
            (false, true) => Some(CredentialPurpose::Gif),
            (true, true) => None,
        };
        if purpose != Some(self.purpose) {
            return Err(MailboxError::InvalidServerKey(
                "incorrect blind credential purpose".into(),
            ));
        }
        Ok(())
    }

    /// Refresh the server's blind signature public key.
    ///
    /// Fetches the key from the server and caches it locally.
    /// Returns the cached key if still valid.
    ///
    /// # Arguments
    ///
    /// * `client` - MailboxClient for server communication
    /// * `kt` - public KT client on the account transport
    async fn refresh_server_key(
        &self,
        client: &mut MailboxClient,
        kt: &mut AnonymousKtClient,
    ) -> Result<ServerPublicKey, MailboxError> {
        tracing::info!("TokenManager: refresh_server_key called");

        let _refresh = MANIFEST_REFRESH.lock().await;

        // Check for cached valid key first. A promoted `next_key` triggers a
        // refresh so the client advances on the server's 24h daily stride
        // instead of riding the cached `next_key` for 47h down to 1h, while
        // keeping the authenticated promoted key as a transient network fallback.
        let now_nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(u64::MAX);
        tracing::info!("TokenManager: checking for cached server key...");
        let promoted_fallback = match self.get_cached_manifest_state_at(now_nanos)? {
            CachedManifestState::Fresh(key) => {
                tracing::info!("TokenManager: cached key is fresh, using it");
                return Ok(key);
            }
            CachedManifestState::PromotedFallback(key) => {
                tracing::info!(
                    key_id = %key.key_id,
                    "TokenManager: cached manifest promoted next_key; refreshing manifest"
                );
                Some(key)
            }
            CachedManifestState::NeedsRefresh => {
                tracing::info!("TokenManager: cached key absent or near expiry");
                None
            }
        };

        let (cached, unreadable_cache) = match self.load_cached_manifest() {
            Ok(Some(previous)) => {
                // An expired manifest still commits to its successor.
                if ServerPublicKey::authenticated_manifest_at(&previous, previous.valid_from)
                    .is_ok()
                {
                    (Some(previous), false)
                } else {
                    (None, true)
                }
            }
            Ok(None) => (None, false),
            Err(MailboxError::InvalidServerKey(_)) => (None, true),
            Err(err) => return Err(err),
        };

        // Fetch new key from server with timeout to prevent hangs
        let settings = SettingsRepository::new(self.db.clone());
        let previous = cached.as_ref();
        let fetched = ServerPublicKey::fetch_manifest(
            |consistency| {
                let mut client = client.clone();
                async move {
                    let response = client
                        .get_blind_signature_public_key(consistency)
                        .await
                        .map_err(|error| MailboxError::Network(error.to_string()))?;
                    self.verify_purpose(&response)?;
                    if let Some(previous) = previous {
                        manifest_skipped_rotation(previous, &response)?;
                    }
                    Ok(response)
                }
            },
            &settings,
            kt,
        )
        .await;
        let (response, server_key) = match fetched {
            Ok(pair) => pair,
            Err(err) => return resolve_refresh_result(Err(err), promoted_fallback, now_nanos),
        };
        let discontinuity = match cached.as_ref() {
            Some(previous) if manifest_skipped_rotation(previous, &response)? => {
                Some("skipped_rotation")
            }
            _ if unreadable_cache => Some("unreadable_cache"),
            _ => None,
        };
        // Publish the authenticated key rows, manifest and recovery record together.
        let mut conn = self
            .db
            .connection()
            .map_err(|e| MailboxError::Storage(e.to_string()))?;
        let tx = conn
            .transaction()
            .map_err(|e| MailboxError::Storage(e.to_string()))?;
        let now = Utc::now().to_rfc3339();
        Self::store_server_key(
            &tx,
            &response.key_id,
            &response.public_key,
            response.valid_until,
        )?;
        if let Some(next) = &response.next_key {
            Self::store_server_key(&tx, &next.key_id, &next.public_key, next.valid_until)?;
        }
        tx.execute(
            "INSERT OR REPLACE INTO settings (key, value, updated_at) VALUES (?1, ?2, ?3)",
            rusqlite::params![
                self.manifest_key(),
                hex::encode(response.encode_to_vec()),
                now
            ],
        )
        .map_err(|e| MailboxError::Storage(e.to_string()))?;
        tx.commit()
            .map_err(|e| MailboxError::Storage(e.to_string()))?;
        // The pinned KT log already authenticated this manifest, so a gap in
        // the locally observed schedule (offline across a rotation, lost cache)
        // is not something the user can act on: log it, store nothing.
        if let Some(reason) = discontinuity {
            tracing::warn!(target: "token_manifest::continuity", reason, "manifest recovered through pinned KT log");
        }
        Ok(server_key)
    }

    /// Cached DER/expiry rows are never a source of trust; verify the signed
    /// manifest again on every load and use its authenticated activation times.
    ///
    /// Returns `Some` only while `manifest.current` is still active with > 1h
    /// remaining. Once `manifest.next_key` becomes active (`now >= next.valid_from`),
    /// returns `None` so callers refresh on the server's 24h rotation stride
    /// rather than reusing the promoted `next_key` down to 1h before expiry.
    pub fn get_cached_server_key(&self) -> Result<Option<ServerPublicKey>, MailboxError> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(u64::MAX);
        self.get_cached_server_key_at(now)
    }

    fn get_cached_server_key_at(&self, now: u64) -> Result<Option<ServerPublicKey>, MailboxError> {
        match self.get_cached_manifest_state_at(now)? {
            CachedManifestState::Fresh(key) => Ok(Some(key)),
            CachedManifestState::PromotedFallback(_) | CachedManifestState::NeedsRefresh => {
                Ok(None)
            }
        }
    }

    fn get_cached_manifest_state_at(&self, now: u64) -> Result<CachedManifestState, MailboxError> {
        let key = match self.load_cached_manifest() {
            Ok(manifest) => manifest
                .as_ref()
                .and_then(|m| ServerPublicKey::authenticated_manifest_at(m, now).ok()),
            Err(MailboxError::InvalidServerKey(_)) => None,
            Err(error) => return Err(error),
        };
        Ok(match key {
            Some(key) => classify_cached_key(key, now),
            None => CachedManifestState::NeedsRefresh,
        })
    }

    fn load_cached_manifest(
        &self,
    ) -> Result<Option<GetBlindSignaturePublicKeyResponse>, MailboxError> {
        let conn = self
            .db
            .connection()
            .map_err(|e| MailboxError::Storage(e.to_string()))?;
        let encoded: Option<String> = conn
            .query_row(
                "SELECT value FROM settings WHERE key = ?1",
                [self.manifest_key()],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| MailboxError::Storage(e.to_string()))?;
        let Some(encoded) = encoded else {
            return Ok(None);
        };
        let invalid = |e: &dyn std::fmt::Display| {
            MailboxError::InvalidServerKey(format!("could not decode cached manifest: {e}"))
        };
        let bytes = hex::decode(encoded).map_err(|e| invalid(&e))?;
        let manifest = GetBlindSignaturePublicKeyResponse::decode(bytes.as_slice())
            .map_err(|e| invalid(&e))?;
        self.verify_purpose(&manifest)?;
        Ok(Some(manifest))
    }

    /// Store a server public key in the database.
    fn store_server_key(
        conn: &rusqlite::Connection,
        key_id: &str,
        public_key_der: &[u8],
        valid_until: u64,
    ) -> Result<(), MailboxError> {
        let now = Utc::now().to_rfc3339();

        conn.execute(
            "INSERT OR REPLACE INTO mailbox_server_keys (key_id, public_key_der, valid_until, created_at)
             VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![key_id, public_key_der, valid_until as i64, now],
        )
        .map_err(|e| MailboxError::Storage(e.to_string()))?;

        Ok(())
    }

    /// Request new tokens from the server.
    ///
    /// Generates ephemeral Ed25519 keypairs, blinds them, sends to server for signing,
    /// unblinds the signatures, and stores the ready tokens.
    ///
    /// # Arguments
    ///
    /// * `pool` - account connection for issuance and manifest verification
    /// * `count` - Number of tokens to request
    ///
    /// # Returns
    ///
    /// The number of tokens successfully acquired.
    pub async fn request_tokens(
        &self,
        pool: &GrpcClientPool,
        count: u32,
    ) -> Result<u32, MailboxError> {
        Ok(self.request_tokens_with_quota(pool, count).await?.0)
    }

    /// Return the locally stored count and the server's remaining daily quota.
    pub(crate) async fn request_tokens_with_quota(
        &self,
        pool: &GrpcClientPool,
        count: u32,
    ) -> Result<(u32, i32), MailboxError> {
        let mut client = pool.mailbox_client().with_purpose(self.purpose);
        let mut kt = pool.account_kt_client();
        tracing::info!("TokenManager: request_tokens called, count={}", count);

        // No local quota gate: the server owns the daily budget (it clamps the
        // count to what is left and answers ResourceExhausted at zero). A local
        // mirror disagreed with it — see `grant_error`. The request itself is
        // capped at 10 (mailbox.proto GetMailboxTokensRequest.count `lte: 10`); a
        // larger count is rejected outright, so each scheduled batch uses one
        // request at the protocol limit.
        let request_count = count.min(MAX_TOKENS_PER_REQUEST);
        tracing::info!("TokenManager: will request {} tokens", request_count);

        // Get/refresh server key
        tracing::info!("TokenManager: refreshing server key...");
        let server_key = self.refresh_server_key(&mut client, &mut kt).await?;
        tracing::info!("TokenManager: got server key, generating keypairs...");

        // Generate ephemeral keypairs and blind them
        let mut blinded_keys = Vec::with_capacity(request_count as usize);
        let mut pending_ops = Vec::with_capacity(request_count as usize);

        for _ in 0..request_count {
            // Generate Ed25519 keypair
            // Use raw random bytes to avoid rand_core version conflicts
            let mut secret_bytes = [0u8; 32];
            {
                use rand::TryRngCore;
                rand::rngs::OsRng
                    .try_fill_bytes(&mut secret_bytes)
                    .expect("OS CSPRNG must not fail");
            }
            let signing_key = SigningKey::from_bytes(&secret_bytes);
            let verifying_key = VerifyingKey::from(&signing_key);

            let public_key_bytes = verifying_key.to_bytes().to_vec();
            let private_key_bytes = signing_key.to_keypair_bytes().to_vec();

            // Blind the public key
            let blinding_op = blind_key(&server_key, &public_key_bytes)?;

            blinded_keys.push(blinding_op.blinded_message.clone());
            pending_ops.push((
                Uuid::new_v4().to_string(),
                public_key_bytes,
                private_key_bytes,
                blinding_op,
            ));
        }

        // The signature response and its blinding secrets belong to this
        // single RPC. A denial or timeout can discard them with the future.
        let response = client
            .get_mailbox_tokens(
                request_count as i32,
                blinded_keys,
                server_key.key_id.clone(),
            )
            .await
            .map_err(grant_error)?;
        tracing::info!(
            "TokenManager: got {} signatures from server, server quota remaining={}",
            response.blinded_signatures.len(),
            response.remaining_quota
        );

        // Process each signature
        let mut success_count = 0;
        for (i, blinded_sig) in response.blinded_signatures.iter().enumerate() {
            if let Some((id, pub_key, priv_key, op)) = pending_ops.get(i) {
                // Unblind the signature
                match unblind(&server_key, blinded_sig, op, pub_key) {
                    Ok(signature) => {
                        // Store ready token
                        if self
                            .store_ready_token(
                                id,
                                pub_key,
                                priv_key,
                                &signature,
                                &server_key.key_id,
                            )
                            .is_ok()
                        {
                            success_count += 1;
                        }
                    }
                    Err(e) => {
                        tracing::warn!("Failed to unblind signature: {}", e);
                    }
                }
            }
        }

        tracing::info!(
            "TokenManager: request_tokens complete, got {} tokens",
            success_count
        );
        Ok((success_count, response.remaining_quota))
    }

    fn quota_pause_key(&self) -> &'static str {
        crate::storage::settings_keys::QUOTA_PAUSES[self.purpose as usize]
    }

    /// What a stored quota pause belongs to: a digest of this sign-in's device
    /// credential. Sign-out deletes the credential and every sign-in gets a new
    /// one, so a pause reaches no other account and no later session, and the
    /// stored value names no account. `None` while signed out.
    pub(crate) fn quota_session(&self) -> Result<Option<Vec<u8>>, MailboxError> {
        use sha2::{Digest, Sha256};
        let credential = SettingsRepository::new(self.db.clone())
            .get_string(crate::storage::settings_keys::DEVICE_AUTH_TOKEN)
            .map_err(|e| MailboxError::Storage(e.to_string()))?;
        Ok(credential.map(|credential| {
            let mut digest = Sha256::new();
            digest.update(b"chatter.token-quota-pause.v1\0");
            digest.update(credential.as_bytes());
            digest.finalize().to_vec()
        }))
    }

    /// Time left, at `now` in Unix seconds, on the pause stored for `session`.
    /// A row that belongs to another sign-in, has run out, lies further ahead
    /// than any pause this client sets, or cannot be read is deleted and
    /// counts as no pause.
    pub(crate) fn quota_pause(
        &self,
        session: &[u8],
        now: i64,
    ) -> Result<Option<std::time::Duration>, MailboxError> {
        let settings = SettingsRepository::new(self.db.clone());
        let key = self.quota_pause_key();
        let left = match settings.get::<(i64, Vec<u8>)>(key) {
            Ok(None) => return Ok(None),
            Ok(Some((until, owner))) if owner.as_slice() == session => until.saturating_sub(now),
            Ok(Some(_)) | Err(crate::error::StorageError::InvalidData(_)) => 0,
            Err(e) => return Err(MailboxError::Storage(e.to_string())),
        };
        if (1..=quota_pause_secs(now)).contains(&left) {
            return Ok(Some(std::time::Duration::from_secs(left as u64)));
        }
        settings
            .delete(key)
            .map_err(|e| MailboxError::Storage(e.to_string()))?;
        Ok(None)
    }

    /// Keep, for `session`, a pause that runs until `until` in Unix seconds.
    pub(crate) fn store_quota_pause(&self, session: &[u8], until: i64) -> Result<(), MailboxError> {
        SettingsRepository::new(self.db.clone())
            .set(self.quota_pause_key(), &(until, session))
            .map_err(|e| MailboxError::Storage(e.to_string()))
    }

    pub(crate) fn clear_quota_pause(&self) -> Result<(), MailboxError> {
        SettingsRepository::new(self.db.clone())
            .delete(self.quota_pause_key())
            .map(|_| ())
            .map_err(|e| MailboxError::Storage(e.to_string()))
    }

    /// Fixed-rate batches can arrive even when the device has no work.
    /// Drop expired, unused credentials. Claimed tokens can be referenced by
    /// live mailboxes, including a mailbox whose creation is still in flight.
    pub(crate) fn prune_expired_unused_tokens(&self) -> Result<(), MailboxError> {
        let conn = self
            .db
            .connection()
            .map_err(|error| MailboxError::Storage(error.to_string()))?;
        let now = Utc::now().timestamp_nanos_opt().unwrap_or(i64::MAX);
        conn.execute(
            "DELETE FROM mailbox_tokens
             WHERE purpose = ?2 AND (used_at IS NULL OR purpose != 0) AND server_key_id IN
                (SELECT key_id FROM mailbox_server_keys WHERE valid_until <= ?1)",
            rusqlite::params![now, self.purpose as i32],
        )
        .map_err(|error| MailboxError::Storage(error.to_string()))?;
        Ok(())
    }

    /// Store a ready-to-use token.
    fn store_ready_token(
        &self,
        id: &str,
        ephemeral_pk: &[u8],
        ephemeral_sk: &[u8],
        signature: &[u8],
        server_key_id: &str,
    ) -> Result<(), MailboxError> {
        let conn = self
            .db
            .connection()
            .map_err(|e| MailboxError::Storage(e.to_string()))?;
        let now = Utc::now().to_rfc3339();

        conn.execute(
            "INSERT INTO mailbox_tokens
             (id, ephemeral_public_key, ephemeral_private_key, signature, server_key_id, created_at, used_at, purpose)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, ?7)",
            rusqlite::params![
                id,
                ephemeral_pk,
                ephemeral_sk,
                signature,
                server_key_id,
                now,
                self.purpose as i32,
            ],
        )
        .map_err(|e| MailboxError::Storage(e.to_string()))?;

        Ok(())
    }

    /// Get an available (unused) token.
    ///
    /// Returns the oldest unused token or None if no tokens available.
    #[allow(clippy::type_complexity)]
    pub fn get_available_token(&self) -> Result<Option<MailboxToken>, MailboxError> {
        let conn = self
            .db
            .connection()
            .map_err(|e| MailboxError::Storage(e.to_string()))?;

        let result: Option<(String, Vec<u8>, Vec<u8>, Vec<u8>)> = conn
            .query_row(
                "SELECT id, ephemeral_public_key, ephemeral_private_key, signature
                 FROM mailbox_tokens WHERE used_at IS NULL AND purpose = ?1 ORDER BY created_at ASC LIMIT 1",
                [self.purpose as i32],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .ok();

        match result {
            Some((id, public_key, private_key, signature)) => Ok(Some(MailboxToken {
                id,
                public_key,
                private_key,
                signature,
            })),
            None => Ok(None),
        }
    }

    /// Atomically claim an available token: returns a token that has been
    /// marked used in the same SQL statement, so concurrent callers never
    /// see the same public key.
    ///
    /// Use this instead of `get_available_token` + `mark_token_used` when the
    /// token is going straight onto the wire — the server rejects any
    /// credential it has seen before, so a race would manifest as a
    /// `permission_denied: credential already used` error.
    pub fn claim_available_token(&self) -> Result<Option<MailboxToken>, MailboxError> {
        let conn = self
            .db
            .connection()
            .map_err(|e| MailboxError::Storage(e.to_string()))?;
        Self::claim_available_token_in(&conn, 0, self.purpose)
    }

    fn claim_available_token_in(
        conn: &rusqlite::Connection,
        reserve: usize,
        purpose: CredentialPurpose,
    ) -> Result<Option<MailboxToken>, MailboxError> {
        let now = Utc::now().to_rfc3339();
        // Signing-key validity is stored in nanoseconds. Only claim tokens whose
        // signing key is STILL currently valid: the server verifies anonymous
        // credentials against currently-valid keys only (no grace), so a token
        // signed by a now-expired key would be rejected. Skipping them here means
        // request_tokens re-mints under the current key instead of us burning a
        // send on a dead credential.
        let now_nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as i64)
            .unwrap_or(0);

        let result = conn.query_row(
            "UPDATE mailbox_tokens \
             SET used_at = ?1 \
             WHERE id = ( \
                 SELECT t.id FROM mailbox_tokens t \
                 JOIN mailbox_server_keys k ON k.key_id = t.server_key_id \
                 WHERE t.used_at IS NULL AND k.valid_until > ?2 AND t.purpose = ?4 \
                 ORDER BY t.created_at ASC \
                 LIMIT 1 OFFSET ?3 \
             ) \
             RETURNING id, ephemeral_public_key, ephemeral_private_key, signature",
            rusqlite::params![now, now_nanos, reserve, purpose as i32],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Vec<u8>>(1)?,
                    row.get::<_, Vec<u8>>(2)?,
                    row.get::<_, Vec<u8>>(3)?,
                ))
            },
        );

        match result {
            Ok((id, public_key, private_key, signature)) => Ok(Some(MailboxToken {
                id,
                public_key,
                private_key,
                signature,
            })),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(MailboxError::Storage(e.to_string())),
        }
    }

    /// Claim a token from the pre-fetched batch, and ONLY from it.
    ///
    /// The one way a send spends a mailbox token. It never asks the server
    /// for more: an authenticated `GetMailboxTokens` followed a moment later
    /// by the anonymous open that spends its output links the two in time,
    /// which is exactly what the blind signature exists to prevent (NDSS'21
    /// §VI-F). The batch is refilled on its own jittered schedule, decoupled
    /// from sends (`CoreServices::spawn_token_refill`); an empty batch fails
    /// the send with `NoTokensAvailable`.
    pub fn claim_prefetched_token(&self) -> Result<MailboxToken, MailboxError> {
        self.claim_available_token()?.ok_or_else(|| {
            tracing::warn!(target: "token_claim::no_prefetched_tokens",
                "TokenManager: pre-fetched token batch is empty; refusing to request-then-spend"
            );
            MailboxError::NoTokensAvailable
        })
    }

    pub(crate) fn claim_send_credential(&self) -> Result<MailboxToken, crate::error::NetworkError> {
        self.claim_prefetched_token().map_err(credential_error)
    }

    /// Restore a GIF credential only after a known pre-admission refusal.
    pub(crate) fn return_unspent_gif_credential(&self, token_id: &str) -> Result<(), MailboxError> {
        let conn = self
            .db
            .connection()
            .map_err(|error| MailboxError::Storage(error.to_string()))?;
        conn.execute(
            "UPDATE mailbox_tokens SET used_at = NULL WHERE id = ?1 AND purpose = ?2",
            rusqlite::params![token_id, CredentialPurpose::Gif as i32],
        )
        .map_err(|error| MailboxError::Storage(error.to_string()))?;
        Ok(())
    }

    /// Debit a durable send and claim its credential together. A dry pool
    /// rolls back the debit, including when the eligible tokens are reserved.
    pub(crate) fn claim_budgeted_credential(
        &self,
        reserve: usize,
        debit: impl FnOnce(&rusqlite::Connection) -> Result<(), crate::error::NetworkError>,
    ) -> Result<MailboxToken, crate::error::NetworkError> {
        let mut conn = self
            .db
            .connection()
            .map_err(|error| crate::error::NetworkError::ServerError(error.to_string()))?;
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|error| crate::error::NetworkError::ServerError(error.to_string()))?;
        debit(&tx)?;
        let token = Self::claim_available_token_in(&tx, reserve, self.purpose)
            .map_err(credential_error)?
            .ok_or(crate::error::NetworkError::AnonymousCredentialsUnavailable)?;
        tx.commit()
            .map_err(|error| crate::error::NetworkError::ServerError(error.to_string()))?;
        Ok(token)
    }

    /// Mark a token as used.
    ///
    /// # Arguments
    ///
    /// * `token_id` - ID of the token to mark as used
    pub fn mark_token_used(&self, token_id: &str) -> Result<(), MailboxError> {
        let conn = self
            .db
            .connection()
            .map_err(|e| MailboxError::Storage(e.to_string()))?;
        let now = Utc::now().to_rfc3339();

        let rows = conn
            .execute(
                "UPDATE mailbox_tokens SET used_at = ?1 WHERE id = ?2 AND used_at IS NULL AND purpose = ?3",
                rusqlite::params![now, token_id, self.purpose as i32],
            )
            .map_err(|e| MailboxError::Storage(e.to_string()))?;

        if rows == 0 {
            return Err(MailboxError::TokenNotFound(token_id.to_string()));
        }

        Ok(())
    }

    /// Count claimable tokens: unused, under a signing key that is still
    /// valid — the same filter as `claim_available_token`. Sends can use this
    /// to park locally while the scheduled issuer continues independently.
    pub fn available_token_count(&self) -> Result<u32, MailboxError> {
        let conn = self
            .db
            .connection()
            .map_err(|e| MailboxError::Storage(e.to_string()))?;
        let now_nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as i64)
            .unwrap_or(0);

        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM mailbox_tokens t \
                 JOIN mailbox_server_keys k ON k.key_id = t.server_key_id \
                 WHERE t.used_at IS NULL AND k.valid_until > ?1 AND t.purpose = ?2",
                rusqlite::params![now_nanos, self.purpose as i32],
                |row| row.get(0),
            )
            .map_err(|e| MailboxError::Storage(e.to_string()))?;

        Ok(count as u32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_grant_error_maps_exhaustion() {
        assert!(matches!(
            grant_error(crate::error::NetworkError::MailboxQuotaExceeded),
            MailboxError::QuotaExhausted
        ));
        assert!(matches!(
            grant_error(crate::error::NetworkError::RateLimited),
            MailboxError::Network(_)
        ));
    }

    #[test]
    fn test_mailbox_token_structure() {
        let token = MailboxToken {
            id: "test-id".to_string(),
            public_key: vec![0u8; 32],
            private_key: vec![0u8; 64],
            signature: vec![0u8; 256],
        };
        assert_eq!(token.id, "test-id");
        assert_eq!(token.public_key.len(), 32);
        assert_eq!(token.private_key.len(), 64);
        assert_eq!(token.signature.len(), 256);
    }

    fn test_db() -> Arc<Database> {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = Arc::new(Database::open(&dir.path().join("tokens.db"), "testpass").expect("open"));
        db.run_migrations().expect("migrations");
        crate::test_tempdir::hold(dir);
        db
    }

    #[test]
    fn unsigned_or_corrupted_cache_is_never_used_for_blinding() {
        let tm = TokenManager::new(test_db());
        TokenManager::store_server_key(
            &tm.db.connection().unwrap(),
            "unsigned",
            b"untrusted DER",
            i64::MAX as u64,
        )
        .unwrap();
        assert!(tm.get_cached_server_key().unwrap().is_none());
        let conn = tm.db.connection().unwrap();
        conn.execute("INSERT INTO settings (key, value, updated_at) VALUES ('mailbox.libsignal_key_manifest', 'corrupt', 'now')", []).unwrap();
        drop(conn);
        assert!(tm.get_cached_server_key().unwrap().is_none());
    }

    #[test]
    fn cached_manifest_propagates_storage_errors() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Database::open(&dir.path().join("tokens.db"), "testpass").unwrap());
        // An unmigrated database has no settings table.
        assert!(matches!(
            TokenManager::new(db).get_cached_server_key(),
            Err(MailboxError::Storage(_))
        ));
    }

    #[test]
    fn cached_manifest_is_reverified_with_its_kt_proof() {
        use crate::mailbox::blind_signature::tests::kt_manifest_vector;
        let Some(m) = kt_manifest_vector() else {
            return;
        };
        let tm = TokenManager::new(test_db());
        let cache = |m: &GetBlindSignaturePublicKeyResponse| {
            tm.db.connection().unwrap().execute(
                "INSERT OR REPLACE INTO settings (key, value, updated_at) VALUES ('mailbox.libsignal_key_manifest', ?1, 'now')",
                [hex::encode(m.encode_to_vec())],
            ).unwrap();
        };
        cache(&m);
        assert_eq!(
            tm.get_cached_server_key().unwrap().unwrap().key_id,
            "vector-current"
        );
        let mut stripped = m.clone();
        stripped.kt_proof = None;
        cache(&stripped);
        assert!(tm.get_cached_server_key().unwrap().is_none());
    }

    fn schedule(
        attachment: bool,
        gif: bool,
        key: u8,
        start: u64,
    ) -> GetBlindSignaturePublicKeyResponse {
        use chatter_proto::mailbox_v1::BlindSignatureNextKey;
        GetBlindSignaturePublicKeyResponse {
            attachment,
            gif,
            key_id: key.to_string(),
            public_key: vec![key],
            valid_from: start,
            valid_until: start + 12,
            next_key: Some(BlindSignatureNextKey {
                key_id: (key + 1).to_string(),
                public_key: vec![key + 1],
                valid_from: start + 9,
                valid_until: start + 21,
            }),
            ..Default::default()
        }
    }

    #[test]
    fn manifest_refresh_preserves_both_windows_and_successor() {
        for (attachment, gif) in [(false, false), (true, false), (false, true)] {
            let cached = schedule(attachment, gif, 1, 10);
            let mut offered = cached.clone();
            offered.kt_proof = Some(Default::default());
            assert!(!manifest_skipped_rotation(&cached, &offered).unwrap());

            let mutations: [fn(&mut GetBlindSignaturePublicKeyResponse); 7] = [
                |m| m.valid_from += 1,
                |m| m.valid_until += 1,
                |m| m.next_key.as_mut().unwrap().key_id = "3".into(),
                |m| m.next_key.as_mut().unwrap().public_key = vec![3],
                |m| m.next_key.as_mut().unwrap().valid_from += 1,
                |m| m.next_key.as_mut().unwrap().valid_until += 1,
                |m| m.next_key = None,
            ];
            for mutate in mutations {
                let mut changed = offered.clone();
                mutate(&mut changed);
                assert!(manifest_skipped_rotation(&cached, &changed).is_err());
            }
            let mut swapped = offered;
            swapped.next_key = schedule(attachment, gif, 2, 10).next_key;
            assert!(manifest_skipped_rotation(&cached, &swapped).is_err());
            assert!(manifest_skipped_rotation(&cached, &schedule(attachment, gif, 3, 19)).is_err());
        }
    }

    #[test]
    fn manifest_continuity_distinguishes_skipped_rotations_from_contradictions() {
        for (attachment, gif) in [(false, false), (true, false), (false, true)] {
            let cached = schedule(attachment, gif, 1, 10);
            let promoted = schedule(attachment, gif, 2, 19);
            assert!(!manifest_skipped_rotation(&cached, &promoted).unwrap());
            let mut changed = promoted.clone();
            changed.valid_from += 1;
            assert!(manifest_skipped_rotation(&cached, &changed).is_err());
            changed = promoted.clone();
            changed.valid_until += 1;
            assert!(manifest_skipped_rotation(&cached, &changed).is_err());
            changed = promoted.clone();
            changed.public_key = vec![4];
            assert!(manifest_skipped_rotation(&cached, &changed).is_err());
            changed = promoted;
            changed.next_key.as_mut().unwrap().public_key = cached.public_key.clone();
            assert!(manifest_skipped_rotation(&cached, &changed).is_err());

            let mut later = schedule(attachment, gif, 4, 37);
            assert!(manifest_skipped_rotation(&cached, &later).unwrap());
            later.public_key = cached.public_key.clone();
            assert!(manifest_skipped_rotation(&cached, &later).is_err());
        }
    }

    // Noon UTC on an arbitrary day: far enough from midnight for a full hour.
    const NOON: i64 = 20_000 * 86_400 + 43_200;

    fn sign_in(tm: &TokenManager, credential: &str) -> Vec<u8> {
        SettingsRepository::new(tm.db.clone())
            .set_string(crate::storage::settings_keys::DEVICE_AUTH_TOKEN, credential)
            .unwrap();
        tm.quota_session().unwrap().unwrap()
    }

    fn pause_rows(tm: &TokenManager) -> usize {
        let settings = SettingsRepository::new(tm.db.clone());
        let stored = settings.get_all().unwrap();
        stored
            .iter()
            .filter(|(key, _)| crate::storage::settings_keys::QUOTA_PAUSES.contains(&key.as_str()))
            .count()
    }

    #[test]
    fn quota_pause_is_an_hour_at_most_and_ends_with_the_utc_day() {
        let midnight = NOON + 43_200;
        assert_eq!(quota_pause_secs(NOON), 3600);
        assert_eq!(quota_pause_secs(midnight - 3600), 3600);
        assert_eq!(quota_pause_secs(midnight - 600), 630);
        assert_eq!(quota_pause_secs(midnight - 1), 31);
        assert_eq!(quota_pause_secs(midnight), 3600);
        for clock in [i64::MIN, -1, 0, i64::MAX] {
            assert!((31..=3600).contains(&quota_pause_secs(clock)));
        }
    }

    #[test]
    fn stored_quota_pause_runs_out() {
        let tm = TokenManager::new(test_db());
        let session = sign_in(&tm, "credential");
        assert_eq!(tm.quota_pause(&session, NOON).unwrap(), None);

        tm.store_quota_pause(&session, NOON + 3600).unwrap();
        let left = |at: i64| {
            tm.quota_pause(&session, at)
                .unwrap()
                .map(|left| left.as_secs())
        };
        assert_eq!(left(NOON), Some(3600));
        assert_eq!(left(NOON + 3599), Some(1));
        assert_eq!(pause_rows(&tm), 1);
        assert_eq!(left(NOON + 3600), None);
        assert_eq!(pause_rows(&tm), 0);

        // A pause set shortly before midnight is still honoured just after it.
        let midnight = NOON + 43_200;
        tm.store_quota_pause(&session, midnight + 30).unwrap();
        assert_eq!(left(midnight - 600), Some(630));
        assert_eq!(left(midnight + 10), Some(20));
        assert_eq!(left(midnight + 30), None);
    }

    #[test]
    fn stored_quota_pause_is_bound_to_the_sign_in() {
        let tm = TokenManager::new(test_db());
        assert_eq!(tm.quota_session().unwrap(), None);
        let first = sign_in(&tm, "first credential");
        assert_eq!(first.len(), 32);
        assert_eq!(sign_in(&tm, "first credential"), first);

        // A reply filed under the earlier sign-in never pauses the next one,
        // whether that is another account or the same account again.
        tm.store_quota_pause(&first, NOON + 3600).unwrap();
        let second = sign_in(&tm, "second credential");
        assert_ne!(second, first);
        assert_eq!(tm.quota_pause(&second, NOON).unwrap(), None);
        assert_eq!(pause_rows(&tm), 0);
        assert_eq!(tm.quota_pause(&first, NOON).unwrap(), None);

        // Nothing stored names the account or holds the credential.
        tm.store_quota_pause(&second, NOON + 3600).unwrap();
        let settings = SettingsRepository::new(tm.db.clone());
        let row: (i64, Vec<u8>) = settings.get("mailbox.quota_probe_after").unwrap().unwrap();
        assert_eq!(row, (NOON + 3600, second));

        // Signed out there is no sign-in to file a pause under.
        settings
            .delete(crate::storage::settings_keys::DEVICE_AUTH_TOKEN)
            .unwrap();
        assert_eq!(tm.quota_session().unwrap(), None);
    }

    #[test]
    fn damaged_or_distant_quota_pause_is_dropped() {
        let tm = TokenManager::new(test_db());
        let session = sign_in(&tm, "credential");
        let write = |value: &str| {
            tm.db.connection().unwrap().execute(
                "INSERT OR REPLACE INTO settings (key, value, updated_at) VALUES ('mailbox.quota_probe_after', ?1, 'now')",
                [value],
            ).unwrap();
        };
        for damaged in ["corrupt", "{\"until\":1}", "[1]", "[\"soon\",[1]]", "null"] {
            write(damaged);
            assert_eq!(tm.quota_pause(&session, NOON).unwrap(), None, "{damaged}");
            assert_eq!(pause_rows(&tm), 0, "{damaged}");
        }
        // A clock set back, or a forged row, cannot pause for more than an hour
        // or past the end of the UTC day.
        let midnight = NOON + 43_200;
        for (until, now) in [
            (NOON + 3601, NOON),
            (i64::MAX, NOON),
            (i64::MIN, NOON),
            (midnight + 31, midnight - 600),
        ] {
            tm.store_quota_pause(&session, until).unwrap();
            assert_eq!(tm.quota_pause(&session, now).unwrap(), None, "{until}");
            assert_eq!(pause_rows(&tm), 0, "{until}");
        }

        // An unmigrated database has no settings table.
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Database::open(&dir.path().join("tokens.db"), "testpass").unwrap());
        assert!(matches!(
            TokenManager::new(db).quota_pause(&session, NOON),
            Err(MailboxError::Storage(_))
        ));
    }

    #[test]
    fn quota_pauses_are_kept_per_purpose() {
        let mailbox = TokenManager::new(test_db());
        let (attachments, gifs) = (mailbox.for_attachments(), mailbox.for_gifs());
        let session = sign_in(&mailbox, "credential");
        let paused = |tm: &TokenManager| tm.quota_pause(&session, NOON).unwrap().is_some();

        gifs.store_quota_pause(&session, NOON + 3600).unwrap();
        assert!(paused(&gifs) && !paused(&mailbox) && !paused(&attachments));
        mailbox.store_quota_pause(&session, NOON + 60).unwrap();
        assert!(paused(&gifs) && paused(&mailbox) && !paused(&attachments));

        // Lifting one purpose's pause leaves the others in place.
        attachments.clear_quota_pause().unwrap();
        gifs.clear_quota_pause().unwrap();
        assert!(!paused(&gifs) && paused(&mailbox));
        mailbox.clear_quota_pause().unwrap();
        mailbox.clear_quota_pause().unwrap();
        assert_eq!(pause_rows(&mailbox), 0);
    }

    #[test]
    fn manifest_refreshes_on_daily_stride_across_day1_day2_day3() {
        use blind_rsa_signatures::{DefaultRng, KeyPairSha384PSSZeroDeterministic as KeyPair};
        use chatter_proto::mailbox_v1::BlindSignatureNextKey;
        use ed25519_dalek::Signer;

        const HOUR: u64 = 3_600_000_000_000;
        const STRIDE: u64 = 24 * HOUR;
        const LIFETIME: u64 = 48 * HOUR;
        const T0: u64 = 1_700_000_000 * 1_000_000_000;

        let signer = ed25519_dalek::SigningKey::from_bytes(&[77; 32]);
        let pin = signer.verifying_key().to_bytes();

        let keys: Vec<(String, Vec<u8>)> = (1..=5)
            .map(|i| {
                let der = KeyPair::generate(&mut DefaultRng, 2048)
                    .unwrap()
                    .pk
                    .to_der()
                    .unwrap();
                (format!("k{i}"), der)
            })
            .collect();

        let make_manifest = |day: usize| {
            let start = T0 + (day as u64) * STRIDE;
            let mut m = GetBlindSignaturePublicKeyResponse {
                attachment: false,
                gif: false,
                key_id: keys[day].0.clone(),
                public_key: keys[day].1.clone(),
                valid_from: start,
                valid_until: start + LIFETIME,
                next_key: Some(BlindSignatureNextKey {
                    key_id: keys[day + 1].0.clone(),
                    public_key: keys[day + 1].1.clone(),
                    valid_from: start + STRIDE,
                    valid_until: start + STRIDE + LIFETIME,
                }),
                signature: vec![],
                kt_proof: None,
            };
            m.signature = signer
                .sign(&crate::mailbox::blind_signature::manifest_bytes_for_test(
                    &m,
                ))
                .to_bytes()
                .to_vec();
            m
        };

        let manifests: Vec<_> = (0..4).map(make_manifest).collect();

        // Day 0 -> Day 1 -> Day 2 -> Day 3:
        // Within each 24h stride window, the current manifest stays Fresh.
        // Immediately at T + 24h (when next_key activates), the cached manifest
        // stops being Fresh (PromotedFallback) so refresh_server_key fetches
        // the next daily manifest without skipping a rotation or riding next_key
        // down to 1h before expiry.
        for day in 0..3 {
            let current = &manifests[day];
            let next_manifest = &manifests[day + 1];
            let day_start = T0 + (day as u64) * STRIDE;

            for offset in [0, 12 * HOUR, STRIDE - 1] {
                let now = day_start + offset;
                let key = ServerPublicKey::verify_manifest_for_test(current, &pin, now).unwrap();
                assert!(
                    matches!(classify_cached_key(key, now), CachedManifestState::Fresh(k) if k.key_id == keys[day].0),
                    "day {day} offset {offset}: current key must remain fresh before stride boundary"
                );
            }

            // Cross the 24h stride boundary: cached manifest promotes next_key
            // and MUST trigger a refresh instead of returning Fresh.
            let boundary = day_start + STRIDE;
            let promoted =
                ServerPublicKey::verify_manifest_for_test(current, &pin, boundary).unwrap();
            assert!(promoted.is_promoted());
            assert_eq!(promoted.key_id, keys[day + 1].0);
            assert!(
                matches!(
                    classify_cached_key(promoted.clone(), boundary),
                    CachedManifestState::PromotedFallback(_)
                ),
                "day {day}: crossing 24h stride must require manifest refresh"
            );

            // Transient network error during refresh falls back to the
            // authenticated promoted key; InvalidServerKey fails closed.
            let fallback = resolve_refresh_result(
                Err(MailboxError::Network("transient".into())),
                Some(promoted.clone()),
                boundary,
            )
            .expect("transient network failure should fall back to valid promoted key");
            assert_eq!(fallback.key_id, keys[day + 1].0);

            assert!(
                resolve_refresh_result(
                    Err(MailboxError::InvalidServerKey("bad manifest".into())),
                    Some(promoted.clone()),
                    boundary,
                )
                .is_err(),
                "invalid server key must fail closed even with a promoted fallback"
            );

            // Within 1h of promoted key's expiry, fallback is no longer valid.
            let near_expiry = promoted.valid_until - MIN_CACHED_KEY_TTL_NS;
            assert!(
                matches!(
                    classify_cached_key(promoted.clone(), near_expiry),
                    CachedManifestState::NeedsRefresh
                ),
                "promoted key within 1h of expiry must require refresh with no fallback"
            );
            assert!(
                resolve_refresh_result(
                    Err(MailboxError::Network("down".into())),
                    Some(promoted),
                    near_expiry,
                )
                .is_err()
            );

            // Fetching the fresh manifest at the 24h stride boundary advances
            // continuity cleanly with zero skipped rotations.
            assert!(
                !manifest_skipped_rotation(current, next_manifest).unwrap(),
                "day {day} -> {} transition must preserve continuity without skipping rotation",
                day + 1
            );
            let refreshed =
                ServerPublicKey::verify_manifest_for_test(next_manifest, &pin, boundary).unwrap();
            assert!(
                matches!(classify_cached_key(refreshed, boundary), CachedManifestState::Fresh(k) if k.key_id == keys[day + 1].0)
            );
        }
    }

    #[test]
    fn cached_kt_manifest_requires_refresh_once_next_key_activates() {
        use crate::mailbox::blind_signature::tests::kt_manifest_vector;
        let Some(m) = kt_manifest_vector() else {
            return;
        };
        let tm = TokenManager::new(test_db());
        tm.db
            .connection()
            .unwrap()
            .execute(
                "INSERT OR REPLACE INTO settings (key, value, updated_at) VALUES ('mailbox.libsignal_key_manifest', ?1, 'now')",
                [hex::encode(m.encode_to_vec())],
            )
            .unwrap();

        let next = m.next_key.as_ref().unwrap();
        assert_eq!(
            tm.get_cached_server_key_at(m.valid_from)
                .unwrap()
                .unwrap()
                .key_id,
            m.key_id
        );
        assert!(
            tm.get_cached_server_key_at(next.valid_from)
                .unwrap()
                .is_none(),
            "once next_key activates, get_cached_server_key must return None to trigger refresh"
        );
        assert!(matches!(
            tm.get_cached_manifest_state_at(next.valid_from).unwrap(),
            CachedManifestState::PromotedFallback(k) if k.key_id == next.key_id
        ));
    }

    #[test]
    fn test_constants() {
        assert_eq!(DEFAULT_TOKEN_REQUEST_COUNT, 5);
        assert_eq!(MIN_TOKEN_THRESHOLD, 2);
    }
}
