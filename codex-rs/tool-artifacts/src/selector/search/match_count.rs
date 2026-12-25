//! Owns the reuse of literal match counts for authenticated bytes.

use std::sync::Arc;
use std::sync::OnceLock;

use crate::exact_reuse::ExactResultCache;
use crate::exact_reuse::ExactReuseKey;

type AuthenticatedSearchCountKey = ExactReuseKey<(String, u64), (String, String, u64), &'static str, bool>;

pub(super) fn search_count_cache() -> &'static ExactResultCache<AuthenticatedSearchCountKey, usize> {
    static CACHE: OnceLock<ExactResultCache<AuthenticatedSearchCountKey, usize>> = OnceLock::new();
    CACHE.get_or_init(|| ExactResultCache::new(128, 256 * 1024))
}

pub(super) fn remember_search_count(key: AuthenticatedSearchCountKey, count: usize) {
    let charge = key.inputs.0.len() + key.source_revision.0.len() + key.source_revision.1.len() + 128;
    search_count_cache().insert(key, Arc::new(count), charge);
}
