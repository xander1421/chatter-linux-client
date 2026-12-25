use super::*;

impl ChatterClient {
    /// Get the SVR backup service (lazy-initialized, persistent instance).
    pub fn svr_backup(&self) -> &crate::services::svr_backup_service::SvrBackupService {
        self.svr_backup_service.get_or_init(|| {
            let settings = Arc::new(
                crate::storage::repositories::settings_repo::SettingsRepository::new(
                    self.services.database.clone(),
                ),
            );
            crate::services::svr_backup_service::SvrBackupService::new(
                self.services.grpc_pool.clone(),
                settings,
                self.signal().clone(),
            )
        })
    }

    /// Get the message-history backup service (lazy-initialized, persistent).
    pub fn message_backup(&self) -> &crate::services::message_backup_service::MessageBackupService {
        self.message_backup_service.get_or_init(|| {
            let settings = Arc::new(
                crate::storage::repositories::settings_repo::SettingsRepository::new(
                    self.services.database.clone(),
                ),
            );
            crate::services::message_backup_service::MessageBackupService::new(
                self.services.database.clone(),
                settings,
                self.services.grpc_pool.clone(),
            )
        })
    }

    // ── Message-history backup façade (UI entry points) ─────────────

    /// Export an encrypted message-history backup to `path` (local mode,
    /// works offline). Passphrase must clear the SVR PIN entropy floor.
    pub async fn export_message_backup(
        &self,
        path: &std::path::Path,
        passphrase: &str,
    ) -> Result<crate::services::message_backup_service::BackupStats, ClientError> {
        self.message_backup()
            .export_to_file(path, passphrase)
            .await
            .map_err(|e| ClientError::Validation(format!("backup export failed: {e}")))
    }

    /// Restore message history from an encrypted backup file. Idempotent
    /// (skip-if-exists) — never clobbers newer local rows.
    pub async fn import_message_backup(
        &self,
        path: &std::path::Path,
        passphrase: &str,
    ) -> Result<ImportSummary, ClientError> {
        self.message_backup()
            .import_from_file(path, passphrase)
            .await
            .map(Into::into)
            .map_err(ClientError::BackupRestore)
    }

    /// Create/refresh the server-side encrypted message backup (PIN-keyed,
    /// server never sees content).
    pub async fn enable_server_message_backup(
        &self,
        pin: &str,
    ) -> Result<crate::services::message_backup_service::BackupStats, ClientError> {
        use crate::services::link_device_service::PinVerification;

        let verification = self.verify_pin_with_backup(pin).await;
        if verification != PinVerification::Match {
            let message = if verification == PinVerification::NotSetUpOnThisDevice {
                chatter_i18n::tr(
                    "This account has no key backup to verify your PIN against. Set up your key backup first.",
                )
            } else {
                verification.message()
            };
            return Err(ClientError::Validation(message));
        }
        self.message_backup()
            .upload_to_server(pin)
            .await
            .map_err(|e| ClientError::Validation(format!("server backup failed: {e}")))
    }

    /// Restore message history from the server-side backup (fresh install
    /// after login + PIN).
    pub async fn restore_server_message_backup(
        &self,
        pin: &str,
    ) -> Result<ImportSummary, ClientError> {
        self.message_backup()
            .restore_from_server(pin)
            .await
            .map(Into::into)
            .map_err(ClientError::BackupRestore)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::repositories::settings_repo::keys;

    #[tokio::test]
    async fn enable_server_message_backup_rejects_wrong_pin_before_upload() {
        let dir = tempfile::tempdir().unwrap();
        let client = ChatterClient::builder()
            .server_url("https://localhost:1")
            .data_dir(dir.path().to_str().unwrap())
            .build()
            .unwrap();
        let settings = &client.auth().settings_repo;
        settings
            .set_string(keys::SVR_SALT_USERNAME, "alice")
            .unwrap();
        let fp = crate::crypto::svr::derive_pin_fingerprint("CorrectPin99!", "alice").unwrap();
        settings.set_bytes(keys::PIN_FINGERPRINT, &fp).unwrap();

        // Wrong PIN fails verification locally before touching the server.
        let err = client
            .enable_server_message_backup("WrongPin999!")
            .await
            .unwrap_err();
        assert!(
            matches!(err, ClientError::Validation(ref msg) if msg.contains("Incorrect PIN")),
            "expected wrong-PIN validation error, got {err:?}"
        );

        // Correct PIN passes verification and reaches upload_to_server (offline error).
        let err = client
            .enable_server_message_backup("CorrectPin99!")
            .await
            .unwrap_err();
        assert!(
            !err.to_string().contains("Incorrect PIN"),
            "correct PIN must pass verification gate, got {err:?}"
        );
    }
}
