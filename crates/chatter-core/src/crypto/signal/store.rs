//! Signal Protocol store.
//!
//! SignalProtocolStore implementation for identity, prekey, session, and sender key storage.
//! Bridges our SQLite-based KeyStore to libsignal's async store traits.

use async_trait::async_trait;
use libsignal_protocol::{
    CiphertextMessageType, Direction, GenericSignedPreKey, IdentityChange, IdentityKey,
    IdentityKeyPair, IdentityKeyStore, KyberPreKeyId, KyberPreKeyRecord, KyberPreKeyStore,
    PreKeyId, PreKeyRecord, PreKeyStore, ProtocolAddress, ProtocolStore, PublicKey,
    SenderKeyRecord, SenderKeyStore, SessionRecord, SessionStore, SignalProtocolError,
    SignedPreKeyId, SignedPreKeyRecord, SignedPreKeyStore,
};
use std::sync::Arc;
use uuid::Uuid;

use crate::error::{CryptoError, IdentityChangeSource, StorageError};
use crate::storage::KeyStore;
#[cfg(feature = "mesh")]
use crate::storage::mesh_binding_store::MeshBindingStore;
use crate::storage::peer_kt_heads::PermitUse;
use crate::storage::peer_verification::{KtRoute, PeerVerification};
#[cfg(feature = "mesh")]
use chatter_mesh::ids::PeerId;

/// Result type for Signal Protocol operations.
type Result<T> = std::result::Result<T, SignalProtocolError>;

/// A simple error wrapper that implements Send + Sync + UnwindSafe.
///
/// libsignal's ApplicationCallbackError requires UnwindSafe, but rusqlite::Error
/// does not implement it. We wrap the error message as a string to satisfy this.
#[derive(Debug)]
struct StorageCallbackError(String);

impl std::fmt::Display for StorageCallbackError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for StorageCallbackError {}

/// Signal Protocol store wrapping all key storage.
///
/// This struct implements all 6 libsignal storage traits by delegating to our
/// SQLite-based KeyStore. It bridges the async trait interfaces that libsignal
/// expects with our synchronous database operations.
#[derive(Clone)]
pub struct SignalStore {
    key_store: Arc<KeyStore>,
    kt_route: Option<KtRoute>,
    outbound_kt_due_at: i64,
    inbound_kt_due_at: i64,
    authenticated_whisper_receive: bool,
    /// What the message this actor command encrypts may do with a "send
    /// anyway once" permit.
    send: PermitUse,
    /// Mesh ratchets have a device-local address space per signed-in account.
    /// Identity keys remain keyed by the ordinary account ID.
    mesh_owner: Option<String>,
    #[cfg(feature = "mesh")]
    mesh_binding: Option<(Arc<MeshBindingStore>, PeerId)>,
}

impl SignalStore {
    /// Create a new SignalStore wrapping the given KeyStore.
    pub fn new(key_store: Arc<KeyStore>) -> Self {
        Self {
            key_store,
            kt_route: Some(KtRoute::Normal),
            outbound_kt_due_at: 0,
            inbound_kt_due_at: 0,
            authenticated_whisper_receive: false,
            send: PermitUse::Setup,
            mesh_owner: None,
            #[cfg(feature = "mesh")]
            mesh_binding: None,
        }
    }

    /// Use the same local identity key with independent mesh session records.
    /// The caller must first check the peer's persisted Verified binding.
    #[cfg(feature = "mesh")]
    pub fn for_mesh(
        key_store: Arc<KeyStore>,
        binding_store: Arc<MeshBindingStore>,
        owner: String,
        peer: PeerId,
    ) -> Self {
        Self {
            key_store,
            kt_route: Some(KtRoute::Normal),
            outbound_kt_due_at: 0,
            inbound_kt_due_at: 0,
            authenticated_whisper_receive: false,
            send: PermitUse::Setup,
            mesh_owner: Some(owner),
            mesh_binding: Some((binding_store, peer)),
        }
    }

    #[cfg(feature = "mesh")]
    fn mesh_pinned_identity(&self, address: &ProtocolAddress) -> Result<Option<IdentityKey>> {
        let Some((bindings, peer)) = &self.mesh_binding else {
            return Ok(None);
        };
        let Some(owner) = &self.mesh_owner else {
            return Ok(None);
        };
        let Some((account, device, bytes)) = bindings
            .verified_identity(owner, peer)
            .map_err(storage_to_signal_error)?
        else {
            return Ok(None);
        };
        if address.name() != Uuid::from_bytes(account).to_string()
            || address.device_id().to_string() != device.to_string()
        {
            return Ok(None);
        }
        if self
            .key_store
            .get_identity(address.name())
            .map_err(storage_to_signal_error)?
            .is_some_and(|online_key| online_key != bytes)
        {
            return Ok(None);
        }
        IdentityKey::try_from(bytes.as_slice())
            .map(Some)
            .map_err(|_| SignalProtocolError::InvalidProtobufEncoding)
    }

