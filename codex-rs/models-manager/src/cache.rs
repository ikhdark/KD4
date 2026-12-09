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
use std::collections::HashSet;
use std::fmt;
use std::io;
use std::io::ErrorKind;
use std::io::Read;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;
use tokio::fs;
use tokio::sync::Semaphore;
use tokio::sync::SemaphorePermit;
use tracing::error;
use tracing::info;

use crate::manager::ModelsCacheIdentity;
use crate::manager::validate_catalog_capabilities;

const MAX_CACHED_SCOPES: usize = 8;
// Each scoped remote listing is bounded to 32 MiB by ModelsClient.
const MAX_CACHE_BYTES: usize = MAX_CACHED_SCOPES * 32 * 1024 * 1024;
// Keep the historical effort_updates_schema field name. Writers predating
// schema 2 discarded supports_reasoning_effort_updates.
const SLUG_PROVENANCE_CACHE_SCHEMA: u32 = 2;
const ROW_PROVENANCE_CACHE_SCHEMA: u32 = 3;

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
pub(crate) struct ModelsCacheSnapshot {
    pub(crate) cache: Option<ModelsCache>,
    pub(crate) remaining_freshness: Option<Duration>,
    pub(crate) write_basis: Option<CacheWriteBasis>,
    file_was_missing: bool,
}

impl ModelsCacheSnapshot {
    pub(crate) fn file_was_missing(&self) -> bool {
        self.file_was_missing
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
    // legacy/imported revision may be reused even with the same ETag, and moving
    // an unchanged current entry into "previous" is not a conflicting write.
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
        allow_expired: bool,
    ) -> io::Result<Option<ModelsCacheSnapshot>> {
        self.load_snapshot(
            expected_version,
            expected_identity,
            allow_expired,
            /*capture_write_basis*/ true,
        )
        .await
    }

    pub(crate) async fn load_fresh_for_identity(
        &self,
        expected_version: &str,
        expected_identity: &str,
    ) -> io::Result<Option<ModelsCacheSnapshot>> {
        self.load_snapshot(
            expected_version,
            expected_identity,
            /*allow_expired*/ false,
            /*capture_write_basis*/ false,
        )
        .await
    }

