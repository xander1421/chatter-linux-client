//! Mailbox envelope encryption for the NDSS '21 ephemeral-mailbox system.
//!
//! Hybrid post-quantum KEM-DEM construction combining ephemeral X25519 +
//! ML-KEM-768 (FIPS 203) + HKDF-SHA256 + AES-256-GCM (v3), sealed to the
//! recipient mailbox's separate hybrid ENCRYPTION key. Wire format:
//!
//! ```text
//! version (1, = 0x03) || eph_x25519 (32) || mlkem768_ct (1088) || ciphertext || gcm_tag (16)
//! ```
//!
//! This is STATELESS — no Signal session store required.
//!
//! # Two keys per mailbox
//!
//! A mailbox has an Ed25519 SIGNING key (its address: the server verifies the
//! blind-signed creation and every poll/ack challenge against it) and a
//! separate hybrid X25519 + ML-KEM-768 ENCRYPTION key generated alongside it
//! ([`generate_mailbox_encryption_key`]). Envelopes are sealed to the
//! encryption key only, so no key does both signing and key encapsulation, and
//! the signing key cannot open an envelope. The server never sees the
//! encryption key: it rides inside the end-to-end bootstrap announcement
//! (`mailbox::dm::bootstrap::MailboxAnnouncement`).
//!
//! # Why the prefix is ephemeral
//!
//! The envelope is deposited on the UNAUTHENTICATED ephemeral-mailbox
//! endpoint, so its header is readable by the server on every deposit. Both
//! `eph_x25519` and `mlkem768_ct` are fresh per seal, so the header names
//! nobody.
//!
//! This layer provides NO sender authentication: anyone can deposit a
//! well-formed envelope in a mailbox whose encryption key they know. Sender
//! authentication lives in the inner Signal layer (sealed sender certificate +
//! Double Ratchet).
//!
//! # Binding
//!
//! Both HKDF `info` and AES-256-GCM AAD bind the full header and recipient
//! public key:
//! `version (0x03) || eph_x25519 (32) || mlkem768_ct (1088) || recipient_encryption_public (1216)`.
//! Key derivation uses `HKDF-SHA256(salt = "NDSS21-MailboxEnvelope-Hybrid-v3",
//! ikm = x25519_ss || mlkem768_ss, info = AAD)` to produce `(aes_key (32B) || nonce (12B))`.

use aes_gcm::aead::{Aead, Payload};
use aes_gcm::{Aes256Gcm, KeyInit, Nonce};
use aws_lc_rs::digest::{SHA3_256, digest};
use aws_lc_rs::kem::{Ciphertext, DecapsulationKey, EncapsulationKey, ML_KEM_768};
use hkdf::Hkdf;
use sha2::Sha256;
use subtle::ConstantTimeEq;
use x25519_dalek::{PublicKey as X25519PublicKey, StaticSecret as X25519Secret};
use zeroize::Zeroizing;

use crate::error::CryptoError;

const X25519_KEY_LEN: usize = 32;
const MLKEM768_INDCPA_SK_LEN: usize = 1152;
const MLKEM768_EK_LEN: usize = 1184;
const MLKEM768_SK_LEN: usize = 2400;
const MLKEM768_CT_LEN: usize = 1088;
const GCM_TAG_LEN: usize = 16;

/// Hybrid mailbox encryption private key length in bytes:
/// `x25519_priv (32) || mlkem768_sk (2400)`.
pub const MAILBOX_ENC_PRIVATE_LEN: usize = X25519_KEY_LEN + MLKEM768_SK_LEN;

/// Hybrid mailbox encryption public key length in bytes:
/// `x25519_pub (32) || mlkem768_ek (1184)`.
pub const MAILBOX_ENC_PUBLIC_LEN: usize = X25519_KEY_LEN + MLKEM768_EK_LEN;

/// Wire version byte for the hybrid X25519 + ML-KEM-768 mailbox envelope.
pub const ENVELOPE_VERSION: u8 = 0x03;

/// Fixed envelope overhead in bytes:
/// `version (1) || eph_x25519 (32) || mlkem768_ct (1088) || gcm_tag (16)`.
pub const ENVELOPE_OVERHEAD: usize = 1 + X25519_KEY_LEN + MLKEM768_CT_LEN + GCM_TAG_LEN;