    fn session_address(&self, address: &ProtocolAddress) -> String {
        match &self.mesh_owner {
            Some(owner) => format!("mesh:{owner}:{}:{}", address.name(), address.device_id()),
            None => address_to_string(address),
        }
    }

    fn is_local_account(&self, account: &str) -> Result<bool> {
        let owner = self
            .key_store
            .receive_read("settings", "auth.current_user_id", "CAST(value AS BLOB)")
            .map_err(storage_to_signal_error)?;
        local_account_matches(owner.as_deref(), account)
    }

    pub(crate) fn set_kt_route(&mut self, route: KtRoute) {
        self.kt_route = Some(route);
        self.inbound_kt_due_at = 0;
        self.authenticated_whisper_receive = false;
        self.send = PermitUse::Setup;
    }

    /// Name the message this command encrypts (its bytes before the actor adds
    /// a transparency head). Only a message the user wrote can spend a permit.
    pub(crate) fn set_send(&mut self, plaintext: &[u8], user_message: bool) {
        use sha2::Digest;
        self.send = if user_message {
            PermitUse::Message(sha2::Sha256::digest(plaintext).into())
        } else {
            PermitUse::Other
        };
    }

    pub(crate) fn defer_outbound_kt_until(&mut self, due_at: i64) {
        self.outbound_kt_due_at = due_at;
    }

    pub(crate) fn defer_received_key_until(&mut self, due_at: i64) {
        self.inbound_kt_due_at = due_at;
    }

    pub(crate) fn defer_inbound_kt_route(&mut self) {
        self.kt_route = None;
    }

    // The Whisper trust callback runs after successful ratchet authentication.
    // A differing key can only pass through the archived record callback:
    // save_identity still rejects it. Keep new prekey handshakes strict.
    pub(crate) fn allow_archived_whisper_receive(&mut self) {
        self.authenticated_whisper_receive = true;
    }

    // SSv2 and sealed plaintext do not invoke is_trusted_identity themselves.
    pub(crate) fn require_sendable_peer(
        &self,
        address: &ProtocolAddress,
    ) -> std::result::Result<(), CryptoError> {
        if self
            .is_local_account(address.name())
            .map_err(|e| CryptoError::Protocol(e.to_string()))?
        {
            return Ok(());
        }
        let key = self.key_store.get_identity(address.name())?;
        let Some(key) = key else {
            return Err(CryptoError::SessionNotFound(address.to_string()));
        };
        self.check_outbound_key(
            address.name(),
            u32::from(address.device_id()),
            &key,
            Some(&key),
        )
    }

    /// The same decision is used by the libsignal store callback and operations
    /// which take a raw identity key instead of a Signal session.
    pub(crate) fn require_sendable_key(
        &self,
        peer: &str,
        key: &[u8],
    ) -> std::result::Result<(), CryptoError> {
        if self
            .is_local_account(peer)
            .map_err(|e| CryptoError::Protocol(e.to_string()))?
        {
            let ours = self
                .key_store
                .get_local_identity()?
                .ok_or(CryptoError::NoIdentity)?;
            let identity = IdentityKeyPair::try_from(ours.1.as_slice())
                .map_err(|e| CryptoError::Protocol(e.to_string()))?;
            return if identity.identity_key().serialize().as_ref() == key {
                Ok(())
            } else {
                Err(untrusted_send(peer, 0, None))
            };
        }
        let stored = self.key_store.get_identity(peer)?;
        self.check_outbound_key(peer, 0, key, stored.as_deref())
    }

    fn check_outbound_key(
        &self,
        peer: &str,
        device: u32,
        key: &[u8],
        stored: Option<&[u8]>,
    ) -> std::result::Result<(), CryptoError> {
        if let Some((candidate, source, device_id)) =
            self.key_store.get_pending_identity_change(peer)?
        {
            return Err(CryptoError::UntrustedIdentity {
                peer_id: peer.to_owned(),
                device_id,
                new_identity_key: Some(candidate),
                attribution: IdentityChangeSource::from_db_str(&source),
            });
        }
        // A head this peer sent exposed a split view, or the server kept
        // refusing to prove it. Any key we verified for them may come from
        // the operator's other branch.
        match self.key_store.peer_kt_block(peer)? {
            None => {}
            Some(crate::storage::peer_kt_heads::KtBlock::Unverified)
                if self.key_store.use_kt_permit(peer, self.send) => {}
            Some(_) => return Err(untrusted_send(peer, device, None)),
        }
        let state = self.key_store.peer_verification(peer, key)?;
        match state {
            PeerVerification::Rejected => Err(untrusted_send(peer, device, None)),
            PeerVerification::UnverifiedInbound => {
                self.key_store.enqueue_kt_at(
                    peer,
                    key,
                    self.kt_route.ok_or_else(|| {
                        CryptoError::Protocol("outbound verification route absent".into())
                    })?,
                    self.outbound_kt_due_at,
                )?;
                Err(CryptoError::KeyVerificationPending {
                    peer_id: peer.to_owned(),
                })
            }
            permitted => {
                if permitted == PeerVerification::Legacy {
                    self.key_store.enqueue_kt_at(
                        peer,
                        key,
                        self.kt_route.ok_or_else(|| {
                            CryptoError::Protocol("outbound verification route absent".into())
                        })?,
                        self.outbound_kt_due_at,
                    )?;
                }
                if stored.is_some_and(|old| old != key) {
                    return Err(untrusted_send(peer, device, None));
                }
                Ok(())
            }
        }
    }

