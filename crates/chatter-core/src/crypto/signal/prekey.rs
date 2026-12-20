//! PreKey bundle management.
//!
//! PreKey generation, storage, and bundle creation for PQXDH key exchange.

use libsignal_protocol::{
    DeviceId, GenericSignedPreKey, IdentityKey, IdentityKeyPair, KeyPair, KyberPreKeyId,
    KyberPreKeyRecord, PreKeyBundle, PreKeyId, PreKeyRecord, SignedPreKeyId, SignedPreKeyRecord,
    Timestamp, kem,
};
use rand::{CryptoRng, Rng};
use std::sync::Arc;
use std::time::SystemTime;

use crate::error::CryptoError;
use crate::storage::KeyStore;

/// Maximum number of prekeys that can be generated in a single batch.
/// Signal recommends maintaining ~100 prekeys; this limit prevents
/// accidental unbounded memory allocation from large count values.
const MAX_PREKEYS_PER_BATCH: u32 = 1000;

/// PreKey manager for PQXDH key agreement.
///
/// Handles generation, storage, and bundle creation of prekeys for
/// Signal Protocol session establishment. Supports:
/// - One-time prekeys (consumed on first use)
/// - Signed prekeys (rotated periodically)
/// - Kyber prekeys (post-quantum resistance)
#[derive(Clone)]
pub struct PreKeyManager {
    key_store: Arc<KeyStore>,
}

impl PreKeyManager {
    /// Create a new PreKeyManager with the given key store.
    pub fn new(key_store: Arc<KeyStore>) -> Self {
        Self { key_store }
    }

    /// Generate a one-time prekey.
    ///
    /// One-time prekeys are consumed when a session is established.
    /// Returns the generated PreKeyRecord which should also be uploaded
    /// to the server.
    pub fn generate_prekey<R: CryptoRng + Rng>(
        &self,
        rng: &mut R,
        id: u32,
    ) -> Result<PreKeyRecord, CryptoError> {
        // Generate the EC key pair
        let key_pair = KeyPair::generate(rng);

        // Create the record
        let record = PreKeyRecord::new(PreKeyId::from(id), &key_pair);

        // Store in database
        self.key_store
            .save_prekey(
                id,
                &record
                    .serialize()
                    .map_err(|e| CryptoError::Protocol(e.to_string()))?,
            )
            .map_err(CryptoError::Storage)?;

        Ok(record)
    }

    /// Generate multiple one-time prekeys.
    ///
    /// Generates `count` prekeys starting from `start_id`.
    /// Returns all generated records for server upload.
    ///
    /// # Errors
    ///
    /// Returns an error if `count` exceeds `MAX_PREKEYS_PER_BATCH` (1000)
    /// to prevent unbounded memory allocation.
    pub fn generate_prekeys<R: CryptoRng + Rng>(
        &self,
        rng: &mut R,
        start_id: u32,
        count: u32,
    ) -> Result<Vec<PreKeyRecord>, CryptoError> {
        // Prevent unbounded allocation - reject unreasonably large batch sizes
        if count > MAX_PREKEYS_PER_BATCH {
            return Err(CryptoError::Validation(format!(
                "Prekey count {} exceeds maximum batch size {}",
                count, MAX_PREKEYS_PER_BATCH
            )));
        }

        let mut records = Vec::with_capacity(count as usize);

        for i in 0..count {
            let record = self.generate_prekey(rng, start_id + i)?;
            records.push(record);
        }

        Ok(records)
    }

    /// Generate a signed prekey.
    ///
    /// Signed prekeys are long-lived and signed with the identity key.
    /// They should be rotated periodically (e.g., every 30 days).
    pub fn generate_signed_prekey<R: CryptoRng + Rng>(
        &self,
        rng: &mut R,
        id: u32,
        identity_key_pair: &IdentityKeyPair,
    ) -> Result<SignedPreKeyRecord, CryptoError> {
        let record = Self::new_signed_prekey(rng, id, identity_key_pair)?;

        // Store in database
        self.key_store
            .save_signed_prekey(
                id,
                &record
                    .serialize()
                    .map_err(|e| CryptoError::Protocol(e.to_string()))?,
            )
            .map_err(CryptoError::Storage)?;

        Ok(record)
    }