    async fn load_snapshot(
        &self,
        expected_version: &str,
        expected_identity: &str,
        allow_expired: bool,
        capture_write_basis: bool,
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
                evaluate_snapshot(
                    path,
                    contents.as_deref(),
                    &version,
                    &identity,
                    ttl,
                    allow_expired,
                    capture_write_basis,
                )
            })
            .await?;
        snapshot.remaining_freshness =
            fresh_until
                .and_then(|deadline| deadline.checked_duration_since(Instant::now()))
                .filter(|remaining| !remaining.is_zero());
        if !allow_expired && snapshot.remaining_freshness.is_none() {
            snapshot.cache = None;
        }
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

    /// Recheck an observed absence cheaply. Metadata for an existing file is
    /// not used as a publication identity; callers must inspect a present file.
    pub(crate) async fn cache_file_still_missing(&self, expected_identity: &str) -> bool {
        self.identity_is_current(expected_identity)
            && fs::metadata(&self.cache_path)
                .await
                .is_err_and(|err| err.kind() == ErrorKind::NotFound)
            && self.identity_is_current(expected_identity)
    }

    pub(crate) async fn write_basis_for_identity(
        &self,
        expected_version: &str,
        expected_identity: &str,
    ) -> io::Result<CacheWriteBasis> {
        if !self.identity_is_current(expected_identity) {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "cache identity changed before write basis capture",
            ));
        }
        let version = expected_version.to_owned();
        let identity = expected_identity.to_owned();
        let basis = self
            .read_and_inspect(move |_, contents| {
                write_basis_from_snapshot(contents.as_deref(), &version, &identity)
            })
            .await?;
        if !self.identity_is_current(expected_identity) {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "cache identity changed during write basis capture",
            ));
        }
        Ok(basis)
    }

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
        let cache = ModelsCache {
            effort_updates_schema: Some(ROW_PROVENANCE_CACHE_SCHEMA),
            revision: None,
            fetched_at: Utc::now(),
            etag,
            client_version: Some(client_version),
            provider_cache_identity: Some(current_identity),
            models: models.to_vec(),
            row_provenance: Some(ModelRowProvenance::from_models(models)),
            fallback_metadata_slugs: Vec::new(),
            default_instruction_slugs: Vec::new(),
        };
        if !self.identity_is_current(expected_identity) {
            info!(
                cache_path = %self.cache_path.display(),
                mismatch_category = "provider_cache_identity",
                "models cache: skipped write after identity changed under file lock"
            );
            return CacheWriteOutcome::IdentityChanged;
        }
        if let Err(err) = self
            .save_internal(CachePublication::Catalog(cache), contents, _file_lock)
            .await
        {
            error!("failed to write models cache: {err}");
            return CacheWriteOutcome::IoFailure;
        }
        CacheWriteOutcome::Written
    }

    pub(crate) async fn renew_cache_ttl_for_identity_if_unchanged(
        &self,
        expected_version: &str,
        expected_etag: &str,
        expected_identity: &str,
        expected_basis: &CacheWriteBasis,
    ) -> io::Result<()> {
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
        let schema = header.effort_updates_schema.ok_or_else(|| {
            io::Error::new(ErrorKind::InvalidData, "cache entry has no schema")
        })?;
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
            return Ok(());
        }
        // A validated candidate with the exact same entry does not need to
        // deserialize its model payload again. A metadata-only basis does.
        if !expected_basis.catalog_validated {
            decode_cache(&entry.fields)?;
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
        self.save_internal(
            CachePublication::Renewed {
                fields: Arc::clone(fields),
                client_version: expected_version.to_owned(),
                identity: expected_identity.to_owned(),
                schema,
                fetched_at: Utc::now(),
            },
            Some(snapshot),
            _file_lock,
        )
        .await
    }

    async fn read_contents(&self) -> io::Result<Option<Vec<u8>>> {
        self.read_and_inspect(|_, contents| contents).await
    }

    async fn save_internal(
        &self,
        update: CachePublication,
        contents: Option<Vec<u8>>,
        file_lock: AtomicWriteLock,
    ) -> io::Result<()> {
        // Merge under the cross-process lock. The guard and retention match the
        // provider/account, client version and schema, not the whole file.
        let cache_path = self.cache_path.clone();
        tokio::task::spawn_blocking(move || {
            // Ownership of the lock moves into the worker before its first wait.
            let _file_lock = file_lock;
            // Reuse the exact snapshot checked under this same lock. Moving it
            // with the lock keeps the writer protected even if its waiter is cancelled.
            let existing = contents
                .as_deref()
                .and_then(|contents| CacheFileIndex::parse(contents).ok());
            let (version, identity, schema) = update.scope();
            let mut last_revision = 0;
            let mut retained_top = None;
            let mut retained_previous = Vec::new();
            if let Some(existing) = &existing {
                // A readable revision participates in anti-ABA allocation even
                // when the corresponding catalog was written by a newer binary.
                let key = CacheEntryKey::from_top(&existing.top);
                last_revision = key.revision().unwrap_or(0);
                if key.belongs_to_other_scope(version, identity, schema) {
                    // The top entry is flat in the legacy format. Retain its
                    // raw field values without nesting the outer previous list.
                    retained_top =
                        Some(serde_json::value::to_raw_value(&existing.top).map_err(invalid_json)?);
                }
                for previous in existing.previous() {
                    let Some(key) = CacheEntryKey::parse(previous) else {
                        continue;
                    };
                    last_revision = last_revision.max(key.revision().unwrap_or(0));
                    if key.belongs_to_other_scope(version, identity, schema) {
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
        })
        .await
        .map_err(|err| io::Error::other(format!("models cache write task failed: {err}")))?
    }

}

fn evaluate_snapshot(
    path: &std::path::Path,
    contents: Option<&[u8]>,
    expected_version: &str,
    expected_identity: &str,
    ttl: Duration,
    allow_expired: bool,
    capture_write_basis: bool,
) -> (ModelsCacheSnapshot, Option<Instant>) {
    let entry = contents
        .and_then(|contents| select_cache_entry(contents, expected_version, expected_identity));
    let mut snapshot = ModelsCacheSnapshot {
        cache: None,
        remaining_freshness: None,
        write_basis: capture_write_basis
            .then(|| write_basis_from_entry(entry.as_ref(), expected_version, expected_identity)),
        file_was_missing: contents.is_none(),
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
                let age = header.age();
                let remaining = age.and_then(|age| remaining_freshness(age, ttl));
                if remaining.is_some() || (allow_expired && age.is_some()) {
                    match decode_cache(&entry.fields) {
                        Ok(cache) => {
                            fresh_until = remaining
                                .and_then(|remaining| observed_at.checked_add(remaining))
                                .filter(|deadline| Instant::now() < *deadline);
                            if let Some(basis) = snapshot.write_basis.as_mut() {
                                basis.catalog_validated = true;
                            }
                            if allow_expired || fresh_until.is_some() {
                                snapshot.cache = Some(cache);
                            }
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

/// Serialized snapshot of models and metadata cached on disk.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ModelsCache {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    effort_updates_schema: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) revision: Option<u64>,
    pub(crate) fetched_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) etag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) client_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) provider_cache_identity: Option<String>,
    pub(crate) models: Vec<ModelInfo>,
    // Index the raw rows, including duplicates. These flags can affect quarantine
    // and are intentionally absent from the public model catalog schema.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    row_provenance: Option<ModelRowProvenance>,
    // Schema 2 used the following slug sets. New publications leave them empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    default_instruction_slugs: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    fallback_metadata_slugs: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ModelRowProvenance {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    default_instruction_rows: Vec<usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    fallback_metadata_rows: Vec<usize>,
}

impl ModelRowProvenance {
    fn from_models(models: &[ModelInfo]) -> Self {
        let mut provenance = Self {
            default_instruction_rows: Vec::new(),
            fallback_metadata_rows: Vec::new(),
        };
        for (index, model) in models.iter().enumerate() {
            if model.uses_default_base_instructions {
                provenance.default_instruction_rows.push(index);
            }
            if model.used_fallback_model_metadata {
                provenance.fallback_metadata_rows.push(index);
            }
        }
        provenance
    }

    fn apply(&self, models: &mut [ModelInfo]) -> io::Result<()> {
        for &index in &self.default_instruction_rows {
            model_at_cache_row(models, index)?.uses_default_base_instructions = true;
        }
        for &index in &self.fallback_metadata_rows {
            model_at_cache_row(models, index)?.used_fallback_model_metadata = true;
        }
        Ok(())
    }
}

fn model_at_cache_row(models: &mut [ModelInfo], index: usize) -> io::Result<&mut ModelInfo> {
    models.get_mut(index).ok_or_else(|| {
        io::Error::new(ErrorKind::InvalidData, "model provenance row is out of bounds")
    })
}

/// Typed metadata for the selected entry only, without decoding its model list.
struct ModelsCacheHeader {
    effort_updates_schema: Option<u32>,
    fetched_at: Option<DateTime<Utc>>,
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
        let _: Option<u64> = optional_cache_field(fields, "revision")?;
        Ok(Self {
            effort_updates_schema: optional_cache_field(fields, "effort_updates_schema")?,
            fetched_at: optional_cache_field(fields, "fetched_at")?,
            etag: optional_cache_field(fields, "etag")?,
        })
    }

    /// Time since the entry was fetched; `None` when missing or in the future.
    fn age(&self) -> Option<Duration> {
        Utc::now()
            .signed_duration_since(self.fetched_at?)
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
                            | "row_provenance"
                            | "default_instruction_slugs"
                            | "fallback_metadata_slugs"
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
            && matches!(
                self.effort_updates_schema(),
                Some(SLUG_PROVENANCE_CACHE_SCHEMA | ROW_PROVENANCE_CACHE_SCHEMA)
            )
    }

    fn belongs_to_other_scope(&self, version: &str, identity: &str, schema: u32) -> bool {
        self.provider_cache_identity()
            .is_some_and(|other_identity| {
                other_identity != identity
                    || self.client_version().as_deref() != Some(version)
                    || self.effort_updates_schema() != Some(schema)
            })
    }
}

enum CachePublication {
    Catalog(ModelsCache),
    Renewed {
        fields: Arc<OwnedRawFields>,
        client_version: String,
        identity: String,
        schema: u32,
        fetched_at: DateTime<Utc>,
    },
}

impl CachePublication {
    fn scope(&self) -> (&str, &str, u32) {
        match self {
            Self::Catalog(cache) => (
                cache.client_version.as_deref().unwrap_or_default(),
                cache.provider_cache_identity.as_deref().unwrap_or_default(),
                ROW_PROVENANCE_CACHE_SCHEMA,
            ),
            Self::Renewed {
                client_version,
                identity,
                schema,
                ..
            } => (client_version, identity, *schema),
        }
    }

    fn serialize(self, revision: u64, previous: Vec<&RawValue>) -> io::Result<Vec<u8>> {
        match self {
            Self::Catalog(mut current) => {
                current.revision = Some(revision);
                serialize_cache_file(&ModelsCacheFile { current, previous })
            }
            Self::Renewed {
                fields, fetched_at, ..
            } => {
                // Update only the metadata under the legacy flat envelope.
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

// Keep the latest entry at the legacy top level for older readers, while newer
// readers can select one of the bounded, most recently published scopes.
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
    // Search in publication order across both supported schemas. A change to
    // either representation must invalidate a stale basis for this scope.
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

fn write_basis_from_snapshot(
    contents: Option<&[u8]>,
    expected_version: &str,
    expected_identity: &str,
) -> CacheWriteBasis {
    let entry = contents
        .and_then(|contents| select_cache_entry(contents, expected_version, expected_identity));
    write_basis_from_entry(entry.as_ref(), expected_version, expected_identity)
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

fn legacy_provenance_slugs(fields: &RawFields<'_>, name: &str) -> io::Result<Vec<String>> {
    if fields.contains_key(name) {
        return required_cache_field(fields, name);
    }
    Ok(Vec::new())
}

fn decode_cache(fields: &RawFields<'_>) -> io::Result<ModelsCache> {
    let mut cache = ModelsCache {
        effort_updates_schema: optional_cache_field(fields, "effort_updates_schema")?,
        revision: optional_cache_field(fields, "revision")?,
        fetched_at: required_cache_field(fields, "fetched_at")?,
        etag: optional_cache_field(fields, "etag")?,
        client_version: optional_cache_field(fields, "client_version")?,
        provider_cache_identity: optional_cache_field(fields, "provider_cache_identity")?,
        models: required_cache_field(fields, "models")?,
        row_provenance: optional_cache_field(fields, "row_provenance")?,
        default_instruction_slugs: legacy_provenance_slugs(fields, "default_instruction_slugs")?,
        fallback_metadata_slugs: legacy_provenance_slugs(fields, "fallback_metadata_slugs")?,
    };
    validate_catalog_capabilities(&cache.models)
        .map_err(|err| io::Error::new(ErrorKind::InvalidData, err))?;
    match cache.effort_updates_schema {
        Some(ROW_PROVENANCE_CACHE_SCHEMA) => cache
            .row_provenance
            .as_ref()
            .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "cache has no row provenance"))?
            .apply(&mut cache.models)?,
        Some(SLUG_PROVENANCE_CACHE_SCHEMA) => apply_legacy_provenance(&mut cache)?,
        _ => return Err(io::Error::new(ErrorKind::InvalidData, "unsupported cache schema")),
    }
    Ok(cache)
}

fn apply_legacy_provenance(cache: &mut ModelsCache) -> io::Result<()> {
    let default_instruction_slugs: HashSet<&str> = cache
        .default_instruction_slugs
        .iter()
        .map(String::as_str)
        .collect();
    let fallback_metadata_slugs: HashSet<&str> = cache
        .fallback_metadata_slugs
        .iter()
        .map(String::as_str)
        .collect();
    let mut flagged_slugs = HashSet::new();
    for model in &mut cache.models {
        let slug = model.slug.as_str();
        let has_default = default_instruction_slugs.contains(slug);
        let is_fallback = fallback_metadata_slugs.contains(slug);
        if (has_default || is_fallback) && !flagged_slugs.insert(slug) {
            // A positive slug bit cannot distinguish which duplicate rows had
            // that flag. Withhold the body and its validator rather than risk
            // resurrecting a rejected model or misclassifying authored text.
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "legacy cache has ambiguous provenance for duplicate models",
            ));
        }
        model.uses_default_base_instructions = has_default;
        model.used_fallback_model_metadata = is_fallback;
    }
    Ok(())
}