    /// Get the underlying KeyStore.
    pub fn key_store(&self) -> Arc<KeyStore> {
        self.key_store.clone()
    }
}

// The persisted owner is the same account fence used at receive commit. A
// malformed owner must not silently downgrade self identity to peer TOFU.
fn local_account_matches(owner: Option<&[u8]>, account: &str) -> Result<bool> {
    match owner {
        None => Ok(false), // unregistered stores have no account identity yet
        Some(bytes) => serde_json::from_slice::<String>(bytes)
            .map(|owner| owner == account)
            .map_err(|_| SignalProtocolError::InvalidProtobufEncoding),
    }
}

/// Convert a ProtocolAddress to the string format used by KeyStore.
///
/// Format: "name:device_id"
fn address_to_string(address: &ProtocolAddress) -> String {
    format!("{}:{}", address.name(), address.device_id())
}

/// Convert a StorageError to a SignalProtocolError.
pub(crate) fn storage_to_signal_error(e: StorageError) -> SignalProtocolError {
    SignalProtocolError::ApplicationCallbackError(
        "storage",
        Box::new(StorageCallbackError(e.to_string())),
    )
}

fn untrusted_send(peer: &str, device: u32, key: Option<Vec<u8>>) -> CryptoError {
    CryptoError::UntrustedIdentity {
        peer_id: peer.to_owned(),
        device_id: device,
        new_identity_key: key,
        attribution: IdentityChangeSource::ServerClaimed,
    }
}

#[derive(Debug, thiserror::Error)]
enum OutboundTrustError {
    #[error("Key verification pending for {0}")]
    Pending(String),
    #[error("Untrusted identity for {peer_id}:{device_id}")]
    Changed {
        peer_id: String,
        device_id: u32,
        candidate: Option<Vec<u8>>,
        attribution: IdentityChangeSource,
    },
}

fn outbound_callback_error(error: CryptoError) -> SignalProtocolError {
    let cause = match error {
        CryptoError::KeyVerificationPending { peer_id } => OutboundTrustError::Pending(peer_id),
        CryptoError::UntrustedIdentity {
            peer_id,
            device_id,
            new_identity_key,
            attribution,
        } => OutboundTrustError::Changed {
            peer_id,
            device_id,
            candidate: new_identity_key,
            attribution,
        },
        CryptoError::Storage(error) => return storage_to_signal_error(error),
        error => return SignalProtocolError::InvalidState("outbound identity", error.to_string()),
    };
    SignalProtocolError::ApplicationCallbackError("is_trusted_identity", Box::new(cause))
}

/// A failed read or write of our own store inside a libsignal callback
/// ([`storage_to_signal_error`]), as the transient storage error it is.
/// `None` for every other error. Without this a locked or failing database
/// during decrypt read as a bad envelope or a session desync, and the inbox
/// dropped a message a later delivery could have decrypted.
pub(crate) fn storage_callback_error(error: &SignalProtocolError) -> Option<CryptoError> {
    let SignalProtocolError::ApplicationCallbackError(_, cause) = error else {
        return None;
    };
    let cause: &dyn std::error::Error = cause.as_ref();
    cause.downcast_ref::<StorageCallbackError>().map(|cause| {
        CryptoError::Storage(StorageError::InvalidData(format!("signal store: {cause}")))
    })
}

pub(crate) fn outbound_identity_error(error: &SignalProtocolError) -> Option<CryptoError> {
    let SignalProtocolError::ApplicationCallbackError(_, cause) = error else {
        return None;
    };
    let cause: &dyn std::error::Error = cause.as_ref();
    Some(match cause.downcast_ref::<OutboundTrustError>()? {
        OutboundTrustError::Pending(peer_id) => CryptoError::KeyVerificationPending {
            peer_id: peer_id.clone(),
        },
        OutboundTrustError::Changed {
            peer_id,
            device_id,
            candidate,
            attribution,
        } => CryptoError::UntrustedIdentity {
            peer_id: peer_id.clone(),
            device_id: *device_id,
            new_identity_key: candidate.clone(),
            attribution: *attribution,
        },
    })
}

// =============================================================================
// IdentityKeyStore
// =============================================================================

