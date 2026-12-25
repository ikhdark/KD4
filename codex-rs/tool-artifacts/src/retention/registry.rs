//! Owns the process-wide retention registry with its lock.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex as StdMutex;
use std::sync::OnceLock;

use crate::pressure;
use crate::retention::index::RetentionRootState;

pub(crate) const MAX_RETENTION_INDEX_ROOTS: usize = 4;

#[derive(Debug, Default)]
pub(crate) struct RetentionRegistry {
    pub(super) roots: BTreeMap<PathBuf, RetentionRootState>,
    pub(super) access_clock: u64,
    pub(crate) pending_sync: BTreeMap<PathBuf, BTreeMap<PathBuf, u64>>,
    pub(crate) next_sync: u64,
    pub(crate) evictions: std::collections::VecDeque<pressure::EvictionReceipt>,
}

fn retention_registry() -> &'static StdMutex<RetentionRegistry> {
    static RETENTION_REGISTRY: OnceLock<StdMutex<RetentionRegistry>> = OnceLock::new();
    RETENTION_REGISTRY.get_or_init(|| StdMutex::new(RetentionRegistry::default()))
}

pub(crate) fn lock_retention_registry() -> std::sync::MutexGuard<'static, RetentionRegistry> {
    retention_registry()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
