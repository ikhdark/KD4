mod format;

use self::format::CachePublication;
pub(crate) use self::format::CacheWriteBasis;
use self::format::DiskRevision;
use self::format::MAX_CACHE_BYTES;
use self::format::cache_size_error;
use self::format::decode_models;
use self::format::select_cache_entry;
use self::format::write_basis_from_entry;
use chrono::Utc;
use codex_file_system::AtomicWriteLock;
use codex_file_system::try_acquire_atomic_write_lock;
use codex_file_system::write_bytes_atomically;
use codex_protocol::openai_models::ModelInfo;
use serde::Serialize;
use std::fmt;
use std::io;
use std::io::ErrorKind;
use std::io::Read;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;
use tokio::sync::Semaphore;
use tokio::sync::SemaphorePermit;
use tracing::error;
use tracing::info;

/// Resolves the complete provider/auth/account identity used by the disk cache.
///
/// The resolver is evaluated for every cache operation so an account or
/// workspace switch cannot keep using the identity captured at construction.
pub type ModelsCacheIdentity = Arc<dyn Fn() -> String + Send + Sync>;

#[derive(Debug)]
pub(crate) enum CacheWriteOutcome {
    Written(PendingCacheWrite),
    RevisionConflict,
    IdentityChanged,
    IoFailure,
}

/// Manages loading and saving of models cache to disk.
pub(crate) struct ModelsCacheManager {
    cache_path: PathBuf,
    cache_ttl: Duration,
    cache_identity: ModelsCacheIdentity,
    io_permit: Semaphore,
    read_permit: Arc<Semaphore>,
}

/// A validated entry (when eligible) and write basis from one atomic disk snapshot.
/// Without remaining freshness, the entry is only a private revalidation candidate.
pub(crate) struct ModelsCacheSnapshot {
    pub(crate) cache: Option<ModelsCache>,
    pub(crate) remaining_freshness: Option<Duration>,
    pub(crate) write_basis: Option<CacheWriteBasis>,
}

pub(crate) const TTL_RENEWAL_FAILED: &str = "failed to renew cache TTL after conditional refresh";

/// A cache write whose revision was already validated under the cross-process
/// lock. Its blocking job owns that lock and the validated snapshot, so it
/// finishes whether or not anyone waits for it.
#[derive(Debug)]
pub(crate) struct PendingCacheWrite(tokio::task::JoinHandle<io::Result<()>>);

impl PendingCacheWrite {
    /// Wait for the write. A cancelled wait may be repeated; a completed one
    /// must not be.
    pub(crate) async fn finish(&mut self) -> io::Result<()> {
        (&mut self.0).await.map_err(|err| {
            // The job logs its own write errors; a panicked or never-started
            // job has no other report.
            let message = format!("models cache write task failed: {err}");
            error!("{message}");
            io::Error::other(message)
        })?
    }
}

impl fmt::Debug for ModelsCacheManager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ModelsCacheManager")
            .field("cache_path", &self.cache_path)
            .field("cache_ttl", &self.cache_ttl)
            .field("cache_identity", &"<redacted resolver>")
            .finish()
    }
}

impl ModelsCacheManager {
    /// Create a new cache manager with the given path and TTL.
    pub(crate) fn new(
        cache_path: PathBuf,
        cache_ttl: Duration,
        cache_identity: ModelsCacheIdentity,
    ) -> Self {
        Self {
            cache_path,
            cache_ttl,
            cache_identity,
            io_permit: Semaphore::new(/*permits*/ 1),
            read_permit: Arc::new(Semaphore::new(/*permits*/ 1)),
        }
    }

    pub(crate) fn current_identity(&self) -> String {
        (self.cache_identity)()
    }

    pub(crate) fn ttl(&self) -> Duration {
        self.cache_ttl
    }

    pub(crate) fn identity_is_current(&self, expected_identity: &str) -> bool {
        self.current_identity() == expected_identity
    }

