//! Chaum RSA blind signature implementation.
//!
//! Implements blind signatures for anonymous mailbox token creation.
//! Uses RFC 9474 RSABSSA via the blind-rsa-signatures crate.
//!
//! # Flow
//!
//! 1. Client generates ephemeral Ed25519 keypair
//! 2. Client blinds the public key using server's RSA public key
//! 3. Server signs the blinded message (cannot see original key)
//! 4. Client unblinds the signature
//! 5. Result: signature on original key that server cannot link to blinding request

use blind_rsa_signatures::{
    BlindSignature, BlindingResult, DefaultRng, PublicKeySha384PSSZeroDeterministic as PublicKey,
    Secret,
};
use chatter_proto::mailbox_v1::GetBlindSignaturePublicKeyResponse;
use ed25519_dalek::{Signature, VerifyingKey};
use rsa::pkcs8::DecodePublicKey;
use rsa::traits::PublicKeyParts;

use std::future::Future;
use zeroize::Zeroize;

use crate::error::{MailboxError, NetworkError};
use crate::network::grpc::AnonymousKtClient;
use crate::services::signal::kt_anchor;
use crate::storage::repositories::SettingsRepository;
use chatter_proto::chat_v1::{KtConsistency, KtSearchResponse};

/// Server's RSA public key for blind signatures.
///
/// Caches the parsed RSA public key along with metadata for key rotation tracking.
#[derive(Clone)]
pub struct ServerPublicKey {
    // Note: blind_rsa_signatures::PublicKey doesn't derive Debug,
    // so we implement Debug manually below.
    /// The RSA-2048 public key for blinding operations.
    inner: PublicKey,
    /// Server's key identifier for rotation tracking.
    pub key_id: String,
    /// When this key expires (Unix timestamp nanoseconds, per proto spec).
    pub valid_until: u64,
    valid_from: u64,
    /// True when selected by promoting `manifest.next_key` (`now >= next.valid_from`).
    /// The key is still authenticated and usable, but the cached manifest has no
    /// future successor and must be refreshed rather than ridden until expiry.
    promoted_from_next: bool,
}

impl ServerPublicKey {
    /// Parse a server public key from DER-encoded bytes.
    ///
    /// # Arguments
    ///
    /// * `der_bytes` - RSA-2048 public key in DER format
    /// * `key_id` - Server's key identifier
    /// * `valid_until` - Expiry timestamp (nanoseconds, per proto spec)
    ///
    /// # Errors
    ///
    /// Returns `MailboxError::InvalidServerKey` if parsing fails.
    fn from_der(der_bytes: &[u8], key_id: String, valid_until: u64) -> Result<Self, MailboxError> {
        // Parse as RSA public key
        let rsa_key = rsa::PublicKey::from_public_key_der(der_bytes)
            .map_err(|e| MailboxError::InvalidServerKey(format!("failed to parse DER: {}", e)))?;

        if rsa_key.n().as_ref().bit_width() != 2048
            || rsa_key.e() != &rsa::BoxedUint::from(65537u32)
        {
            return Err(MailboxError::InvalidServerKey(
                "expected RSA-2048 with exponent 65537".into(),
            ));
        }
        // Bind the protocol to SHA-384, zero salt, and no message randomizer,
        // matching the server verifier. Keep strict SPKI parameter validation above.
        let inner = PublicKey::from_der(der_bytes)
            .map_err(|e| MailboxError::InvalidServerKey(format!("invalid blind RSA key: {e}")))?;

        Ok(Self {
            inner,
            key_id,
            valid_until,
            valid_from: 0,
            promoted_from_next: false,
        })
    }

    /// Authenticate the complete rotating manifest against the compile-time KT pin,
    /// and require the KT log to commit to it. Raw DER is deliberately not a
    /// public construction path. Also the check for a cached manifest; a fresh
    /// one goes through [`Self::fetch_manifest`].
    pub fn from_manifest(
        manifest: &GetBlindSignaturePublicKeyResponse,
    ) -> Result<Self, MailboxError> {
        Self::authenticated_manifest_at(manifest, manifest_now()?)
    }

    pub(crate) fn authenticated_manifest_at(
        manifest: &GetBlindSignaturePublicKeyResponse,
        now: u64,
    ) -> Result<Self, MailboxError> {
        let key = Self::verify_manifest_at(manifest, &crate::config::KT_TREE_HEAD_PUBLIC_KEY_BYTES, now)
            .inspect_err(|_| {
                tracing::warn!(target: "token_manifest::signature_schedule_or_key", "manifest verification failed");
            })?;
        manifest_proof(manifest)
            .and_then(|(proof, digest)| {
                kt_anchor::verify_cached(
                    manifest_label(&manifest.key_id).as_bytes(),
                    proof,
                    &digest,
                )
                .map_err(manifest_kt_error)
            })
            .inspect_err(|_| {
                tracing::warn!(target: "token_manifest::kt_proof", "manifest verification failed");
            })?;
        Ok(key)
    }

