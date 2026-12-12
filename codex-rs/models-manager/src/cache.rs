use chrono::DateTime;
use chrono::Utc;
use codex_file_system::AtomicWriteLock;
use codex_file_system::try_acquire_atomic_write_lock;
use codex_file_system::write_bytes_atomically;
use codex_protocol::openai_models::ModelInfo;
use serde::Deserialize;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde::de::MapAccess;
use serde::de::Visitor;
use serde_json::value::RawValue;
use std::collections::BTreeMap;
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

use crate::manager::ModelsCacheIdentity;
use crate::manager::validate_catalog_capabilities;

const MAX_CACHED_SCOPES: usize = 8;
// Each scoped remote listing is bounded to 32 MiB by ModelsClient.
const MAX_CACHE_BYTES: usize = MAX_CACHED_SCOPES * 32 * 1024 * 1024;
// Keep the envelope's schema key to fence publications by cache format across
// processes. Older rows lost Ultra preferences, access metadata and retirement
// dates; their validators must not renew a partial catalog on a 304.
const CACHE_SCHEMA_VERSION: u32 = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CacheWriteOutcome {
    Written,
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
            error!("models cache write task failed: {err}");
            io::Error::other(format!("models cache write task failed: {err}"))
        })?
    }
}

#[derive(Clone)]
pub(crate) struct CacheWriteBasis {
    disk_revision: DiskRevision,
    client_version: String,
    provider_cache_identity: String,
    catalog_validated: bool,
}

impl CacheWriteBasis {
    fn matches(
        &self,
        entry: Option<&CacheEntry<'_>>,
        expected_version: &str,
        expected_identity: &str,
    ) -> bool {
        self.client_version == expected_version
            && self.provider_cache_identity == expected_identity
            && match (&self.disk_revision, entry) {
                (DiskRevision::Missing, None) => true,
                (
                    DiskRevision::Entry(expected),
                    Some(CacheEntry {
                        fields: actual,
                        header: Ok(_),
                        ..
                    }),
                ) => {
                    expected.len() == actual.len()
                        && expected.iter().zip(actual).all(
                            |((key, value), (other_key, other_value))| {
                                key == other_key && value.get() == other_value.get()
                            },
                        )
                }
                (DiskRevision::Opaque(expected), Some(entry)) if entry.header.is_err() => {
                    expected.as_slice() == entry.contents
                }
                _ => false,
            }
    }
}