#[async_trait(?Send)]
impl IdentityKeyStore for SignalStore {
    async fn get_identity_key_pair(&self) -> Result<IdentityKeyPair> {
        let (_, key_pair_bytes) = self
            .key_store
            .get_local_identity()
            .map_err(storage_to_signal_error)?
            .ok_or(SignalProtocolError::InvalidState(
                "get_identity_key_pair",
                "no local identity".to_string(),
            ))?;

        IdentityKeyPair::try_from(key_pair_bytes.as_slice())
            .map_err(|_| SignalProtocolError::InvalidProtobufEncoding)
    }

    async fn get_local_registration_id(&self) -> Result<u32> {
        let (registration_id, _) = self
            .key_store
            .get_local_identity()
            .map_err(storage_to_signal_error)?
            .ok_or(SignalProtocolError::InvalidState(
                "get_local_registration_id",
                "no local identity".to_string(),
            ))?;

        Ok(registration_id)
    }

    async fn save_identity(
        &mut self,
        address: &ProtocolAddress,
        identity: &IdentityKey,
    ) -> Result<IdentityChange> {
        // SECURITY: identity keys are pinned per ACCOUNT (bare user id), not per
        // (user, device). Chatter's linked devices all share the primary's
        // identity key, so every legitimate device of a user presents the same
        // key. Per-account keying means a device presenting a DIFFERENT key — a
        // server-injected "ghost" device — fails is_trusted_identity and is
        // never encrypted to. (Sessions/prekeys/sender-keys remain per-device.)
        let account = address.name();
        if self.mesh_owner.is_some() {
            // A mesh bundle may never introduce or replace an account identity.
            // Verification pins it before libsignal gets the bundle.
            #[cfg(feature = "mesh")]
            if self.mesh_pinned_identity(address)?.as_ref() != Some(identity) {
                return Err(SignalProtocolError::UntrustedIdentity(address.clone()));
            }
            return Ok(IdentityChange::from_changed(false));
        }
        let is_local = self.is_local_account(account)?;
        if is_local && self.get_identity_key_pair().await?.identity_key() != identity {
            return Err(SignalProtocolError::UntrustedIdentity(address.clone()));
        }
        if self.authenticated_whisper_receive
            && self
                .key_store
                .get_identity(account)
                .map_err(storage_to_signal_error)?
                .is_some_and(|old| old.as_slice() != identity.serialize().as_ref())
        {
            return Err(SignalProtocolError::UntrustedIdentity(address.clone()));
        }
        let key_changed = self
            .key_store
            .save_routed_identity(
                account,
                &identity.serialize(),
                self.kt_route.filter(|_| !is_local),
            )
            .map_err(storage_to_signal_error)?;

        if key_changed {
            tracing::warn!(
                account = %account,
                "Identity key changed - archiving all device sessions for re-establishment"
            );
            // The safety number no longer matches the new key, so any prior
            // manual verification is stale — clear it (the MITM/re-registration
            // signal the verification system exists to surface).
            self.key_store
                .unverify_peer(account)
                .map_err(storage_to_signal_error)?;
            // A re-key invalidates EVERY device session for this account, not
            // just the device whose message surfaced the change. Archive each
            // (not delete) so in-transit messages under the old ratchet still
            // decrypt while forcing new session establishment for all devices.
            for (addr, record_bytes) in self
                .key_store
                .list_sessions_for_user(account)
                .map_err(storage_to_signal_error)?
            {
                let mut record = SessionRecord::deserialize(&record_bytes)?;
                record.archive_current_state()?;
                self.key_store
                    .store_session(&addr, &record.serialize()?)
                    .map_err(storage_to_signal_error)?;
            }
        }

        Ok(IdentityChange::from_changed(key_changed))
    }

    async fn record_received_identity(
        &mut self,
        address: &ProtocolAddress,
        identity: &IdentityKey,
    ) -> Result<()> {
        if self.mesh_owner.is_some() || self.is_local_account(address.name())? {
            return Ok(());
        }
        let peer = address.name();
        let observed = identity.serialize();
        let route = self.kt_route.unwrap_or(KtRoute::AnonymousTor);
        match self
            .key_store
            .get_identity(peer)
            .map_err(storage_to_signal_error)?
        {
            Some(pinned) if pinned.as_slice() != observed.as_ref() => self
                .key_store
                .enqueue_archived_kt(peer, &pinned, &observed, route, self.inbound_kt_due_at)
                .map_err(storage_to_signal_error),
            Some(_) => self
                .key_store
                .enqueue_inbound_kt(peer, &observed, route, self.inbound_kt_due_at)
                .map_err(storage_to_signal_error),
            None => Ok(()),
        }
    }

