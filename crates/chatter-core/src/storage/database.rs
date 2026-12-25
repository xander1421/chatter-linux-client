//! SQLCipher database connection.
//!
//! Encrypted database connection pool management using SQLCipher.
//!
//! Architecture:
//! - Single writer connection protected by Mutex (serializes writes)
//! - Pool of reader connections for concurrent reads (WAL mode enables this)
//! - Reader pool creates connections lazily and reuses them

use crate::error::StorageError;
use crate::storage::migrations::default_migrations;
use parking_lot::{Condvar, Mutex, MutexGuard};
use rusqlite::{Connection, OpenFlags};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use zeroize::Zeroizing;

/// Number of reader connections in the pool.
const READER_POOL_SIZE: usize = 2;

/// SQLCipher 4's PBKDF2-HMAC-SHA512 iteration count.
const KDF_ITER: u32 = 256_000;

/// Derive the key SQLCipher 4 would derive from `passphrase`, as its raw
/// key-plus-salt form `x'<64 hex><32 hex>'`, so the slow KDF runs once per
/// [`Database::open`] instead of once per connection.
fn derive_raw_key(path: &Path, passphrase: &str) -> Result<Zeroizing<String>, StorageError> {
    use std::io::Read;

    // In-memory databases have no salt on disk; an empty key means no
    // encryption; an `x'..'` key is raw already.
    let is_raw = passphrase
        .get(..2)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("x'"));
    if path.as_os_str() == ":memory:" || passphrase.is_empty() || is_raw {
        return Ok(Zeroizing::new(passphrase.to_string()));
    }

    // The salt is the first 16 bytes of the file. A new database gets a random
    // one here, which SQLCipher then writes to that header.
    let mut salt = [0u8; 16];
    match std::fs::File::open(path).and_then(|mut file| file.read_exact(&mut salt)) {
        Ok(()) => {}
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::UnexpectedEof
            ) =>
        {
            use rand::TryRngCore;
            rand::rngs::OsRng
                .try_fill_bytes(&mut salt)
                .map_err(|e| StorageError::Encryption(format!("No random database salt: {e}")))?;
        }
        Err(e) => {
            return Err(StorageError::Encryption(format!(
                "Failed to read the database salt: {e}"
            )));
        }
    }

    let key = chatter_attachment_crypto::pbkdf2_hmac_sha512(passphrase.as_bytes(), &salt, KDF_ITER);
    let mut raw = Zeroizing::new(String::with_capacity(99));
    raw.push_str("x'");
    raw.push_str(&Zeroizing::new(hex::encode(&key[..32])));
    raw.push_str(&hex::encode(salt));
    raw.push('\'');
    Ok(raw)
}

/// Restrict the main database file and its WAL/SHM sidecars to owner-only
/// (`0600`) permissions on Unix. Missing sidecar files are ignored cleanly.
#[cfg(unix)]
fn harden_db_file_permissions(path: &Path) {
    use std::ffi::OsString;
    use std::os::unix::fs::PermissionsExt;

    if path.as_os_str() == ":memory:" {
        return;
    }

    let mut wal = OsString::from(path.as_os_str());
    wal.push("-wal");
    let mut shm = OsString::from(path.as_os_str());
    shm.push("-shm");

    for file_path in [path, Path::new(&wal), Path::new(&shm)] {
        match std::fs::set_permissions(file_path, std::fs::Permissions::from_mode(0o600)) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                tracing::warn!(
                    path = %file_path.display(),
                    error = %err,
                    "Failed to restrict database file permissions to 0600"
                );
            }
        }
    }
}

/// Pre-create a brand-new database file with `0600` permissions on Unix so it
/// is never briefly world-readable under a default `022` umask.
#[cfg(unix)]
fn precreate_db_file_0600(path: &Path) {
    use std::os::unix::fs::OpenOptionsExt;

    if path.as_os_str() == ":memory:" {
        return;
    }

    let _ = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path);
}

