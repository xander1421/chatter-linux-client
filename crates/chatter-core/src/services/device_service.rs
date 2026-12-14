//! Device management service.
//!
//! List, rename, and revoke user devices (Signal-style multi-device support).

use std::sync::Arc;

use libsignal_protocol::IdentityKeyPair;
use zeroize::Zeroizing;

use crate::crypto::device_name::{decrypt_device_name, encrypt_device_name};
use crate::crypto::signal::identity::IdentityKeyManager;
use crate::domain::ids::ChannelId;
use crate::error::{CryptoError, NetworkError, StorageError};
use crate::network::grpc::auth_client::AuthClient;
use crate::services::channel::ChannelService;
use crate::services::signal::SignalService;
use crate::storage::key_store::KeyStore;
use crate::storage::repositories::settings_repo::{SettingsRepository, keys};

/// This account's identity key pair — one of the two inputs every device name
/// is keyed with. Every device of the account holds it.
fn account_identity(key_store: &Arc<KeyStore>) -> Result<IdentityKeyPair, CryptoError> {
    IdentityKeyManager::new(key_store.clone())
        .get_identity()?
        .map(|(_, pair)| pair)
        .ok_or(CryptoError::NoIdentity)
}

/// This account's 32-byte profile key — the symmetric secret mixed with the
/// account identity private key so device names resist harvest-now-decrypt-later.
fn account_profile_key(
    settings_repo: &SettingsRepository,
) -> Result<Zeroizing<[u8; 32]>, CryptoError> {
    let bytes = Zeroizing::new(
        settings_repo
            .get_bytes(keys::PROFILE_KEY)?
            .ok_or_else(|| CryptoError::KeyNotFound("profile key missing".into()))?,
    );
    if bytes.len() != 32 {
        return Err(CryptoError::InvalidKeyLength {
            expected: 32,
            got: bytes.len(),
        });
    }
    let mut key = Zeroizing::new([0u8; 32]);
    key.copy_from_slice(&bytes);
    Ok(key)
}

/// Decrypt a device's `encrypted_name` from the server. `None` when the device
/// was never named, or when the name does not decrypt under our account keys
/// (written by something other than one of our devices) — the caller then
/// labels the device by its info instead.
pub(crate) fn readable_device_name(
    settings_repo: &SettingsRepository,
    key_store: &Arc<KeyStore>,
    encrypted: &[u8],
) -> Option<String> {
    if encrypted.is_empty() {
        return None;
    }
    let decrypted = (|| {
        let profile_key = account_profile_key(settings_repo)?;
        let identity = account_identity(key_store)?;
        decrypt_device_name(encrypted, &profile_key, &identity)
    })();
    match decrypted {
        Ok(name) if !name.is_empty() => Some(name),
        Ok(_) => None,
        Err(e) => {
            tracing::warn!(error = %e, "device name did not decrypt under the account keys");
            None
        }
    }
}

/// Device management errors.
#[derive(Debug, thiserror::Error)]
pub enum DeviceError {
    /// Operation requires user to be logged in.
    #[error("not logged in")]
    NotLoggedIn,

    /// Cannot revoke the primary device.
    #[error("cannot revoke primary device")]
    CannotRevokePrimary,

    /// Cannot revoke the current device (use logout instead).
    #[error("cannot revoke current device")]
    CannotRevokeCurrent,

    /// Network operation failed.
    #[error("network error: {0}")]
    Network(#[from] NetworkError),

    /// Storage operation failed.
    #[error("storage error: {0}")]
    Storage(#[from] StorageError),

    /// Encrypting the device name failed (no identity key, or name too long).
    #[error("device name: {0}")]
    Crypto(#[from] CryptoError),

    /// Failed to list channels for post-revoke sender-key rotation marking.
    #[error("list channels for rotation: {0}")]
    ListChannelsForRotation(String),

    /// One or more channels failed sender-key rotation marking after revoke.
    /// The revoked device still holds the old key for these channels until
    /// rotation succeeds on retry.
    #[error(
        "{} channel(s) failed sender-key rotation marking after revoke",
        failures.len()
    )]
    RotationMarkingFailed { failures: Vec<(ChannelId, String)> },
}

/// Device management service.
///
/// Provides device listing, renaming, and revocation functionality.
/// Revocation also rotates sender keys for every encrypted channel so the
/// revoked device can no longer decrypt future messages.
pub struct DeviceService {
    settings_repo: Arc<SettingsRepository>,
    channel_service: Arc<ChannelService>,
    signal_service: Arc<SignalService>,
}

impl DeviceService {
    /// Create a new DeviceService with dependencies.
    pub fn new(
        settings_repo: Arc<SettingsRepository>,
        channel_service: Arc<ChannelService>,
        signal_service: Arc<SignalService>,
    ) -> Self {
        Self {
            settings_repo,
            channel_service,
            signal_service,
        }
    }

    /// Check if a user is currently logged in.
    fn is_logged_in(&self) -> bool {
        self.settings_repo
            .get_string(keys::CURRENT_USER_ID)
            .ok()
            .flatten()
            .is_some()
    }