    async fn is_trusted_identity(
        &self,
        address: &ProtocolAddress,
        identity: &IdentityKey,
        direction: Direction,
    ) -> Result<bool> {
        #[cfg(feature = "mesh")]
        if self.mesh_owner.is_some() {
            return Ok(self.mesh_pinned_identity(address)?.as_ref() == Some(identity));
        }
        // Per-account keying (see save_identity): trust is evaluated against the
        // account's single pinned identity key, so a ghost device with a
        // divergent key is rejected regardless of its device id.
        //
        // LOAD-BEARING: `address.name()` (account) — NOT libsignal's default
        // `address.to_string()` (account.device). Switching it silently lets a
        // server-injected device TOFU-trust and receive fan-out. Compiles
        // either way; guarded only by
        // `tests/round3_security_e2e.rs::ghost_device_with_divergent_identity_is_untrusted`.
        // Provisioning and SVR restore share the account identity key. Use
        // that local anchor even before the first self sync and even if a
        // legacy remote self row was poisoned. Never trust a device's TOFU key.
        if self.is_local_account(address.name())? {
            return Ok(self.get_identity_key_pair().await?.identity_key() == identity);
        }
        let stored_key = self
            .key_store
            .get_identity(address.name())
            .map_err(storage_to_signal_error)?;

        if matches!(direction, Direction::Sending) {
            self.check_outbound_key(
                address.name(),
                u32::from(address.device_id()),
                &identity.serialize(),
                stored_key.as_deref(),
            )
            .map_err(outbound_callback_error)?;
            return Ok(true);
        }

        match stored_key {
            None => Ok(self.mesh_owner.is_none()), // mesh never accepts TOFU
            Some(bytes) => {
                let stored_identity = IdentityKey::try_from(bytes.as_slice())
                    .map_err(|_| SignalProtocolError::InvalidProtobufEncoding)?;
                Ok(&stored_identity == identity || self.authenticated_whisper_receive)
            }
        }
    }

    async fn get_identity(&self, address: &ProtocolAddress) -> Result<Option<IdentityKey>> {
        #[cfg(feature = "mesh")]
        if self.mesh_owner.is_some() {
            return self.mesh_pinned_identity(address);
        }
        if self.is_local_account(address.name())? {
            return Ok(Some(*self.get_identity_key_pair().await?.identity_key()));
        }
        let stored_key = self
            .key_store
            .get_identity(address.name())
            .map_err(storage_to_signal_error)?;

        match stored_key {
            None => Ok(None),
            Some(bytes) => {
                let identity = IdentityKey::try_from(bytes.as_slice())
                    .map_err(|_| SignalProtocolError::InvalidProtobufEncoding)?;
                Ok(Some(identity))
            }
        }
    }
}

// =============================================================================
// PreKeyStore
// =============================================================================

#[async_trait(?Send)]
impl PreKeyStore for SignalStore {
    async fn get_pre_key(&self, prekey_id: PreKeyId) -> Result<PreKeyRecord> {
        let id: u32 = prekey_id.into();
        #[cfg(feature = "mesh")]
        if let (Some(owner), Some((bindings, _))) = (&self.mesh_owner, &self.mesh_binding) {
            let bytes = bindings
                .mesh_prekey(owner, 1, id)
                .map_err(storage_to_signal_error)?
                .ok_or(SignalProtocolError::InvalidPreKeyId)?;
            return PreKeyRecord::deserialize(&bytes);
        }
        let record_bytes = self
            .key_store
            .get_prekey(id)
            .map_err(storage_to_signal_error)?
            .ok_or(SignalProtocolError::InvalidPreKeyId)?;

        PreKeyRecord::deserialize(&record_bytes)
    }

    async fn save_pre_key(&mut self, prekey_id: PreKeyId, record: &PreKeyRecord) -> Result<()> {
        let id: u32 = prekey_id.into();
        #[cfg(feature = "mesh")]
        if let (Some(owner), Some((bindings, _))) = (&self.mesh_owner, &self.mesh_binding) {
            return bindings
                .save_mesh_prekey(owner, 1, id, &record.serialize()?)
                .map_err(storage_to_signal_error);
        }
        self.key_store
            .save_prekey(id, &record.serialize()?)
            .map_err(storage_to_signal_error)?;
        Ok(())
    }

    async fn remove_pre_key(&mut self, prekey_id: PreKeyId) -> Result<()> {
        let id: u32 = prekey_id.into();
        #[cfg(feature = "mesh")]
        if let (Some(owner), Some((bindings, _))) = (&self.mesh_owner, &self.mesh_binding) {
            return bindings
                .consume_mesh_prekey(owner, id)
                .map_err(storage_to_signal_error);
        }
        self.key_store
            .remove_prekey(id)
            .map_err(storage_to_signal_error)?;
        Ok(())
    }
}

// =============================================================================
// SignedPreKeyStore
// =============================================================================

