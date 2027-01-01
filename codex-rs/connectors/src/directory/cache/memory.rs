//! Bounded, per-identity directory cache and stale disk promotion.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::Mutex as StdMutex;
use std::time::Duration;
use std::time::Instant;

use super::SharedConnectorDirectory;
use crate::AppInfo;
use crate::account_snapshot::ChatgptAccountScope;

/// For a complete listing.
pub(crate) const CONNECTORS_CACHE_TTL: Duration = Duration::from_secs(3600);
/// For an older or incomplete listing that stands in for one that failed.
pub(crate) const FALLBACK_CACHE_TTL: Duration = Duration::from_secs(5 * 60);

#[derive(Clone)]
struct CachedConnectorDirectory {
    expires_at: Instant,
    connectors: SharedConnectorDirectory,
}

const MAX_DIRECTORY_CACHE_SCOPES: usize = 16;
static CONNECTOR_DIRECTORY_CACHE: LazyLock<
    StdMutex<HashMap<ChatgptAccountScope, CachedConnectorDirectory>>,
> = LazyLock::new(|| StdMutex::new(HashMap::new()));

fn insert_directory_cache(
    cache: &mut HashMap<ChatgptAccountScope, CachedConnectorDirectory>,
    key: ChatgptAccountScope,
    entry: CachedConnectorDirectory,
) -> Option<CachedConnectorDirectory> {
    let evicted = if !cache.contains_key(&key)
        && cache.len() >= MAX_DIRECTORY_CACHE_SCOPES
        && let Some(oldest) = cache
            .iter()
            .min_by_key(|(_, entry)| entry.expires_at)
            .map(|(key, _)| key.clone())
    {
        cache.remove(&oldest)
    } else {
        None
    };
    cache.insert(key, entry).or(evicted)
}

pub(super) fn promote_disk_directory_connectors(
    cache_key: &ChatgptAccountScope,
    connectors: Vec<AppInfo>,
) -> SharedConnectorDirectory {
    let connectors = Arc::new(connectors);
    let entry = CachedConnectorDirectory {
        expires_at: Instant::now(),
        connectors: Arc::clone(&connectors),
    };
    let mut cache_guard = CONNECTOR_DIRECTORY_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(cached) = cache_guard.get(cache_key) {
        return Arc::clone(&cached.connectors);
    }
    let evicted = insert_directory_cache(&mut cache_guard, cache_key.clone(), entry);
    drop(cache_guard);
    drop(evicted);
    connectors
}

pub(super) fn cached_directory_connectors_in_memory(
    cache_key: &ChatgptAccountScope,
) -> Option<SharedConnectorDirectory> {
    let cache_guard = CONNECTOR_DIRECTORY_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    cache_guard
        .get(cache_key)
        .map(|cached| Arc::clone(&cached.connectors))
}

pub(crate) fn unexpired_directory_connectors_in_memory(
    cache_key: &ChatgptAccountScope,
) -> Option<SharedConnectorDirectory> {
    let cache_guard = CONNECTOR_DIRECTORY_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let cached = cache_guard.get(cache_key)?;
    if Instant::now() < cached.expires_at {
        return Some(Arc::clone(&cached.connectors));
    }
    None
}

pub(crate) fn write_cached_directory_connectors_in_memory(
    cache_key: ChatgptAccountScope,
    connectors: SharedConnectorDirectory,
    ttl: Duration,
) {
    let entry = CachedConnectorDirectory {
        expires_at: Instant::now() + ttl,
        connectors,
    };
    let evicted = {
        let mut cache_guard = CONNECTOR_DIRECTORY_CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        insert_directory_cache(&mut cache_guard, cache_key, entry)
    };
    drop(evicted);
}
