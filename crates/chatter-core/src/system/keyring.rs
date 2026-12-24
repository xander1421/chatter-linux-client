//! Keyring.
//!
//! Secure credential storage using system keyring (Secret Service on Linux).
//! Provides secure storage for sensitive data like database passphrases.
//!
//! The keyring entry is keyed by the database path, allowing multiple instances
//! (e.g., different XDG_DATA_HOME for testing) to have separate passphrases.

use crate::error::SystemError;

use super::platform::APP_ID;

/// Service name for keyring entries (platform-specific).
const SERVICE: &str = APP_ID;

/// Name of the opt-out marker, looked for beside the database file.
pub const NO_KEYRING_MARKER: &str = "no-keyring";

/// Whether this build carries the keyring opt-outs at all: unit tests, and
/// builds with the `insecure-no-keyring` feature, which `build.rs` refuses in a
/// release profile. Anywhere else the environment variables
/// (`CHATTER_NO_KEYRING`, `CHATTER_DB_PASSPHRASE_FILE`, `CHATTER_DB_PASSPHRASE`,
/// `CHATTER_MESH_SEAL_KEY`) and the marker below are inert, so neither a file
/// planted in the user's home nor a doctored launch environment moves a shipped
/// client's keys out of its keyring.
const OPT_OUT_COMPILED_IN: bool = cfg!(any(test, feature = "insecure-no-keyring"));

/// A key handed in through the environment (`CHATTER_DB_PASSPHRASE`,
/// `CHATTER_MESH_SEAL_KEY`), honoured only where the opt-outs are compiled in.
/// A release build ignores it: otherwise whoever can set the launch environment
/// (an `environment.d` file, a `.desktop` override) chooses the database key,
/// and the unreadable-database recovery path would rebuild the database under
/// it.
#[must_use]
pub(crate) fn dev_env_key(name: &str) -> Option<String> {
    dev_env_key_in(OPT_OUT_COMPILED_IN, name)
}

fn dev_env_key_in(opt_out_compiled_in: bool, name: &str) -> Option<String> {
    if !opt_out_compiled_in {
        return None;
    }
    std::env::var(name).ok()
}

/// Whether this machine has opted out of the OS keyring entirely.
///
/// Always false unless the build carries the opt-out ([`OPT_OUT_COMPILED_IN`]).
/// Then true when `CHATTER_NO_KEYRING` is set, or when a `no-keyring` file sits beside
/// the database. The marker exists because the environment variable only helps
/// when whoever launched the process remembered to set it: a desktop entry, a bare
/// `cargo run`, or a debugger all start the app without it and land back on a
/// Secret Service prompt that nobody is present to answer. The marker travels with
/// the data directory instead, so the choice holds however the app is started.
///
/// # This is a deliberate weakening
///
/// With the keyring out of the picture the database passphrase and the mesh seal
/// key are plaintext files next to the database, mode 0600 — protected by file
/// permissions and nothing else. Anything that can read the user's home directory
/// can decrypt their message history. It is here for development and headless
/// testing on a box with no unlockable Secret Service. Delete the marker (and the
/// key files, if the material should be gone) to go back to the keyring.
#[must_use]
pub fn keyring_disabled(db_path: &std::path::Path) -> bool {
    keyring_disabled_in(OPT_OUT_COMPILED_IN, db_path)
}

fn keyring_disabled_in(opt_out_compiled_in: bool, db_path: &std::path::Path) -> bool {
    if !opt_out_compiled_in {
        return false;
    }
    if std::env::var("CHATTER_NO_KEYRING").is_ok() {
        return true;
    }
    db_path
        .parent()
        .is_some_and(|dir| dir.join(NO_KEYRING_MARKER).exists())
}