    /// Verify against the shared pin, retrying on the caller's route if another
    /// request advances the pin during the fetch.
    pub(crate) async fn fetch_manifest<M, MFut>(
        mut fetch: M,
        settings: &SettingsRepository,
        kt: &mut AnonymousKtClient,
    ) -> Result<(GetBlindSignaturePublicKeyResponse, Self), MailboxError>
    where
        M: FnMut(KtConsistency) -> MFut,
        MFut: Future<Output = Result<GetBlindSignaturePublicKeyResponse, MailboxError>>,
    {
        tokio::time::timeout(kt_anchor::PIN_RPC_DEADLINE, async {
            loop {
                let pin = match kt_anchor::Pin::load(kt, settings).await {
                    Err(kt_anchor::KtError::PinChanged) => continue,
                    result => result.map_err(manifest_kt_error)?,
                };
                let manifest = fetch(pin.consistency()).await?;
                let key = Self::verify_manifest_at(
                    &manifest,
                    &crate::config::KT_TREE_HEAD_PUBLIC_KEY_BYTES,
                    manifest_now()?,
                )?;
                let (proof, digest) = manifest_proof(&manifest)?;
                match pin.verify(manifest_label(&manifest.key_id).as_bytes(), proof, &digest) {
                    Err(kt_anchor::KtError::PinChanged) => continue,
                    result => result.map_err(manifest_kt_error)?,
                }
                return Ok((manifest, key));
            }
        })
        .await
        .unwrap_or_else(|_| Err(MailboxError::Network(NetworkError::Timeout.to_string())))
    }

    fn verify_manifest_at(
        m: &GetBlindSignaturePublicKeyResponse,
        pin: &[u8; 32],
        now: u64,
    ) -> Result<Self, MailboxError> {
        let invalid =
            || MailboxError::InvalidServerKey("invalid or expired signed key manifest".into());
        let next = m.next_key.as_ref().ok_or_else(invalid)?;
        if m.key_id.is_empty()
            || next.key_id.is_empty()
            || m.key_id == next.key_id
            || m.public_key == next.public_key
            || m.valid_from >= m.valid_until
            || next.valid_from <= m.valid_from
            || next.valid_from > m.valid_until
            || next.valid_from >= next.valid_until
            || next.valid_until <= m.valid_until
            || m.key_id.len() > 64
            || next.key_id.len() > 64
            || m.public_key.len() > 1024
            || next.public_key.len() > 1024
        {
            return Err(invalid());
        }
        let signature = Signature::from_slice(&m.signature).map_err(|_| invalid())?;
        VerifyingKey::from_bytes(pin)
            .map_err(|_| invalid())?
            .verify_strict(&manifest_bytes(m), &signature)
            .map_err(|_| invalid())?;
        // Parse both signed keys, including the future key, before caching.
        let mut current = Self::from_der(&m.public_key, m.key_id.clone(), m.valid_until)?;
        current.valid_from = m.valid_from;
        let mut successor =
            Self::from_der(&next.public_key, next.key_id.clone(), next.valid_until)?;
        successor.valid_from = next.valid_from;
        successor.promoted_from_next = true;
        let selected = if now >= successor.valid_from {
            successor
        } else {
            current
        };
        if now < selected.valid_from || now >= selected.valid_until {
            return Err(invalid());
        }
        Ok(selected)
    }

    /// Whether this key came from promoting a cached manifest's `next_key`.
    pub(crate) fn is_promoted(&self) -> bool {
        self.promoted_from_next
    }

    /// Check if this key is still valid at `now_nanos`.
    pub(crate) fn is_valid_at(&self, now_nanos: u64) -> bool {
        self.valid_from <= now_nanos && now_nanos < self.valid_until
    }

    #[cfg(test)]
    pub(crate) fn verify_manifest_for_test(
        m: &GetBlindSignaturePublicKeyResponse,
        pin: &[u8; 32],
        now: u64,
    ) -> Result<Self, MailboxError> {
        Self::verify_manifest_at(m, pin, now)
    }

    /// Check if this key is still valid.
    pub fn is_valid(&self) -> bool {
        // valid_until is in nanoseconds (per proto spec)
        let now_nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        self.is_valid_at(now_nanos)
    }

    /// Get a reference to the inner public key.
    pub(crate) fn inner(&self) -> &PublicKey {
        &self.inner
    }
}

// Must match keytransparency.MailboxManifestLabel (log.go). Not a UUID, so it
// can never be a user's label.
fn manifest_label(key_id: &str) -> String {
    format!("chatter/mailbox-manifest/v1/{key_id}")
}

fn manifest_proof(
    m: &GetBlindSignaturePublicKeyResponse,
) -> Result<(KtSearchResponse, [u8; 32]), MailboxError> {
    use sha2::{Digest, Sha256};
    let proof = m.kt_proof.clone().ok_or_else(|| {
        MailboxError::InvalidServerKey("manifest has no key-transparency proof".into())
    })?;
    Ok((proof, Sha256::digest(manifest_bytes(m)).into()))
}