/// SQLCipher database connection pool.
pub struct Database {
    /// Bound outstanding blocking jobs to the existing readers plus one writer.
    blocking_jobs: Arc<tokio::sync::Semaphore>,
    /// Writer connection with mutex for thread-safe access.
    writer: Arc<Mutex<Connection>>,
    /// Pool of reader connections.
    readers: Arc<ReaderPool>,
    /// Path to database file.
    path: PathBuf,
    /// One core consumer of committed message inserts, independent of UI events.
    message_stores: Arc<tokio::sync::Notify>,
    /// Wake the DM bootstrap reply retry loop whenever a new reply is retained.
    bootstrap_replies: Arc<tokio::sync::Notify>,
    /// Earliest retry time per owner for retained anonymous submissions.
    pub(crate) retained_retry_due: Mutex<HashMap<String, Option<i64>>>,
}

/// Pool of read-only connections for concurrent database reads.
struct ReaderPool {
    /// Available reader connections + condvar for waiters.
    available: Mutex<VecDeque<Connection>>,
    /// Notified when a connection is returned to the pool.
    returned: Condvar,
    /// Path for creating new connections.
    path: PathBuf,
    /// SQLCipher key for new connections, already derived (see
    /// [`derive_raw_key`]). Zeroizing clears it on drop.
    key: Zeroizing<String>,
    /// Current number of connections (available + in-use). Atomic for race-free creation.
    count: AtomicUsize,
}

impl ReaderPool {
    fn new(path: PathBuf, key: Zeroizing<String>) -> Self {
        Self {
            available: Mutex::new(VecDeque::with_capacity(READER_POOL_SIZE)),
            returned: Condvar::new(),
            path,
            key,
            count: AtomicUsize::new(0),
        }
    }

    /// Try to reserve a new reader slot under `READER_POOL_SIZE`.
    fn try_claim_slot(&self) -> bool {
        let mut current = self.count.load(Ordering::Acquire);
        loop {
            if current >= READER_POOL_SIZE {
                return false;
            }
            match self.count.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return true,
                Err(actual) => current = actual,
            }
        }
    }

    /// Open a reader after claiming a slot; on error release the slot and wake
    /// one waiter so it can re-attempt slot claim instead of sleeping until timeout.
    fn open_claimed_reader(&self) -> Result<PooledReader<'_>, StorageError> {
        match self.open_reader() {
            Ok(conn) => Ok(PooledReader {
                conn: Some(conn),
                pool: self,
            }),
            Err(e) => {
                self.count.fetch_sub(1, Ordering::AcqRel);
                // Synchronize with waiters checking `try_claim_slot()` under
                // `available` so `notify_one()` cannot race ahead of `wait_for`.
                drop(self.available.lock());
                self.returned.notify_one();
                Err(e)
            }
        }
    }

    /// Acquire a reader connection from the pool.
    fn acquire(&self) -> Result<PooledReader<'_>, StorageError> {
        // Fast path: grab an available connection.
        {
            let mut available = self.available.lock();
            if let Some(conn) = available.pop_front() {
                return Ok(PooledReader {
                    conn: Some(conn),
                    pool: self,
                });
            }
        }

        // Try to create a new connection if pool isn't full.
        // Loop on CAS contention until we either claim a slot or observe the pool full.
        if self.try_claim_slot() {
            return self.open_claimed_reader();
        }

        // Pool is full and all connections are in use — wait up to 10s for one to be returned
        // or for a failed concurrent `open_reader()` to free a slot.
        let mut available = self.available.lock();
        let deadline = Duration::from_secs(10);
        let start = std::time::Instant::now();
        loop {
            if let Some(conn) = available.pop_front() {
                return Ok(PooledReader {
                    conn: Some(conn),
                    pool: self,
                });
            }
            if self.try_claim_slot() {
                drop(available);
                return self.open_claimed_reader();
            }
            let elapsed = start.elapsed();
            if elapsed >= deadline {
                return Err(StorageError::ConnectionPool(
                    "Reader pool exhausted: all connections in use for >10s".into(),
                ));
            }
            let remaining = deadline - elapsed;
            self.returned.wait_for(&mut available, remaining);
        }
    }

    /// Return a connection to the pool.
    fn release(&self, conn: Connection) {
        self.available.lock().push_back(conn);
        self.returned.notify_one();
    }

    /// Open a new read-only SQLCipher connection.
    fn open_reader(&self) -> Result<Connection, StorageError> {
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(&self.path, flags)?;

        // Set SQLCipher encryption key using a reference to avoid heap copies
        conn.pragma_update(None, "key", self.key.as_str())
            .map_err(|e| StorageError::Encryption(format!("Failed to set reader key: {}", e)))?;
        // Pin KDF params (see writer-side comment).
        conn.pragma_update(None, "cipher_compatibility", "4")
            .map_err(|e| {
                StorageError::Encryption(format!("Failed to pin cipher_compatibility: {}", e))
            })?;
        conn.pragma_update(None, "kdf_iter", KDF_ITER)
            .map_err(|e| StorageError::Encryption(format!("Failed to pin kdf_iter: {}", e)))?;
        conn.pragma_update(None, "cipher_page_size", "4096")
            .map_err(|e| {
                StorageError::Encryption(format!("Failed to pin cipher_page_size: {}", e))
            })?;

        conn.execute_batch("SELECT count(*) FROM sqlite_master;")
            .map_err(|e| StorageError::Encryption(format!("Invalid reader key: {}", e)))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "busy_timeout", "5000")?;
        // Keep temporary B-trees in RAM so plaintext never spills to /tmp.
        conn.pragma_update(None, "temp_store", "MEMORY")?;
        // Bound each reader's private SQLCipher page cache to 2 MiB.
        conn.pragma_update(None, "cache_size", "-2048")?;
        // mmap intentionally not set: SQLCipher ignores on encrypted DBs.

        Ok(conn)
    }
}