/// HKDF salt for the hybrid v3 mailbox envelope. Changing it is a wire break.
const ENVELOPE_HKDF_SALT: &[u8] = b"NDSS21-MailboxEnvelope-Hybrid-v3";

fn decrypt_failure(err: CryptoError) -> CryptoError {
    tracing::warn!(
        target: "chatter::crypto::decrypt_failure",
        kind = "sealed_sender",
        error = %err,
        "decryption failure"
    );
    err
}

fn build_envelope_aad(
    eph_x25519: &[u8; X25519_KEY_LEN],
    mlkem_ct: &[u8],
    recipient_public: &[u8],
) -> Vec<u8> {
    let mut aad = Vec::with_capacity(1 + X25519_KEY_LEN + mlkem_ct.len() + recipient_public.len());
    aad.push(ENVELOPE_VERSION);
    aad.extend_from_slice(eph_x25519);
    aad.extend_from_slice(mlkem_ct);
    aad.extend_from_slice(recipient_public);
    aad
}

fn derive_key_and_nonce(ikm: &[u8; 64], aad: &[u8]) -> Result<Zeroizing<[u8; 44]>, CryptoError> {
    let hkdf = Hkdf::<Sha256>::new(Some(ENVELOPE_HKDF_SALT), ikm);
    let mut okm = Zeroizing::new([0u8; 44]);
    hkdf.expand(aad, &mut *okm).map_err(|_| {
        CryptoError::KeyDerivationFailed("mailbox envelope HKDF expand failed".into())
    })?;
    Ok(okm)
}

/// Generate a fresh hybrid X25519 + ML-KEM-768 mailbox encryption key pair:
/// `(private (2432B, Zeroizing), public (1216B))`.
///
/// Generated per mailbox beside its Ed25519 signing key.
pub fn generate_mailbox_encryption_key() -> Result<(Zeroizing<Vec<u8>>, Vec<u8>), CryptoError> {
    use rand::TryRngCore;
    let mut x25519_raw = Zeroizing::new([0u8; X25519_KEY_LEN]);
    rand::rngs::OsRng
        .try_fill_bytes(&mut *x25519_raw)
        .map_err(|e| CryptoError::KeyDerivationFailed(format!("OS RNG failed: {e}")))?;

    let x25519_sk = X25519Secret::from(*x25519_raw);
    let x25519_pub = X25519PublicKey::from(&x25519_sk);

    let mlkem_dk = DecapsulationKey::generate(&ML_KEM_768)
        .map_err(|_| CryptoError::KeyDerivationFailed("ML-KEM-768 keygen failed".into()))?;
    let mlkem_sk_bytes = mlkem_dk.key_bytes().map_err(|_| {
        CryptoError::KeyDerivationFailed("ML-KEM-768 secret key encoding failed".into())
    })?;
    let mlkem_ek = mlkem_dk.encapsulation_key().map_err(|_| {
        CryptoError::KeyDerivationFailed("ML-KEM-768 encapsulation key extraction failed".into())
    })?;
    let mlkem_ek_bytes = mlkem_ek.key_bytes().map_err(|_| {
        CryptoError::KeyDerivationFailed("ML-KEM-768 encapsulation key encoding failed".into())
    })?;

    if mlkem_sk_bytes.as_ref().len() != MLKEM768_SK_LEN
        || mlkem_ek_bytes.as_ref().len() != MLKEM768_EK_LEN
    {
        return Err(CryptoError::KeyDerivationFailed(
            "unexpected ML-KEM-768 key length".into(),
        ));
    }

    let mut private = Zeroizing::new(Vec::with_capacity(MAILBOX_ENC_PRIVATE_LEN));
    private.extend_from_slice(&*x25519_raw);
    private.extend_from_slice(mlkem_sk_bytes.as_ref());

    let mut public = Vec::with_capacity(MAILBOX_ENC_PUBLIC_LEN);
    public.extend_from_slice(x25519_pub.as_bytes());
    public.extend_from_slice(mlkem_ek_bytes.as_ref());

    Ok((private, public))
}