    async fn acquire_io_permit(&self) -> io::Result<SemaphorePermit<'_>> {
        self.io_permit
            .acquire()
            .await
            .map_err(|_| io::Error::other("models cache I/O gate closed"))
    }

    async fn acquire_file_lock(&self) -> io::Result<AtomicWriteLock> {
        let cache_path = self.cache_path.clone();
        // Persistence is optional: never leave a blocking worker waiting for
        // another process to release this cache's transaction lock.
        tokio::task::spawn_blocking(move || {
            try_acquire_atomic_write_lock(&cache_path)?.ok_or_else(|| {
                io::Error::new(ErrorKind::WouldBlock, "models cache transaction is busy")
            })
        })
        .await
        .map_err(|err| io::Error::other(format!("models cache lock task failed: {err}")))?
    }

    /// Read a consistent snapshot without contending for publication ownership.
    /// An expired catalog is returned only for revalidation and never marked fresh.
    pub(crate) async fn load_snapshot_for_identity(
        &self,
        expected_version: &str,
        expected_identity: &str,
    ) -> io::Result<Option<ModelsCacheSnapshot>> {
        if !self.identity_is_current(expected_identity) {
            info!(
                cache_path = %self.cache_path.display(),
                mismatch_category = "provider_cache_identity",
                "models cache: skipped load after identity changed"
            );
            return Ok(None);
        }
        let version = expected_version.to_owned();
        let identity = expected_identity.to_owned();
        let ttl = self.cache_ttl;
        let (mut snapshot, fresh_until) = self
            .read_and_inspect(move |path, contents| {
                evaluate_snapshot(path, contents.as_deref(), &version, &identity, ttl)
            })
            .await?;
        snapshot.remaining_freshness =
            fresh_until
                .and_then(|deadline| deadline.checked_duration_since(Instant::now()))
                .filter(|remaining| !remaining.is_zero());
        Ok(self
            .identity_is_current(expected_identity)
            .then_some(snapshot))
    }

    async fn read_and_inspect<T: Send + 'static>(
        &self,
        inspect: impl FnOnce(&std::path::Path, Option<Vec<u8>>) -> T + Send + 'static,
    ) -> io::Result<T> {
        let permit = Arc::clone(&self.read_permit)
            .acquire_owned()
            .await
            .map_err(|_| io::Error::other("models cache read gate closed"))?;
        let path = self.cache_path.clone();
        // Keep the permit with the blocking job, including if its waiter is
        // cancelled. Do not accumulate detached parsers on the async executor.
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let file = match std::fs::File::open(&path) {
                Ok(file) => file,
                Err(err) if err.kind() == ErrorKind::NotFound => return Ok(inspect(&path, None)),
                Err(err) => return Err(err),
            };
            if file.metadata()?.len() > MAX_CACHE_BYTES as u64 {
                return Err(cache_size_error());
            }
            // Bound the read itself: the same file can grow after the metadata check.
            let mut contents = Vec::new();
            file.take(MAX_CACHE_BYTES as u64 + 1)
                .read_to_end(&mut contents)?;
            if contents.len() > MAX_CACHE_BYTES {
                return Err(cache_size_error());
            }
            Ok(inspect(&path, Some(contents)))
        })
        .await
        .map_err(|err| io::Error::other(format!("models cache read task failed: {err}")))?
    }

    /// Validates the write against `expected_basis` under the cross-process
    /// lock before returning. `Written` means that validation passed and the
    /// returned job owns the write; every other outcome started no write.
    pub(crate) async fn persist_cache_for_identity_outcome(
        &self,
        models: &[ModelInfo],
        etag: Option<String>,
        client_version: String,
        expected_identity: &str,
        expected_basis: &CacheWriteBasis,
    ) -> CacheWriteOutcome {
        let _permit = match self.acquire_io_permit().await {
            Ok(permit) => permit,
            Err(err) => {
                error!("failed to acquire models cache I/O gate: {err}");
                return CacheWriteOutcome::IoFailure;
            }
        };
        let _file_lock = match self.acquire_file_lock().await {
            Ok(lock) => lock,
            Err(err) => {
                error!("failed to acquire models cache file lock: {err}");
                return CacheWriteOutcome::IoFailure;
            }
        };
        let current_identity = self.current_identity();
        if current_identity != expected_identity {
            info!(
                cache_path = %self.cache_path.display(),
                mismatch_category = "provider_cache_identity",
                "models cache: skipped write after identity changed"
            );
            return CacheWriteOutcome::IdentityChanged;
        }
        let contents = match self.read_contents().await {
            Ok(contents) => contents,
            Err(err) => {
                error!("failed to read models cache before write: {err}");
                return CacheWriteOutcome::IoFailure;
            }
        };
        let entry = contents
            .as_deref()
            .and_then(|contents| select_cache_entry(contents, &client_version, expected_identity));
        if !expected_basis.matches(entry.as_ref(), &client_version, expected_identity) {
            info!(
                cache_path = %self.cache_path.display(),
                "models cache: skipped stale cross-process write"
            );
            return CacheWriteOutcome::RevisionConflict;
        }
        let update = CachePublication::Catalog {
            fetched_at: Utc::now(),
            client_version,
            identity: current_identity,
            cache: ModelsCache {
                etag,
                models: models.to_vec(),
            },
        };
        if !self.identity_is_current(expected_identity) {
            info!(
                cache_path = %self.cache_path.display(),
                mismatch_category = "provider_cache_identity",
                "models cache: skipped write after identity changed under file lock"
            );
            return CacheWriteOutcome::IdentityChanged;
        }
        let write = self.start_save(
            update,
            contents,
            _file_lock,
            "failed to write models cache",
        );
        CacheWriteOutcome::Written(write)
    }

    /// Runs every renewal check under the cross-process lock before returning.
    /// `Ok(Some(_))` is the validated rewrite, owned by its job; `Ok(None)`
    /// means the entry is young enough that nothing is written.
    pub(crate) async fn renew_cache_ttl_for_identity_if_unchanged(
        &self,
        expected_version: &str,
        expected_etag: &str,
        expected_identity: &str,
        expected_basis: &CacheWriteBasis,
    ) -> io::Result<Option<PendingCacheWrite>> {
        let _permit = self.acquire_io_permit().await?;
        let _file_lock = self.acquire_file_lock().await?;
        if !self.identity_is_current(expected_identity) {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "cache identity changed before TTL renewal",
            ));
        }
        let snapshot = self
            .read_contents()
            .await?
            .ok_or_else(cache_identity_missing)?;
        let entry = select_cache_entry(&snapshot, expected_version, expected_identity)
            .ok_or_else(cache_identity_missing)?;
        if !expected_basis.matches(Some(&entry), expected_version, expected_identity) {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "cache revision changed before TTL renewal",
            ));
        }
        let header = entry.header?;
        // The ETag alone is not evidence that a matching cached body was usable.
        if !expected_basis.catalog_validated {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "cache entry was not validated for TTL renewal",
            ));
        }
        if header.etag.as_deref() != Some(expected_etag) {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "cache belongs to a different client, provider/auth scope, or ETag identity",
            ));
        }
        // Model responses revalidate the ETag on every request. Rewriting the whole
        // cache for each would cost a durable write per response without extending
        // its useful life, so renew only once more than half the TTL has elapsed.
        if header.age().is_some_and(|age| age < self.cache_ttl / 2) {
            return Ok(None);
        }
        let DiskRevision::Entry(fields) = &expected_basis.disk_revision else {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "cache entry cannot be renewed",
            ));
        };
        if !self.identity_is_current(expected_identity) {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "cache identity changed during TTL renewal",
            ));
        }
        Ok(Some(self.start_save(
            CachePublication::Renewed {
                fields: Arc::clone(fields),
                client_version: expected_version.to_owned(),
                identity: expected_identity.to_owned(),
                fetched_at: Utc::now(),
            },
            Some(snapshot),
            _file_lock,
            TTL_RENEWAL_FAILED,
        )))
    }

    async fn read_contents(&self) -> io::Result<Option<Vec<u8>>> {
        self.read_and_inspect(|_, contents| contents).await
    }

    /// Starts the merge and atomic write. The job reports its own failure with
    /// `failure`, because the caller that validated it may no longer be waiting.
    fn start_save(
        &self,
        update: CachePublication,
        contents: Option<Vec<u8>>,
        file_lock: AtomicWriteLock,
        failure: &'static str,
    ) -> PendingCacheWrite {
        // Merge under the cross-process lock. The guard and retention match the
        // provider/account, client version and schema, not the whole file.
        let cache_path = self.cache_path.clone();
        let write = move || -> io::Result<()> {
            // Ownership of the lock moves into the worker before its first wait.
            let _file_lock = file_lock;
            // Reuse the exact snapshot checked under this same lock. Moving it
            // with the lock keeps the writer protected even if its waiter is cancelled.
            let json = update.merge(contents.as_deref())?;
            write_bytes_atomically(&cache_path, &json)
        };
        PendingCacheWrite(tokio::task::spawn_blocking(move || {
            let written = write();
            if let Err(err) = &written {
                error!("{failure}: {err}");
            }
            written
        }))
    }
}

