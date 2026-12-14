//! Call encryption key derivation.
//!
//! Derives 32-byte post-quantum PFS root keys for LiveKit E2EE from hybrid
//! X25519 + ML-KEM-768 key exchange bound to both peers' Signal identities.
//! Note: upstream prebuilt `webrtc-51ef663` derives AES-128-GCM media frame
//! keys from the 32-byte root key installed in LiveKit's KeyProvider.
//!
//! # Design
//!
//! ## DM Calls (Hybrid X25519 + ML-KEM-768 Ephemeral Key Exchange)
//!
//! For 1:1 calls, we combine ephemeral X25519 with ephemeral ML-KEM-768
//! (FIPS 203) for post-quantum Perfect Forward Secrecy (PQ-PFS):
//! 1. Caller generates ephemeral X25519 + ML-KEM-768 keypairs and sends
//!    `(x25519_pub (32B), mlkem768_ek (1184B))` in the offer.
//! 2. Callee generates an ephemeral X25519 keypair, runs X25519 DH +
//!    ML-KEM-768 encapsulation against the caller's offer keys, and sends
//!    `(callee_x25519_pub (32B), mlkem768_ct (1088B))` in the answer.
//! 3. Caller computes X25519 DH + ML-KEM-768 decapsulation to obtain the
//!    identical 64-byte hybrid shared secret `x25519_ss || mlkem768_ss`.
//! 4. Both sides derive the 32-byte root key:
//!    `HKDF-SHA256(salt = "ChatterCallKey-v2", ikm = x25519_ss || mlkem768_ss,
//!                 info = "Chatter_Calling_HybridMLKEM768_SRTPKey_KDF" || call_id || caller_identity || callee_identity)`.
//! 5. Ephemeral private keys and hybrid shared secrets are zeroized on drop.
//!
//! ## Group Calls (Distributed Key)
//!
//! For group calls, the initiator generates a random symmetric key and
//! distributes it to all participants via pairwise sealed-sender messages.
//! Key rotation occurs when members leave.
//!
//! # Usage
//!
//! ```ignore
//! // DM call with hybrid X25519 + ML-KEM-768 ephemeral keys (PQ-PFS)
//! let ephemeral = EphemeralCallKey::generate()?;
//! let offer_x25519 = ephemeral.public_key_bytes();
//! let offer_mlkem_ek = ephemeral.pq_encapsulation_key_bytes()?;
//! // ... send offer, receive answer (peer_x25519, peer_mlkem_ct) ...
//! let shared = ephemeral.decapsulate_hybrid(&peer_x25519, &peer_mlkem_ct)?;
//! let call_key = derive_call_key_ephemeral(&shared, &our_identity, &peer_identity, call_id, true)?;
//! // ephemeral and shared are automatically zeroized on drop
//!
//! // Group call key
//! let group_key = generate_group_call_key();
//! // ... distribute to members via pairwise sealed-sender messages ...
//! ```

use aws_lc_rs::kem::{Ciphertext, DecapsulationKey, EncapsulationKey, ML_KEM_768};
use hkdf::Hkdf;
use libsignal_protocol::{IdentityKey, IdentityKeyPair};
use sha2::Sha256;
use x25519_dalek::{PublicKey as X25519PublicKey, StaticSecret as X25519PrivateKey};
use zeroize::{ZeroizeOnDrop, Zeroizing};

use crate::error::CryptoError;

/// ML-KEM-768 (FIPS 203) encapsulation key length in bytes (sent in call offers).
pub const MLKEM768_EK_LEN: usize = 1184;

/// ML-KEM-768 (FIPS 203) ciphertext length in bytes (sent in call answers).
pub const MLKEM768_CT_LEN: usize = 1088;

/// HKDF salt for call key derivation.
const CALL_KEY_SALT: &[u8] = b"ChatterCallKey-v2";

/// Info prefix for call key derivation.
const CALL_KEY_INFO_PREFIX: &[u8] = b"call-encryption:";

/// Info string for hybrid X25519 + ML-KEM-768 ephemeral DM call key derivation.
const EPHEMERAL_CALL_INFO: &[u8] = b"Chatter_Calling_HybridMLKEM768_SRTPKey_KDF";

/// Derives a 32-byte call encryption root key from a shared secret.
///
/// The root of a call's ratchet chain (`CallKeyState::new`). Upstream prebuilt
/// `webrtc-51ef663` derives AES-128-GCM media frame keys from this 32-byte root.
///
/// # Arguments
/// * `shared_secret` - 32-byte shared secret or group call key
/// * `call_id` - Unique call identifier (used as info)
///
/// # Returns
/// 32-byte root key suitable for LiveKit E2EE KeyProvider.
pub fn derive_call_key(shared_secret: &[u8; 32], call_id: &str) -> Result<[u8; 32], CryptoError> {
    let hkdf = Hkdf::<Sha256>::new(Some(CALL_KEY_SALT), shared_secret);

    // Combine prefix with call_id for info parameter
    let mut info = CALL_KEY_INFO_PREFIX.to_vec();
    info.extend_from_slice(call_id.as_bytes());

    let mut call_key = [0u8; 32];
    hkdf.expand(&info, &mut call_key)
        .map_err(|_| CryptoError::KeyDerivationFailed("HKDF expand failed".into()))?;

    Ok(call_key)
}

// =============================================================================
// Ephemeral Hybrid Key Exchange (X25519 + ML-KEM-768 PQ-PFS for DM calls)
// =============================================================================

