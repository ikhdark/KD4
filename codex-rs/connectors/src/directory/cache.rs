use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::Weak;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use codex_utils_string::sha1_hex;
use indexmap::IndexMap;
use serde::Deserialize;
use serde::Serialize;
use tokio::sync::Notify;
use tracing::warn;

use crate::AppInfo;

mod memory;

use memory::cached_directory_connectors_in_memory;
use memory::promote_disk_directory_connectors;
pub(crate) use memory::unexpired_directory_connectors_in_memory;

pub use memory::CONNECTORS_CACHE_TTL;

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ConnectorDirectoryCacheKey {
    chatgpt_base_url: String,
    account_id: Option<String>,
    chatgpt_user_id: Option<String>,
    pub(crate) is_workspace_account: bool,
}

impl ConnectorDirectoryCacheKey {
    pub fn new(
        chatgpt_base_url: String,
        account_id: Option<String>,
        chatgpt_user_id: Option<String>,
        is_workspace_account: bool,
    ) -> Self {
        Self {
            chatgpt_base_url,
            account_id,
            chatgpt_user_id,
            is_workspace_account,
        }
    }
}

pub(crate) type SharedConnectorDirectory = Arc<Vec<AppInfo>>;

pub(crate) const CONNECTOR_DIRECTORY_DISK_CACHE_SCHEMA_VERSION: u8 = 1;
const CONNECTOR_DIRECTORY_DISK_CACHE_DIR: &str = "cache/codex_app_directory";

#[derive(Clone, PartialEq, Eq, Hash)]
pub struct ConnectorDirectoryCacheContext {
    pub(crate) codex_home: PathBuf,
    pub(crate) cache_key: ConnectorDirectoryCacheKey,
}

impl ConnectorDirectoryCacheContext {
    pub fn new(codex_home: PathBuf, cache_key: ConnectorDirectoryCacheKey) -> Self {
        Self {
            codex_home,
            cache_key,
        }
    }

    pub(crate) fn cache_path(&self) -> PathBuf {
        let cache_key_json = serde_json::to_string(&self.cache_key).unwrap_or_default();
        let cache_key_hash = sha1_hex(cache_key_json.as_bytes());
        self.codex_home
            .join(CONNECTOR_DIRECTORY_DISK_CACHE_DIR)
            .join(format!("{cache_key_hash}.json"))
    }
}

type DiskLoads = HashMap<ConnectorDirectoryCacheContext, Weak<DirectoryDiskLookup>>;
static DIRECTORY_DISK_LOOKUPS: LazyLock<Mutex<DiskLoads>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

#[derive(Default)]
struct DirectoryDiskLookup {
    started: AtomicBool,
    result: OnceLock<Option<SharedConnectorDirectory>>,
    ready: Notify,
}

impl DirectoryDiskLookup {
    fn for_context(cache_context: &ConnectorDirectoryCacheContext) -> (Arc<Self>, bool) {
        let mut lookups = DIRECTORY_DISK_LOOKUPS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(lookup) = lookups.get(cache_context).and_then(Weak::upgrade)
            && lookup.result.get().is_none()
        {
            return (lookup, false);
        }
        lookups.retain(|_, lookup| lookup.strong_count() > 0);
        let lookup = Arc::new(Self::default());
        lookups.insert(cache_context.clone(), Arc::downgrade(&lookup));
        (lookup, true)
    }

    fn claim(&self) -> bool {
        !self.started.swap(true, Ordering::Relaxed)
    }

    fn finish(&self, result: Option<SharedConnectorDirectory>) {
        let _ = self.result.set(result);
        self.ready.notify_waiters();
    }

    async fn wait(&self) -> Option<SharedConnectorDirectory> {
        loop {
            let ready = self.ready.notified();
            if let Some(result) = self.result.get() {
                return result.clone();
            }
            ready.await;
        }
    }
}

struct DiskLookupTask {
    lookup: Arc<DirectoryDiskLookup>,
    claimed: bool,
}

impl DiskLookupTask {
    fn new(lookup: &Arc<DirectoryDiskLookup>) -> Self {
        Self {
            lookup: Arc::clone(lookup),
            claimed: false,
        }
    }

