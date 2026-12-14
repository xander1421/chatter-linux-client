//! Encrypted device names (v2 — hybrid symmetric post-quantum AES-256-GCM).
//!
//! Wire-encoded as `chat.v1.DeviceName` (`auth.proto`). The server treats
//! `encrypted_name` as opaque bytes (`1..=225`).
//!
//! # Key schedule
//!
//! ```text
//! ikm = profile_key (32) || account_identity.private_key() (32)
//! key = HKDF-SHA256(salt = "Chatter-DeviceName-v2", ikm = ikm, info = "aes-256-gcm")
//! ```
//!
//! Both inputs are required:
//! - `profile_key` is 256-bit OS-random symmetric and NEVER sent to the server,
//!   providing post-quantum confidentiality against a CRQC server.
//! - `account_identity.private_key()` is NEVER shared with contacts, keeping
//!   device names confidential against a malicious contact holding `profile_key`.
//!
//! # Wire layout (`DeviceName`)
//!
//! - `ephemeral_public`: `[0x02]` (1-byte version marker `VERSION_V2 = 0x02`)
//! - `synthetic_iv`: 12-byte fresh OS-random AES-256-GCM nonce
//! - `ciphertext`: `AES-256-GCM(key, nonce, aad = &[0x02], plaintext)` (includes 16-byte tag)

use aes_gcm::aead::{Aead, Payload};
use aes_gcm::{Aes256Gcm, KeyInit, Nonce};
use hkdf::Hkdf;
use libsignal_protocol::IdentityKeyPair;
use prost::Message;
use sha2::Sha256;
use zeroize::Zeroizing;

use crate::error::CryptoError;
use chatter_proto::chat_v1::DeviceName;

/// Upper bound on the encoded `DeviceName` — Signal-Server's
/// `SetDeviceNameRequest.name` bound (device.proto, 1..225), which our server
/// and the `encrypted_name` buf.validate rules enforce too. With a 1-byte
/// version marker, 12-byte nonce, and 16-byte GCM tag, the protobuf encoding
/// leaves 189 bytes of UTF-8 for the name.
pub const MAX_ENCODED_DEVICE_NAME_LEN: usize = 225;

const VERSION_V2: u8 = 0x02;
const NONCE_LEN: usize = 12;
const KEY_LEN: usize = 32;
const HKDF_SALT: &[u8] = b"Chatter-DeviceName-v2";
const HKDF_INFO: &[u8] = b"aes-256-gcm";

fn derive_key(
    profile_key: &[u8; 32],
    account_identity: &IdentityKeyPair,
) -> Result<Zeroizing<[u8; KEY_LEN]>, CryptoError> {
    let priv_bytes = Zeroizing::new(account_identity.private_key().serialize());
    if priv_bytes.len() != 32 {
        return Err(CryptoError::InvalidKeyLength {
            expected: 32,
            got: priv_bytes.len(),
        });
    }
    let mut ikm = Zeroizing::new([0u8; 64]);
    ikm[..32].copy_from_slice(profile_key);
    ikm[32..].copy_from_slice(priv_bytes.as_ref());

    let hk = Hkdf::<Sha256>::new(Some(HKDF_SALT), &*ikm);
    let mut key = Zeroizing::new([0u8; KEY_LEN]);
    hk.expand(HKDF_INFO, key.as_mut())
        .map_err(|e| CryptoError::KeyDerivationFailed(format!("device name HKDF: {e}")))?;
    Ok(key)
}