#[async_trait(?Send)]
impl SignedPreKeyStore for SignalStore {
    async fn get_signed_pre_key(
        &self,
        signed_prekey_id: SignedPreKeyId,
    ) -> Result<SignedPreKeyRecord> {
        let id: u32 = signed_prekey_id.into();
        #[cfg(feature = "mesh")]
        if let (Some(owner), Some((bindings, _))) = (&self.mesh_owner, &self.mesh_binding) {
            let bytes = bindings
                .mesh_prekey(owner, 2, id)
                .map_err(storage_to_signal_error)?
                .ok_or(SignalProtocolError::InvalidSignedPreKeyId)?;
            return SignedPreKeyRecord::deserialize(&bytes);
        }
        let record_bytes = self
            .key_store
            .get_signed_prekey(id)
            .map_err(storage_to_signal_error)?
            .ok_or(SignalProtocolError::InvalidSignedPreKeyId)?;

        SignedPreKeyRecord::deserialize(&record_bytes)
    }

    async fn save_signed_pre_key(
        &mut self,
        signed_prekey_id: SignedPreKeyId,
        record: &SignedPreKeyRecord,
    ) -> Result<()> {
        let id: u32 = signed_prekey_id.into();
        #[cfg(feature = "mesh")]
        if let (Some(owner), Some((bindings, _))) = (&self.mesh_owner, &self.mesh_binding) {
            return bindings
                .save_mesh_prekey(owner, 2, id, &record.serialize()?)
                .map_err(storage_to_signal_error);
        }
        self.key_store
            .save_signed_prekey(id, &record.serialize()?)
            .map_err(storage_to_signal_error)?;
        Ok(())
    }
}

// =============================================================================
// KyberPreKeyStore
// =============================================================================

#[async_trait(?Send)]
impl KyberPreKeyStore for SignalStore {
    async fn get_kyber_pre_key(&self, kyber_prekey_id: KyberPreKeyId) -> Result<KyberPreKeyRecord> {
        let id: u32 = kyber_prekey_id.into();
        #[cfg(feature = "mesh")]
        if let (Some(owner), Some((bindings, _))) = (&self.mesh_owner, &self.mesh_binding) {
            let bytes = bindings
                .mesh_prekey(owner, 3, id)
                .map_err(storage_to_signal_error)?
                .ok_or(SignalProtocolError::InvalidKyberPreKeyId)?;
            return KyberPreKeyRecord::deserialize(&bytes);
        }
        let record_bytes = self
            .key_store
            .get_kyber_prekey(id)
            .map_err(storage_to_signal_error)?
            .ok_or(SignalProtocolError::InvalidKyberPreKeyId)?;

        KyberPreKeyRecord::deserialize(&record_bytes)
    }

    async fn save_kyber_pre_key(
        &mut self,
        kyber_prekey_id: KyberPreKeyId,
        record: &KyberPreKeyRecord,
    ) -> Result<()> {
        let id: u32 = kyber_prekey_id.into();
        #[cfg(feature = "mesh")]
        if let (Some(owner), Some((bindings, _))) = (&self.mesh_owner, &self.mesh_binding) {
            return bindings
                .save_mesh_prekey(owner, 3, id, &record.serialize()?)
                .map_err(storage_to_signal_error);
        }
        self.key_store
            .save_kyber_prekey(id, &record.serialize()?)
            .map_err(storage_to_signal_error)?;
        Ok(())
    }

    async fn mark_kyber_pre_key_used(
        &mut self,
        kyber_prekey_id: KyberPreKeyId,
        ec_prekey_id: SignedPreKeyId,
        base_key: &PublicKey,
    ) -> Result<()> {
        let kyber_id: u32 = kyber_prekey_id.into();
        let ec_id: u32 = ec_prekey_id.into();

        #[cfg(feature = "mesh")]
        if let (Some(owner), Some((bindings, _))) = (&self.mesh_owner, &self.mesh_binding) {
            return bindings
                .mark_mesh_kyber_used(owner, kyber_id, ec_id, &base_key.serialize())
                .map_err(|e| match e {
                    StorageError::InvalidData(_) => SignalProtocolError::InvalidMessage(
                        CiphertextMessageType::PreKey,
                        "reused base key".to_string(),
                    ),
                    other => storage_to_signal_error(other),
                });
        }

        self.key_store
            .mark_kyber_prekey_used(kyber_id, ec_id, &base_key.serialize())
            .map_err(|e| {
                // Check if this is a key reuse error
                if let StorageError::InvalidData(_) = e {
                    SignalProtocolError::InvalidMessage(
                        CiphertextMessageType::PreKey,
                        "reused base key".to_string(),
                    )
                } else {
                    storage_to_signal_error(e)
                }
            })?;
        Ok(())
    }
}

// =============================================================================
// SessionStore
// =============================================================================

#[async_trait(?Send)]
impl SessionStore for SignalStore {
    async fn load_session(&self, address: &ProtocolAddress) -> Result<Option<SessionRecord>> {
        #[cfg(feature = "mesh")]
        if self.mesh_owner.is_some() && self.mesh_pinned_identity(address)?.is_none() {
            return Err(SignalProtocolError::UntrustedIdentity(address.clone()));
        }
        let address_str = self.session_address(address);

        let record_bytes = self
            .key_store
            .load_session(&address_str)
            .map_err(storage_to_signal_error)?;

        match record_bytes {
            None => Ok(None),
            Some(bytes) => {
                let record = SessionRecord::deserialize(&bytes)?;
                Ok(Some(record))
            }
        }
    }