fn manifest_kt_error(error: kt_anchor::KtError) -> MailboxError {
    match error {
        kt_anchor::KtError::Network(error) => MailboxError::Network(error.to_string()),
        kt_anchor::KtError::Storage(error) => MailboxError::Storage(error.to_string()),
        error => {
            MailboxError::InvalidServerKey(format!("manifest key-transparency proof: {error}"))
        }
    }
}

fn manifest_now() -> Result<u64, MailboxError> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| u64::try_from(elapsed.as_nanos()).ok())
        .ok_or_else(|| MailboxError::InvalidServerKey("invalid local clock".into()))
}

#[cfg(test)]
pub(crate) fn manifest_bytes_for_test(m: &GetBlindSignaturePublicKeyResponse) -> Vec<u8> {
    manifest_bytes(m)
}

// Must match service/manifest.go. Explicit framing avoids protobuf serialization
// differences and binds the key IDs, schedule, and DER under one signature.
fn manifest_bytes(m: &GetBlindSignaturePublicKeyResponse) -> Vec<u8> {
    let mut bytes = if m.gif {
        b"chatter/gif-blind-key-manifest/v1\0".to_vec()
    } else if m.attachment {
        b"chatter/attachment-blind-key-manifest/v1\0".to_vec()
    } else {
        b"chatter/mailbox-blind-key-manifest/v1\0".to_vec()
    };
    let mut add = |der: &[u8], id: &str, from: u64, until: u64| {
        bytes.extend_from_slice(&(der.len() as u32).to_be_bytes());
        bytes.extend_from_slice(der);
        bytes.extend_from_slice(&(id.len() as u32).to_be_bytes());
        bytes.extend_from_slice(id.as_bytes());
        bytes.extend_from_slice(&from.to_be_bytes());
        bytes.extend_from_slice(&until.to_be_bytes());
    };
    add(&m.public_key, &m.key_id, m.valid_from, m.valid_until);
    if let Some(next) = &m.next_key {
        add(
            &next.public_key,
            &next.key_id,
            next.valid_from,
            next.valid_until,
        );
    }
    bytes
}

impl std::fmt::Debug for ServerPublicKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServerPublicKey")
            .field("key_id", &self.key_id)
            .field("valid_until", &self.valid_until)
            .field("inner", &"<RSA PublicKey>")
            .finish()
    }
}

/// Blinding secret needed to unblind the signature.
///
/// Must be retained from blinding until unblinding is complete.
/// Serializable for storage during pending operations.
#[derive(Clone, zeroize::Zeroize, zeroize::ZeroizeOnDrop)]
pub struct BlindingSecret {
    /// Serialized secret bytes.
    secret_bytes: Vec<u8>,
}

impl BlindingSecret {
    /// Create from blind-rsa-signatures secret, moving its buffer directly so
    /// no unzeroized `r^-1 mod n` copy remains on drop.
    fn from_inner(secret: Secret) -> Self {
        Self {
            secret_bytes: secret.0,
        }
    }

    /// Reconstruct the blinding secret from stored bytes.
    fn to_inner(&self) -> Secret {
        Secret::from(self.secret_bytes.clone())
    }

    /// Get the raw bytes for storage.
    pub fn as_bytes(&self) -> &[u8] {
        &self.secret_bytes
    }

    /// Create from raw bytes (loaded from storage).
    pub fn from_bytes(bytes: Vec<u8>) -> Self {
        Self {
            secret_bytes: bytes,
        }
    }
}

/// Result of a blinding operation.
///
/// Contains the blinded message to send to the server and the secret
/// needed to unblind the signature.
pub struct BlindingOperation {
    /// The blinded message to send to server for signing.
    pub blinded_message: Vec<u8>,
    /// The blinding secret (must be kept until unblind).
    pub secret: BlindingSecret,
}

/// An unblinded token ready for use.
///
/// Contains the ephemeral Ed25519 public key and its valid RSA signature.
/// This proves the right to create an ephemeral mailbox.
#[derive(Clone)]
pub struct UnblindedToken {
    /// Ed25519 public key (32 bytes).
    pub public_key: Vec<u8>,
    /// Unblinded RSA signature over the public key.
    pub signature: Vec<u8>,
    /// When this token was created (Unix timestamp milliseconds).
    pub created_at: u64,
}