/// Encrypt `name` under `(profile_key, account_identity)` and return the
/// serialized `DeviceName` the server stores. Errors when the encoding would
/// exceed [`MAX_ENCODED_DEVICE_NAME_LEN`] (the server would reject it).
pub fn encrypt_device_name(
    name: &str,
    profile_key: &[u8; 32],
    account_identity: &IdentityKeyPair,
) -> Result<Vec<u8>, CryptoError> {
    let key = derive_key(profile_key, account_identity)?;

    let mut nonce_bytes = [0u8; NONCE_LEN];
    {
        use rand::TryRngCore as _;
        rand::rngs::OsRng
            .try_fill_bytes(&mut nonce_bytes)
            .map_err(|e| CryptoError::EncryptionFailed(format!("OS CSPRNG failed: {e}")))?;
    }
    let nonce = <&Nonce<_>>::try_from(&nonce_bytes[..])
        .map_err(|_| CryptoError::EncryptionFailed("device name: invalid nonce length".into()))?;

    let cipher = Aes256Gcm::new_from_slice(&*key).map_err(|_| CryptoError::InvalidKeyFormat)?;
    let ciphertext = cipher
        .encrypt(
            nonce,
            Payload {
                msg: name.as_bytes(),
                aad: &[VERSION_V2],
            },
        )
        .map_err(|e| CryptoError::EncryptionFailed(format!("device name encrypt: {e}")))?;

    let encoded = DeviceName {
        ephemeral_public: vec![VERSION_V2],
        synthetic_iv: nonce_bytes.to_vec(),
        ciphertext,
    }
    .encode_to_vec();
    if encoded.len() > MAX_ENCODED_DEVICE_NAME_LEN {
        return Err(CryptoError::EncryptionFailed(format!(
            "device name too long: encodes to {} bytes, limit {MAX_ENCODED_DEVICE_NAME_LEN}",
            encoded.len()
        )));
    }
    Ok(encoded)
}