    async fn store_session(
        &mut self,
        address: &ProtocolAddress,
        record: &SessionRecord,
    ) -> Result<()> {
        #[cfg(feature = "mesh")]
        if self.mesh_owner.is_some() && self.mesh_pinned_identity(address)?.is_none() {
            return Err(SignalProtocolError::UntrustedIdentity(address.clone()));
        }
        let address_str = self.session_address(address);
        self.key_store
            .store_session(&address_str, &record.serialize()?)
            .map_err(storage_to_signal_error)?;
        Ok(())
    }
}

// =============================================================================
// SenderKeyStore
// =============================================================================

#[async_trait(?Send)]
impl SenderKeyStore for SignalStore {
    async fn store_sender_key(
        &mut self,
        sender: &ProtocolAddress,
        distribution_id: Uuid,
        record: &SenderKeyRecord,
    ) -> Result<()> {
        let sender_str = address_to_string(sender);
        let distribution_str = distribution_id.to_string();

        self.key_store
            .store_sender_key(&sender_str, &distribution_str, &record.serialize()?)
            .map_err(storage_to_signal_error)?;
        Ok(())
    }

    async fn load_sender_key(
        &mut self,
        sender: &ProtocolAddress,
        distribution_id: Uuid,
    ) -> Result<Option<SenderKeyRecord>> {
        let sender_str = address_to_string(sender);
        let distribution_str = distribution_id.to_string();

        let record_bytes = self
            .key_store
            .load_sender_key(&sender_str, &distribution_str)
            .map_err(storage_to_signal_error)?;

        match record_bytes {
            None => Ok(None),
            Some(bytes) => {
                let record = SenderKeyRecord::deserialize(&bytes)?;
                Ok(Some(record))
            }
        }
    }
}

// =============================================================================
// ProtocolStore (marker trait)
// =============================================================================

impl ProtocolStore for SignalStore {}

/// Private write overlay for an exact sealed-envelope admission check. Both
/// clones share the overlay, but no identity/session write reaches SQLite until
/// commit. Kept inside the single-threaded Signal actor for the whole batch.
#[derive(Clone)]
pub(crate) struct StagedSignalStore {
    base: SignalStore,
    sessions: std::rc::Rc<std::cell::RefCell<Vec<(ProtocolAddress, SessionRecord)>>>,
    identities: std::rc::Rc<std::cell::RefCell<Vec<(ProtocolAddress, IdentityKey)>>>,
}
impl StagedSignalStore {
    pub(crate) fn new(base: SignalStore) -> Self {
        Self {
            base,
            sessions: Default::default(),
            identities: Default::default(),
        }
    }
    /// Caller marks submission before committing, retaining conservative
    /// uncertainty on storage failure. All envelope admission precedes this.
    pub(crate) async fn commit(&mut self) -> Result<()> {
        // Match the base store's account anchor checks before entering SQLite.
        // Mesh identities are pre-pinned and must never be introduced here.
        let staged_identities = self.identities.borrow().clone();
        for (address, identity) in &staged_identities {
            if self.base.is_local_account(address.name())?
                && self.base.get_identity_key_pair().await?.identity_key() != identity
            {
                return Err(SignalProtocolError::UntrustedIdentity(address.clone()));
            }
            #[cfg(feature = "mesh")]
            if self.base.mesh_owner.is_some()
                && self.base.mesh_pinned_identity(address)?.as_ref() != Some(identity)
            {
                return Err(SignalProtocolError::UntrustedIdentity(address.clone()));
            }
        }
        #[cfg(feature = "mesh")]
        for (address, _) in self.sessions.borrow().iter() {
            if self.base.mesh_owner.is_some() && self.base.mesh_pinned_identity(address)?.is_none()
            {
                return Err(SignalProtocolError::UntrustedIdentity(address.clone()));
            }
        }
        let identities = if self.base.mesh_owner.is_some() {
            Vec::new()
        } else {
            staged_identities
                .iter()
                .map(|(address, identity)| {
                    (address.name().to_owned(), identity.serialize().to_vec())
                })
                .collect::<Vec<_>>()
        };
        let sessions = self
            .sessions
            .borrow()
            .iter()
            .map(|(address, record)| Ok((self.base.session_address(address), record.serialize()?)))
            .collect::<Result<Vec<_>>>()?;
        self.base
            .key_store
            .commit_signal_send(&identities, &sessions)
            .map_err(storage_to_signal_error)
    }
}
#[async_trait(?Send)]
impl SessionStore for StagedSignalStore {
    async fn load_session(&self, address: &ProtocolAddress) -> Result<Option<SessionRecord>> {
        if let Some((_, record)) = self.sessions.borrow().iter().find(|(a, _)| a == address) {
            return Ok(Some(record.clone()));
        }
        self.base.load_session(address).await
    }
    async fn store_session(
        &mut self,
        address: &ProtocolAddress,
        record: &SessionRecord,
    ) -> Result<()> {
        // Serialize now too, so malformed staged state cannot be admitted.
        record.serialize()?;
        let mut sessions = self.sessions.borrow_mut();
        if let Some((_, old)) = sessions.iter_mut().find(|(a, _)| a == address) {
            *old = record.clone();
        } else {
            sessions.push((address.clone(), record.clone()));
        }
        Ok(())
    }
}
#[async_trait(?Send)]
impl IdentityKeyStore for StagedSignalStore {
    async fn get_identity_key_pair(&self) -> Result<IdentityKeyPair> {
        self.base.get_identity_key_pair().await
    }
    async fn get_local_registration_id(&self) -> Result<u32> {
        self.base.get_local_registration_id().await
    }
    async fn get_identity(&self, address: &ProtocolAddress) -> Result<Option<IdentityKey>> {
        if let Some((_, identity)) = self
            .identities
            .borrow()
            .iter()
            .find(|(a, _)| a.name() == address.name())
        {
            return Ok(Some(*identity));
        }
        self.base.get_identity(address).await
    }
    async fn is_trusted_identity(
        &self,
        address: &ProtocolAddress,
        identity: &IdentityKey,
        direction: Direction,
    ) -> Result<bool> {
        if let Some((_, staged)) = self
            .identities
            .borrow()
            .iter()
            .find(|(a, _)| a.name() == address.name())
        {
            if staged != identity {
                return Ok(false);
            }
        }
        self.base
            .is_trusted_identity(address, identity, direction)
            .await
    }
    async fn save_identity(
        &mut self,
        address: &ProtocolAddress,
        identity: &IdentityKey,
    ) -> Result<IdentityChange> {
        if self.base.is_local_account(address.name())?
            && self.base.get_identity_key_pair().await?.identity_key() != identity
        {
            return Err(SignalProtocolError::UntrustedIdentity(address.clone()));
        }
        let changed = self
            .get_identity(address)
            .await?
            .is_some_and(|old| old != *identity);
        let mut identities = self.identities.borrow_mut();
        if let Some((_, old)) = identities
            .iter_mut()
            .find(|(a, _)| a.name() == address.name())
        {
            *old = *identity;
        } else {
            identities.push((address.clone(), *identity));
        }
        Ok(IdentityChange::from_changed(changed))
    }
}