/// Install the native persistent backend before creating an entry.
/// Unsupported builds fail closed; an in-memory store is never selected implicitly.
pub(crate) fn ensure_default_store() -> keyring::Result<()> {
    static INIT: parking_lot::Mutex<()> = parking_lot::Mutex::new(());
    let _guard = INIT.lock();
    if keyring::get_default_store().is_some() {
        return Ok(());
    }
    #[cfg(all(target_os = "linux", feature = "desktop-system"))]
    let store = zbus_secret_service_keyring_store::Store::new()?;
    #[cfg(all(target_os = "windows", feature = "desktop-system"))]
    let store = windows_native_keyring_store::Store::new()?;
    #[cfg(all(target_os = "macos", feature = "desktop-system"))]
    let store = apple_native_keyring_store::keychain::Store::new()?;
    #[cfg(all(target_os = "ios", feature = "ios"))]
    let store = apple_native_keyring_store::protected::Store::new()?;
    #[cfg(any(
        all(
            any(target_os = "linux", target_os = "windows", target_os = "macos"),
            feature = "desktop-system"
        ),
        all(target_os = "ios", feature = "ios")
    ))]
    {
        keyring::set_default_store(store);
        Ok(())
    }
    #[cfg(not(any(
        all(
            any(target_os = "linux", target_os = "windows", target_os = "macos"),
            feature = "desktop-system"
        ),
        all(target_os = "ios", feature = "ios")
    )))]
    Err(keyring::Error::NoDefaultStore)
}

/// Secure credential storage using the system keyring.
///
/// Uses the Secret Service API (GNOME Keyring, KWallet) on Linux
/// to securely store credentials like the database passphrase.
///
/// Each keyring instance is tied to a specific database path, allowing
/// multiple database instances to have separate passphrases (useful for
/// testing with different XDG_DATA_HOME settings).
///
/// # Example
///
/// ```ignore
/// use chatter_core::system::Keyring;
/// use std::path::PathBuf;
///
/// let keyring = Keyring::new(PathBuf::from("/path/to/chatter.db"));
/// keyring.set_passphrase("my-secure-passphrase")?;
/// let passphrase = keyring.get_passphrase()?;
/// ```
pub struct Keyring {
    /// Username identifier derived from database path.
    username: String,
    /// Path to a local fallback file for the passphrase.
    local_path: std::path::PathBuf,
    /// Kept so the `no-keyring` marker can be looked for beside the database.
    db_path: std::path::PathBuf,
}

impl Keyring {
    pub fn new(db_path: std::path::PathBuf) -> Self {
        use sha2::{Digest, Sha256};

        // 1. Unique ID for this DB
        let path_str = db_path.to_string_lossy();
        // iOS relocates an app's data container when installing an update.
        // The relative database location remains stable, and Keychain already
        // isolates this app's credentials from other apps.
        #[cfg(target_os = "ios")]
        let path_str = ios_database_identity(&path_str);
        let mut hasher = Sha256::new();
        hasher.update(path_str.as_bytes());
        let hash = hasher.finalize();
        let hash_hex = hex::encode(&hash[..8]);
        let username = format!("db:{}", hash_hex);

        // 2. Local fallback path (adjacent to DB but hidden)
        let mut local_path = db_path.clone();
        local_path.set_extension("passphrase");

        Self {
            username,
            local_path,
            db_path,
        }
    }

    /// Creates a new keyring Entry for the database passphrase.
    fn entry(&self) -> Result<keyring::Entry, SystemError> {
        ensure_default_store().map_err(map_keyring_error)?;
        keyring::Entry::new(SERVICE, &self.username).map_err(map_keyring_error)
    }

    /// Retrieves the database passphrase.
    ///
    /// Priority:
    /// 1. `CHATTER_DB_PASSPHRASE` env var (explicit override, e.g. CI/headless)
    /// 2. Local `.passphrase` file IFF `CHATTER_DB_PASSPHRASE_FILE` is set
    /// 3. System Keyring (default — Secret Service / Keychain / Cred Manager)
    ///
    /// 1 and 2 exist only in a build that carries the opt-outs
    /// ([`OPT_OUT_COMPILED_IN`]); a release build always uses 3.
    ///
    /// SECURITY: the keyring is the secure default. The local-file mode
    /// (`CHATTER_DB_PASSPHRASE_FILE=1`) is naked — the passphrase sits at
    /// `<db>.passphrase` mode 0600, so anything that can read the user's home
    /// (compromised browser, sync agent, backup tool, second user on a
    /// misconfigured box) recovers the SQLCipher key. Only opt into it on
    /// boxes with no Secret Service daemon (some minimal WMs, headless CI),
    /// and prefer `CHATTER_DB_PASSPHRASE` there instead.
    pub fn get_passphrase(&self) -> Result<String, SystemError> {
        if let Some(passphrase) = dev_env_key("CHATTER_DB_PASSPHRASE") {
            return Ok(passphrase);
        }

        if self.use_local_file() {
            return self.read_local_file();
        }

        tracing::debug!("accessing system keyring for DB passphrase");
        self.entry()?.get_password().map_err(map_keyring_error)
    }