    fn run(mut self, cache_context: &ConnectorDirectoryCacheContext) {
        // A synchronous caller can claim a load that is queued but not yet
        // running on the blocking pool, rather than blocking a pool thread.
        self.claimed = self.lookup.claim();
        if !self.claimed {
            return;
        }

        let connectors = cached_directory_connectors_in_memory(&cache_context.cache_key)
            .or_else(|| match load_cached_directory_connectors_from_disk(cache_context) {
                CachedConnectorDirectoryDiskLoad::Hit { connectors } => Some(
                    promote_disk_directory_connectors(&cache_context.cache_key, connectors),
                ),
                CachedConnectorDirectoryDiskLoad::Missing
                | CachedConnectorDirectoryDiskLoad::Invalid => None,
            });
        self.lookup.finish(connectors);
    }
}

impl Drop for DiskLookupTask {
    fn drop(&mut self) {
        if (self.claimed || self.lookup.claim()) && self.lookup.result.get().is_none() {
            // Release synchronous and asynchronous waiters even if the blocking
            // task unwinds or its runtime cancels it before starting.
            self.lookup.finish(None);
            warn!(target: "codex_connectors::directory_cache", "connector directory cache lookup task did not complete");
        }
    }
}

pub fn cached_directory_connectors(
    cache_context: &ConnectorDirectoryCacheContext,
) -> Option<Vec<AppInfo>> {
    if let Some(cached_connectors) = cached_directory_connectors_in_memory(&cache_context.cache_key)
    {
        return Some(cached_connectors.as_ref().clone());
    }
    let (lookup, _) = DirectoryDiskLookup::for_context(cache_context);
    DiskLookupTask::new(&lookup).run(cache_context);
    let result = lookup.result.wait();
    cached_directory_connectors_in_memory(&cache_context.cache_key)
        .or_else(|| result.clone())
        .map(|connectors| connectors.as_ref().clone())
}

/// Looks up the directory without doing cold cache I/O on an async worker.
pub async fn cached_directory_connectors_async(
    cache_context: ConnectorDirectoryCacheContext,
) -> Option<Vec<AppInfo>> {
    if let Some(connectors) = cached_directory_connectors_in_memory(&cache_context.cache_key) {
        return Some(connectors.as_ref().clone());
    }
    let (lookup, start) = DirectoryDiskLookup::for_context(&cache_context);
    let cache_key = cache_context.cache_key.clone();
    if start {
        let task = DiskLookupTask::new(&lookup);
        drop(tokio::task::spawn_blocking(move || task.run(&cache_context)));
    }
    let result = lookup.wait().await;
    cached_directory_connectors_in_memory(&cache_key)
        .or(result)
        .map(|connectors| connectors.as_ref().clone())
}

enum CachedConnectorDirectoryDiskLoad {
    Hit { connectors: Vec<AppInfo> },
    Missing,
    Invalid,
}

fn load_cached_directory_connectors_from_disk(
    cache_context: &ConnectorDirectoryCacheContext,
) -> CachedConnectorDirectoryDiskLoad {
    let cache_path = cache_context.cache_path();
    let bytes = match std::fs::read(&cache_path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return CachedConnectorDirectoryDiskLoad::Missing;
        }
        Err(err) => {
            warn!(
                target: "codex_connectors::directory_cache",
                cache_path = %cache_path.display(),
                "failed to read connector directory disk cache: {err}"
            );
            return CachedConnectorDirectoryDiskLoad::Invalid;
        }
    };
    // Reject the bytes we read without deleting a pathname another writer may have replaced.
    let cache: ConnectorDirectoryDiskCache = match serde_json::from_slice(&bytes) {
        Ok(cache) => cache,
        Err(err) => {
            warn!(
                target: "codex_connectors::directory_cache",
                cache_path = %cache_path.display(),
                category = ?err.classify(),
                line = err.line(),
                column = err.column(),
                "failed to parse connector directory disk cache"
            );
            return CachedConnectorDirectoryDiskLoad::Invalid;
        }
    };
    if cache.schema_version != CONNECTOR_DIRECTORY_DISK_CACHE_SCHEMA_VERSION {
        return CachedConnectorDirectoryDiskLoad::Invalid;
    }
    if cache
        .connectors
        .iter()
        .any(|connector| connector.id.is_empty() || connector.id.trim() != connector.id)
    {
        return CachedConnectorDirectoryDiskLoad::Invalid;
    }

    CachedConnectorDirectoryDiskLoad::Hit {
        connectors: cache.connectors,
    }
}