/// A read-only connection borrowed from the pool.
///
/// Automatically returns to the pool when dropped.
pub struct PooledReader<'a> {
    conn: Option<Connection>,
    pool: &'a ReaderPool,
}

impl std::ops::Deref for PooledReader<'_> {
    type Target = Connection;

    fn deref(&self) -> &Self::Target {
        self.conn.as_ref().expect("connection taken")
    }
}

impl Drop for PooledReader<'_> {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take() {
            self.pool.release(conn);
        }
    }
}

impl Database {
    /// Execute a complete synchronous repository operation away from runtime workers.
    /// Admission is asynchronous; cancellation cannot release capacity before an
    /// already running database operation has actually finished.
    pub(crate) async fn run_blocking<T, F>(&self, operation: F) -> Result<T, StorageError>
    where
        T: Send + 'static,
        F: FnOnce() -> Result<T, StorageError> + Send + 'static,
    {
        let permit = self
            .blocking_jobs
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| StorageError::ConnectionPool("Database worker closed".into()))?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            operation()
        })
        .await
        .map_err(|_| StorageError::ConnectionPool("Database worker failed".into()))?
    }

    /// Coalesced wake hints: durable receipt obligations live in SQL.
    pub(crate) fn subscribe_message_stores(&self) -> Arc<tokio::sync::Notify> {
        self.message_stores.clone()
    }

    pub(crate) fn announce_message_store(&self, _message: &crate::domain::message::Message) {
        self.message_stores.notify_one();
    }

    pub(crate) fn subscribe_bootstrap_replies(&self) -> Arc<tokio::sync::Notify> {
        self.bootstrap_replies.clone()
    }

    pub(crate) fn notify_bootstrap_reply(&self) {
        self.bootstrap_replies.notify_one();
    }

    /// Open an encrypted SQLCipher database.
    ///
    /// Creates the database file if it doesn't exist. The passphrase is used
    /// to encrypt all data at rest using SQLCipher.
    ///
    /// # Arguments
    ///
    /// * `path` - Path to the database file
    /// * `passphrase` - Encryption passphrase for SQLCipher
    ///
    /// # Errors
    ///
    /// Returns `StorageError::Encryption` if the passphrase is invalid or
    /// encryption setup fails. Returns `StorageError::Database` for other
    /// database errors.
    pub fn open(path: &Path, passphrase: &str) -> Result<Self, StorageError> {
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX;

        #[cfg(unix)]
        precreate_db_file_0600(path);

        // Before SQLite opens the file: closing our own handle on it later
        // would drop the POSIX locks SQLite holds in this process.
        let key = derive_raw_key(path, passphrase)?;
        let conn = Connection::open_with_flags(path, flags)?;

        // Set SQLCipher encryption key
        // The key must be set before any other operations
        conn.pragma_update(None, "key", key.as_str()).map_err(|e| {
            StorageError::Encryption(format!("Failed to set encryption key: {}", e))
        })?;

        // SECURITY: pin SQLCipher KDF parameters so a future library bump
        // can't silently lower them. SQLCipher 4 defaults are PBKDF2-SHA512
        // with 256k iterations + 4096-byte page size; we restate them
        // explicitly so the values are part of our schema contract, not a
        // dependency-version contract.
        conn.pragma_update(None, "cipher_compatibility", "4")
            .map_err(|e| {
                StorageError::Encryption(format!("Failed to pin cipher_compatibility: {}", e))
            })?;
        conn.pragma_update(None, "kdf_iter", KDF_ITER)
            .map_err(|e| StorageError::Encryption(format!("Failed to pin kdf_iter: {}", e)))?;
        conn.pragma_update(None, "cipher_page_size", "4096")
            .map_err(|e| {
                StorageError::Encryption(format!("Failed to pin cipher_page_size: {}", e))
            })?;

        // Verify the key is correct by selecting from sqlite_master
        // This works for both new and existing databases
        conn.execute_batch("SELECT count(*) FROM sqlite_master;")
            .map_err(|e| StorageError::Encryption(format!("Invalid encryption key: {}", e)))?;

        // Enable foreign key constraints
        conn.pragma_update(None, "foreign_keys", "ON")?;

        // Enable WAL mode for better concurrency (allows concurrent reads while writing)
        // This is essential for proactive DM session establishment which opens a second connection
        conn.pragma_update(None, "journal_mode", "WAL")?;

        // busy_timeout: wait up to 5 seconds if database is locked by another connection
        // Without this, concurrent writes/reads that hit a lock fail immediately with SQLITE_BUSY.
        // 5s is generous for a desktop app — typical lock hold times are <10ms.
        conn.pragma_update(None, "busy_timeout", "5000")?;

        // synchronous=NORMAL is safe with WAL mode — data is still durable across crashes.
        // FULL (default) forces extra fsync on every commit which is unnecessary with WAL.
        // Signal Desktop uses the same setting.
        conn.pragma_update(None, "synchronous", "NORMAL")?;

        // Keep temporary B-trees in RAM so plaintext never spills to /tmp, and
        // overwrite deleted pages so disappearing messages do not linger in freelist.
        conn.pragma_update(None, "temp_store", "MEMORY")?;
        conn.pragma_update(None, "secure_delete", "ON")?;

        // Negative cache_size values are KiB. Bound the writer's private
        // SQLCipher page cache to 4 MiB; readers have separate 2 MiB caches.
        conn.pragma_update(None, "cache_size", "-4096")?;

        #[cfg(unix)]
        harden_db_file_permissions(path);

        // Intentionally NOT setting `mmap_size`: SQLCipher disables
        // mmap-based I/O on encrypted databases (see
        // https://www.zetetic.net/sqlcipher/sqlcipher-api/#mmap_size). The
        // pragma is silently ignored today, but if a future SQLCipher build
        // ever loosened that, mapped pages would expose plaintext to the
        // OS page cache. Don't set it.

        // Create reader pool for concurrent read access
        let readers = Arc::new(ReaderPool::new(path.to_path_buf(), key));

        Ok(Self {
            blocking_jobs: Arc::new(tokio::sync::Semaphore::new(READER_POOL_SIZE + 1)),
            message_stores: Arc::new(tokio::sync::Notify::new()),
            bootstrap_replies: Arc::new(tokio::sync::Notify::new()),
            retained_retry_due: Mutex::new(HashMap::new()),
            writer: Arc::new(Mutex::new(conn)),
            readers,
            path: path.to_path_buf(),
        })
    }

    /// Get a locked writer connection for database mutations.
    ///
    /// Use this for INSERT, UPDATE, DELETE operations.
    /// The returned guard holds the mutex lock until dropped.
    ///
    /// For read-only queries (SELECT), prefer `read_connection()` which
    /// allows concurrent access.
    pub fn connection(&self) -> Result<MutexGuard<'_, Connection>, StorageError> {
        Ok(self.writer.lock())
    }

    /// Get a read-only connection for database queries.
    ///
    /// Use this for SELECT operations. Multiple readers can execute
    /// concurrently thanks to SQLite WAL mode.
    ///
    /// The connection is automatically returned to the pool when dropped.
    ///
    /// # Example
    ///
    /// ```ignore
    /// let conn = db.read_connection()?;
    /// let mut stmt = conn.prepare("SELECT * FROM messages WHERE channel_id = ?")?;
    /// let messages = stmt.query_map([channel_id], |row| { ... })?;
    /// ```
    pub fn read_connection(&self) -> Result<PooledReader<'_>, StorageError> {
        self.readers.acquire()
    }

    /// Get the path to the database file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Open a fresh read-only connection for streaming BLOB access.
    pub fn open_reader_connection(&self) -> Result<Connection, StorageError> {
        self.readers.open_reader()
    }

    /// Explicitly close the database connection.
    ///
    /// This consumes the Database instance. Note that connections are also
    /// closed automatically when the Database is dropped.
    ///
    /// # Errors
    ///
    /// Returns `StorageError::ConnectionPool` if the mutex is poisoned or
    /// if the connection cannot be unwrapped (other references exist).
    pub fn close(self) -> Result<(), StorageError> {
        // Try to get the inner writer connection
        let writer = Arc::try_unwrap(self.writer).map_err(|_| {
            StorageError::ConnectionPool(
                "Cannot close: other references to writer connection exist".into(),
            )
        })?;

        let conn = writer.into_inner();

        // Close the writer connection explicitly
        conn.close().map_err(|(_, e)| StorageError::Database(e))?;

        // Reader pool connections are closed when the ReaderPool is dropped

        Ok(())
    }

    /// Run all pending database migrations.
    ///
    /// Creates schema_version table if needed and applies any migrations
    /// that haven't been run yet. Safe to call multiple times.
    ///
    /// # Errors
    ///
    /// Returns `StorageError::Migration` if any migration fails.
    pub fn run_migrations(&self) -> Result<(), StorageError> {
        let conn = self.connection()?;
        let runner = default_migrations();
        runner.run(&conn)?;
        drop(conn);
        #[cfg(unix)]
        harden_db_file_permissions(&self.path);
        if let Err(error) = crate::storage::repositories::attachment_repo::AttachmentRepository::retry_pending_cleanup(self) {
            tracing::warn!(%error, "pending attachment cleanup will be retried");
        }
        Ok(())
    }
}