    /// Whether the naked local-file passphrase mode is explicitly opted into.
    ///
    /// Either by `CHATTER_DB_PASSPHRASE_FILE` for a single run, or by the
    /// [`keyring_disabled`] marker, which persists the same choice for every
    /// launch however it happens. Both only in a build that carries the
    /// opt-out ([`OPT_OUT_COMPILED_IN`]).
    fn use_local_file(&self) -> bool {
        dev_env_key("CHATTER_DB_PASSPHRASE_FILE").is_some() || keyring_disabled(&self.db_path)
    }

    /// Read the on-disk default passphrase.
    fn read_local_file(&self) -> Result<String, SystemError> {
        if !self.local_path.exists() {
            return Err(SystemError::KeyringNoEntry);
        }
        let pass = std::fs::read_to_string(&self.local_path)
            .map_err(|e| SystemError::Keyring(format!("Failed to read local passphrase: {}", e)))?;
        Ok(pass.trim().to_string())
    }

    // A former file-backed install can have no keyring entry even though its
    // database key still exists. Never import that file or replace its key.
    fn missing_keyring_entry(&self) -> SystemError {
        match (self.db_path.try_exists(), self.local_path.try_exists()) {
            (Ok(true), Ok(true)) => SystemError::Keyring(
                "Existing database has a local passphrase file but no keyring entry. Restore the original key in the system keyring before starting.".into(),
            ),
            (Err(error), _) | (_, Err(error)) => {
                SystemError::Keyring(format!("Cannot check existing database key files: {error}"))
            }
            _ => SystemError::KeyringNoEntry,
        }
    }

    pub fn get_passphrase_with_retry(
        &self,
        max_retries: u32,
        retry_delay_secs: u64,
    ) -> Result<String, SystemError> {
        // Retry only matters for the keyring path (Secret Service unlock
        // prompt). Env var + local file are synchronous.
        if dev_env_key("CHATTER_DB_PASSPHRASE").is_some() || self.use_local_file() {
            return self.get_passphrase();
        }

        tracing::info!("Accessing system keyring... (please unlock if prompted)");
        for attempt in 0..=max_retries {
            if attempt > 0 {
                std::thread::sleep(std::time::Duration::from_secs(retry_delay_secs));
            }

            match self.entry() {
                Ok(entry) => match entry.get_password() {
                    Ok(p) => return Ok(p),
                    Err(keyring::Error::NoEntry) => return Err(self.missing_keyring_entry()),
                    Err(e) if stop_keyring_retry(&e) => return Err(map_keyring_error(e)),
                    Err(_) => continue,
                },
                Err(e) => return Err(e),
            }
        }
        Err(SystemError::Keyring("Timeout".into()))
    }