type PendingDirectoryWrites = IndexMap<PathBuf, SharedConnectorDirectory>;
type DirectoryDiskWrites = HashMap<ConnectorDirectoryCacheKey, PendingDirectoryWrites>;

static DIRECTORY_DISK_WRITES: LazyLock<Mutex<DirectoryDiskWrites>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub(crate) fn cache_directory_connectors(
    cache_context: ConnectorDirectoryCacheContext,
    connectors: SharedConnectorDirectory,
) {
    memory::write_cached_directory_connectors_in_memory(
        cache_context.cache_key.clone(),
        Arc::clone(&connectors),
        CONNECTORS_CACHE_TTL,
    );
    schedule_directory_write(cache_context, connectors);
}

fn schedule_directory_write(
    cache_context: ConnectorDirectoryCacheContext,
    connectors: SharedConnectorDirectory,
) {
    let cache_path = cache_context.cache_path();
    let cache_key = cache_context.cache_key;
    let (start, superseded) = {
        let mut writes = DIRECTORY_DISK_WRITES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match writes.entry(cache_key.clone()) {
            Entry::Occupied(mut entry) => {
                let pending = entry.get_mut();
                // Append the newest entry even if an earlier generation targeted
                // the same path; order also holds for different spellings of a home.
                let superseded = pending.shift_remove(&cache_path);
                pending.insert(cache_path, connectors);
                (false, superseded)
            }
            Entry::Vacant(entry) => {
                entry.insert(IndexMap::from([(cache_path, connectors)]));
                (true, None)
            }
        }
    };
    drop(superseded);
    if start {
        let writer = DirectoryDiskWriter {
            cache_key,
            active: true,
        };
        drop(tokio::task::spawn_blocking(move || writer.run()));
    }
}

struct DirectoryDiskWriter {
    cache_key: ConnectorDirectoryCacheKey,
    active: bool,
}

impl DirectoryDiskWriter {
    fn run(mut self) {
        while let Some((path, connectors)) = self.next_write() {
            write_cached_directory_connectors_to_disk(&path, &connectors);
        }
    }

    fn next_write(&mut self) -> Option<(PathBuf, SharedConnectorDirectory)> {
        let mut writes = DIRECTORY_DISK_WRITES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let pending = writes.get_mut(&self.cache_key)?;
        if let Some(write) = pending.shift_remove_index(0) {
            return Some(write);
        }
        writes.remove(&self.cache_key);
        self.active = false;
        None
    }
}

impl Drop for DirectoryDiskWriter {
    fn drop(&mut self) {
        if self.active {
            // Release ownership if the blocking job unwinds or never starts.
            let pending = DIRECTORY_DISK_WRITES
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&self.cache_key);
            drop(pending);
        }
    }
}

fn write_cached_directory_connectors_to_disk(cache_path: &Path, connectors: &[AppInfo]) {
    let Ok(bytes) = serde_json::to_vec(&ConnectorDirectoryDiskCacheRef {
        schema_version: CONNECTOR_DIRECTORY_DISK_CACHE_SCHEMA_VERSION,
        connectors,
    }) else {
        return;
    };
    let _ = codex_file_system::write_bytes_atomically(cache_path, &bytes);
}

#[derive(Serialize)]
struct ConnectorDirectoryDiskCacheRef<'a> {
    schema_version: u8,
    connectors: &'a [AppInfo],
}

#[derive(Deserialize)]
struct ConnectorDirectoryDiskCache {
    schema_version: u8,
    connectors: Vec<AppInfo>,
}