/// Platform smoke check: open (creating) an encrypted database at `path` and
/// return the SQLite version it reports. The iOS staticlib bring-up uses it to
/// prove SQLCipher links and runs inside the app sandbox.
pub fn sqlite_version_at(path: &Path, passphrase: &str) -> Result<String, StorageError> {
    let db = Database::open(path, passphrase)?;
    let conn = db.open_reader_connection()?;
    Ok(conn.query_row("SELECT sqlite_version()", [], |r| r.get(0))?)
}

#[cfg(test)]
mod blocking_tests {
    use super::*;

    #[tokio::test(flavor = "current_thread")]
    async fn cancelled_waiters_do_not_release_running_database_job_capacity() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(Database::open(&dir.path().join("jobs.db"), "fixture-only").unwrap());
        let (entered, mut entries) = tokio::sync::mpsc::channel(READER_POOL_SIZE + 1);
        let mut gates = Vec::new();
        let mut tasks = Vec::new();
        for _ in 0..=READER_POOL_SIZE {
            let (release, wait) = std::sync::mpsc::channel();
            gates.push(release);
            let db = db.clone();
            let entered = entered.clone();
            tasks.push(tokio::spawn(async move {
                db.run_blocking(move || {
                    let _ = entered.blocking_send(());
                    let _ = wait.recv_timeout(Duration::from_secs(2));
                    Ok(())
                })
                .await
            }));
        }
        for _ in 0..=READER_POOL_SIZE {
            entries.recv().await.unwrap();
        }
        for task in tasks {
            task.abort();
        }
        let entered_fourth = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let observed = entered_fourth.clone();
        let waiting = db.run_blocking(move || {
            observed.store(true, Ordering::SeqCst);
            Ok(())
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(20), waiting)
                .await
                .is_err()
        );
        assert!(
            !entered_fourth.load(Ordering::SeqCst),
            "cancelling async callers must not admit extra blocking operations"
        );
        for gate in gates {
            let _ = gate.send(());
        }
        tokio::time::timeout(Duration::from_secs(2), db.run_blocking(|| Ok(())))
            .await
            .unwrap()
            .unwrap();
    }

    /// The derived key must be the one SQLCipher derives itself, or every
    /// existing database would stop opening.
    #[test]
    fn derived_key_matches_sqlcipher_in_both_directions() {
        let dir = tempfile::tempdir().unwrap();
        let read =
            |conn: &Connection| conn.query_row("SELECT x FROM t", [], |r| r.get::<_, i64>(0));

        // Written by SQLCipher from the passphrase, opened by us.
        let old = dir.path().join("old.db");
        let conn = Connection::open(&old).unwrap();
        conn.pragma_update(None, "key", "it's a fixture").unwrap();
        conn.execute_batch("CREATE TABLE t(x); INSERT INTO t VALUES (7);")
            .unwrap();
        drop(conn);
        let db = Database::open(&old, "it's a fixture").unwrap();
        assert_eq!(read(&db.connection().unwrap()).unwrap(), 7);
        assert_eq!(read(&db.read_connection().unwrap()).unwrap(), 7);
        assert_eq!(read(&db.open_reader_connection().unwrap()).unwrap(), 7);
        drop(db);
        assert!(Database::open(&old, "wrong").is_err());

        // Created by us, opened by SQLCipher from the passphrase.
        let new = dir.path().join("new.db");
        let db = Database::open(&new, "it's a fixture").unwrap();
        db.connection()
            .unwrap()
            .execute_batch("CREATE TABLE t(x); INSERT INTO t VALUES (9);")
            .unwrap();
        drop(db);
        let conn = Connection::open(&new).unwrap();
        conn.pragma_update(None, "key", "it's a fixture").unwrap();
        assert_eq!(read(&conn).unwrap(), 9);
    }

    #[test]
    fn database_hardening_pragmas_cache_sizes_and_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("chatter.db");
        let db = Database::open(&db_path, "hardening-fixture").unwrap();

        {
            let writer = db.connection().unwrap();
            let temp_store: i64 = writer
                .query_row("PRAGMA temp_store;", [], |r| r.get(0))
                .unwrap();
            let secure_delete: i64 = writer
                .query_row("PRAGMA secure_delete;", [], |r| r.get(0))
                .unwrap();
            let cache_size: i64 = writer
                .query_row("PRAGMA cache_size;", [], |r| r.get(0))
                .unwrap();
            assert_eq!(temp_store, 2, "writer PRAGMA temp_store must be MEMORY (2)");
            assert_eq!(
                secure_delete, 1,
                "writer PRAGMA secure_delete must be ON (1)"
            );
            assert_eq!(cache_size, -4096, "writer cache_size must be 4 MiB (-4096)");

            // Materialize WAL/SHM sidecars so we can verify permissions on reopen.
            writer
                .execute_batch("CREATE TABLE t(x INTEGER); INSERT INTO t VALUES (1);")
                .unwrap();
        }

        {
            let reader = db.read_connection().unwrap();
            let temp_store: i64 = reader
                .query_row("PRAGMA temp_store;", [], |r| r.get(0))
                .unwrap();
            let cache_size: i64 = reader
                .query_row("PRAGMA cache_size;", [], |r| r.get(0))
                .unwrap();
            assert_eq!(temp_store, 2, "reader PRAGMA temp_store must be MEMORY (2)");
            assert_eq!(cache_size, -2048, "reader cache_size must be 2 MiB (-2048)");
        }

        {
            let streaming_reader = db.open_reader_connection().unwrap();
            let temp_store: i64 = streaming_reader
                .query_row("PRAGMA temp_store;", [], |r| r.get(0))
                .unwrap();
            let cache_size: i64 = streaming_reader
                .query_row("PRAGMA cache_size;", [], |r| r.get(0))
                .unwrap();
            assert_eq!(
                temp_store, 2,
                "streaming reader PRAGMA temp_store must be MEMORY (2)"
            );
            assert_eq!(
                cache_size, -2048,
                "streaming reader cache_size must be 2 MiB (-2048)"
            );
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let wal_path = dir.path().join("chatter.db-wal");
            let shm_path = dir.path().join("chatter.db-shm");

            // Widen permissions on the DB and any existing WAL/SHM sidecars,
            // then reopen to verify `Database::open` tightens all of them to 0600.
            for path in [&db_path, &wal_path, &shm_path] {
                if path.exists() {
                    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644)).unwrap();
                }
            }
            drop(db);

            let _reopened = Database::open(&db_path, "hardening-fixture").unwrap();
            let db_mode = std::fs::metadata(&db_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(db_mode, 0o600, "chatter.db must have 0600 permissions");
            for sidecar in [&wal_path, &shm_path] {
                if sidecar.exists() {
                    let mode = std::fs::metadata(sidecar).unwrap().permissions().mode() & 0o777;
                    assert_eq!(
                        mode,
                        0o600,
                        "{} must have 0600 permissions",
                        sidecar.display()
                    );
                }
            }
        }
    }

    #[test]
    fn reader_pool_concurrent_acquire_opens_full_pool_and_wakes_waiter_on_open_failure() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("reader_pool.db");
        let db = Arc::new(Database::open(&db_path, "pool-fixture").unwrap());
        db.connection()
            .unwrap()
            .execute_batch("CREATE TABLE t(x INTEGER); INSERT INTO t VALUES (42);")
            .unwrap();

        // 1. All READER_POOL_SIZE threads race on an empty pool simultaneously and
        //    must all acquire distinct connections concurrently (a single-shot CAS
        //    race would strand losing threads in `wait_for` until timeout).
        let start = Arc::new(std::sync::Barrier::new(READER_POOL_SIZE));
        let all_acquired = Arc::new(std::sync::Barrier::new(READER_POOL_SIZE));
        let mut handles = Vec::with_capacity(READER_POOL_SIZE);
        for _ in 0..READER_POOL_SIZE {
            let db = Arc::clone(&db);
            let start = Arc::clone(&start);
            let all_acquired = Arc::clone(&all_acquired);
            handles.push(std::thread::spawn(move || {
                start.wait();
                let reader = db.read_connection().expect("must acquire pooled reader");
                let val: i64 = reader.query_row("SELECT x FROM t", [], |r| r.get(0)).unwrap();
                assert_eq!(val, 42);
                all_acquired.wait();
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        assert_eq!(db.readers.count.load(Ordering::Acquire), READER_POOL_SIZE);

        // 2. If `open_reader()` fails after claiming the final slot, a sleeping
        //    waiter is woken immediately instead of stalling for the 10s deadline.
        let bad_pool = Arc::new(ReaderPool::new(
            dir.path().join("missing-db.db"),
            Zeroizing::new("x'00'".to_string()),
        ));
        bad_pool.count.store(READER_POOL_SIZE - 1, Ordering::Release);
        assert!(bad_pool.try_claim_slot());
        assert_eq!(bad_pool.count.load(Ordering::Acquire), READER_POOL_SIZE);

        let waiter_pool = Arc::clone(&bad_pool);
        let waiter = std::thread::spawn(move || {
            let started = std::time::Instant::now();
            let err = waiter_pool.acquire().err().expect("missing DB must fail");
            (started.elapsed(), err)
        });
        std::thread::sleep(Duration::from_millis(50));
        // Failing open_claimed_reader decrements count and wakes the waiter.
        assert!(bad_pool.open_claimed_reader().is_err());

        let (elapsed, err) = waiter.join().unwrap();
        assert!(
            elapsed < Duration::from_secs(3),
            "waiter must wake promptly after failed open_reader(), took {elapsed:?}"
        );
        assert!(
            !matches!(err, StorageError::ConnectionPool(_)),
            "waiter should retry opening rather than hitting pool exhaustion timeout, got {err:?}"
        );
    }
}