    /// Where [`get_passphrase`](Self::get_passphrase) would read from.
    ///
    /// Reported at startup because "retrieved existing passphrase" alone is the
    /// same sentence whether the keyring answered, an environment variable did, or
    /// a plaintext file beside the database did — and those have very different
    /// security properties. A log line that cannot distinguish them is how a
    /// machine silently running without its keyring looks identical to one using
    /// it.
    #[must_use]
    pub fn passphrase_source(&self) -> &'static str {
        if dev_env_key("CHATTER_DB_PASSPHRASE").is_some() {
            "CHATTER_DB_PASSPHRASE"
        } else if self.use_local_file() {
            "a plaintext file beside the database (keyring opted out)"
        } else {
            "the OS keyring"
        }
    }

    pub fn set_passphrase(&self, passphrase: &str) -> Result<(), SystemError> {
        if dev_env_key("CHATTER_DB_PASSPHRASE").is_some() {
            return Ok(());
        }

        if self.use_local_file() {
            return self.write_local_file(passphrase);
        }

        self.entry()?
            .set_password(passphrase)
            .map_err(map_keyring_error)
    }

    fn write_local_file(&self, passphrase: &str) -> Result<(), SystemError> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&self.local_path)
                .map_err(|e| SystemError::Keyring(e.to_string()))?;

            use std::io::Write;
            file.write_all(passphrase.as_bytes())
                .map_err(|e| SystemError::Keyring(e.to_string()))?;
        }

        #[cfg(not(unix))]
        {
            std::fs::write(&self.local_path, passphrase)
                .map_err(|e| SystemError::Keyring(e.to_string()))?;
        }

        Ok(())
    }

    pub fn set_passphrase_with_retry(
        &self,
        passphrase: &str,
        max_retries: u32,
        retry_delay_secs: u64,
    ) -> Result<(), SystemError> {
        // Retry only matters for the keyring path. Env var + local file
        // are synchronous.
        if dev_env_key("CHATTER_DB_PASSPHRASE").is_some() || self.use_local_file() {
            return self.set_passphrase(passphrase);
        }

        for attempt in 0..=max_retries {
            if attempt > 0 {
                std::thread::sleep(std::time::Duration::from_secs(retry_delay_secs));
            }
            if let Ok(entry) = self.entry() {
                match entry.set_password(passphrase) {
                    Ok(()) => return Ok(()),
                    Err(e) if stop_keyring_retry(&e) => return Err(map_keyring_error(e)),
                    Err(_) => {}
                }
            }
        }
        Err(SystemError::Keyring("Failed to store in keyring".into()))
    }

    /// Removes the database passphrase from wherever
    /// [`set_passphrase`](Self::set_passphrase) stores it. An absent entry is
    /// already removed.
    ///
    /// # Errors
    ///
    /// Returns `SystemError::Keyring` if the keyring service is unavailable or
    /// access is denied, or if the local file cannot be deleted.
    pub fn delete_passphrase(&self) -> Result<(), SystemError> {
        if dev_env_key("CHATTER_DB_PASSPHRASE").is_some() {
            return Ok(());
        }
        if self.use_local_file() {
            return match std::fs::remove_file(&self.local_path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(SystemError::Keyring(
                    format!("Failed to delete local passphrase: {e}"),
                )),
                _ => Ok(()),
            };
        }
        match self.entry()?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(map_keyring_error(e)),
        }
    }

    /// Checks if a passphrase exists in the keyring or environment.
    ///
    /// Returns `true` if a passphrase is stored or CHATTER_DB_PASSPHRASE is set.
    pub fn has_passphrase(&self) -> bool {
        // Check env var first
        if dev_env_key("CHATTER_DB_PASSPHRASE").is_some() {
            return true;
        }
        self.get_passphrase().is_ok()
    }
}

#[cfg(any(target_os = "ios", test))]
fn ios_database_identity(path: &str) -> &str {
    path.split_once("/Containers/Data/Application/")
        .and_then(|(_, relative)| relative.split_once('/'))
        .map(|(_, relative)| relative)
        .unwrap_or(path)
}

// Note: No Default impl - Keyring requires a database path

// Retrying a denied or cancelled request can show the same prompt again.
// The macOS store reports these Security.framework errors as PlatformFailure.
fn stop_keyring_retry(error: &keyring::Error) -> bool {
    match error {
        keyring::Error::NoStorageAccess(_) => true,
        #[cfg(all(target_os = "macos", feature = "desktop-system"))]
        keyring::Error::PlatformFailure(cause) => cause
            .downcast_ref::<security_framework::base::Error>()
            // errSecUserCanceled, errSecAuthFailed, errSecInteractionNotAllowed.
            .is_some_and(|error| matches!(error.code(), -128 | -25293 | -25308)),
        _ => false,
    }
}

/// Maps keyring crate errors to SystemError.
fn map_keyring_error(e: keyring::Error) -> SystemError {
    SystemError::Keyring(e.to_string())
}