/// Ephemeral hybrid X25519 + ML-KEM-768 keypair held by the DM call initiator.
///
/// Provides post-quantum Perfect Forward Secrecy (PQ-PFS) for DM calls:
/// - Both X25519 (`StaticSecret`) and ML-KEM-768 (`DecapsulationKey`) private
///   keys are zeroized on drop.
/// - Fresh keypairs are generated per call from OS entropy.
/// - Deleted immediately after decapsulating the callee's answer.
#[derive(ZeroizeOnDrop)]
pub struct EphemeralCallKey {
    /// X25519 private key (32 bytes, StaticSecret zeroizes on drop).
    #[zeroize(skip)]
    secret: X25519PrivateKey,
    /// X25519 public key (32 bytes).
    public: X25519PublicKey,
    /// ML-KEM-768 decapsulation key (AWS-LC cleanses key bytes on drop).
    #[zeroize(skip)]
    pq_dk: DecapsulationKey,
}

impl EphemeralCallKey {
    /// Generate fresh ephemeral X25519 and ML-KEM-768 keypairs for a DM call offer.
    ///
    /// Both private keys are zeroized when this struct is dropped.
    pub fn generate() -> Result<Self, CryptoError> {
        // SECURITY: ephemeral private keys must come from OS entropy directly,
        // never from a userspace ChaCha PRG seeded once (`rand::rng()`).
        // Memory disclosure of a single PRG seed would otherwise reproduce every
        // ephemeral key generated by this thread.
        use rand::TryRngCore;
        let mut secret_bytes = Zeroizing::new([0u8; 32]);
        rand::rngs::OsRng
            .try_fill_bytes(&mut *secret_bytes)
            .map_err(|e| CryptoError::KeyDerivationFailed(format!("OS RNG failed: {e}")))?;

        let secret = X25519PrivateKey::from(*secret_bytes);
        let public = X25519PublicKey::from(&secret);
        let pq_dk = DecapsulationKey::generate(&ML_KEM_768)
            .map_err(|_| CryptoError::KeyDerivationFailed("ML-KEM-768 keygen failed".into()))?;

        Ok(Self {
            secret,
            public,
            pq_dk,
        })
    }

    /// Get the caller's ephemeral X25519 public key bytes (32 bytes) for the offer.
    pub fn public_key_bytes(&self) -> [u8; 32] {
        *self.public.as_bytes()
    }

    /// Get the caller's ephemeral ML-KEM-768 encapsulation key bytes (1184 bytes) for the offer.
    pub fn pq_encapsulation_key_bytes(&self) -> Result<Vec<u8>, CryptoError> {
        let ek = self.pq_dk.encapsulation_key().map_err(|_| {
            CryptoError::KeyDerivationFailed(
                "ML-KEM-768 encapsulation key extraction failed".into(),
            )
        })?;
        let key_bytes = ek.key_bytes().map_err(|_| {
            CryptoError::KeyDerivationFailed("ML-KEM-768 encapsulation key encoding failed".into())
        })?;
        let out = key_bytes.as_ref().to_vec();
        if out.len() != MLKEM768_EK_LEN {
            return Err(CryptoError::KeyDerivationFailed(format!(
                "unexpected ML-KEM-768 encapsulation key length: {} (expected {MLKEM768_EK_LEN})",
                out.len()
            )));
        }
        Ok(out)
    }

    /// Caller-side completion: combine X25519 ECDH with ML-KEM-768 decapsulation.
    ///
    /// # Arguments
    /// * `peer_x25519_pub` - Callee's ephemeral X25519 public key (32 bytes)
    /// * `peer_mlkem_ct` - Callee's ML-KEM-768 ciphertext (must be 1088 bytes)
    ///
    /// # Returns
    /// Zeroizing 64-byte hybrid shared secret `x25519_ss (32) || mlkem768_ss (32)`.
    pub fn decapsulate_hybrid(
        &self,
        peer_x25519_pub: &[u8; 32],
        peer_mlkem_ct: &[u8],
    ) -> Result<Zeroizing<[u8; 64]>, CryptoError> {
        if peer_mlkem_ct.len() != MLKEM768_CT_LEN {
            return Err(CryptoError::KeyDerivationFailed(format!(
                "invalid ML-KEM-768 ciphertext length: {} (expected {MLKEM768_CT_LEN})",
                peer_mlkem_ct.len()
            )));
        }

        let peer_pk = X25519PublicKey::from(*peer_x25519_pub);
        let x25519_ss = self.secret.diffie_hellman(&peer_pk);

        // RFC 7748 §6.1: reject low-order peer keys that collapse ECDH to a
        // constant. Fail closed so a malicious answer public key cannot weaken
        // the classical half of the hybrid shared secret.
        if !x25519_ss.was_contributory() {
            return Err(CryptoError::KeyDerivationFailed(
                "non-contributory ECDH (low-order public key)".into(),
            ));
        }

        let mlkem_ss = self
            .pq_dk
            .decapsulate(Ciphertext::from(peer_mlkem_ct))
            .map_err(|_| {
                CryptoError::KeyDerivationFailed("ML-KEM-768 decapsulation failed".into())
            })?;
        if mlkem_ss.as_ref().len() != 32 {
            return Err(CryptoError::KeyDerivationFailed(format!(
                "unexpected ML-KEM-768 shared secret length: {}",
                mlkem_ss.as_ref().len()
            )));
        }

        let mut hybrid = Zeroizing::new([0u8; 64]);
        hybrid[..32].copy_from_slice(x25519_ss.as_bytes());
        hybrid[32..].copy_from_slice(mlkem_ss.as_ref());
        Ok(hybrid)
    }
}