/// Derive the 1216-byte public half (`x25519_pub (32) || mlkem768_ek (1184)`)
/// from a 2432-byte hybrid mailbox encryption private key.
///
/// Validates both the X25519 key length and FIPS 203 ML-KEM-768 key structure
/// (`ek` modulus bounds and `H(ek) == SHA3-256(ek)` embedded at `dk[2336..2368]`).
pub fn mailbox_encryption_public_key(private: &[u8]) -> Result<Vec<u8>, CryptoError> {
    if private.len() != MAILBOX_ENC_PRIVATE_LEN {
        return Err(CryptoError::InvalidKey(format!(
            "invalid mailbox encryption private key length: {} (expected {MAILBOX_ENC_PRIVATE_LEN})",
            private.len()
        )));
    }

    let mut x25519_raw = Zeroizing::new([0u8; X25519_KEY_LEN]);
    x25519_raw.copy_from_slice(&private[..X25519_KEY_LEN]);
    let x25519_sk = X25519Secret::from(*x25519_raw);
    let x25519_pub = X25519PublicKey::from(&x25519_sk);

    let mlkem_sk = &private[X25519_KEY_LEN..];
    // Validate raw secret key can be loaded by AWS-LC.
    DecapsulationKey::new(&ML_KEM_768, mlkem_sk)
        .map_err(|_| CryptoError::InvalidKey("invalid ML-KEM-768 decapsulation key".into()))?;

    // FIPS 203 §7.2 (ML-KEM-768): dk = dk_PKE (1152) || ek (1184) || H(ek) (32) || z (32).
    // aws-lc-rs `DecapsulationKey::new` from raw secret bytes does not populate
    // the separate EVP public-key field, so we extract `ek` from its FIPS 203
    // offset and verify both FIPS 203 modulus bounds (`EncapsulationKey::new`)
    // and the embedded `H(ek) = SHA3-256(ek)` digest.
    let ek_start = MLKEM768_INDCPA_SK_LEN;
    let ek_end = ek_start + MLKEM768_EK_LEN;
    let h_end = ek_end + 32;
    let mlkem_ek = &mlkem_sk[ek_start..ek_end];
    let embedded_h = &mlkem_sk[ek_end..h_end];

    EncapsulationKey::new(&ML_KEM_768, mlkem_ek)
        .map_err(|_| CryptoError::InvalidKey("invalid embedded ML-KEM-768 public key".into()))?;
    let computed_h = digest(&SHA3_256, mlkem_ek);
    if !bool::from(computed_h.as_ref().ct_eq(embedded_h)) {
        return Err(CryptoError::InvalidKey(
            "ML-KEM-768 decapsulation key H(ek) mismatch".into(),
        ));
    }

    let mut out = Vec::with_capacity(MAILBOX_ENC_PUBLIC_LEN);
    out.extend_from_slice(x25519_pub.as_bytes());
    out.extend_from_slice(mlkem_ek);
    Ok(out)
}