    /// Build a signed prekey without writing it to the device store.
    pub(crate) fn new_signed_prekey<R: CryptoRng + Rng>(
        rng: &mut R,
        id: u32,
        identity_key_pair: &IdentityKeyPair,
    ) -> Result<SignedPreKeyRecord, CryptoError> {
        // Generate EC key pair for the signed prekey
        let key_pair = KeyPair::generate(rng);

        // Sign the public key with our identity key
        let signature = identity_key_pair
            .private_key()
            .calculate_signature(&key_pair.public_key.serialize(), rng)
            .map_err(|e| CryptoError::Protocol(e.to_string()))?;

        // Calculate timestamp (saturate to 0 if the system clock is before 1970)
        let timestamp = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();

        // Create the record using the GenericSignedPreKey trait
        let record = SignedPreKeyRecord::new(
            SignedPreKeyId::from(id),
            Timestamp::from_epoch_millis(timestamp as u64),
            &key_pair,
            &signature.into_vec(),
        );

        Ok(record)
    }

    /// Generate a Kyber prekey (post-quantum).
    ///
    /// Kyber prekeys provide post-quantum resistance using ML-KEM (Kyber1024).
    /// They are signed with the identity key and are required for PQXDH.
    pub fn generate_kyber_prekey(
        &self,
        id: u32,
        identity_key_pair: &IdentityKeyPair,
    ) -> Result<KyberPreKeyRecord, CryptoError> {
        // Generate Kyber key pair using libsignal's built-in method
        // This uses OsRng internally and signs with the identity key
        let record = KyberPreKeyRecord::generate(
            kem::KeyType::Kyber1024,
            KyberPreKeyId::from(id),
            identity_key_pair.private_key(),
        )
        .map_err(|e| CryptoError::Protocol(e.to_string()))?;

        // Store in database
        self.key_store
            .save_kyber_prekey(
                id,
                &record
                    .serialize()
                    .map_err(|e| CryptoError::Protocol(e.to_string()))?,
            )
            .map_err(CryptoError::Storage)?;

        Ok(record)
    }

    /// Create a prekey bundle for upload to the server.
    ///
    /// A prekey bundle contains all the public key material needed for
    /// another device to establish a session with us using PQXDH.
    ///
    /// # Arguments
    /// * `registration_id` - Our device's registration ID (14-bit, 1-16383)
    /// * `device_id` - Our device ID
    /// * `prekey` - One-time prekey (optional but recommended)
    /// * `signed_prekey` - Signed prekey (required)
    /// * `kyber_prekey` - Kyber prekey (required for PQXDH)
    /// * `identity_key` - Our identity public key
    pub fn create_prekey_bundle(
        &self,
        registration_id: u32,
        device_id: u32,
        prekey: Option<&PreKeyRecord>,
        signed_prekey: &SignedPreKeyRecord,
        kyber_prekey: &KyberPreKeyRecord,
        identity_key: IdentityKey,
    ) -> Result<PreKeyBundle, CryptoError> {
        // Extract prekey info if present
        let pre_key_option = match prekey {
            Some(pk) => {
                let id = pk.id().map_err(|e| CryptoError::Protocol(e.to_string()))?;
                let public_key = pk
                    .public_key()
                    .map_err(|e| CryptoError::Protocol(e.to_string()))?;
                Some((id, public_key))
            }
            None => None,
        };

        // Extract signed prekey info
        let signed_id = signed_prekey
            .id()
            .map_err(|e| CryptoError::Protocol(e.to_string()))?;
        let signed_public = signed_prekey
            .public_key()
            .map_err(|e| CryptoError::Protocol(e.to_string()))?;
        let signed_signature = signed_prekey
            .signature()
            .map_err(|e| CryptoError::Protocol(e.to_string()))?;

        // Extract Kyber prekey info
        let kyber_id = kyber_prekey
            .id()
            .map_err(|e| CryptoError::Protocol(e.to_string()))?;
        let kyber_public = kyber_prekey
            .public_key()
            .map_err(|e| CryptoError::Protocol(e.to_string()))?;
        let kyber_signature = kyber_prekey
            .signature()
            .map_err(|e| CryptoError::Protocol(e.to_string()))?;

        // Create DeviceId (1-127 range)
        let device = DeviceId::try_from(device_id)
            .map_err(|e| CryptoError::Protocol(format!("invalid device_id: {}", e)))?;

        // Create the bundle
        PreKeyBundle::new(
            registration_id,
            device,
            pre_key_option,
            signed_id,
            signed_public,
            signed_signature,
            kyber_id,
            kyber_public,
            kyber_signature,
            identity_key,
        )
        .map_err(|e| CryptoError::Protocol(e.to_string()))
    }

    /// Get the count of available one-time prekeys.
    pub fn get_prekey_count(&self) -> Result<u32, CryptoError> {
        self.key_store.count_prekeys().map_err(CryptoError::Storage)
    }