fn evaluate_snapshot(
    path: &std::path::Path,
    contents: Option<&[u8]>,
    expected_version: &str,
    expected_identity: &str,
    ttl: Duration,
) -> (ModelsCacheSnapshot, Option<Instant>) {
    let entry = contents
        .and_then(|contents| select_cache_entry(contents, expected_version, expected_identity));
    let mut snapshot = ModelsCacheSnapshot {
        cache: None,
        remaining_freshness: None,
        write_basis: Some(write_basis_from_entry(
            entry.as_ref(),
            expected_version,
            expected_identity,
        )),
    };
    let mut fresh_until = None;
    if let Some(entry) = entry {
        let log_unusable = |err: &io::Error| {
            error!(cache_path = %path.display(), %err, "models cache: ignored unreadable entry");
        };
        // An unreadable catalog can neither be published nor supply an ETag,
        // but a network refresh may heal it using this same observation.
        match entry.header {
            Ok(header) => {
                let observed_at = Instant::now();
                if let Some(age) = header.age() {
                    match decode_models(&entry.fields) {
                        Ok(models) => {
                            fresh_until = remaining_freshness(age, ttl)
                                .and_then(|remaining| observed_at.checked_add(remaining))
                                .filter(|deadline| Instant::now() < *deadline);
                            if let Some(basis) = snapshot.write_basis.as_mut() {
                                basis.catalog_validated = true;
                            }
                            snapshot.cache = Some(ModelsCache {
                                etag: header.etag,
                                models,
                            });
                        }
                        Err(err) => log_unusable(&err),
                    }
                }
                info!(
                    cache_path = %path.display(),
                    expected_version,
                    fetched_at = ?header.fetched_at,
                    fresh = fresh_until.is_some(),
                    eligible = snapshot.cache.is_some(),
                    "models cache: evaluated cache snapshot"
                );
            }
            Err(err) => log_unusable(&err),
        }
    }
    (snapshot, fresh_until)
}

/// Endpoint rows and validator, without any local presentation metadata.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct ModelsCache {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) etag: Option<String>,
    pub(crate) models: Vec<ModelInfo>,
}

fn remaining_freshness(age: Duration, ttl: Duration) -> Option<Duration> {
    if ttl.is_zero() {
        return None;
    }
    ttl.checked_sub(age)
        .filter(|remaining| !remaining.is_zero())
}

fn cache_identity_missing() -> io::Error {
    io::Error::new(ErrorKind::NotFound, "cache identity not found")
}