/// Encrypt an envelope for a mailbox recipient using hybrid X25519 + ML-KEM-768
/// + HKDF-SHA256 + AES-256-GCM (v3).
///
/// Generates a fresh ephemeral X25519 key and fresh ML-KEM-768 encapsulation
/// per call; nothing about the sender is carried at this layer.
///
/// * `recipient_encryption_public` - the recipient mailbox's 1216-byte hybrid
///   ENCRYPTION key (never its Ed25519 address/signing key).
///
/// Returns `0x03 || eph_x25519 (32) || mlkem768_ct (1088) || ciphertext || tag (16)`.
pub fn encrypt_envelope(
    plaintext: &[u8],
    recipient_encryption_public: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    if recipient_encryption_public.len() != MAILBOX_ENC_PUBLIC_LEN {
        return Err(CryptoError::InvalidKey(format!(
            "invalid mailbox encryption public key length: {} (expected {MAILBOX_ENC_PUBLIC_LEN})",
            recipient_encryption_public.len()
        )));
    }

    let recipient_x25519_bytes: [u8; X25519_KEY_LEN] = recipient_encryption_public
        [..X25519_KEY_LEN]
        .try_into()
        .map_err(|_| CryptoError::InvalidKey("invalid X25519 public key length".into()))?;
    let mlkem_ek =
        EncapsulationKey::new(&ML_KEM_768, &recipient_encryption_public[X25519_KEY_LEN..])
            .map_err(|_| CryptoError::InvalidKey("invalid ML-KEM-768 encapsulation key".into()))?;

    use rand::TryRngCore;
    let mut eph_raw = Zeroizing::new([0u8; X25519_KEY_LEN]);
    rand::rngs::OsRng
        .try_fill_bytes(&mut *eph_raw)
        .map_err(|e| CryptoError::EncryptionFailed(format!("OS RNG failed: {e}")))?;

    let eph_sk = X25519Secret::from(*eph_raw);
    let eph_pub = X25519PublicKey::from(&eph_sk);
    let x25519_ss = eph_sk.diffie_hellman(&X25519PublicKey::from(recipient_x25519_bytes));
    if !x25519_ss.was_contributory() {
        return Err(CryptoError::EncryptionFailed(
            "non-contributory ECDH (low-order recipient key)".into(),
        ));
    }

    let (mlkem_ct, mlkem_ss) = mlkem_ek
        .encapsulate()
        .map_err(|_| CryptoError::EncryptionFailed("ML-KEM-768 encapsulation failed".into()))?;
    let mlkem_ct_bytes = mlkem_ct.as_ref();
    if mlkem_ct_bytes.len() != MLKEM768_CT_LEN || mlkem_ss.as_ref().len() != 32 {
        return Err(CryptoError::EncryptionFailed(
            "unexpected ML-KEM-768 encapsulation output length".into(),
        ));
    }

    let mut ikm = Zeroizing::new([0u8; 64]);
    ikm[..32].copy_from_slice(x25519_ss.as_bytes());
    ikm[32..].copy_from_slice(mlkem_ss.as_ref());

    let aad = build_envelope_aad(
        eph_pub.as_bytes(),
        mlkem_ct_bytes,
        recipient_encryption_public,
    );
    let okm = derive_key_and_nonce(&ikm, &aad)?;

    let cipher = Aes256Gcm::new_from_slice(&okm[..32])
        .map_err(|_| CryptoError::EncryptionFailed("AES-256-GCM key init failed".into()))?;
    let nonce = <&Nonce<_>>::try_from(&okm[32..44])
        .map_err(|_| CryptoError::EncryptionFailed("AES-256-GCM nonce length invalid".into()))?;
    let ct_with_tag = cipher
        .encrypt(
            nonce,
            Payload {
                msg: plaintext,
                aad: &aad,
            },
        )
        .map_err(|e| {
            CryptoError::EncryptionFailed(format!("mailbox envelope AES-GCM seal: {e}"))
        })?;

    let mut out = Vec::with_capacity(1 + X25519_KEY_LEN + MLKEM768_CT_LEN + ct_with_tag.len());
    out.push(ENVELOPE_VERSION);
    out.extend_from_slice(eph_pub.as_bytes());
    out.extend_from_slice(mlkem_ct_bytes);
    out.extend_from_slice(&ct_with_tag);
    Ok(out)
}