/// Decrypt a serialized v2 `DeviceName` using `(profile_key, account_identity)`.
/// Fails on a malformed encoding, legacy v1 payload, wrong keys, or any
/// tampering with the version, nonce, or ciphertext.
pub fn decrypt_device_name(
    encoded: &[u8],
    profile_key: &[u8; 32],
    account_identity: &IdentityKeyPair,
) -> Result<String, CryptoError> {
    let msg = DeviceName::decode(encoded).map_err(|e| {
        CryptoError::DecryptionFailed(format!("device name: malformed encoding: {e}"))
    })?;
    if msg.ephemeral_public.as_slice() != [VERSION_V2] {
        return Err(CryptoError::DecryptionFailed(
            "device name: unsupported version".into(),
        ));
    }
    if msg.synthetic_iv.len() != NONCE_LEN {
        return Err(CryptoError::DecryptionFailed(
            "device name: nonce must be 12 bytes".into(),
        ));
    }

    let key = derive_key(profile_key, account_identity)?;
    let cipher = Aes256Gcm::new_from_slice(&*key).map_err(|_| CryptoError::InvalidKeyFormat)?;
    let nonce = <&Nonce<_>>::try_from(&msg.synthetic_iv[..])
        .map_err(|_| CryptoError::DecryptionFailed("device name: invalid nonce length".into()))?;
    let plaintext = Zeroizing::new(
        cipher
            .decrypt(
                nonce,
                Payload {
                    msg: &msg.ciphertext,
                    aad: &[VERSION_V2],
                },
            )
            .map_err(|_| CryptoError::DecryptionFailed("device name: decryption failed".into()))?,
    );
    std::str::from_utf8(&plaintext)
        .map(str::to_owned)
        .map_err(|_| CryptoError::DecryptionFailed("device name: plaintext is not UTF-8".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity() -> IdentityKeyPair {
        use rand::TryRngCore as _;
        IdentityKeyPair::generate(&mut rand::rngs::OsRng.unwrap_err())
    }

    fn tampered(enc: &[u8], f: impl FnOnce(&mut DeviceName)) -> Vec<u8> {
        let mut msg = DeviceName::decode(enc).unwrap();
        f(&mut msg);
        msg.encode_to_vec()
    }

    #[test]
    fn round_trip() {
        let id = identity();
        let profile_key = [0x42u8; 32];
        for name in ["v1.19.0 on Windows 10", "", "Alex's 手机 📱"] {
            let enc = encrypt_device_name(name, &profile_key, &id).unwrap();
            let msg = DeviceName::decode(&enc[..]).unwrap();
            assert_eq!(msg.ephemeral_public, vec![VERSION_V2]);
            assert_eq!(msg.synthetic_iv.len(), NONCE_LEN);
            assert_eq!(msg.ciphertext.len(), name.len() + 16);
            assert_eq!(decrypt_device_name(&enc, &profile_key, &id).unwrap(), name);
        }
    }

    #[test]
    fn fresh_nonce_per_encryption() {
        let id = identity();
        let profile_key = [0x42u8; 32];
        let a = encrypt_device_name("Desktop", &profile_key, &id).unwrap();
        let b = encrypt_device_name("Desktop", &profile_key, &id).unwrap();
        assert_ne!(a, b);
        let msg_a = DeviceName::decode(&a[..]).unwrap();
        let msg_b = DeviceName::decode(&b[..]).unwrap();
        assert_ne!(msg_a.synthetic_iv, msg_b.synthetic_iv);
    }

    #[test]
    fn wrong_profile_key_fails() {
        let id = identity();
        let profile_key = [0x42u8; 32];
        let wrong_profile_key = [0x43u8; 32];
        let enc = encrypt_device_name("v1.19.0 on Windows 10", &profile_key, &id).unwrap();
        assert!(decrypt_device_name(&enc, &wrong_profile_key, &id).is_err());
    }

    #[test]
    fn wrong_identity_key_fails() {
        let ours = identity();
        let theirs = identity();
        let profile_key = [0x42u8; 32];
        let enc = encrypt_device_name("v1.19.0 on Windows 10", &profile_key, &ours).unwrap();
        assert!(decrypt_device_name(&enc, &profile_key, &theirs).is_err());
    }

    #[test]
    fn tampered_ciphertext_fails() {
        let id = identity();
        let profile_key = [0x42u8; 32];
        let enc = encrypt_device_name("v1.19.0 on Windows 10", &profile_key, &id).unwrap();
        let bad = tampered(&enc, |m| m.ciphertext[0] ^= 0x01);
        assert!(decrypt_device_name(&bad, &profile_key, &id).is_err());
    }

    #[test]
    fn tampered_nonce_fails() {
        let id = identity();
        let profile_key = [0x42u8; 32];
        let enc = encrypt_device_name("v1.19.0 on Windows 10", &profile_key, &id).unwrap();
        let bad = tampered(&enc, |m| m.synthetic_iv[11] ^= 0x80);
        assert!(decrypt_device_name(&bad, &profile_key, &id).is_err());
    }

    #[test]
    fn tampered_version_fails() {
        let id = identity();
        let profile_key = [0x42u8; 32];
        let enc = encrypt_device_name("v1.19.0 on Windows 10", &profile_key, &id).unwrap();
        for bad_ver in [vec![], vec![0x01], vec![0x03], vec![0x02, 0x00]] {
            let bad = tampered(&enc, |m| m.ephemeral_public = bad_ver);
            assert!(decrypt_device_name(&bad, &profile_key, &id).is_err());
        }
    }

    #[test]
    fn legacy_v1_encoding_rejected() {
        let id = identity();
        let profile_key = [0x42u8; 32];
        let mut legacy_ephemeral = vec![0x05];
        legacy_ephemeral.extend_from_slice(&[0x11; 32]);
        let legacy = DeviceName {
            ephemeral_public: legacy_ephemeral,
            synthetic_iv: vec![0x22; 16],
            ciphertext: vec![0x33; 21],
        }
        .encode_to_vec();
        assert!(decrypt_device_name(&legacy, &profile_key, &id).is_err());
    }

    #[test]
    fn malformed_encodings_fail() {
        let id = identity();
        let profile_key = [0x42u8; 32];
        assert!(decrypt_device_name(&[0xff, 0xff], &profile_key, &id).is_err());
        let enc = encrypt_device_name("x", &profile_key, &id).unwrap();
        assert!(
            decrypt_device_name(
                &tampered(&enc, |m| m.synthetic_iv.truncate(8)),
                &profile_key,
                &id
            )
            .is_err()
        );
        assert!(
            decrypt_device_name(
                &tampered(&enc, |m| m.synthetic_iv.push(0)),
                &profile_key,
                &id
            )
            .is_err()
        );
        assert!(
            decrypt_device_name(
                &tampered(&enc, |m| m.ephemeral_public.clear()),
                &profile_key,
                &id
            )
            .is_err()
        );
    }

    #[test]
    fn length_bound_matches_server() {
        let id = identity();
        let profile_key = [0x42u8; 32];
        let max = "a".repeat(189);
        let enc = encrypt_device_name(&max, &profile_key, &id).unwrap();
        assert_eq!(enc.len(), MAX_ENCODED_DEVICE_NAME_LEN);
        assert!(encrypt_device_name(&"a".repeat(190), &profile_key, &id).is_err());
    }
}
