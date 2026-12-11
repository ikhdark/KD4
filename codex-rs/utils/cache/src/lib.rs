use std::borrow::Borrow;
use std::hash::Hash;
use std::num::NonZeroUsize;

use lru::LruCache;
use sha1::Digest;
use sha1::Sha1;
use tokio::sync::Mutex;
use tokio::sync::MutexGuard;

/// A minimal LRU cache protected by a Tokio mutex.
/// Operations work with or without a Tokio runtime and never wait for the
/// mutex. Contended calls bypass the cache: it is best-effort storage, not
/// authoritative state.
pub struct BlockingLruCache<K, V> {
    inner: Mutex<LruCache<K, V>>,
}

impl<K, V> BlockingLruCache<K, V>
where
    K: Eq + Hash,
{
    /// Creates a cache with the provided non-zero capacity.
    #[must_use]
    pub fn new(capacity: NonZeroUsize) -> Self {
        Self {
            inner: Mutex::new(LruCache::new(capacity)),
        }
    }

    /// Returns a clone of the cached value for `key`, or computes and inserts it.
    /// Computation runs without the cache lock, so unrelated lookups and reentrant
    /// access can proceed. Concurrent misses may compute more than once; an entry
    /// inserted during computation wins if the cache can be reacquired.
    pub fn get_or_insert_with(&self, key: K, value: impl FnOnce() -> V) -> V
    where
        V: Clone,
    {
        if let Some(v) = self.get(&key) {
            return v;
        }
        let v = value();
        if let Some(mut guard) = self.try_lock() {
            if let Some(v) = guard.get(&key) {
                return v.clone();
            }
            // Insert and return a clone to keep ownership in the cache.
            guard.put(key, v.clone());
        }
        v
    }

    /// Returns a clone of the cached value corresponding to `key`, if present.
    pub fn get<Q>(&self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
        V: Clone,
    {
        let mut guard = self.try_lock()?;
        guard.get(key).cloned()
    }

    /// Inserts `value` for `key` if the lock is available, returning the prior
    /// entry. Returns `None` on contention or when no entry was replaced.
    pub fn insert(&self, key: K, value: V) -> Option<V> {
        let mut guard = self.try_lock()?;
        guard.put(key, value)
    }

    /// Removes the entry for `key` if it exists and the lock is available.
    /// Returns `None` on contention or when the key is absent.
    pub fn remove<Q>(&self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ?Sized,
    {
        let mut guard = self.try_lock()?;
        guard.pop(key)
    }

    /// Clears all entries if the lock is available; otherwise does nothing.
    /// Use [`Self::with_mut`] if the caller needs to observe completion.
    pub fn clear(&self) {
        if let Some(mut guard) = self.try_lock() {
            guard.clear();
        }
    }

    /// Executes `callback` on the stored cache, or returns `None` without calling
    /// it if the lock is already held. Reentrant cache calls also bypass the
    /// cache until the callback returns.
    pub fn with_mut<R>(&self, callback: impl FnOnce(&mut LruCache<K, V>) -> R) -> Option<R> {
        let mut guard = self.try_lock()?;
        Some(callback(&mut guard))
    }

    /// Like [`Self::with_mut`], but a contended lock is retried for a short,
    /// bounded number of thread yields before giving up. For callers whose
    /// fallback costs far more than waiting out a holder that only reads or
    /// inserts an entry. Returns `None` if the lock stayed contended.
    pub fn with_mut_after_contention<R>(
        &self,
        callback: impl FnOnce(&mut LruCache<K, V>) -> R,
    ) -> Option<R> {
        const CONTENDED_ATTEMPTS: usize = 128;
        let mut guard = self.try_lock();
        for _ in 0..CONTENDED_ATTEMPTS {
            if guard.is_some() {
                break;
            }
            std::thread::yield_now();
            guard = self.try_lock();
        }
        let mut guard = guard?;
        Some(callback(&mut guard))
    }

    /// Provides direct, nonblocking access to the cache guard.
    /// Keep the guard in synchronous code and release it before awaiting.
    pub fn try_lock(&self) -> Option<MutexGuard<'_, LruCache<K, V>>> {
        self.inner.try_lock().ok()
    }

    /// Historical name for [`Self::try_lock`]. Returns `None` on contention.
    pub fn blocking_lock(&self) -> Option<MutexGuard<'_, LruCache<K, V>>> {
        self.try_lock()
    }
}

/// Computes the SHA-1 digest of `bytes`.
///
/// Useful for content-based cache keys when you want to avoid staleness
/// caused by path-only keys.
#[must_use]
pub fn sha1_digest(bytes: &[u8]) -> [u8; 20] {
    let mut hasher = Sha1::new();
    hasher.update(bytes);
    let result = hasher.finalize();
    let mut out = [0; 20];
    out.copy_from_slice(&result);
    out
}