#[path = "receive_store.rs"]
pub(crate) mod receive;

#[cfg(test)]
mod own_identity_regressions {
    use super::*;

    #[tokio::test]
    async fn own_devices_use_local_anchor_even_with_absent_or_poisoned_self_pin() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let db = Arc::new(crate::storage::Database::open(file.path(), "fixture").unwrap());
        db.run_migrations().unwrap();
        let own = crate::domain::ids::UserId::new().to_string();
        crate::storage::SettingsRepository::new(db.clone())
            .set_string("auth.current_user_id", &own)
            .unwrap();
        let keys = Arc::new(KeyStore::new(db));
        let mut rng = rand::rng();
        let local = IdentityKeyPair::generate(&mut rng);
        let ghost = IdentityKeyPair::generate(&mut rng);
        keys.set_local_identity(1, &local.serialize()).unwrap();
        let mut store = SignalStore::new(keys.clone());
        let linked =
            ProtocolAddress::new(own.clone(), libsignal_protocol::DeviceId::new(2).unwrap());
        assert!(
            store
                .is_trusted_identity(&linked, local.identity_key(), Direction::Receiving)
                .await
                .unwrap()
        );
        assert!(
            !store
                .is_trusted_identity(&linked, ghost.identity_key(), Direction::Receiving)
                .await
                .unwrap()
        );
        keys.save_identity(&own, &ghost.identity_key().serialize())
            .unwrap();
        assert_eq!(
            store.get_identity(&linked).await.unwrap(),
            Some(*local.identity_key())
        );
        assert!(
            store
                .save_identity(&linked, ghost.identity_key())
                .await
                .is_err()
        );
        // The CAS receive overlay must have exactly the same anchor.
        let mut receive = super::receive::ReceiveStore::new(store);
        assert!(
            receive
                .is_trusted_identity(&linked, local.identity_key(), Direction::Receiving)
                .await
                .unwrap()
        );
        assert!(
            !receive
                .is_trusted_identity(&linked, ghost.identity_key(), Direction::Receiving)
                .await
                .unwrap()
        );
        assert!(
            receive
                .save_identity(&linked, ghost.identity_key())
                .await
                .is_err()
        );
        assert!(
            receive
                .save_identity(&linked, local.identity_key())
                .await
                .is_ok()
        );
    }
}
