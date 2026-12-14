//! Cryptographic operations layer.
//!
//! All encryption, decryption, and key management operations.
//! Wraps libsignal with proper storage backends.
//!
//! Note: For blind signatures, use `crate::mailbox::blind_signature` which implements
//! deterministic RSABSSA per NDSS '21 spec, compatible with the Go server.

pub mod auth_crypto;
pub mod call_key_provider;
pub mod device_credentials;
pub mod device_name;
pub mod dm_crypto;
pub mod ecies;
pub mod envelope_crypto;
pub mod group_send;
pub mod kdf;
pub mod message_backup;
pub mod opaque;
pub mod pow;
pub mod profile_crypto;
pub mod provisioning;
pub mod secret_key;
pub mod secret_string;
pub mod signal;
pub mod svr;
pub mod svr_backup;

pub use call_key_provider::{
    CallKeyState,
    // Ephemeral hybrid key exchange (X25519 + ML-KEM-768 PQ-PFS for DM calls)
    EphemeralCallKey,
    MLKEM768_CT_LEN,
    MLKEM768_EK_LEN,
    derive_call_key,
    derive_call_key_ephemeral,
    encapsulate_hybrid_for_offer,
    // Group call key generation
    generate_group_call_key,
};
pub use device_credentials::{DeviceCredentials, DeviceToken, derive_uak};
pub use dm_crypto::{decrypt_dm_bytes, decrypt_dm_message, encrypt_dm_bytes, encrypt_dm_message};
pub use envelope_crypto::{
    ENVELOPE_OVERHEAD, ENVELOPE_VERSION, MAILBOX_ENC_PRIVATE_LEN, MAILBOX_ENC_PUBLIC_LEN,
    decrypt_envelope, encrypt_envelope, generate_mailbox_encryption_key,
    mailbox_encryption_public_key,
};

pub use provisioning::{
    ProvisioningKeypair, decrypt_envelope as decrypt_provision_envelope,
    encrypt_envelope as encrypt_provision_envelope,
};
pub use secret_key::{SecretKey32, SecretKey64};
pub use secret_string::SecretString;
pub use signal::{
    IdentityKeyManager, PreKeyManager, SealedSenderManager, SenderKeyManager, SessionManager,
    SignalStore,
};

/// Draw directly from the OS CSPRNG for Curve25519 and mesh key material.
pub(crate) fn os_rng() -> rand_core_10::UnwrapErr<getrandom::SysRng> {
    rand_core_10::UnwrapErr(getrandom::SysRng)
}
