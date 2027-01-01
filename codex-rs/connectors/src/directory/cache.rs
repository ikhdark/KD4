//! Owns the connector directory cache over its disk snapshot: joined lookups and ordered writes.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::Weak;

use indexmap::IndexMap;
use serde::Deserialize;
use serde::Serialize;
use tokio::sync::Notify;
use tracing::warn;

use crate::AppInfo;
use crate::account_snapshot::AccountSnapshotKind;
use crate::account_snapshot::ChatgptAccountScope;
use crate::account_snapshot::SnapshotContents;
use crate::account_snapshot::SnapshotFileName;
use crate::account_snapshot::SnapshotReadError;

mod memory;

use memory::cached_directory_connectors_in_memory;
use memory::promote_disk_directory_connectors;
pub(crate) use memory::unexpired_directory_connectors_in_memory;

pub(crate) use memory::FALLBACK_CACHE_TTL;
pub(crate) use memory::write_cached_directory_connectors_in_memory;

pub(crate) type SharedConnectorDirectory = Arc<Vec<AppInfo>>;

const DIRECTORY_SNAPSHOT: AccountSnapshotKind = AccountSnapshotKind {
    directory: "cache/codex_app_directory",
    schema_version: 1,
    file_name: SnapshotFileName::Sha1,
    label: "connector directory cache",
};

#[derive(Clone, PartialEq, Eq, Hash)]
pub struct ConnectorDirectoryCacheContext {
    pub(crate) codex_home: PathBuf,
    pub(crate) cache_key: ChatgptAccountScope,
}

impl ConnectorDirectoryCacheContext {
    pub fn new(codex_home: PathBuf, cache_key: ChatgptAccountScope) -> Self {
        Self {
            codex_home,
            cache_key,
        }
    }

    pub(crate) fn cache_path(&self) -> PathBuf {
        DIRECTORY_SNAPSHOT.path(&self.codex_home, &self.cache_key)
    }
}

type DiskLoads = HashMap<ConnectorDirectoryCacheContext, Weak<DirectoryDiskLookup>>;
static DIRECTORY_DISK_LOOKUPS: LazyLock<Mutex<DiskLoads>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

#[derive(Default)]
struct DirectoryDiskLookup {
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
}

impl DiskLookupTask {
    fn new(lookup: &Arc<DirectoryDiskLookup>) -> Self {
        Self {
            lookup: Arc::clone(lookup),
        }
    }

    fn run(self, cache_context: &ConnectorDirectoryCacheContext) {
        let connectors = cached_directory_connectors_in_memory(&cache_context.cache_key)
            .or_else(|| {
                let connectors = load_cached_directory_connectors_from_disk(cache_context)?;
                Some(promote_disk_directory_connectors(&cache_context.cache_key, connectors))
            });
        self.lookup.finish(connectors);
    }
}

impl Drop for DiskLookupTask {
    fn drop(&mut self) {
        if self.lookup.result.get().is_none() {
            // Release waiters even if the blocking task unwinds or is cancelled before starting.
            self.lookup.finish(None);
            warn!(target: "codex_connectors::directory_cache", "connector directory cache lookup task did not complete");
        }
    }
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

fn load_cached_directory_connectors_from_disk(
    cache_context: &ConnectorDirectoryCacheContext,
) -> Option<Vec<AppInfo>> {
    let cache_path = cache_context.cache_path();
    // Reject the bytes we read without deleting a pathname another writer may have replaced.
    let cache: ConnectorDirectoryDiskCache = match DIRECTORY_SNAPSHOT.read(&cache_path) {
        Ok(cache) => cache?,
        Err(SnapshotReadError::Read(err)) => {
            warn!(
                target: "codex_connectors::directory_cache",
                cache_path = %cache_path.display(),
                "failed to read connector directory disk cache: {err}"
            );
            return None;
        }
        Err(SnapshotReadError::Parse(err)) => {
            warn!(
                target: "codex_connectors::directory_cache",
                cache_path = %cache_path.display(),
                category = ?err.classify(),
                line = err.line(),
                column = err.column(),
                "failed to parse connector directory disk cache"
            );
            return None;
        }
    };
    cache
        .connectors
        .iter()
        .all(|connector| !connector.id.is_empty() && connector.id.trim() == connector.id)
        .then_some(cache.connectors)
}

type PendingDirectoryWrites = IndexMap<PathBuf, SharedConnectorDirectory>;
type DirectoryDiskWrites = HashMap<ChatgptAccountScope, PendingDirectoryWrites>;

static DIRECTORY_DISK_WRITES: LazyLock<Mutex<DirectoryDiskWrites>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub(crate) fn cache_directory_connectors(
    cache_context: ConnectorDirectoryCacheContext,
    connectors: SharedConnectorDirectory,
) {
    write_cached_directory_connectors_in_memory(
        cache_context.cache_key.clone(),
        Arc::clone(&connectors),
        memory::CONNECTORS_CACHE_TTL,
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
    cache_key: ChatgptAccountScope,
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
    let _ = DIRECTORY_SNAPSHOT.write(
        cache_path,
        &ConnectorDirectoryDiskCacheRef {
            schema_version: DIRECTORY_SNAPSHOT.schema_version,
            connectors,
        },
    );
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

impl SnapshotContents for ConnectorDirectoryDiskCache {
    fn schema_version(&self) -> u8 {
        self.schema_version
    }
}
