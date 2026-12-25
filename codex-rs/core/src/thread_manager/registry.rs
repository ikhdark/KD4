use super::*;
use std::sync::TryLockError;
use std::sync::mpsc;
use codex_protocol::ThreadId;
use crate::codex_thread::CodexThread;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::Weak;
use tokio::sync::Mutex as AsyncMutex;
use tokio::sync::OwnedMutexGuard;
use tokio::sync::broadcast;

const THREAD_REGISTRY_RECLAIM_BATCH: usize = 16;

impl ThreadRegistryLease {
    pub(crate) fn register_v2_residency_owner(
        &self,
        owner: Weak<dyn V2ResidencyOwner>,
    ) -> V2ResidencyRegistration {
        let mut owners = self
            .entry
            .v2_residency_owners
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        owners.retain(|owner| owner.strong_count() != 0);
        if !owners.iter().any(|current| current.ptr_eq(&owner)) {
            owners.push(owner);
        }
        V2ResidencyRegistration {
            _entry: Arc::clone(&self.entry),
        }
    }

    pub(super) fn retire_v2_residency(&self, expected: &Arc<CodexThread>) {
        let mut owners = self
            .entry
            .v2_residency_owners
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        owners.retain(|owner| {
            let Some(owner) = owner.upgrade() else {
                return false;
            };
            owner.retire_resident_generation(self.entry.thread_id, expected);
            true
        });
    }
}

impl Drop for ThreadRegistryLeaseEntry {
    fn drop(&mut self) {
        let Some(registry) = self.registry.upgrade() else {
            return;
        };
        match registry.map.try_lock() {
            Ok(mut map) => map.remove_if_idle(self.thread_id),
            Err(TryLockError::Poisoned(error)) => {
                error.into_inner().remove_if_idle(self.thread_id);
            }
            Err(TryLockError::WouldBlock) => {
                // A lease may be dropped on a native worker or during cancellation.
                // Hand off reclamation rather than waiting for the registry lock.
                let _ = registry.deferred_removals.send(self.thread_id);
            }
        }
    }
}

struct ThreadRegistryLeaseMap {
    entries: HashMap<ThreadId, Weak<ThreadRegistryLeaseEntry>>,
    deferred_removals: mpsc::Receiver<ThreadId>,
}

impl ThreadRegistryLeaseMap {
    fn remove_if_idle(&mut self, thread_id: ThreadId) {
        // An acquisition may have installed a replacement since the old entry
        // expired. Never remove an entry that still has a holder or waiter.
        if self
            .entries
            .get(&thread_id)
            .is_some_and(|entry| entry.strong_count() == 0)
        {
            self.entries.remove(&thread_id);
        }
    }
}

pub(super) struct ThreadRegistryLeases {
    map: Mutex<ThreadRegistryLeaseMap>,
    deferred_removals: mpsc::Sender<ThreadId>,
}

impl Default for ThreadRegistryLeases {
    fn default() -> Self {
        let (sender, receiver) = mpsc::channel();
        Self {
            map: Mutex::new(ThreadRegistryLeaseMap {
                entries: HashMap::new(),
                deferred_removals: receiver,
            }),
            deferred_removals: sender,
        }
    }
}

impl ThreadRegistryLeases {
    async fn acquire(self: &Arc<Self>, thread_id: ThreadId) -> ThreadRegistryLease {
        // Retain the entry while waiting as well as while holding the lock.
        let entry = self.entry(thread_id);
        let guard = Arc::clone(&entry.lock).lock_owned().await;
        ThreadRegistryLease {
            _guard: guard,
            entry,
        }
    }

    fn entry(self: &Arc<Self>, thread_id: ThreadId) -> Arc<ThreadRegistryLeaseEntry> {
        let mut map = self.map.lock().unwrap_or_else(PoisonError::into_inner);
        for _ in 0..THREAD_REGISTRY_RECLAIM_BATCH {
            let Ok(expired_id) = map.deferred_removals.try_recv() else {
                break;
            };
            map.remove_if_idle(expired_id);
        }
        let slot = map.entries.entry(thread_id).or_default();
        if let Some(entry) = slot.upgrade() {
            return entry;
        }
        let entry = Arc::new(ThreadRegistryLeaseEntry {
            thread_id,
            lock: Arc::new(AsyncMutex::new(())),
            registry: Arc::downgrade(self),
            v2_residency_owners: Default::default(),
        });
        *slot = Arc::downgrade(&entry);
        entry
    }
}

impl ThreadManager {
    pub fn subscribe_thread_created(&self) -> broadcast::Receiver<ThreadId> {
        self.state.thread_created_tx.subscribe()
    }

    /// Returns IDs whose current loaded instance emitted a `thread_created` notification.
    pub async fn list_thread_created_ids(&self) -> Vec<ThreadId> {
        self.state.list_thread_created_ids().await
    }