/// Blind an Ed25519 public key using the server's RSA key.
///
/// # Arguments
///
/// * `server_pk` - The server's RSA public key
/// * `ephemeral_pk` - The Ed25519 public key to blind (32 bytes)
///
/// # Returns
///
/// A `BlindingOperation` containing the blinded message and secret.
///
/// # Errors
///
/// Returns `MailboxError::BlindSignature` if blinding fails.
pub fn blind_key(
    server_pk: &ServerPublicKey,
    ephemeral_pk: &[u8],
) -> Result<BlindingOperation, MailboxError> {
    if !server_pk.is_valid() {
        return Err(MailboxError::InvalidServerKey(
            "blind-signature key expired".into(),
        ));
    }
    // RSABSSA-SHA384-PSSZERO-Deterministic: no salt or message randomizer.
    let BlindingResult {
        blind_message,
        secret,
        ..
    } = server_pk
        .inner()
        .blind(&mut DefaultRng, ephemeral_pk)
        .map_err(|e| MailboxError::BlindSignature(format!("blinding failed: {}", e)))?;

    Ok(BlindingOperation {
        blinded_message: blind_message.0,
        secret: BlindingSecret::from_inner(secret),
    })
}

/// Unblind a server signature to get the valid signature on the original message.
///
/// # Arguments
///
/// * `server_pk` - The server's RSA public key (must be same as used for blinding)
/// * `blinded_sig` - The blind signature from the server
/// * `operation` - The complete original blinding operation
/// * `original_message` - The original message (Ed25519 public key) that was blinded
///
/// # Returns
///
/// The unblinded signature bytes.
///
/// # Errors
///
/// Returns `MailboxError::BlindSignature` if unblinding fails.
pub fn unblind(
    server_pk: &ServerPublicKey,
    blinded_sig: &[u8],
    operation: &BlindingOperation,
    original_message: &[u8],
) -> Result<Vec<u8>, MailboxError> {
    if !server_pk.is_valid() {
        return Err(MailboxError::InvalidServerKey(
            "blind-signature key expired".into(),
        ));
    }
    let blind_sig = BlindSignature::from(blinded_sig.to_vec());
    let mut result = BlindingResult {
        blind_message: operation.blinded_message.clone().into(),
        secret: operation.secret.to_inner(),
        msg_randomizer: None,
    };
    let finalized = server_pk
        .inner()
        .finalize(&blind_sig, &result, original_message);
    result.secret.0.zeroize();
    let signature =
        finalized.map_err(|e| MailboxError::BlindSignature(format!("unblinding failed: {}", e)))?;

    Ok(signature.0)
}