    /// Get the next available prekey ID.
    ///
    /// Returns the maximum existing prekey ID + 1, or 1 if no prekeys exist.
    pub fn get_next_prekey_id(&self) -> Result<u32, CryptoError> {
        let max_id = self
            .key_store
            .max_prekey_id()
            .map_err(CryptoError::Storage)?;
        Ok(max_id + 1)
    }

    /// Check if prekey refresh is needed.
    ///
    /// Returns `true` if the number of available prekeys is below the threshold.
    /// Signal recommends maintaining at least 100 prekeys.
    pub fn needs_prekey_refresh(&self, threshold: u32) -> Result<bool, CryptoError> {
        let count = self.get_prekey_count()?;
        Ok(count < threshold)
    }

    /// Check if signed prekey rotation is needed.
    ///
    /// Returns `true` if the latest signed prekey is older than `max_age_hours`.
    /// Signal rotates signed prekeys every 2 days (48 hours).
    pub fn needs_signed_prekey_rotation(&self, max_age_hours: u64) -> Result<bool, CryptoError> {
        let created_at = self
            .key_store
            .get_latest_signed_prekey_created_at()
            .map_err(CryptoError::Storage)?;

        match created_at {
            Some(dt) => {
                let age = chrono::Utc::now().signed_duration_since(dt);
                Ok(age.num_hours() >= max_age_hours as i64)
            }
            // No signed prekey exists — rotation needed
            None => Ok(true),
        }
    }

    /// Get the next available signed prekey ID.
    pub fn get_next_signed_prekey_id(&self) -> Result<u32, CryptoError> {
        let max_id = self
            .key_store
            .max_signed_prekey_id()
            .map_err(CryptoError::Storage)?;
        Ok(max_id + 1)
    }

    /// Get the next available Kyber prekey ID.
    pub fn get_next_kyber_prekey_id(&self) -> Result<u32, CryptoError> {
        let max_id = self
            .key_store
            .max_kyber_prekey_id()
            .map_err(CryptoError::Storage)?;
        Ok(max_id + 1)
    }

    /// Clean up expired signed prekeys older than `max_age_days`.
    pub fn cleanup_expired_signed_prekeys(&self, max_age_days: u64) -> Result<u32, CryptoError> {
        self.key_store
            .cleanup_expired_signed_prekeys(max_age_days)
            .map_err(CryptoError::Storage)
    }

    /// Clean up expired Kyber prekeys older than `max_age_days`.
    ///
    /// Kyber prekeys are rotated alongside signed prekeys (PQXDH pairing)
    /// and must be pruned on the same cadence to avoid unbounded growth
    /// in the local key store. Keeps the most recent Kyber prekey so
    /// freshly-initiated PQXDH handshakes can still complete.
    pub fn cleanup_expired_kyber_prekeys(&self, max_age_days: u64) -> Result<u32, CryptoError> {
        self.key_store
            .cleanup_expired_kyber_prekeys(max_age_days)
            .map_err(CryptoError::Storage)
    }

    /// Get a signed prekey by ID.
    pub fn get_signed_prekey(&self, id: u32) -> Result<Option<SignedPreKeyRecord>, CryptoError> {
        let bytes = self
            .key_store
            .get_signed_prekey(id)
            .map_err(CryptoError::Storage)?;

        match bytes {
            Some(data) => {
                let record = SignedPreKeyRecord::deserialize(&data)
                    .map_err(|e| CryptoError::Protocol(e.to_string()))?;
                Ok(Some(record))
            }
            None => Ok(None),
        }
    }

    /// Get a Kyber prekey by ID.
    pub fn get_kyber_prekey(&self, id: u32) -> Result<Option<KyberPreKeyRecord>, CryptoError> {
        let bytes = self
            .key_store
            .get_kyber_prekey(id)
            .map_err(CryptoError::Storage)?;

        match bytes {
            Some(data) => {
                let record = KyberPreKeyRecord::deserialize(&data)
                    .map_err(|e| CryptoError::Protocol(e.to_string()))?;
                Ok(Some(record))
            }
            None => Ok(None),
        }
    }

    /// Get a one-time prekey by ID.
    pub fn get_prekey(&self, id: u32) -> Result<Option<PreKeyRecord>, CryptoError> {
        let bytes = self
            .key_store
            .get_prekey(id)
            .map_err(CryptoError::Storage)?;

        match bytes {
            Some(data) => {
                let record = PreKeyRecord::deserialize(&data)
                    .map_err(|e| CryptoError::Protocol(e.to_string()))?;
                Ok(Some(record))
            }
            None => Ok(None),
        }
    }
}