#[derive(Clone)]
enum DiskRevision {
    Missing,
    // Compare the full selected entry, excluding the outer sibling list. A
    // revision or ETag alone is not a complete comparison, and moving an
    // unchanged current entry into "previous" is not a conflicting write.
    Entry(Arc<OwnedRawFields>),
    Opaque(Arc<Vec<u8>>),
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
    ) -> (CacheWriteOutcome, Option<PendingCacheWrite>) {
        let _permit = match self.acquire_io_permit().await {
            Ok(permit) => permit,
            Err(err) => {
                error!("failed to acquire models cache I/O gate: {err}");
                return (CacheWriteOutcome::IoFailure, None);
            }
        };
        let _file_lock = match self.acquire_file_lock().await {
            Ok(lock) => lock,
            Err(err) => {
                error!("failed to acquire models cache file lock: {err}");
                return (CacheWriteOutcome::IoFailure, None);
            }
        };
        let current_identity = self.current_identity();
        if current_identity != expected_identity {
            info!(
                cache_path = %self.cache_path.display(),
                mismatch_category = "provider_cache_identity",
                "models cache: skipped write after identity changed"
            );
            return (CacheWriteOutcome::IdentityChanged, None);
        }
        let contents = match self.read_contents().await {
            Ok(contents) => contents,
            Err(err) => {
                error!("failed to read models cache before write: {err}");
                return (CacheWriteOutcome::IoFailure, None);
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
            return (CacheWriteOutcome::RevisionConflict, None);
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
            return (CacheWriteOutcome::IdentityChanged, None);
        }
        let write = self.start_save(
            update,
            contents,
            _file_lock,
            "failed to write models cache",
        );
        (CacheWriteOutcome::Written, Some(write))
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
            .ok_or_else(|| io::Error::new(ErrorKind::NotFound, "cache identity not found"))?;
        let entry = select_cache_entry(&snapshot, expected_version, expected_identity)
            .ok_or_else(|| io::Error::new(ErrorKind::NotFound, "cache identity not found"))?;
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
            "failed to renew cache TTL after conditional refresh",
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
            let existing = contents
                .as_deref()
                .and_then(|contents| CacheFileIndex::parse(contents).ok());
            let (version, identity) = update.scope();
            let mut last_revision = 0;
            let mut retained_top = None;
            let mut retained_previous = Vec::new();
            if let Some(existing) = &existing {
                // A readable revision participates in anti-ABA allocation even
                // when the corresponding catalog was written by a newer binary.
                let key = CacheEntryKey::from_top(&existing.top);
                last_revision = key.revision().unwrap_or(0);
                if key.should_retain(version, identity) {
                    // Retain raw field values without nesting the outer previous list.
                    retained_top =
                        Some(serde_json::value::to_raw_value(&existing.top).map_err(invalid_json)?);
                }
                for previous in existing.previous() {
                    let Some(key) = CacheEntryKey::parse(previous) else {
                        continue;
                    };
                    last_revision = last_revision.max(key.revision().unwrap_or(0));
                    if key.should_retain(version, identity) {
                        retained_previous.push(previous);
                    }
                }
            }
            // Never reuse a numeric revision that an older writer may be
            // comparing. Exhaustion is a failed optional write, not a wrap.
            let revision = last_revision.checked_add(1).ok_or_else(|| {
                io::Error::new(ErrorKind::InvalidData, "models cache revision exhausted")
            })?;
            let previous = retained_top
                .as_deref()
                .into_iter()
                .chain(retained_previous)
                .take(MAX_CACHED_SCOPES - 1)
                .collect();
            let json = update.serialize(revision, previous)?;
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

/// Typed metadata for the selected entry only, without decoding its model list.
struct ModelsCacheHeader {
    fetched_at: DateTime<Utc>,
    etag: Option<String>,
}

impl ModelsCacheHeader {
    fn parse(fields: &RawFields<'_>, duplicate_header: bool) -> io::Result<Self> {
        if duplicate_header {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "duplicate models cache entry field",
            ));
        }
        // Decode the revision to reject malformed metadata, even though the
        // mutation guard compares the selected raw fields.
        let _: u64 = required_cache_field(fields, "revision")?;
        Ok(Self {
            fetched_at: required_cache_field(fields, "fetched_at")?,
            etag: optional_cache_field(fields, "etag")?,
        })
    }

    /// Time since the entry was fetched; `None` for a future timestamp.
    fn age(&self) -> Option<Duration> {
        Utc::now()
            .signed_duration_since(self.fetched_at)
            .to_std()
            .ok()
    }
}

fn remaining_freshness(age: Duration, ttl: Duration) -> Option<Duration> {
    if ttl.is_zero() {
        return None;
    }
    ttl.checked_sub(age)
        .filter(|remaining| !remaining.is_zero())
}

type RawFields<'a> = BTreeMap<String, &'a RawValue>;
type OwnedRawFields = BTreeMap<String, Box<RawValue>>;

// Parse each raw value once while detecting duplicate known fields; unknown
// extensions remain opaque raw values for exact comparison and preservation.
struct IndexedFields<'a> {
    fields: RawFields<'a>,
    duplicate_header: bool,
}

impl<'de> Deserialize<'de> for IndexedFields<'de> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct FieldsVisitor;

        impl<'de> Visitor<'de> for FieldsVisitor {
            type Value = IndexedFields<'de>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a models cache object")
            }

            fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
                let mut fields = RawFields::new();
                let mut duplicate_header = false;
                while let Some((key, value)) = map.next_entry::<String, &'de RawValue>()? {
                    let known = matches!(
                        key.as_str(),
                        "revision"
                            | "fetched_at"
                            | "etag"
                            | "effort_updates_schema"
                            | "client_version"
                            | "provider_cache_identity"
                            | "models"
                    );
                    if fields.insert(key, value).is_some() && known {
                        duplicate_header = true;
                    }
                }
                Ok(IndexedFields {
                    fields,
                    duplicate_header,
                })
            }
        }

        deserializer.deserialize_map(FieldsVisitor)
    }
}

/// The flat envelope has the newest entry at the top. Keep the previous list
/// raw: a lookup of that top entry does not need to parse the sibling index.
struct CacheFileIndex<'a> {
    top: RawFields<'a>,
    duplicate_header: bool,
    previous: Option<&'a RawValue>,
}

impl<'a> CacheFileIndex<'a> {
    fn parse(contents: &'a [u8]) -> io::Result<Self> {
        let IndexedFields {
            mut fields,
            duplicate_header,
        } = serde_json::from_slice(contents).map_err(invalid_json)?;
        let previous = fields.remove("previous");
        Ok(Self {
            top: fields,
            duplicate_header,
            previous,
        })
    }