    /// Get the current device ID if logged in.
    fn current_device_id(&self) -> Option<u32> {
        self.settings_repo
            .get(keys::CURRENT_DEVICE_ID)
            .ok()
            .flatten()
    }

    /// Rename a device.
    ///
    /// # Arguments
    ///
    /// * `device_id` - Signal device ID to rename
    /// * `new_name` - New name for the device
    pub async fn rename_device(
        &self,
        auth_client: &mut AuthClient,
        device_id: u32,
        new_name: &str,
    ) -> Result<(), DeviceError> {
        if !self.is_logged_in() {
            return Err(DeviceError::NotLoggedIn);
        }

        let identity = account_identity(&self.signal_service.key_store)?;
        let profile_key = account_profile_key(&self.settings_repo)?;
        let encrypted = encrypt_device_name(new_name, &profile_key, &identity)?;
        auth_client.rename_device(device_id, encrypted).await?;
        Ok(())
    }

    /// Name this device on the server (encrypted to the account identity
    /// key). Registration and login create the device row without a name —
    /// the server cannot write one it is not allowed to read.
    pub async fn name_this_device(
        &self,
        auth_client: &mut AuthClient,
        name: &str,
    ) -> Result<(), DeviceError> {
        let device_id = self.current_device_id().ok_or(DeviceError::NotLoggedIn)?;
        self.rename_device(auth_client, device_id, name).await
    }

    /// Revoke a device (unlink from account).
    ///
    /// This will invalidate the device's credentials and remove it from the account.
    /// Cannot revoke the primary device (device_id = 1) or the current device.
    ///
    /// # Arguments
    ///
    /// * `device_id` - Signal device ID to revoke
    pub async fn revoke_device(
        &self,
        auth_client: &mut AuthClient,
        device_id: u32,
    ) -> Result<(), DeviceError> {
        if !self.is_logged_in() {
            return Err(DeviceError::NotLoggedIn);
        }

        // Cannot revoke primary device
        if device_id == 1 {
            return Err(DeviceError::CannotRevokePrimary);
        }

        // Cannot revoke current device (use logout instead)
        if Some(device_id) == self.current_device_id() {
            return Err(DeviceError::CannotRevokeCurrent);
        }

        auth_client.revoke_device(device_id).await?;
        Ok(())
    }

    /// Revoke a device and rotate sender keys on every encrypted channel.
    ///
    /// The revoked device still holds old sender keys locally; rotation ensures
    /// the next message sent from this client uses a fresh key that the revoked
    /// device cannot read. Rotation is lazy — each channel is only marked, and
    /// the actual key generation + SKDM redistribution happens on the next
    /// send via `encrypt_for_group`.
    ///
    /// This is the preferred entry point for unlinking a device; bare
    /// `revoke_device` leaves sender keys intact and is a privacy bug.
    pub async fn revoke_and_rotate(
        &self,
        auth_client: &mut AuthClient,
        device_id: u32,
    ) -> Result<(), DeviceError> {
        self.revoke_device(auth_client, device_id).await?;

        // Lazy rotation: mark EVERY channel the user is a member of, not just
        // the MRU-unsectioned slice (get_channels_mru filters out channels
        // that belong to custom sidebar sections — those still need rotation).
        let channels = self
            .channel_service
            .get_channels_for_user()
            .map_err(|e| DeviceError::ListChannelsForRotation(e.to_string()))?;

        let mut failures: Vec<(ChannelId, String)> = Vec::new();
        for channel in channels {
            if !channel.config.require_encryption {
                continue;
            }
            if let Err(e) = self.signal_service.mark_channel_for_rotation(&channel.id) {
                tracing::error!(
                    channel_id = %channel.id,
                    revoked_device_id = device_id,
                    error = %e,
                    "Failed to mark channel for sender-key rotation after device revoke"
                );
                failures.push((channel.id, e.to_string()));
            }
        }

        if !failures.is_empty() {
            // Do NOT report success when any channel was missed — the caller
            // needs to know that some of this user's channels will keep using
            // the old sender key (which the revoked device still holds).
            return Err(DeviceError::RotationMarkingFailed { failures });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::Database;
    use rand::TryRngCore as _;

    #[test]
    fn readable_device_name_reads_stored_profile_key_and_identity() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Database::open(&dir.path().join("dev.db"), "testpass").unwrap());
        db.run_migrations().unwrap();
        let settings = SettingsRepository::new(db.clone());
        let key_store = Arc::new(KeyStore::new(db));

        let identity = IdentityKeyPair::generate(&mut rand::rngs::OsRng.unwrap_err());
        key_store
            .set_local_identity(1, &identity.serialize())
            .unwrap();
        let profile_key = [0x5Au8; 32];
        settings.set_bytes(keys::PROFILE_KEY, &profile_key).unwrap();

        let encrypted = encrypt_device_name("Work Laptop", &profile_key, &identity).unwrap();
        assert_eq!(
            readable_device_name(&settings, &key_store, &encrypted).as_deref(),
            Some("Work Laptop")
        );

        // Missing profile key fails closed to None.
        settings.delete(keys::PROFILE_KEY).unwrap();
        assert_eq!(
            readable_device_name(&settings, &key_store, &encrypted),
            None
        );
    }
}