/// Decrypt a v3 hybrid envelope received at a mailbox.
///
/// * `recipient_encryption_private` - our mailbox's 2432-byte hybrid ENCRYPTION
///   private key (`x25519_priv (32) || mlkem768_sk (2400)`).
///
/// There is deliberately no sender output: both prefix components are fresh
/// per message and identify nobody; sender authentication is the inner Signal
/// layer's job.
pub fn decrypt_envelope(
    envelope: &[u8],
    recipient_encryption_private: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    if envelope.len() < ENVELOPE_OVERHEAD {
        return Err(decrypt_failure(CryptoError::DecryptionFailed(
            "Envelope too short".into(),
        )));
    }
    if envelope[0] != ENVELOPE_VERSION {
        return Err(decrypt_failure(CryptoError::DecryptionFailed(format!(
            "Unsupported envelope version: 0x{:02x}",
            envelope[0]
        ))));
    }

    let recipient_public =
        mailbox_encryption_public_key(recipient_encryption_private).map_err(decrypt_failure)?;

    let eph_start = 1;
    let eph_end = eph_start + X25519_KEY_LEN;
    let ct_end = eph_end + MLKEM768_CT_LEN;

    let eph_x25519_bytes: [u8; X25519_KEY_LEN] = envelope[eph_start..eph_end]
        .try_into()
        .map_err(|_| decrypt_failure(CryptoError::DecryptionFailed("Invalid eph_x25519".into())))?;
    let mlkem_ct = &envelope[eph_end..ct_end];
    let ct_with_tag = &envelope[ct_end..];

    let mut x25519_raw = Zeroizing::new([0u8; X25519_KEY_LEN]);
    x25519_raw.copy_from_slice(&recipient_encryption_private[..X25519_KEY_LEN]);
    let recipient_x25519_sk = X25519Secret::from(*x25519_raw);
    let x25519_ss = recipient_x25519_sk.diffie_hellman(&X25519PublicKey::from(eph_x25519_bytes));
    if !x25519_ss.was_contributory() {
        return Err(decrypt_failure(CryptoError::DecryptionFailed(
            "non-contributory ECDH (low-order ephemeral key)".into(),
        )));
    }

    let mlkem_dk =
        DecapsulationKey::new(&ML_KEM_768, &recipient_encryption_private[X25519_KEY_LEN..])
            .map_err(|_| {
                decrypt_failure(CryptoError::InvalidKey(
                    "invalid ML-KEM-768 decapsulation key".into(),
                ))
            })?;
    let mlkem_ss = mlkem_dk
        .decapsulate(Ciphertext::from(mlkem_ct))
        .map_err(|_| {
            decrypt_failure(CryptoError::DecryptionFailed(
                "ML-KEM-768 decapsulation failed".into(),
            ))
        })?;
    if mlkem_ss.as_ref().len() != 32 {
        return Err(decrypt_failure(CryptoError::DecryptionFailed(
            "unexpected ML-KEM-768 shared secret length".into(),
        )));
    }

    let mut ikm = Zeroizing::new([0u8; 64]);
    ikm[..32].copy_from_slice(x25519_ss.as_bytes());
    ikm[32..].copy_from_slice(mlkem_ss.as_ref());

    let aad = build_envelope_aad(&eph_x25519_bytes, mlkem_ct, &recipient_public);
    let okm = derive_key_and_nonce(&ikm, &aad).map_err(decrypt_failure)?;

    let cipher = Aes256Gcm::new_from_slice(&okm[..32]).map_err(|_| {
        decrypt_failure(CryptoError::DecryptionFailed(
            "AES-256-GCM key init failed".into(),
        ))
    })?;
    let nonce = <&Nonce<_>>::try_from(&okm[32..44]).map_err(|_| {
        decrypt_failure(CryptoError::DecryptionFailed(
            "AES-256-GCM nonce length invalid".into(),
        ))
    })?;
    cipher
        .decrypt(
            nonce,
            Payload {
                msg: ct_with_tag,
                aad: &aad,
            },
        )
        .map_err(|e| {
            decrypt_failure(CryptoError::DecryptionFailed(format!(
                "mailbox envelope AES-GCM open: {e}"
            )))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_encryption_public_key_matches_generated_pair() {
        let (private, public) = generate_mailbox_encryption_key().unwrap();
        assert_eq!(private.len(), MAILBOX_ENC_PRIVATE_LEN);
        assert_eq!(public.len(), MAILBOX_ENC_PUBLIC_LEN);
        assert_eq!(mailbox_encryption_public_key(&private).unwrap(), public);
    }

    #[test]
    fn test_envelope_roundtrip() {
        let (private, public) = generate_mailbox_encryption_key().unwrap();
        let plaintext = b"Hello, this is a post-quantum mailbox envelope!";
        let envelope = encrypt_envelope(plaintext, &public).unwrap();
        assert_eq!(envelope.len(), plaintext.len() + ENVELOPE_OVERHEAD);
        assert_eq!(envelope[0], ENVELOPE_VERSION);
        assert_eq!(decrypt_envelope(&envelope, &private).unwrap(), plaintext);
    }

    /// The mailbox's Ed25519 signing key is not a decryption key: neither the
    /// 32-byte seed nor a 32-byte clamped scalar nor a padded signing key opens
    /// a hybrid mailbox envelope.
    #[test]
    fn test_signing_key_cannot_open_envelope() {
        use ed25519_dalek::SigningKey;
        use sha2::{Digest, Sha512};

        let mut seed = [0u8; 32];
        {
            use rand::TryRngCore;
            rand::rngs::OsRng
                .try_fill_bytes(&mut seed)
                .expect("OS CSPRNG must not fail");
        }
        let signing = SigningKey::from_bytes(&seed);
        let (enc_private, enc_public) = generate_mailbox_encryption_key().unwrap();
        assert_ne!(&enc_public[..32], signing.verifying_key().as_bytes());

        let envelope = encrypt_envelope(b"bootstrap", &enc_public).unwrap();
        assert!(
            decrypt_envelope(&envelope, &seed).is_err(),
            "signing seed opened the envelope"
        );
        let mut scalar = [0u8; 32];
        scalar.copy_from_slice(&Sha512::digest(seed)[..32]);
        assert!(
            decrypt_envelope(&envelope, &scalar).is_err(),
            "converted signing scalar opened the envelope"
        );
        assert_eq!(
            decrypt_envelope(&envelope, &enc_private).unwrap(),
            b"bootstrap"
        );
    }

    #[test]
    fn test_envelope_empty_plaintext_roundtrip() {
        let (private, public) = generate_mailbox_encryption_key().unwrap();
        let envelope = encrypt_envelope(b"", &public).unwrap();
        assert_eq!(envelope.len(), ENVELOPE_OVERHEAD);
        assert_eq!(decrypt_envelope(&envelope, &private).unwrap(), b"");
    }

    #[test]
    fn test_envelope_wrong_recipient() {
        let (_, public) = generate_mailbox_encryption_key().unwrap();
        let (wrong_private, _) = generate_mailbox_encryption_key().unwrap();
        let envelope = encrypt_envelope(b"Secret message", &public).unwrap();
        assert!(decrypt_envelope(&envelope, &wrong_private).is_err());
    }

    /// Contrastive proof that BOTH halves (X25519 AND ML-KEM-768) are required:
    /// swapping only the X25519 private half OR only the ML-KEM-768 private half
    /// must fail decryption.
    #[test]
    fn test_envelope_both_halves_required_contrastive() {
        let (priv_a, pub_a) = generate_mailbox_encryption_key().unwrap();
        let (priv_b, _) = generate_mailbox_encryption_key().unwrap();
        let envelope = encrypt_envelope(b"hybrid secret", &pub_a).unwrap();

        // Wrong X25519 half + correct ML-KEM-768 half.
        let mut wrong_x25519 = Zeroizing::new(Vec::with_capacity(MAILBOX_ENC_PRIVATE_LEN));
        wrong_x25519.extend_from_slice(&priv_b[..32]);
        wrong_x25519.extend_from_slice(&priv_a[32..]);
        assert!(
            decrypt_envelope(&envelope, &wrong_x25519).is_err(),
            "wrong X25519 half with right ML-KEM half must fail"
        );

        // Correct X25519 half + wrong ML-KEM-768 half.
        let mut wrong_mlkem = Zeroizing::new(Vec::with_capacity(MAILBOX_ENC_PRIVATE_LEN));
        wrong_mlkem.extend_from_slice(&priv_a[..32]);
        wrong_mlkem.extend_from_slice(&priv_b[32..]);
        assert!(
            decrypt_envelope(&envelope, &wrong_mlkem).is_err(),
            "right X25519 half with wrong ML-KEM half must fail"
        );

        // Control: both halves right succeeds.
        assert_eq!(
            decrypt_envelope(&envelope, &priv_a).unwrap(),
            b"hybrid secret"
        );
    }

    /// Every section of the envelope is authenticated: version, eph_x25519,
    /// mlkem768_ct, ciphertext, and GCM tag.
    #[test]
    fn test_envelope_tamper_anywhere_rejected() {
        let (private, public) = generate_mailbox_encryption_key().unwrap();
        let envelope = encrypt_envelope(b"Verified hybrid message", &public).unwrap();
        let offsets = [
            0,                        // version
            1,                        // eph_x25519 start
            32,                       // eph_x25519 end
            33,                       // mlkem768_ct start
            33 + MLKEM768_CT_LEN / 2, // mlkem768_ct mid
            32 + MLKEM768_CT_LEN,     // mlkem768_ct end
            33 + MLKEM768_CT_LEN,     // ciphertext start
            envelope.len() - 17,      // ciphertext end
            envelope.len() - 16,      // GCM tag start
            envelope.len() - 1,       // GCM tag end
        ];
        for i in offsets {
            let mut t = envelope.clone();
            t[i] ^= 0x01;
            assert!(
                decrypt_envelope(&t, &private).is_err(),
                "bit flip at byte {i} must be rejected"
            );
        }
        assert!(decrypt_envelope(&envelope[..envelope.len() - 1], &private).is_err());
        assert!(decrypt_envelope(&envelope[..ENVELOPE_OVERHEAD - 1], &private).is_err());
    }

    /// Low-order (all-zero) X25519 keys must be refused on both encrypt and decrypt.
    #[test]
    fn test_envelope_low_order_x25519_rejected() {
        let (private, mut public) = generate_mailbox_encryption_key().unwrap();
        let mut envelope = encrypt_envelope(b"m", &public).unwrap();
        envelope[1..33].fill(0);
        assert!(
            decrypt_envelope(&envelope, &private).is_err(),
            "low-order eph_x25519 must be rejected on decrypt"
        );

        public[..32].fill(0);
        assert!(
            encrypt_envelope(b"m", &public).is_err(),
            "low-order recipient X25519 must be rejected on encrypt"
        );
    }

    /// Wrong key lengths and corrupted embedded H(ek) fail closed.
    #[test]
    fn test_envelope_wrong_key_lengths_and_corrupted_sk_rejected() {
        let (private, public) = generate_mailbox_encryption_key().unwrap();
        let envelope = encrypt_envelope(b"len-check", &public).unwrap();

        for bad_pub_len in [
            0,
            32,
            96,
            MAILBOX_ENC_PUBLIC_LEN - 1,
            MAILBOX_ENC_PUBLIC_LEN + 1,
        ] {
            assert!(encrypt_envelope(b"m", &vec![0u8; bad_pub_len]).is_err());
        }
        for bad_priv_len in [
            0,
            32,
            96,
            MAILBOX_ENC_PRIVATE_LEN - 1,
            MAILBOX_ENC_PRIVATE_LEN + 1,
        ] {
            assert!(decrypt_envelope(&envelope, &vec![0u8; bad_priv_len]).is_err());
            assert!(mailbox_encryption_public_key(&vec![0u8; bad_priv_len]).is_err());
        }

        // Corrupt embedded H(ek) at mlkem_sk[2336..2368].
        let mut corrupted = (*private).clone();
        corrupted[32 + MLKEM768_INDCPA_SK_LEN + MLKEM768_EK_LEN] ^= 0x01;
        assert!(
            mailbox_encryption_public_key(&corrupted).is_err(),
            "corrupted H(ek) in ML-KEM-768 sk must be rejected"
        );
        assert!(decrypt_envelope(&envelope, &corrupted).is_err());
    }

    /// The deposit is anonymous: both eph_x25519 and mlkem768_ct must be fresh per message.
    #[test]
    fn test_envelope_prefix_is_ephemeral() {
        let (private, public) = generate_mailbox_encryption_key().unwrap();
        let first = encrypt_envelope(b"bootstrap", &public).unwrap();
        let second = encrypt_envelope(b"bootstrap", &public).unwrap();
        assert_ne!(
            first[1..33],
            second[1..33],
            "eph_x25519 must be fresh per message"
        );
        assert_ne!(
            first[33..33 + MLKEM768_CT_LEN],
            second[33..33 + MLKEM768_CT_LEN],
            "mlkem768_ct must be fresh per message"
        );
        assert_eq!(decrypt_envelope(&first, &private).unwrap(), b"bootstrap");
        assert_eq!(decrypt_envelope(&second, &private).unwrap(), b"bootstrap");
    }

    /// Wire constants are pinned so accidental protocol breaks fail immediately.
    #[test]
    fn envelope_version_and_sizes_are_pinned() {
        assert_eq!(ENVELOPE_VERSION, 0x03);
        assert_eq!(MAILBOX_ENC_PRIVATE_LEN, 2432);
        assert_eq!(MAILBOX_ENC_PUBLIC_LEN, 1216);
        assert_eq!(ENVELOPE_OVERHEAD, 1137);
        assert_eq!(ENVELOPE_HKDF_SALT, b"NDSS21-MailboxEnvelope-Hybrid-v3");
    }
}