/// Callee-side hybrid key exchange for an incoming DM call offer.
///
/// Validates `caller_mlkem_ek` (1184 bytes), generates a fresh ephemeral X25519
/// keypair from OS entropy, rejects non-contributory ECDH, and encapsulates to
/// the caller's ML-KEM-768 encapsulation key.
///
/// # Returns
/// `(callee_x25519_pub (32B), mlkem768_ct (1088B), Zeroizing(x25519_ss || mlkem768_ss))`.
pub fn encapsulate_hybrid_for_offer(
    caller_x25519_pub: &[u8; 32],
    caller_mlkem_ek: &[u8],
) -> Result<([u8; 32], Vec<u8>, Zeroizing<[u8; 64]>), CryptoError> {
    if caller_mlkem_ek.len() != MLKEM768_EK_LEN {
        return Err(CryptoError::InvalidKey(format!(
            "invalid ML-KEM-768 encapsulation key length: {} (expected {MLKEM768_EK_LEN})",
            caller_mlkem_ek.len()
        )));
    }
    let ek = EncapsulationKey::new(&ML_KEM_768, caller_mlkem_ek)
        .map_err(|_| CryptoError::InvalidKey("invalid ML-KEM-768 encapsulation key".into()))?;

    use rand::TryRngCore;
    let mut secret_bytes = Zeroizing::new([0u8; 32]);
    rand::rngs::OsRng
        .try_fill_bytes(&mut *secret_bytes)
        .map_err(|e| CryptoError::KeyDerivationFailed(format!("OS RNG failed: {e}")))?;

    let callee_secret = X25519PrivateKey::from(*secret_bytes);
    let callee_public = X25519PublicKey::from(&callee_secret);
    let x25519_ss = callee_secret.diffie_hellman(&X25519PublicKey::from(*caller_x25519_pub));

    if !x25519_ss.was_contributory() {
        return Err(CryptoError::KeyDerivationFailed(
            "non-contributory ECDH (low-order public key)".into(),
        ));
    }

    let (mlkem_ct, mlkem_ss) = ek
        .encapsulate()
        .map_err(|_| CryptoError::KeyDerivationFailed("ML-KEM-768 encapsulation failed".into()))?;
    let ct_bytes = mlkem_ct.as_ref().to_vec();
    if ct_bytes.len() != MLKEM768_CT_LEN {
        return Err(CryptoError::KeyDerivationFailed(format!(
            "unexpected ML-KEM-768 ciphertext length: {} (expected {MLKEM768_CT_LEN})",
            ct_bytes.len()
        )));
    }
    if mlkem_ss.as_ref().len() != 32 {
        return Err(CryptoError::KeyDerivationFailed(format!(
            "unexpected ML-KEM-768 shared secret length: {}",
            mlkem_ss.as_ref().len()
        )));
    }

    let mut hybrid = Zeroizing::new([0u8; 64]);
    hybrid[..32].copy_from_slice(x25519_ss.as_bytes());
    hybrid[32..].copy_from_slice(mlkem_ss.as_ref());
    Ok((*callee_public.as_bytes(), ct_bytes, hybrid))
}

/// Derive a 32-byte DM call root key from the 64-byte hybrid shared secret
/// (`x25519_ss || mlkem768_ss`) and both Signal identities.
///
/// Key = HKDF-SHA256(
///     salt: "ChatterCallKey-v2",
///     ikm: x25519_ss || mlkem768_ss,
///     info: "Chatter_Calling_HybridMLKEM768_SRTPKey_KDF" || call_id || caller_identity || callee_identity
/// )
///
/// Upstream prebuilt `webrtc-51ef663` derives AES-128-GCM media frame keys
/// from this 32-byte root key.
///
/// # Arguments
/// * `hybrid_shared` - 64-byte hybrid shared secret (`x25519_ss || mlkem768_ss`)
/// * `our_identity` - Our Signal identity keypair
/// * `peer_identity` - Peer's Signal identity public key
/// * `call_id` - Unique call identifier
/// * `we_are_caller` - True if we initiated the call (determines identity ordering)
///
/// # Returns
/// 32-byte PQ-PFS root key suitable for LiveKit E2EE KeyProvider.
pub fn derive_call_key_ephemeral(
    hybrid_shared: &[u8; 64],
    our_identity: &IdentityKeyPair,
    peer_identity: &IdentityKey,
    call_id: &str,
    we_are_caller: bool,
) -> Result<[u8; 32], CryptoError> {
    let hkdf = Hkdf::<Sha256>::new(Some(CALL_KEY_SALT), hybrid_shared);

    // Build info: prefix || call_id || caller_identity || callee_identity
    // Order is deterministic based on who initiated
    let our_id_bytes = our_identity.identity_key().serialize();
    let peer_id_bytes = peer_identity.serialize();

    let mut info = Vec::with_capacity(
        EPHEMERAL_CALL_INFO.len() + call_id.len() + our_id_bytes.len() + peer_id_bytes.len(),
    );
    info.extend_from_slice(EPHEMERAL_CALL_INFO);
    info.extend_from_slice(call_id.as_bytes());

    // Caller identity always comes first for deterministic derivation
    if we_are_caller {
        info.extend_from_slice(&our_id_bytes);
        info.extend_from_slice(&peer_id_bytes);
    } else {
        info.extend_from_slice(&peer_id_bytes);
        info.extend_from_slice(&our_id_bytes);
    }

    let mut call_key = [0u8; 32];
    hkdf.expand(&info, &mut call_key)
        .map_err(|_| CryptoError::KeyDerivationFailed("Ephemeral HKDF expand failed".into()))?;

    Ok(call_key)
}

