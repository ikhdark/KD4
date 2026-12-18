//! Shared proxy decisions and per-key lookup leases for blocking and async callers.

use std::collections::HashMap;
use std::io;
use std::sync::Arc;
use std::sync::Condvar;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::Weak;
use std::time::Duration;
use std::time::Instant;

use sha2::Digest;
use sha2::Sha256;
use tokio::sync::Notify;

use super::RequestOrigin;
use super::SystemProxyDecision;
use super::proxy_resolution_timeout;
use super::resolve_platform_system_proxy;

const SYSTEM_PROXY_SUCCESS_CACHE_TTL: Duration = Duration::from_secs(60);
const SYSTEM_PROXY_UNAVAILABLE_CACHE_TTL: Duration = Duration::from_secs(5);
const SYSTEM_PROXY_CACHE_MAX_ENTRIES: usize = 256;

pub(super) fn lookup_system_proxy(
    key: [u8; 32],
    request_url: &str,
    origin: &RequestOrigin,
    is_cancelled: &dyn Fn() -> bool,
) -> Option<SystemProxyDecision> {
    // The resolution lease remains with this operation, including while native
    // work winds down after cancellation. An expired worker must not publish.
    if is_cancelled() {
        return None;
    }
    let decision = resolve_platform_system_proxy(request_url, origin, is_cancelled);
    let mut cache = lock_proxy_cache();
    if is_cancelled() {
        return None;
    }
    insert_system_proxy_cache_entry(&mut cache.entries, key, decision.clone(), Instant::now());
    Some(decision)
}

#[derive(Default)]
pub(super) struct ResolutionGate {
    busy: Mutex<bool>,
    sync_ready: Condvar,
    async_ready: Notify,
}

impl ResolutionGate {
    pub(super) fn acquire_sync(
        self: Arc<Self>,
        deadline: Option<Instant>,
    ) -> io::Result<ResolutionLease> {
        let mut busy = self.busy.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        while *busy {
            busy = if let Some(deadline) = deadline {
                let now = Instant::now();
                if now >= deadline {
                    return Err(proxy_resolution_timeout());
                }
                self.sync_ready.wait_timeout(busy, deadline - now)
                    .unwrap_or_else(std::sync::PoisonError::into_inner).0
            } else {
                self.sync_ready.wait(busy)
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
            };
        }
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            // A timed-out waiter that was notified must pass the wake-up on.
            self.sync_ready.notify_one();
            return Err(proxy_resolution_timeout());
        }
        *busy = true;
        drop(busy);
        Ok(ResolutionLease(self))
    }

    pub(super) async fn acquire_async(self: Arc<Self>) -> ResolutionLease {
        loop {
            // notify_waiters also marks a Notified future created before the state check.
            let ready = self.async_ready.notified();
            let acquired = {
                let mut busy = self.busy.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                if *busy {
                    false
                } else {
                    *busy = true;
                    true
                }
            };
            if acquired {
                drop(ready);
                return ResolutionLease(self);
            }
            ready.await;
        }
    }
}

pub(super) struct ResolutionLease(Arc<ResolutionGate>);

impl Drop for ResolutionLease {
    fn drop(&mut self) {
        *self.0.busy.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = false;
        self.0.sync_ready.notify_one();
        self.0.async_ready.notify_waiters();
    }
}

pub(super) fn system_proxy_resolution_gate(key: [u8; 32]) -> Arc<ResolutionGate> {
    let mut cache = lock_proxy_cache();
    if let Some(gate) = cache.gates.get(&key).and_then(Weak::upgrade) {
        return gate;
    }
    cache.gates.retain(|_, gate| gate.strong_count() != 0);
    let gate = Arc::new(ResolutionGate::default());
    cache.gates.insert(key, Arc::downgrade(&gate));
    gate
}

struct CachedSystemProxyDecision {
    resolved: SystemProxyDecision,
    expires_at: Instant,
}

#[derive(Default)]
struct SystemProxyCache {
    entries: HashMap<[u8; 32], CachedSystemProxyDecision>,
    gates: HashMap<[u8; 32], Weak<ResolutionGate>>,
}

static SYSTEM_PROXY_CACHE: OnceLock<Mutex<SystemProxyCache>> = OnceLock::new();

fn lock_proxy_cache() -> std::sync::MutexGuard<'static, SystemProxyCache> {
    SYSTEM_PROXY_CACHE
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(super) fn cached_system_proxy_decision(key: &[u8; 32]) -> Option<SystemProxyDecision> {
    let mut cache = lock_proxy_cache();
    let cached = cache.entries.get(key)?;
    if cached.expires_at > Instant::now() {
        return Some(cached.resolved.clone());
    }
    cache.entries.remove(key);
    None
}

fn insert_system_proxy_cache_entry(
    cache: &mut HashMap<[u8; 32], CachedSystemProxyDecision>,
    key: [u8; 32],
    resolved: SystemProxyDecision,
    now: Instant,
) {
    let ttl = match &resolved {
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        SystemProxyDecision::Direct | SystemProxyDecision::Proxy { .. } => {
            SYSTEM_PROXY_SUCCESS_CACHE_TTL
        }
        SystemProxyDecision::Unavailable { .. } => SYSTEM_PROXY_UNAVAILABLE_CACHE_TTL,
    };

    cache.retain(|_, cached| cached.expires_at > now);
    if cache.len() >= SYSTEM_PROXY_CACHE_MAX_ENTRIES
        && !cache.contains_key(&key)
        && let Some(cache_key_to_evict) = cache
            .iter()
            .min_by_key(|(_, cached)| cached.expires_at)
            .map(|(cache_key, _)| *cache_key)
    {
        cache.remove(&cache_key_to_evict);
    }
    cache.insert(
        key,
        CachedSystemProxyDecision {
            resolved,
            expires_at: now + ttl,
        },
    );
}

pub(super) fn system_proxy_cache_key(request_url: &str) -> [u8; 32] {
    // Keep URL-specific PAC decisions without retaining the raw routed URL.
    // The cache is process-local: hexadecimal encoding only adds an allocation
    // and doubles the hashed key bytes on every warm lookup.
    let mut hasher = Sha256::new();
    hasher.update(b"system-proxy-cache-v1\0");
    hasher.update(request_url.as_bytes());
    hasher.finalize().into()
}