/// Test-only keyring backend that persists for the whole test process.
///
/// `keyring::mock` builds a fresh, empty credential for every `Entry::new`, so a
/// store written through one entry is invisible to the next: first-run passphrase
/// verification logs "FAILED to verify passphrase storage" and any fixture that
/// reopens its database gets `NoEntry`. Entries are keyed by service and user,
/// and the user is derived from the database path, so tests in distinct temp
/// directories never see each other's secrets.
#[cfg(test)]
pub(crate) fn test_credential_store() -> std::sync::Arc<keyring::CredentialStore> {
    use keyring::api::{CredentialApi, CredentialStoreApi};
    use std::collections::HashMap;
    use std::sync::{LazyLock, Mutex};

    type Store = Mutex<HashMap<(String, String), Vec<u8>>>;
    static STORE: LazyLock<Store> = LazyLock::new(Store::default);

    #[derive(Debug)]
    struct Cred(String, String);
    impl CredentialApi for Cred {
        fn get_credential(&self) -> keyring::Result<Option<std::sync::Arc<keyring::Credential>>> {
            Ok(None)
        }
        fn get_specifiers(&self) -> Option<(String, String)> {
            Some((self.0.clone(), self.1.clone()))
        }
        fn set_secret(&self, secret: &[u8]) -> keyring::Result<()> {
            let key = (self.0.clone(), self.1.clone());
            STORE.lock().unwrap().insert(key, secret.to_vec());
            Ok(())
        }
        fn get_secret(&self) -> keyring::Result<Vec<u8>> {
            let key = (self.0.clone(), self.1.clone());
            STORE
                .lock()
                .unwrap()
                .get(&key)
                .cloned()
                .ok_or(keyring::Error::NoEntry)
        }
        fn delete_credential(&self) -> keyring::Result<()> {
            let key = (self.0.clone(), self.1.clone());
            STORE
                .lock()
                .unwrap()
                .remove(&key)
                .map(drop)
                .ok_or(keyring::Error::NoEntry)
        }
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    #[derive(Debug)]
    struct Builder;
    impl CredentialStoreApi for Builder {
        fn vendor(&self) -> String {
            "chatter-test".into()
        }
        fn id(&self) -> String {
            "persistent-process-store".into()
        }
        fn persistence(&self) -> keyring::CredentialPersistence {
            keyring::CredentialPersistence::ProcessOnly
        }
        fn build(
            &self,
            service: &str,
            user: &str,
            _modifiers: Option<&HashMap<&str, &str>>,
        ) -> keyring::Result<keyring::Entry> {
            Ok(keyring::Entry::new_with_credential(std::sync::Arc::new(
                Cred(service.to_owned(), user.to_owned()),
            )))
        }
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    std::sync::Arc::new(Builder)
}

#[cfg(test)]
mod tests {
    /// A desktop dependency must not switch shared blocking zbus to Tokio:
    /// keyring/notification calls from async app code would nest runtimes.
    /// Only the desktop keyring store pulls in zbus's blocking API.
    #[cfg(all(target_os = "linux", feature = "desktop-system"))]
    #[tokio::test]
    async fn blocking_dbus_inside_async_runtime_reports_connection_error() {
        // A unique absent socket avoids the user's bus, keyring and prompts.
        let directory = tempfile::tempdir().unwrap();
        let address = format!("unix:path={}/absent-bus", directory.path().display());
        let connection = std::panic::catch_unwind(|| {
            zbus::blocking::connection::Builder::address(address.as_str())
                .unwrap()
                .build()
        });
        assert!(
            connection.is_ok(),
            "blocking D-Bus must not nest Tokio runtimes"
        );
        assert!(
            connection.unwrap().is_err(),
            "absent socket must fail closed"
        );
    }

    use super::*;

    #[test]
    fn retry_policy_preserves_other_platform_errors() {
        use keyring::Error::{NoStorageAccess, PlatformFailure};

        let cause = || Box::new(std::io::Error::from_raw_os_error(-128));
        assert!(stop_keyring_retry(&NoStorageAccess(cause())));
        assert!(!stop_keyring_retry(&PlatformFailure(cause())));
    }

    #[cfg(all(target_os = "macos", feature = "desktop-system"))]
    #[test]
    fn retry_policy_uses_native_keychain_status() {
        use apple_native_keyring_store::keychain::decode_error;
        use security_framework::base::Error;

        for code in [-128, -25293, -25308] {
            assert!(stop_keyring_retry(&decode_error(Error::from_code(code))));
        }
        // errSecIO remains retryable.
        assert!(!stop_keyring_retry(&decode_error(Error::from_code(-36))));
    }

    #[test]
    fn missing_entry_preserves_file_backed_database() {
        let dir = tempfile::tempdir().unwrap();
        let keyring = Keyring::new(dir.path().join("history.db"));
        assert!(matches!(
            keyring.missing_keyring_entry(),
            SystemError::KeyringNoEntry
        ));
        std::fs::write(&keyring.db_path, b"history").unwrap();
        std::fs::write(&keyring.local_path, b"fixture").unwrap();
        assert!(matches!(
            keyring.missing_keyring_entry(),
            SystemError::Keyring(_)
        ));
        assert_eq!(std::fs::read(&keyring.db_path).unwrap(), b"history");
    }

    #[test]
    fn ios_database_identity_survives_container_relocation() {
        let old = "/private/var/mobile/Containers/Data/Application/OLD/Library/Application Support/com.chatter.chatter/chatter.db";
        let new = "/private/var/mobile/Containers/Data/Application/NEW/Library/Application Support/com.chatter.chatter/chatter.db";
        assert_eq!(ios_database_identity(old), ios_database_identity(new));
        assert_ne!(
            ios_database_identity(old),
            ios_database_identity(&new.replace("chatter.db", "other.db"))
        );
        assert_eq!(ios_database_identity("/tmp/test.db"), "/tmp/test.db");
    }

    // Note: These tests require a running Secret Service (GNOME Keyring/KWallet).
    // They may fail in CI environments without a keyring daemon.
    // Mark with #[ignore] if running in headless CI.

    #[test]
    fn test_keyring_roundtrip_local() {
        let temp_dir = tempfile::tempdir().unwrap();
        let db_path = temp_dir.path().join("test.db");
        let keyring = Keyring::new(db_path);
        let test_pass = "test-passphrase-local";

        // Exercise the local-file path directly (private methods) so the test
        // is independent of the CHATTER_DB_PASSPHRASE_FILE env toggle and can't
        // race other tests mutating process env, nor touch the real keyring.
        assert!(keyring.read_local_file().is_err());

        keyring.write_local_file(test_pass).expect("Should write");
        let retrieved = keyring.read_local_file().expect("Should read");
        assert_eq!(retrieved, test_pass);

        assert!(keyring.local_path.exists());
    }

    #[test]
    fn delete_passphrase_removes_the_local_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(NO_KEYRING_MARKER), b"").unwrap();
        let keyring = Keyring::new(dir.path().join("chatter.db"));
        keyring.write_local_file("fixture").unwrap();
        keyring.delete_passphrase().unwrap();
        assert!(!keyring.local_path.exists());
        // Already gone counts as removed.
        keyring.delete_passphrase().unwrap();
    }

    #[test]
    fn test_keyring_unique_per_path() {
        // Different paths should produce different usernames and local_paths
        let keyring1 = Keyring::new(std::path::PathBuf::from("/tmp/user1/chatter.db"));
        let keyring2 = Keyring::new(std::path::PathBuf::from("/tmp/user2/chatter.db"));

        assert_ne!(keyring1.username, keyring2.username);
        assert_ne!(keyring1.local_path, keyring2.local_path);
    }

    #[test]
    fn marker_opt_out_is_inert_unless_compiled_in() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("chatter.db");
        std::fs::write(dir.path().join(NO_KEYRING_MARKER), b"").unwrap();
        // A release build ignores a planted marker (and the env var: the same
        // early return runs before either is read).
        assert!(!keyring_disabled_in(false, &db_path));
        // A test or `insecure-no-keyring` build honours it.
        assert!(keyring_disabled_in(true, &db_path));
        assert!(OPT_OUT_COMPILED_IN);
    }

    #[test]
    fn env_supplied_keys_are_ignored_unless_compiled_in() {
        // PATH is always set, so the only thing that can hide it is the gate.
        assert_eq!(dev_env_key_in(false, "PATH"), None);
        assert!(dev_env_key_in(true, "PATH").is_some());
    }

    #[test]
    fn test_credential_store_persists_across_entries() {
        let builder = test_credential_store();
        let user = format!("persist-{}", std::process::id());
        let write = builder.build(SERVICE, &user, None).unwrap();
        write.set_password("p").unwrap();
        let reopened = builder.build(SERVICE, &user, None).unwrap();
        assert_eq!(reopened.get_password().unwrap(), "p");
        reopened.delete_credential().unwrap();
        assert!(matches!(write.get_password(), Err(keyring::Error::NoEntry)));
    }
}