// =============================================================================
// Group Call Key Generation
// =============================================================================

/// Generate a random 32-byte group call encryption key.
///
/// This key is distributed to all group members via **pairwise sealed sender**
/// messages (client-side fanout). Each member receives an independent encrypted
/// message - the server cannot correlate these to a single group.
///
/// Per Signal Protocol & NDSS '21:
/// - Server-side fanout (Sender Keys) is prohibited - reveals group membership
/// - Client-side pairwise encryption preserves metadata privacy
/// - Each GroupCallKey message is sent via sealed sender like a DM
///
/// Key rotation:
/// - When a member leaves, generate new key and redistribute via pairwise
/// - Use 3-second delay before using new key (allow propagation)
pub fn generate_group_call_key() -> [u8; 32] {
    // SECURITY: see comment in `EphemeralCallKey::generate` - draw from OS
    // each time, never from a userspace ChaCha PRG seeded once.
    use rand::TryRngCore;
    let mut rng = rand::rngs::OsRng.unwrap_err();
    let mut key = [0u8; 32];
    rand::RngCore::fill_bytes(&mut rng, &mut key);
    key
}

/// Key provider for LiveKit E2EE integration.
///
/// Wraps the derived key and provides methods for key ratcheting
/// during long calls. Each ratchet produces a new key derived from
/// the current key, providing forward secrecy within the call.
///
/// # Security
///
/// Automatically zeroizes the encryption key when dropped to prevent
/// key material from lingering in memory after the call ends.
// Staged media installation candidates retain the same zeroizing drop behavior.
#[derive(Clone, ZeroizeOnDrop)]
pub struct CallKeyState {
    /// Current encryption key (zeroized on drop).
    #[zeroize(drop)]
    current_key: [u8; 32],
    /// Call ID this key is for.
    call_id: String,
    /// Chain position: the epoch of `current_key` (= LiveKit key index).
    /// Advanced by [`ratchet`](Self::ratchet) every 30 s and by one extra
    /// step at each rotation.
    epoch: u32,
    /// Rotation generation: the epoch the newest key from OUTSIDE the chain
    /// (a rotation, on a leave or a join) was issued at; 0 for the
    /// root key. Separate from `epoch` so ratchet advancement never makes a
    /// newer rotation look stale: a key is new iff it was issued after
    /// `anchor`, wherever our own ratchet has got to since.
    anchor: u32,
}

/// How far ahead of our chain position a key from outside it may be issued.
/// Every participant's position is the wall-clock epoch, or the newest
/// rotation's until the clock passes it (`call_worker::ratchet_to`). A
/// rotation is issued at the rotator's position + 1; add one for a 30 s
/// boundary the rotator crossed first, and one for an earlier rotation still
/// in flight to us. Anything further ahead is not a key any honest
/// participant sends — and adopting it would let the sender outrun every
/// later rotation.
pub const MAX_ADOPT_LEAD: u32 = 3;

/// How far ahead a joiner's FIRST key may be issued — the key that takes it
/// off the ring's root chain, on which it stands at the wall-clock epoch.
/// Every join and leave rotates the call one position ahead and the clock
/// takes back one position per 30 s, so a call with churn runs ahead of the
/// clock. 20 is ten minutes of rotations outrunning it. The bound is what a
/// key authority that later leaves can pin a joiner ahead by: the next
/// rotations are then refused until they pass it — delayed, not prevented.
pub const MAX_JOIN_LEAD: u32 = 20;

impl CallKeyState {
    /// Create a new key state for a call.
    ///
    /// # Arguments
    /// * `shared_secret` - 32-byte ECDH shared secret
    /// * `call_id` - Unique call identifier
    pub fn new(shared_secret: &[u8; 32], call_id: &str) -> Result<Self, CryptoError> {
        let current_key = derive_call_key(shared_secret, call_id)?;
        Ok(Self {
            current_key,
            call_id: call_id.to_string(),
            epoch: 0,
            anchor: 0,
        })
    }

    /// Get the current encryption key.
    pub fn current_key(&self) -> &[u8; 32] {
        &self.current_key
    }

    /// Get the current key as a Vec (for LiveKit KeyProvider).
    pub fn current_key_vec(&self) -> Vec<u8> {
        self.current_key.to_vec()
    }

    /// Get the current epoch.
    pub fn epoch(&self) -> u32 {
        self.epoch
    }

    /// Generation of the newest key adopted or rotated in from outside the
    /// chain; 0 while only the starting key is held.
    pub fn anchor(&self) -> u32 {
        self.anchor
    }

    /// Get the call ID.
    pub fn call_id(&self) -> &str {
        &self.call_id
    }

    /// Rotate to a fresh `key` (member-leave rotation): it becomes the
    /// chain's key one position ahead, and the rotation's generation.
    /// Unlike [`ratchet`](Self::ratchet) the key is not derived from the old
    /// chain, so a departed member cannot follow. Returns the epoch the key
    /// is issued at — what the other participants are sent.
    pub fn rotate(&mut self, key: [u8; 32]) -> Result<u32, CryptoError> {
        let epoch = self
            .epoch
            .checked_add(1)
            .ok_or_else(|| CryptoError::KeyDerivationFailed("call key epoch exhausted".into()))?;
        self.current_key = key;
        self.epoch = epoch;
        self.anchor = epoch;
        Ok(epoch)
    }