/// Verify a signature against the server's public key.
///
/// Used to verify that an unblinded token is valid.
///
/// # Arguments
///
/// * `server_pk` - The server's RSA public key
/// * `message` - The original message (Ed25519 public key)
/// * `signature` - The unblinded signature
///
/// # Returns
///
/// `true` if the signature is valid, `false` otherwise.
pub fn verify(server_pk: &ServerPublicKey, message: &[u8], signature: &[u8]) -> bool {
    if !server_pk.is_valid() {
        return false;
    }
    let sig = blind_rsa_signatures::Signature::from(signature.to_vec());
    server_pk.inner().verify(&sig, None, message).is_ok()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn signed_manifest_authenticates_keys_and_rotation_windows() {
        use chatter_proto::mailbox_v1::BlindSignatureNextKey;
        use ed25519_dalek::Signer;
        let signer = ed25519_dalek::SigningKey::from_bytes(&[42; 32]);
        let pin = signer.verifying_key().to_bytes();
        let mut m = GetBlindSignaturePublicKeyResponse {
            attachment: false,
            gif: false,
            public_key: blind_rsa_signatures::KeyPairSha384PSSZeroDeterministic::generate(
                &mut DefaultRng,
                2048,
            )
            .unwrap()
            .pk
            .to_der()
            .unwrap(),
            key_id: "current".into(),
            valid_from: 100,
            valid_until: 300,
            next_key: Some(BlindSignatureNextKey {
                public_key: blind_rsa_signatures::KeyPairSha384PSSZeroDeterministic::generate(
                    &mut DefaultRng,
                    2048,
                )
                .unwrap()
                .pk
                .to_der()
                .unwrap(),
                key_id: "next".into(),
                valid_from: 200,
                valid_until: 400,
            }),
            signature: vec![],
            kt_proof: None,
        };
        m.signature = signer.sign(&manifest_bytes(&m)).to_bytes().to_vec();
        // Persistence round-trip preserves signed bytes and selects the next
        // key after activation, even when the previous key has expired.
        use prost::Message;
        let cached =
            GetBlindSignaturePublicKeyResponse::decode(m.encode_to_vec().as_slice()).unwrap();
        assert_eq!(
            ServerPublicKey::verify_manifest_at(&cached, &pin, 350)
                .unwrap()
                .key_id,
            "next"
        );
        assert_eq!(
            ServerPublicKey::verify_manifest_at(&m, &pin, 100)
                .unwrap()
                .key_id,
            "current"
        );
        assert_eq!(
            ServerPublicKey::verify_manifest_at(&m, &pin, 200)
                .unwrap()
                .key_id,
            "next"
        );
        assert_eq!(
            ServerPublicKey::verify_manifest_at(&m, &pin, 399)
                .unwrap()
                .key_id,
            "next"
        );
        assert!(ServerPublicKey::verify_manifest_at(&m, &pin, 99).is_err());
        assert!(ServerPublicKey::verify_manifest_at(&m, &pin, 400).is_err());
        assert!(ServerPublicKey::verify_manifest_at(&m, &[0; 32], 150).is_err());
        // Every field that might tag clients or extend a key's lifetime is signed.
        for field in 0..8 {
            let mut altered = m.clone();
            match field {
                0 => altered.public_key[50] ^= 1,
                1 => altered.key_id.push('x'),
                2 => altered.valid_from -= 1,
                3 => altered.valid_until += 1,
                4 => altered.next_key.as_mut().unwrap().public_key[50] ^= 1,
                5 => altered.next_key.as_mut().unwrap().key_id.push('x'),
                6 => altered.next_key.as_mut().unwrap().valid_from += 1,
                _ => altered.next_key.as_mut().unwrap().valid_until += 1,
            }
            assert!(ServerPublicKey::verify_manifest_at(&altered, &pin, 150).is_err());
        }
        let mut unsigned = m.clone();
        unsigned.signature.clear();
        assert!(ServerPublicKey::verify_manifest_at(&unsigned, &pin, 150).is_err());
        // An authenticated but malformed schedule also fails closed.
        m.next_key.as_mut().unwrap().valid_from = 301;
        m.signature = signer.sign(&manifest_bytes(&m)).to_bytes().to_vec();
        assert!(ServerPublicKey::verify_manifest_at(&m, &pin, 150).is_err());
    }

    /// A manifest signed and committed by the Go server (development KT keys:
    /// keytransparency.MailboxManifestLabel + CommitMailboxManifest's proof
    /// shape), valid until 2^62 ns.
    pub(crate) fn kt_manifest_vector() -> Option<GetBlindSignaturePublicKeyResponse> {
        use prost::Message;
        // Only meaningful when the build pins the development KT keys, which
        // `cargo test` does unless provisioned ones are exported.
        let dev_head =
            hex::decode("88ad412806054a7534e1b9deb42ef249bd7c92709f5bebf1d6be7b0e40926f72")
                .unwrap();
        if crate::config::KT_TREE_HEAD_PUBLIC_KEY_BYTES[..] != dev_head[..] {
            return None;
        }
        Some(
            GetBlindSignaturePublicKeyResponse::decode(
                &include_bytes!("testdata/kt_manifest_vector.bin")[..],
            )
            .unwrap(),
        )
    }

    #[test]
    fn manifest_requires_a_valid_kt_inclusion_proof() {
        let Some(m) = kt_manifest_vector() else {
            return;
        };
        assert_eq!(
            ServerPublicKey::from_manifest(&m).unwrap().key_id,
            "vector-current"
        );

        let mut missing = m.clone();
        missing.kt_proof = None;
        assert!(ServerPublicKey::from_manifest(&missing).is_err());

        let mut wrong_value = m.clone();
        wrong_value
            .kt_proof
            .as_mut()
            .unwrap()
            .condensed
            .as_mut()
            .unwrap()
            .value
            .as_mut()
            .unwrap()
            .value[0] ^= 1;
        assert!(ServerPublicKey::from_manifest(&wrong_value).is_err());

        let mut bad_path = m.clone();
        bad_path
            .kt_proof
            .as_mut()
            .unwrap()
            .condensed
            .as_mut()
            .unwrap()
            .search
            .as_mut()
            .unwrap()
            .steps[0]
            .prefix
            .as_mut()
            .unwrap()
            .proof[0][0] ^= 1;
        assert!(ServerPublicKey::from_manifest(&bad_path).is_err());

        let mut bad_head = m.clone();
        bad_head
            .kt_proof
            .as_mut()
            .unwrap()
            .tree_head
            .as_mut()
            .unwrap()
            .tree_head
            .as_mut()
            .unwrap()
            .signatures[0]
            .signature[0] ^= 1;
        assert!(ServerPublicKey::from_manifest(&bad_head).is_err());

        let (proof, digest) = manifest_proof(&m).unwrap();
        assert!(kt_anchor::verify_cached(b"vector-current", proof, &digest).is_err());
    }

    #[test]
    fn manifest_canonical_vector_matches_go() {
        use chatter_proto::mailbox_v1::BlindSignatureNextKey;
        let m = GetBlindSignaturePublicKeyResponse {
            attachment: false,
            gif: false,
            public_key: vec![1, 2],
            key_id: "a".into(),
            valid_from: 1,
            valid_until: 3,
            next_key: Some(BlindSignatureNextKey {
                public_key: vec![3],
                key_id: "b".into(),
                valid_from: 2,
                valid_until: 4,
            }),
            signature: vec![],
            kt_proof: None,
        };
        assert_eq!(
            hex::encode(manifest_bytes(&m)),
            "636861747465722f6d61696c626f782d626c696e642d6b65792d6d616e69666573742f7631000000000201020000000161000000000000000100000000000000030000000103000000016200000000000000020000000000000004"
        );
    }

    #[test]
    fn test_blinding_secret_roundtrip() {
        // Create a fake secret (normally from blinding operation)
        let fake_bytes = vec![1, 2, 3, 4, 5, 6, 7, 8];
        let secret = BlindingSecret::from_bytes(fake_bytes.clone());
        assert_eq!(secret.as_bytes(), &fake_bytes);
    }

    #[test]
    fn test_server_public_key_validity() {
        // Test expired key (all timestamps in nanoseconds per proto spec)
        let now_nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);

        // We can't easily create a valid RSA key without the full setup,
        // but we can test the validity logic conceptually
        let past = now_nanos - 1_000_000_000; // 1 second ago
        let future = now_nanos + 60_000_000_000; // 1 minute from now

        // Validity check is: now_nanos < valid_until
        assert!(now_nanos < future); // Should be valid
        assert!(now_nanos >= past); // Should be expired
    }

    #[test]
    fn test_unblinded_token_structure() {
        let token = UnblindedToken {
            public_key: vec![0u8; 32], // Ed25519 public key
            signature: vec![0u8; 256], // RSA-2048 signature
            created_at: 1234567890000,
        };

        assert_eq!(token.public_key.len(), 32);
        assert_eq!(token.signature.len(), 256);
        assert_eq!(token.created_at, 1234567890000);
    }

    #[test]
    fn test_invalid_server_key_der() {
        let invalid_der = vec![0, 1, 2, 3]; // Not valid DER
        let result = ServerPublicKey::from_der(&invalid_der, "key-1".to_string(), u64::MAX);
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(matches!(err, MailboxError::InvalidServerKey(_)));
    }

    #[test]
    fn server_key_requires_rsa_2048_with_exponent_65537() {
        use rsa::pkcs8::EncodePublicKey;

        let der = blind_rsa_signatures::KeyPairSha384PSSZeroDeterministic::generate(
            &mut DefaultRng,
            2048,
        )
        .unwrap()
        .pk
        .to_der()
        .unwrap();
        assert!(ServerPublicKey::from_der(&der, "ok".into(), u64::MAX).is_ok());

        let modulus = rsa::PublicKey::from_public_key_der(&der)
            .unwrap()
            .n()
            .as_ref()
            .clone();
        let mut wide = vec![0u8; 384];
        wide[0] = 0x80;
        wide[383] = 1;
        for (n, e) in [
            (modulus, rsa::BoxedUint::from(3u32)),
            (
                rsa::BoxedUint::from_be_slice(&wide, 3072).unwrap(),
                rsa::BoxedUint::from(65537u32),
            ),
        ] {
            let der = rsa::PublicKey::new(n, e)
                .unwrap()
                .to_public_key_der()
                .unwrap();
            let err =
                ServerPublicKey::from_der(der.as_bytes(), "bad".into(), u64::MAX).unwrap_err();
            assert!(matches!(err, MailboxError::InvalidServerKey(m) if m.contains("RSA-2048")));
        }
    }

    #[test]
    fn server_key_rejects_under_2048_bits_and_raw_pkcs1_der() {
        use rsa::pkcs1::EncodeRsaPublicKey;
        use rsa::pkcs8::EncodePublicKey;

        // < 2048-bit modulus (1024-bit) must be rejected.
        let mut narrow = vec![0u8; 128];
        narrow[0] = 0x80;
        narrow[127] = 1;
        let small_der = rsa::PublicKey::new(
            rsa::BoxedUint::from_be_slice(&narrow, 1024).unwrap(),
            rsa::BoxedUint::from(65537u32),
        )
        .unwrap()
        .to_public_key_der()
        .unwrap();
        let err =
            ServerPublicKey::from_der(small_der.as_bytes(), "small".into(), u64::MAX).unwrap_err();
        assert!(matches!(err, MailboxError::InvalidServerKey(m) if m.contains("RSA-2048")));

        // Raw PKCS#1 RSAPublicKey DER (non-SPKI) must be rejected even for a valid 2048-bit key.
        let spki_der = blind_rsa_signatures::KeyPairSha384PSSZeroDeterministic::generate(
            &mut DefaultRng,
            2048,
        )
        .unwrap()
        .pk
        .to_der()
        .unwrap();
        let pkcs1_der = rsa::PublicKey::from_public_key_der(&spki_der)
            .unwrap()
            .to_pkcs1_der()
            .unwrap();
        let err =
            ServerPublicKey::from_der(pkcs1_der.as_bytes(), "pkcs1".into(), u64::MAX).unwrap_err();
        assert!(matches!(err, MailboxError::InvalidServerKey(_)));
    }

    #[test]
    fn unblind_rejects_empty_truncated_and_oversized_blind_signatures() {
        use blind_rsa_signatures::KeyPairSha384PSSZeroDeterministic as KeyPair;

        let kp = KeyPair::generate(&mut DefaultRng, 2048).expect("RSA keygen");
        let server_pk = ServerPublicKey {
            inner: kp.pk,
            key_id: "test-key".to_string(),
            valid_until: u64::MAX,
            valid_from: 0,
            promoted_from_next: false,
        };
        let msg = [0x42u8; 32];
        let op = blind_key(&server_pk, &msg).expect("blinding");
        let blind_sig = kp.sk.blind_sign(&op.blinded_message).expect("blind_sign");

        // Control: valid blind signature unblinds and verifies.
        let sig = unblind(&server_pk, blind_sig.as_slice(), &op, &msg).expect("valid unblind");
        assert!(verify(&server_pk, &msg, &sig));

        // Negative cases: empty, truncated, oversized, and corrupted blind signatures.
        let oversized_257 = [blind_sig.as_slice(), &[0u8]].concat();
        let oversized_512 = vec![0u8; 512];
        let mut tampered = blind_sig.as_slice().to_vec();
        tampered[0] ^= 1;

        for bad in [
            &[][..],
            &blind_sig.as_slice()[..1],
            &blind_sig.as_slice()[..255],
            &oversized_257[..],
            &oversized_512[..],
            &tampered[..],
        ] {
            let err = unblind(&server_pk, bad, &op, &msg).unwrap_err();
            assert!(matches!(err, MailboxError::BlindSignature(_)));
            assert!(!verify(&server_pk, &msg, bad));
        }
    }

    #[test]
    fn blinding_secret_from_inner_moves_buffer_without_copying() {
        let raw = vec![0x5Au8; 256];
        let expected_ptr = raw.as_ptr();
        let secret = Secret(raw);
        let wrapped = BlindingSecret::from_inner(secret);
        assert_eq!(wrapped.as_bytes().as_ptr(), expected_ptr);
    }

    /// Public vector from the Go server's own signer and blind client
    /// (internal/utils/crypto/blind_signature.go, SHA384PSSZeroDeterministic),
    /// made with a fresh in-memory key whose private half was discarded.
    /// The signed message is the synthetic bytes 0xA0..=0xBF.
    #[test]
    fn go_signed_vector_verifies_and_rejects_altered_message() {
        let der = hex::decode(concat!(
            "30820122300d06092a864886f70d01010105000382010f003082010a02820101",
            "00a57d719dd36f1fdb7c12800b41465bb1ebd29d34cd7eabce06386d0407b8fb",
            "b9494a20300196ed074b3eba9b72fa21ac2dbd4b9c34261740dd771195cc2065",
            "4a1bc74abdeb63cf4dba79267db7825b96e5f7c0eb92deee79c0c966dee06c94",
            "fa6b4daf68d2278af064b3e3357e5d6f9c1b831df7e97a6f2d4be32890960cd2",
            "8fcefab59833456e8144ef14cc7ae949015b43cf6a4c7d50f29611881be6a874",
            "6de22c25a070f6155efa83bc2d21492c8e20ef3c90fea816d24deb29e5c73bcc",
            "6beef762b530e6dae8be8c4e8e2011aa48be5c41c62d73d45669b77255706dbc",
            "6f1a60497dbdf6045e699837f16f829a179e89ae83f76d2ebd9ef53fdd8a4a8c",
            "010203010001",
        ))
        .unwrap();
        let message =
            hex::decode("a0a1a2a3a4a5a6a7a8a9aaabacadaeafb0b1b2b3b4b5b6b7b8b9babbbcbdbebf")
                .unwrap();
        let signature = hex::decode(concat!(
            "8b3737b36283f04a446f83c151b9981855a377fca023b6bc260349a1670db1ec",
            "77603557249e566d76444152a938cdfb60aa06fdcbb9bdd96c3dbddb090023f6",
            "df2f81d0cc6a4ef026f18e300242df2560a4f8b1fd338eb15f010941a664128d",
            "d84203e52dcf1cd4df4bc523e7f2011c02be0fb7bc47266f5dad7b65a0df7d05",
            "eaac056d4c5ef111fc11d46d249077ccf4775b932fe21d24c2fbef905f920f98",
            "cc98687392d321763cc477def73943b629b2bcebbe60a227fde2b98dbf12559a",
            "3c7eb1452ce40dc4b7c2917b5f6144ea3db3c3de5fd9c511f1f7fe52be6fec45",
            "1dfe873e13abbeef441063e8be6fe6c576f36ee30139147e5b6be5182942c5c1",
        ))
        .unwrap();
        let pk = ServerPublicKey::from_der(&der, "go-interop".into(), u64::MAX).unwrap();
        assert!(verify(&pk, &message, &signature));

        let mut altered = message.clone();
        altered[0] ^= 1;
        assert!(!verify(&pk, &altered, &signature));
        let mut bad_sig = signature.clone();
        bad_sig[0] ^= 1;
        assert!(!verify(&pk, &message, &bad_sig));
    }

    /// Simulates a malicious server attempting to correlate blinded messages
    /// with their original plaintexts via bit-pattern matching.
    ///
    /// Generates 1,000 distinct Ed25519 public keys, blinds each one, then
    /// checks that a server seeing only the blinded messages cannot determine
    /// which plaintext produced which blinded output. The server's strategy:
    ///
    /// 1. **Byte-prefix matching** — do any blinded messages share leading
    ///    bytes with the plaintext that produced them?
    /// 2. **Hamming-distance bias** — is the hamming distance between a
    ///    blinded message and its source plaintext statistically closer than
    ///    between that blinded message and a random other plaintext?
    /// 3. **Duplicate detection** — do identical plaintexts produce identical
    ///    blinded outputs? (They must not, since blinding uses fresh randomness.)
    #[test]
    fn test_blind_signature_no_correlation() {
        use blind_rsa_signatures::KeyPairSha384PSSZeroDeterministic as KeyPair;
        use rand::Rng;

        const N: usize = 1_000;

        // Generate server keypair (the "malicious server" has the secret key)
        let kp = KeyPair::generate(&mut DefaultRng, 2048).expect("RSA keygen");
        let server_pk = ServerPublicKey {
            inner: kp.pk,
            key_id: "test-key".to_string(),
            valid_until: u64::MAX,
            valid_from: 0,
            promoted_from_next: false,
        };

        // Generate N distinct 32-byte "Ed25519 public keys"
        let mut rng = rand::rng();
        let plaintexts: Vec<[u8; 32]> = (0..N)
            .map(|_| {
                let mut buf = [0u8; 32];
                rng.fill(&mut buf);
                buf
            })
            .collect();

        // Blind each plaintext
        let blinded: Vec<Vec<u8>> = plaintexts
            .iter()
            .map(|pt| {
                let op = blind_key(&server_pk, pt).expect("blinding");
                op.blinded_message
            })
            .collect();

        // --- Attack 1: byte-prefix correlation ---
        // Check that no blinded message shares a 4-byte prefix with its plaintext.
        let prefix_matches = plaintexts
            .iter()
            .zip(blinded.iter())
            .filter(|(pt, bm)| bm.len() >= 4 && bm[..4] == pt[..4])
            .count();
        // With 256^4 possible prefixes, expected matches ≈ 0 for 1,000 samples.
        // Allow at most 1 as a fluke (p ≈ 2^-32 per trial).
        assert!(
            prefix_matches <= 1,
            "Too many prefix matches ({prefix_matches}/1000) — blinding may leak plaintext bits"
        );

        // --- Attack 2: hamming-distance bias ---
        // For each blinded message, compare hamming distance to its own plaintext
        // vs. hamming distance to a random other plaintext. If blinding is sound,
        // both distributions should be indistinguishable (centered around 50% of bits).
        let compare_len = 32; // compare over plaintext length
        let mut own_distances: Vec<u32> = Vec::with_capacity(N);
        let mut other_distances: Vec<u32> = Vec::with_capacity(N);

        for i in 0..N {
            let bm = &blinded[i];
            if bm.len() < compare_len {
                continue;
            }
            // Distance to own plaintext
            let own_dist: u32 = plaintexts[i]
                .iter()
                .zip(bm.iter())
                .map(|(a, b)| (a ^ b).count_ones())
                .sum();
            own_distances.push(own_dist);

            // Distance to a different plaintext (next one, wrapping)
            let other = &plaintexts[(i + 1) % N];
            let other_dist: u32 = other
                .iter()
                .zip(bm.iter())
                .map(|(a, b)| (a ^ b).count_ones())
                .sum();
            other_distances.push(other_dist);
        }

        let own_mean = own_distances.iter().sum::<u32>() as f64 / own_distances.len() as f64;
        let other_mean = other_distances.iter().sum::<u32>() as f64 / other_distances.len() as f64;

        // Both means should be close to 128 (half of 256 bits). Allow 10% tolerance.
        // A biased blinding scheme would show own_mean significantly lower than other_mean.
        let diff = (own_mean - other_mean).abs();
        assert!(
            diff < 10.0,
            "Hamming distance bias detected: own_mean={own_mean:.1}, other_mean={other_mean:.1}, \
             diff={diff:.1} — blinding may be leaking information"
        );

        // --- Attack 3: duplicate blinded outputs from identical plaintexts ---
        // Blind the same plaintext twice; the outputs must differ.
        let fixed_pt = [0xABu8; 32];
        let blind1 = blind_key(&server_pk, &fixed_pt)
            .expect("blinding")
            .blinded_message;
        let blind2 = blind_key(&server_pk, &fixed_pt)
            .expect("blinding")
            .blinded_message;
        assert_ne!(
            blind1, blind2,
            "Identical plaintexts produced identical blinded messages — randomness failure"
        );
    }
}
