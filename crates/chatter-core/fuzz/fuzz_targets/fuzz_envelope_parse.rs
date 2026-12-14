#![no_main]
//! Fuzz target: envelope decryption / parsing path.
//!
//! Property: `decrypt_envelope` must NEVER panic on arbitrary input.
//! Returning `Err` is the expected outcome for random bytes; even if the
//! length check passes and an HPKE `enc` is plucked off the front, the
//! AES-256-GCM tag will fail verification and the function returns
//! `CryptoError::DecryptionFailed`.
//!
//! This target uses ONLY the public chatter-core API:
//!   - `chatter_core::crypto::envelope_crypto::decrypt_envelope`
//! re-exported as `chatter_core::crypto::decrypt_envelope`.
//!
//! The recipient mailbox private key is fixed (all-zeros) since we only care
//! about the parsing / AEAD-failure path, not real key material. Using a fixed
//! key also makes the corpus reproducible.

use std::sync::LazyLock;

use libfuzzer_sys::fuzz_target;
use zeroize::Zeroizing;

use chatter_core::crypto::{decrypt_envelope, generate_mailbox_encryption_key};

static RECIPIENT_KEY: LazyLock<Zeroizing<Vec<u8>>> = LazyLock::new(|| {
    generate_mailbox_encryption_key()
        .expect("fuzz recipient hybrid keygen")
        .0
});

fuzz_target!(|data: &[u8]| {
    // Exercise the full hybrid X25519 + ML-KEM-768 + HKDF + AES-GCM path with
    // a valid recipient key as well as the invalid-key-length rejection path.
    let _ = std::hint::black_box(decrypt_envelope(data, &RECIPIENT_KEY));
    let _ = std::hint::black_box(decrypt_envelope(data, &[0u8; 32]));
});