    /// Adopt `key`, issued by the call's rotator at `epoch` (its rotation on
    /// a leave or a join), so we hold the chain it holds.
    ///
    /// Returns false — and changes nothing — when the key is not newer than
    /// the last one adopted (`epoch <= anchor`: a replay, or a rotation
    /// superseded by a later one) or is issued further ahead of our position
    /// than [`MAX_ADOPT_LEAD`] ([`MAX_JOIN_LEAD`] for the first key adopted).
    ///
    /// A key issued at or behind our position is NOT stale: our ratchet
    /// simply crossed a boundary before it arrived. It is ratcheted forward
    /// to our position — the same HKDF steps its sender took — so a rotation
    /// that arrives late still replaces the chain the departed member can
    /// derive. A key ahead of us moves us up to its epoch.
    pub fn adopt(&mut self, key: [u8; 32], epoch: u32) -> Result<bool, CryptoError> {
        let lead = if self.anchor == 0 {
            MAX_JOIN_LEAD
        } else {
            MAX_ADOPT_LEAD
        };
        if epoch <= self.anchor || epoch > self.epoch.saturating_add(lead) {
            return Ok(false);
        }
        let mut current = key;
        let mut at = epoch;
        while at < self.epoch {
            at += 1;
            current = self.derive_at(&current, at)?;
        }
        self.current_key = current;
        self.epoch = at;
        self.anchor = epoch;
        Ok(true)
    }

    /// Ratchet the key forward (for long-running calls).
    ///
    /// Derives a new key from the current key + epoch, providing
    /// forward secrecy within the call. Even if the current key
    /// is compromised, previous keys cannot be derived.
    pub fn ratchet(&mut self) -> Result<(), CryptoError> {
        let next = self.next_epoch()?;
        self.current_key = self.derive_at(&self.current_key, next)?;
        self.epoch = next;
        Ok(())
    }

    /// Compute the NEXT epoch's key WITHOUT advancing this state.
    ///
    /// Used to pre-install `epoch + 1` in LiveKit so a peer whose ratchet
    /// timer fires slightly ahead can decrypt immediately. The value is
    /// identical to `current_key` after a subsequent [`ratchet`] call — same
    /// HKDF derivation — so installing it now and re-installing it on the next
    /// tick is idempotent.
    pub fn peek_next_key(&self) -> Result<[u8; 32], CryptoError> {
        self.derive_at(&self.current_key, self.next_epoch()?)
    }

    fn next_epoch(&self) -> Result<u32, CryptoError> {
        self.epoch
            .checked_add(1)
            .ok_or_else(|| CryptoError::KeyDerivationFailed("call key epoch exhausted".into()))
    }