    /// Acquires the current notified instance and prevents replacement until the guard is dropped.
    pub async fn acquire_thread_created_thread(
        &self,
        thread_id: ThreadId,
    ) -> Option<ThreadCreatedThreadGuard> {
        self.state.acquire_thread_created_thread(thread_id).await
    }
}

impl ThreadManagerState {
    async fn list_thread_created_ids(&self) -> Vec<ThreadId> {
        let threads = self.threads.read().await;
        let mut created_instances = self
            .thread_created_instances
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        created_instances.retain(|thread_id, notified_thread| {
            let Some(notified_thread) = notified_thread.upgrade() else {
                return false;
            };
            threads
                .get(thread_id)
                .is_some_and(|loaded_thread| Arc::ptr_eq(loaded_thread, &notified_thread))
        });
        created_instances.keys().copied()
            .filter(|thread_id| !self.removal_is_committed(*thread_id))
            .collect()
    }

    async fn acquire_thread_created_thread(
        &self,
        thread_id: ThreadId,
    ) -> Option<ThreadCreatedThreadGuard> {
        let thread_registry_lease = self.acquire_thread_registry_lease(thread_id).await;
        let loaded_thread = self.get_thread(thread_id).await.ok()?;
        let created_instances = self
            .thread_created_instances
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let notified_thread = created_instances
            .get(&thread_id)
            .and_then(std::sync::Weak::upgrade)
            .filter(|notified_thread| Arc::ptr_eq(notified_thread, &loaded_thread))?;
        drop(created_instances);
        Some(ThreadCreatedThreadGuard {
            thread_id,
            thread: notified_thread,
            _thread_registry_lease: thread_registry_lease,
        })
    }

    pub(crate) async fn acquire_thread_registry_lease(
        &self,
        thread_id: ThreadId,
    ) -> ThreadRegistryLease {
        self.thread_registry_leases.acquire(thread_id).await
    }

    /// Serialize reconstruction through publication without holding the
    /// separate registry lease during setup or descendant recovery.
    pub(super) async fn acquire_resume_lease(
        &self,
        history: &InitialHistory,
    ) -> Option<ThreadRegistryLease> {
        match history {
            InitialHistory::Resumed(resumed) => {
                Some(self.resume_leases.acquire(resumed.conversation_id).await)
            }
            InitialHistory::New | InitialHistory::Cleared | InitialHistory::Forked(_) => None,
        }
    }

    pub(super) fn forget_thread_created_instance_if_same(
        &self,
        thread_id: &ThreadId,
        expected_thread: &Arc<CodexThread>,
    ) {
        let mut created_instances = self
            .thread_created_instances
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if created_instances
            .get(thread_id)
            .and_then(std::sync::Weak::upgrade)
            .is_some_and(|notified_thread| Arc::ptr_eq(&notified_thread, expected_thread))
        {
            created_instances.remove(thread_id);
        }
    }

    pub(crate) async fn notify_thread_created(
        &self,
        thread_id: ThreadId,
        thread: &Arc<CodexThread>,
    ) {
        let _thread_registry_lease = self.acquire_thread_registry_lease(thread_id).await;
        let threads = self.threads.read().await;
        if !threads
            .get(&thread_id)
            .is_some_and(|loaded_thread| Arc::ptr_eq(loaded_thread, thread))
        {
            return;
        }
        self.thread_created_instances
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(thread_id, Arc::downgrade(thread));
        let _ = self.thread_created_tx.send(thread_id);
    }
}

pub(super) const THREAD_CREATED_CHANNEL_CAPACITY: usize = 1024;

pub(crate) struct ThreadRegistryLease {
    // Unlock before releasing the entry reference.
    _guard: OwnedMutexGuard<()>,
    pub(super) entry: Arc<ThreadRegistryLeaseEntry>,
}

pub(crate) trait V2ResidencyOwner: Send + Sync {
    fn retire_resident_generation(&self, thread_id: ThreadId, expected: &Arc<CodexThread>);
}

/// Keeps this ID's publication fence alive for a charged residency generation.
#[derive(Clone)]
pub(crate) struct V2ResidencyRegistration {
    _entry: Arc<ThreadRegistryLeaseEntry>,
}

pub(super) struct ThreadRegistryLeaseEntry {
    pub(super) thread_id: ThreadId,
    lock: Arc<AsyncMutex<()>>,
    registry: Weak<ThreadRegistryLeases>,
    v2_residency_owners: std::sync::Mutex<Vec<Weak<dyn V2ResidencyOwner>>>,
}

/// Keeps the exact notified thread instance loaded while a consumer registers it.
pub struct ThreadCreatedThreadGuard {
    thread_id: ThreadId,
    thread: Arc<CodexThread>,
    _thread_registry_lease: ThreadRegistryLease,
}

impl ThreadCreatedThreadGuard {
    pub fn thread_id(&self) -> ThreadId {
        self.thread_id
    }

    pub fn thread(&self) -> &Arc<CodexThread> {
        &self.thread
    }
}