    fn previous(&self) -> Vec<&'a RawValue> {
        self.previous
            .and_then(|previous| serde_json::from_str(previous.get()).ok())
            .unwrap_or_default()
    }
}

#[derive(Deserialize)]
struct CacheEntryKey<'a> {
    #[serde(borrow)]
    provider_cache_identity: Option<&'a RawValue>,
    #[serde(borrow)]
    client_version: Option<&'a RawValue>,
    #[serde(borrow)]
    revision: Option<&'a RawValue>,
    #[serde(borrow)]
    effort_updates_schema: Option<&'a RawValue>,
}

impl<'a> CacheEntryKey<'a> {
    fn from_top(top: &RawFields<'a>) -> Self {
        Self {
            provider_cache_identity: top.get("provider_cache_identity").copied(),
            client_version: top.get("client_version").copied(),
            revision: top.get("revision").copied(),
            effort_updates_schema: top.get("effort_updates_schema").copied(),
        }
    }

    fn parse(raw: &'a RawValue) -> Option<Self> {
        if !raw.get().trim_ascii_start().starts_with('{') {
            return None;
        }
        serde_json::from_str(raw.get()).ok()
    }

    fn provider_cache_identity(&self) -> Option<String> {
        serde_json::from_str(self.provider_cache_identity?.get()).ok()
    }

    fn client_version(&self) -> Option<String> {
        serde_json::from_str(self.client_version?.get()).ok()
    }

    fn revision(&self) -> Option<u64> {
        serde_json::from_str(self.revision?.get()).ok()
    }

    fn effort_updates_schema(&self) -> Option<u32> {
        serde_json::from_str(self.effort_updates_schema?.get()).ok()
    }

    fn matches(&self, expected_version: &str, expected_identity: &str) -> bool {
        self.provider_cache_identity().as_deref() == Some(expected_identity)
            && self.client_version().as_deref() == Some(expected_version)
            && self.effort_updates_schema() == Some(CACHE_SCHEMA_VERSION)
    }

    fn should_retain(&self, version: &str, identity: &str) -> bool {
        // Do not carry legacy catalogs or synthesized metadata into a new
        // publication. Preserve future versions opaquely for their own writers.
        self.provider_cache_identity()
            .is_some_and(|other_identity| match self.effort_updates_schema() {
                Some(schema) if schema > CACHE_SCHEMA_VERSION => true,
                Some(CACHE_SCHEMA_VERSION) => {
                    other_identity != identity || self.client_version().as_deref() != Some(version)
                }
                _ => false,
            })
    }
}

enum CachePublication {
    Catalog {
        client_version: String,
        identity: String,
        fetched_at: DateTime<Utc>,
        cache: ModelsCache,
    },
    Renewed {
        fields: Arc<OwnedRawFields>,
        client_version: String,
        identity: String,
        fetched_at: DateTime<Utc>,
    },
}

impl CachePublication {
    fn scope(&self) -> (&str, &str) {
        match self {
            Self::Catalog {
                client_version,
                identity,
                ..
            }
            | Self::Renewed {
                client_version,
                identity,
                ..
            } => (client_version, identity),
        }
    }

    fn serialize(self, revision: u64, previous: Vec<&RawValue>) -> io::Result<Vec<u8>> {
        match self {
            Self::Catalog {
                client_version,
                identity,
                fetched_at,
                cache,
            } => {
                #[derive(Serialize)]
                struct Catalog {
                    effort_updates_schema: u32,
                    revision: u64,
                    fetched_at: DateTime<Utc>,
                    client_version: String,
                    provider_cache_identity: String,
                    #[serde(flatten)]
                    cache: ModelsCache,
                }

                let current = Catalog {
                    effort_updates_schema: CACHE_SCHEMA_VERSION,
                    revision,
                    fetched_at,
                    client_version,
                    provider_cache_identity: identity,
                    cache,
                };
                serialize_cache_file(&ModelsCacheFile { current, previous })
            }
            Self::Renewed {
                fields, fetched_at, ..
            } => {
                // Keep the validated model payload and unknown extensions raw.
                let fetched_at = serde_json::value::to_raw_value(&fetched_at).map_err(invalid_json)?;
                let revision = serde_json::value::to_raw_value(&revision).map_err(invalid_json)?;
                let mut current: BTreeMap<_, _> = fields
                    .iter()
                    .map(|(key, value)| (key.as_str(), value.as_ref()))
                    .collect();
                current.insert("fetched_at", fetched_at.as_ref());
                current.insert("revision", revision.as_ref());
                serialize_cache_file(&ModelsCacheFile { current, previous })
            }
        }
    }
}