    /// The chain step to `epoch`: HKDF of the previous epoch's `key`.
    fn derive_at(&self, key: &[u8; 32], epoch: u32) -> Result<[u8; 32], CryptoError> {
        let info = format!("{}:epoch:{}", self.call_id, epoch);
        let hkdf = Hkdf::<Sha256>::new(Some(CALL_KEY_SALT), key);
        let mut next = [0u8; 32];
        hkdf.expand(info.as_bytes(), &mut next)
            .map_err(|_| CryptoError::KeyDerivationFailed("Key ratchet failed".into()))?;
        Ok(next)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Round-3 #4: ensure ephemeral call keys come from the OS each draw,
    /// not a userspace ChaCha PRG. Two consecutive draws must produce
    /// distinct outputs with overwhelming probability.
    ///
    /// This guards against a future regression that swaps `OsRng.unwrap_err()`
    /// back to `rand::rng()` (ThreadRng): under either RNG the test would
    /// pass for "different output", but ThreadRng caches a seed in process
    /// memory which is the actual hazard. The companion regression we rely on
    /// is the reading of the source file by `karpathy-guidelines` style
    /// review — not pure runtime detection.
    #[test]
    fn ephemeral_call_keys_are_random() {
        let k1 = EphemeralCallKey::generate().unwrap();
        let k2 = EphemeralCallKey::generate().unwrap();
        assert_ne!(k1.public_key_bytes(), k2.public_key_bytes());
        assert_ne!(k1.public_key_bytes(), [0u8; 32]);
        assert_ne!(
            k1.pq_encapsulation_key_bytes().unwrap(),
            k2.pq_encapsulation_key_bytes().unwrap()
        );
    }

    #[test]
    fn group_call_keys_are_random() {
        let g1 = generate_group_call_key();
        let g2 = generate_group_call_key();
        assert_ne!(g1, g2);
        assert_ne!(g1, [0u8; 32]);
    }

    #[test]
    fn test_derive_call_key_deterministic() {
        let shared_secret = [1u8; 32];
        let call_id = "test-call-123";

        let key1 = derive_call_key(&shared_secret, call_id).unwrap();
        let key2 = derive_call_key(&shared_secret, call_id).unwrap();

        // Same inputs = same output
        assert_eq!(key1, key2);
    }

    #[test]
    fn test_derive_call_key_different_call_ids() {
        let shared_secret = [1u8; 32];

        let key1 = derive_call_key(&shared_secret, "call-1").unwrap();
        let key2 = derive_call_key(&shared_secret, "call-2").unwrap();

        // Different call_id = different key
        assert_ne!(key1, key2);
    }

    #[test]
    fn test_derive_call_key_different_secrets() {
        let secret1 = [1u8; 32];
        let secret2 = [2u8; 32];

        let key1 = derive_call_key(&secret1, "call-1").unwrap();
        let key2 = derive_call_key(&secret2, "call-1").unwrap();

        // Different shared_secret = different key
        assert_ne!(key1, key2);
    }

    #[test]
    fn test_key_state_initialization() {
        let shared_secret = [1u8; 32];
        let state = CallKeyState::new(&shared_secret, "test-call").unwrap();

        assert_eq!(state.epoch(), 0);
        assert_eq!(state.call_id(), "test-call");
        assert_eq!(state.current_key().len(), 32);
    }

    #[test]
    fn test_key_state_ratchet() {
        let shared_secret = [1u8; 32];
        let mut state = CallKeyState::new(&shared_secret, "test-call").unwrap();

        let initial_key = *state.current_key();
        assert_eq!(state.epoch(), 0);

        state.ratchet().unwrap();
        assert_eq!(state.epoch(), 1);
        assert_ne!(*state.current_key(), initial_key);
    }

    #[test]
    fn test_key_state_multiple_ratchets() {
        let shared_secret = [1u8; 32];
        let mut state = CallKeyState::new(&shared_secret, "test-call").unwrap();

        let key0 = *state.current_key();
        state.ratchet().unwrap();
        let key1 = *state.current_key();
        state.ratchet().unwrap();
        let key2 = *state.current_key();

        // All keys should be different
        assert_ne!(key0, key1);
        assert_ne!(key1, key2);
        assert_ne!(key0, key2);

        assert_eq!(state.epoch(), 2);
    }

    #[test]
    fn test_key_state_vec_output() {
        let shared_secret = [1u8; 32];
        let state = CallKeyState::new(&shared_secret, "test-call").unwrap();

        let key_vec = state.current_key_vec();
        assert_eq!(key_vec.len(), 32);
        assert_eq!(key_vec.as_slice(), state.current_key());
    }

    // =========================================================================
    // Ephemeral Hybrid Key Exchange Tests (X25519 + ML-KEM-768 PQ-PFS)
    // =========================================================================

    #[test]
    fn test_ephemeral_key_generation() {
        let key1 = EphemeralCallKey::generate().unwrap();
        let key2 = EphemeralCallKey::generate().unwrap();

        assert_ne!(key1.public_key_bytes(), key2.public_key_bytes());
        assert_eq!(key1.public_key_bytes().len(), 32);

        let ek1 = key1.pq_encapsulation_key_bytes().unwrap();
        let ek2 = key2.pq_encapsulation_key_bytes().unwrap();
        assert_eq!(ek1.len(), MLKEM768_EK_LEN);
        assert_eq!(ek2.len(), MLKEM768_EK_LEN);
        assert_ne!(ek1, ek2);
    }

    #[test]
    fn test_ephemeral_hybrid_kex_symmetric() {
        let caller = EphemeralCallKey::generate().unwrap();
        let caller_x25519 = caller.public_key_bytes();
        let caller_ek = caller.pq_encapsulation_key_bytes().unwrap();

        let (callee_x25519, mlkem_ct, callee_shared) =
            encapsulate_hybrid_for_offer(&caller_x25519, &caller_ek).unwrap();
        assert_eq!(mlkem_ct.len(), MLKEM768_CT_LEN);

        let caller_shared = caller
            .decapsulate_hybrid(&callee_x25519, &mlkem_ct)
            .unwrap();

        assert_eq!(
            *caller_shared, *callee_shared,
            "hybrid X25519 + ML-KEM-768 shared secrets must match"
        );
        assert_ne!(&caller_shared[..32], &[0u8; 32]);
        assert_ne!(&caller_shared[32..], &[0u8; 32]);
    }

    #[test]
    fn test_derive_call_key_ephemeral_symmetric() {
        let mut rng = rand::rng();
        let caller_identity = IdentityKeyPair::generate(&mut rng);
        let callee_identity = IdentityKeyPair::generate(&mut rng);

        let caller = EphemeralCallKey::generate().unwrap();
        let caller_x25519 = caller.public_key_bytes();
        let caller_ek = caller.pq_encapsulation_key_bytes().unwrap();

        let (callee_x25519, mlkem_ct, callee_shared) =
            encapsulate_hybrid_for_offer(&caller_x25519, &caller_ek).unwrap();
        let caller_shared = caller
            .decapsulate_hybrid(&callee_x25519, &mlkem_ct)
            .unwrap();

        let call_id = "test-call-123";

        let caller_key = derive_call_key_ephemeral(
            &caller_shared,
            &caller_identity,
            callee_identity.identity_key(),
            call_id,
            true,
        )
        .unwrap();

        let callee_key = derive_call_key_ephemeral(
            &callee_shared,
            &callee_identity,
            caller_identity.identity_key(),
            call_id,
            false,
        )
        .unwrap();

        assert_eq!(
            caller_key, callee_key,
            "Both parties must derive the identical 32-byte call key"
        );
    }

    /// Contrastive proof that BOTH halves (X25519 AND ML-KEM-768) contribute
    /// to the derived call key: corrupting either half produces a mismatched
    /// call key (or fails closed).
    #[test]
    fn test_hybrid_both_halves_contribute_contrastive() {
        let mut rng = rand::rng();
        let caller_identity = IdentityKeyPair::generate(&mut rng);
        let callee_identity = IdentityKeyPair::generate(&mut rng);
        let call_id = "contrastive-call";

        let caller = EphemeralCallKey::generate().unwrap();
        let caller_x25519 = caller.public_key_bytes();
        let caller_ek = caller.pq_encapsulation_key_bytes().unwrap();

        let (callee_x25519, mlkem_ct, callee_shared) =
            encapsulate_hybrid_for_offer(&caller_x25519, &caller_ek).unwrap();
        let callee_key = derive_call_key_ephemeral(
            &callee_shared,
            &callee_identity,
            caller_identity.identity_key(),
            call_id,
            false,
        )
        .unwrap();

        // 1. Corrupt ML-KEM-768 ciphertext (implicit rejection yields pseudorandom
        //    mlkem_ss != callee's mlkem_ss, so caller derives a completely different key).
        let mut bad_ct = mlkem_ct.clone();
        bad_ct[0] ^= 0x01;
        let bad_mlkem_shared = caller.decapsulate_hybrid(&callee_x25519, &bad_ct).unwrap();
        assert_eq!(
            &bad_mlkem_shared[..32],
            &callee_shared[..32],
            "X25519 half unchanged"
        );
        assert_ne!(
            &bad_mlkem_shared[32..],
            &callee_shared[32..],
            "ML-KEM-768 implicit rejection must diverge"
        );
        let bad_mlkem_key = derive_call_key_ephemeral(
            &bad_mlkem_shared,
            &caller_identity,
            callee_identity.identity_key(),
            call_id,
            true,
        )
        .unwrap();
        assert_ne!(
            bad_mlkem_key, callee_key,
            "corrupted ML-KEM ciphertext must yield mismatched call key"
        );

        // 2. Replace X25519 public key with a different contributory key (leave
        //    ML-KEM ciphertext intact) so the assertion unconditionally runs.
        let wrong_x25519 = EphemeralCallKey::generate().unwrap().public_key_bytes();
        let bad_x25519_shared = caller
            .decapsulate_hybrid(&wrong_x25519, &mlkem_ct)
            .expect("distinct valid X25519 key must decapsulate cleanly");
        assert_eq!(
            &bad_x25519_shared[32..],
            &callee_shared[32..],
            "ML-KEM half unchanged"
        );
        assert_ne!(
            &bad_x25519_shared[..32],
            &callee_shared[..32],
            "X25519 half must diverge"
        );
        let bad_x25519_key = derive_call_key_ephemeral(
            &bad_x25519_shared,
            &caller_identity,
            callee_identity.identity_key(),
            call_id,
            true,
        )
        .unwrap();
        assert_ne!(
            bad_x25519_key, callee_key,
            "corrupted X25519 key must yield mismatched call key"
        );

        // 3. Low-order all-zero X25519 key fails closed on both sides.
        assert!(caller.decapsulate_hybrid(&[0u8; 32], &mlkem_ct).is_err());
        assert!(encapsulate_hybrid_for_offer(&[0u8; 32], &caller_ek).is_err());

        // 4. Wrong ML-KEM lengths fail closed on both sides.
        assert!(
            caller
                .decapsulate_hybrid(&callee_x25519, &mlkem_ct[..MLKEM768_CT_LEN - 1])
                .is_err()
        );
        assert!(
            caller
                .decapsulate_hybrid(&callee_x25519, &vec![0u8; MLKEM768_EK_LEN])
                .is_err()
        );
        assert!(
            encapsulate_hybrid_for_offer(&caller_x25519, &caller_ek[..MLKEM768_EK_LEN - 1])
                .is_err()
        );
        assert!(encapsulate_hybrid_for_offer(&caller_x25519, &vec![0u8; MLKEM768_CT_LEN]).is_err());
    }

    #[test]
    fn test_ephemeral_keys_unique_per_call() {
        let mut rng = rand::rng();
        let caller_identity = IdentityKeyPair::generate(&mut rng);
        let callee_identity = IdentityKeyPair::generate(&mut rng);

        // Call 1
        let caller1 = EphemeralCallKey::generate().unwrap();
        let (_, _, shared1) = encapsulate_hybrid_for_offer(
            &caller1.public_key_bytes(),
            &caller1.pq_encapsulation_key_bytes().unwrap(),
        )
        .unwrap();
        let key1 = derive_call_key_ephemeral(
            &shared1,
            &caller_identity,
            callee_identity.identity_key(),
            "call-1",
            true,
        )
        .unwrap();

        // Call 2 (different ephemeral keys)
        let caller2 = EphemeralCallKey::generate().unwrap();
        let (_, _, shared2) = encapsulate_hybrid_for_offer(
            &caller2.public_key_bytes(),
            &caller2.pq_encapsulation_key_bytes().unwrap(),
        )
        .unwrap();
        let key2 = derive_call_key_ephemeral(
            &shared2,
            &caller_identity,
            callee_identity.identity_key(),
            "call-2",
            true,
        )
        .unwrap();

        assert_ne!(key1, key2, "Different calls should have different keys");
    }

    // =========================================================================
    // Group Call Key Tests
    // =========================================================================

    #[test]
    fn test_generate_group_call_key() {
        let key1 = generate_group_call_key();
        let key2 = generate_group_call_key();

        // Each key should be 32 bytes
        assert_eq!(key1.len(), 32);
        assert_eq!(key2.len(), 32);

        // Keys should be unique
        assert_ne!(key1, key2, "Each group call key should be unique");
    }

    #[test]
    fn test_key_state_reset() {
        let shared_secret = [1u8; 32];
        let mut state = CallKeyState::new(&shared_secret, "test-call").unwrap();

        let initial_key = *state.current_key();
        assert_eq!(state.epoch(), 0);

        // Ratchet once so we're at epoch 1
        state.ratchet().unwrap();
        let ratcheted_key = *state.current_key();
        assert_eq!(state.epoch(), 1);

        // Reset with a new random key
        let new_key = [42u8; 32];
        assert!(state.adopt(new_key, 2).unwrap());
        assert_eq!(state.epoch(), 2);
        assert_ne!(*state.current_key(), initial_key);
        assert_ne!(*state.current_key(), ratcheted_key);

        // The new key is derived from new_key (not the old chain)
        // Subsequent ratchets should work from the new key
        state.ratchet().unwrap();
        assert_eq!(state.epoch(), 3);
        assert_ne!(*state.current_key(), new_key);
    }

    #[test]
    fn test_key_state_reset_breaks_chain() {
        // Verify that adopt() produces a key the old chain can't derive
        let shared_secret = [1u8; 32];
        let mut state_a = CallKeyState::new(&shared_secret, "test-call").unwrap();
        let mut state_b = CallKeyState::new(&shared_secret, "test-call").unwrap();

        // Both at epoch 0, same key
        assert_eq!(state_a.current_key(), state_b.current_key());

        // A resets with new key (member left), B continues ratcheting (departed member)
        let new_key = generate_group_call_key();
        assert!(state_a.adopt(new_key, 1).unwrap());
        state_b.ratchet().unwrap();

        // Keys must differ — departed member can't derive the rotated key
        assert_ne!(state_a.current_key(), state_b.current_key());
    }

    /// Two participants on the same chain, ratcheted to `epoch`.
    fn synced_pair(epoch: u32) -> (CallKeyState, CallKeyState) {
        let mut a = CallKeyState::new(&[7u8; 32], "call").unwrap();
        let mut b = CallKeyState::new(&[7u8; 32], "call").unwrap();
        for _ in 0..epoch {
            a.ratchet().unwrap();
            b.ratchet().unwrap();
        }
        (a, b)
    }

    #[test]
    fn rotation_arriving_after_receivers_ratchet_is_adopted_at_its_position() {
        let (mut rotator, mut receiver) = synced_pair(5);
        let key = generate_group_call_key();
        let issued = rotator.rotate(key).unwrap();
        assert_eq!(issued, 6);

        // Both cross a boundary before the rotation reaches the receiver;
        // the receiver crosses one more.
        rotator.ratchet().unwrap();
        receiver.ratchet().unwrap();
        receiver.ratchet().unwrap();
        assert_eq!(receiver.epoch(), 7);

        assert!(
            receiver.adopt(key, issued).unwrap(),
            "a late rotation is not stale"
        );
        assert_eq!(receiver.epoch(), 7);
        assert_eq!(
            receiver.current_key(),
            rotator.current_key(),
            "same chain as the rotator"
        );
    }

    #[test]
    fn rotation_ahead_of_receiver_moves_it_up() {
        let (mut rotator, mut receiver) = synced_pair(5);
        let key = generate_group_call_key();
        let issued = rotator.rotate(key).unwrap();
        assert!(receiver.adopt(key, issued).unwrap());
        assert_eq!(receiver.epoch(), 6);
        assert_eq!(receiver.current_key(), rotator.current_key());
        rotator.ratchet().unwrap();
        receiver.ratchet().unwrap();
        assert_eq!(receiver.current_key(), rotator.current_key());
    }

    #[test]
    fn replayed_or_superseded_rotation_is_refused() {
        let (mut rotator, mut receiver) = synced_pair(5);
        let first = generate_group_call_key();
        let first_at = rotator.rotate(first).unwrap();
        let second = generate_group_call_key();
        let second_at = rotator.rotate(second).unwrap();
        assert!(
            second_at > first_at,
            "two rotations in one 30 s window stay ordered"
        );

        assert!(receiver.adopt(second, second_at).unwrap());
        let held = *receiver.current_key();
        assert!(
            !receiver.adopt(first, first_at).unwrap(),
            "superseded rotation arrives late"
        );
        assert!(!receiver.adopt(second, second_at).unwrap(), "replay");
        assert_eq!(*receiver.current_key(), held);
        assert!(
            !receiver.adopt(generate_group_call_key(), 0).unwrap(),
            "epoch 0 is the root"
        );
    }

    #[test]
    fn far_future_key_is_refused() {
        let (_, mut receiver) = synced_pair(5);
        let held = *receiver.current_key();
        assert!(!receiver.adopt([9u8; 32], 5 + MAX_JOIN_LEAD + 1).unwrap());
        assert!(!receiver.adopt([9u8; 32], u32::MAX).unwrap());
        assert_eq!(receiver.epoch(), 5);
        assert_eq!(*receiver.current_key(), held);
        assert!(
            receiver.adopt([9u8; 32], 5 + MAX_JOIN_LEAD).unwrap(),
            "a joiner's first key: edge of the window"
        );

        // Once keyed, the window is the rotation lead.
        let at = receiver.epoch();
        assert!(!receiver.adopt([8u8; 32], at + MAX_ADOPT_LEAD + 1).unwrap());
        assert!(receiver.adopt([8u8; 32], at + MAX_ADOPT_LEAD).unwrap());
    }

    #[test]
    fn epoch_never_overflows() {
        let mut state = CallKeyState::new(&[1u8; 32], "call").unwrap();
        state.epoch = u32::MAX - 1;
        state.anchor = u32::MAX - 2;
        assert!(state.adopt([2u8; 32], u32::MAX).unwrap());
        assert_eq!(state.epoch(), u32::MAX);
        assert!(state.ratchet().is_err());
        assert!(state.peek_next_key().is_err());
        assert!(state.rotate([3u8; 32]).is_err());
        assert_eq!(state.epoch(), u32::MAX);
        assert_eq!(*state.current_key(), [2u8; 32]);
    }

    #[test]
    fn test_group_call_key_not_all_zeros() {
        let key = generate_group_call_key();

        // Key should not be all zeros (cryptographic randomness)
        assert_ne!(key, [0u8; 32], "Group call key should not be all zeros");
    }
}