fn cache_size_error() -> io::Error {
    io::Error::new(
        ErrorKind::InvalidData,
        format!("models cache exceeds {MAX_CACHE_BYTES} bytes"),
    )
}

fn serialize_cache_file(value: &impl Serialize) -> io::Result<Vec<u8>> {
    #[derive(Default)]
    struct CacheBytes(Vec<u8>);

    impl io::Write for CacheBytes {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if bytes.len() > MAX_CACHE_BYTES - self.0.len() {
                return Err(cache_size_error());
            }
            self.0.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let mut bytes = CacheBytes::default();
    serde_json::to_writer(&mut bytes, value).map_err(invalid_json)?;
    Ok(bytes.0)
}

// Keep the latest entry at the top with a bounded list of recently used scopes.
#[derive(Serialize)]
struct ModelsCacheFile<'a, T> {
    #[serde(flatten)]
    current: T,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    previous: Vec<&'a RawValue>,
}

struct CacheEntry<'a> {
    contents: &'a [u8],
    fields: RawFields<'a>,
    header: io::Result<ModelsCacheHeader>,
}

/// Select only the requested scope from a single owned file snapshot.
fn select_cache_entry<'a>(
    contents: &'a [u8],
    expected_version: &str,
    expected_identity: &str,
) -> Option<CacheEntry<'a>> {
    let index = match CacheFileIndex::parse(contents) {
        Ok(index) => index,
        Err(error) => {
            // An unreadable file is an opaque basis: a fetch may replace it,
            // but only if its contents haven't changed in the meantime.
            return Some(CacheEntry {
                contents,
                fields: RawFields::new(),
                header: Err(error),
            });
        }
    };
    // Select only the current format, searching in publication order.
    let top_key = CacheEntryKey::from_top(&index.top);
    let (contents, indexed) = if top_key.matches(expected_version, expected_identity) {
        (
            contents,
            Ok(IndexedFields {
                fields: index.top,
                duplicate_header: index.duplicate_header,
            }),
        )
    } else {
        let raw = index.previous().into_iter().find(|raw| {
            CacheEntryKey::parse(raw)
                .is_some_and(|key| key.matches(expected_version, expected_identity))
        })?;
        let contents = raw.get().as_bytes();
        (contents, serde_json::from_slice(contents).map_err(invalid_json))
    };
    let (fields, header) = match indexed {
        Ok(entry) => {
            let header = ModelsCacheHeader::parse(&entry.fields, entry.duplicate_header);
            (entry.fields, header)
        }
        Err(err) => (RawFields::new(), Err(err)),
    };
    Some(CacheEntry {
        contents,
        fields,
        header,
    })
}

fn write_basis_from_entry(
    entry: Option<&CacheEntry<'_>>,
    expected_version: &str,
    expected_identity: &str,
) -> CacheWriteBasis {
    let disk_revision = match entry {
        Some(CacheEntry {
            fields,
            header: Ok(_),
            ..
        }) => DiskRevision::Entry(Arc::new(
            fields
                .iter()
                .map(|(key, value)| (key.clone(), (*value).to_owned()))
                .collect(),
        )),
        Some(entry) => DiskRevision::Opaque(Arc::new(entry.contents.to_vec())),
        None => DiskRevision::Missing,
    };
    CacheWriteBasis {
        disk_revision,
        client_version: expected_version.to_owned(),
        provider_cache_identity: expected_identity.to_owned(),
        catalog_validated: false,
    }
}

fn invalid_json(err: serde_json::Error) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, err.to_string())
}

fn optional_cache_field<T: DeserializeOwned>(
    fields: &RawFields<'_>,
    name: &str,
) -> io::Result<Option<T>> {
    match fields.get(name) {
        Some(raw) => serde_json::from_str(raw.get()).map_err(invalid_json),
        None => Ok(None),
    }
}

fn required_cache_field<T: DeserializeOwned>(fields: &RawFields<'_>, name: &str) -> io::Result<T> {
    let raw = fields.get(name).ok_or_else(|| {
        io::Error::new(ErrorKind::InvalidData, format!("missing models cache field {name}"))
    })?;
    serde_json::from_str(raw.get()).map_err(invalid_json)
}

fn decode_models(fields: &RawFields<'_>) -> io::Result<Vec<ModelInfo>> {
    let models: Vec<ModelInfo> = required_cache_field(fields, "models")?;
    validate_catalog_capabilities(&models)
        .map_err(|err| io::Error::new(ErrorKind::InvalidData, err))?;
    Ok(models)
}
