use std::collections::HashMap;
use std::collections::HashSet;
use std::hash::Hash;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::Weak;
use std::time::Instant;

use codex_protocol::ThreadId;
use tokio::sync::OwnedMutexGuard;
use tokio::sync::OwnedRwLockReadGuard;
use tokio::sync::OwnedRwLockWriteGuard;
use tokio::sync::RwLock;
use tokio::sync::RwLockWriteGuard;

/// A weak gate is upgraded and replaced under one registry lock so an identity
/// cannot get two live gates. Amortize the capacity-wide stale-entry sweep
/// over the admissions since the previous sweep; the fast path is one lookup.
pub(super) struct WeakGateRegistry<K, V> {
    entries: HashMap<K, Weak<V>>,
    admissions_until_sweep: usize,
}

impl<K, V> Default for WeakGateRegistry<K, V> {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            admissions_until_sweep: 64,
        }
    }
}

impl<K: Eq + Hash, V> WeakGateRegistry<K, V> {
    pub(super) fn get_or_insert_with(&mut self, key: K, make: impl FnOnce() -> V) -> Arc<V> {
        self.admissions_until_sweep -= 1;
        if self.admissions_until_sweep == 0 {
            self.entries.retain(|_, gate| gate.strong_count() > 0);
            if self.entries.len() <= self.entries.capacity() / 4 {
                self.entries.shrink_to_fit();
            }
            self.admissions_until_sweep = self.entries.capacity().max(64);
        }
        let entry = self.entries.entry(key).or_default();
        entry.upgrade().unwrap_or_else(|| {
            let gate = Arc::new(make());
            *entry = Arc::downgrade(&gate);
            gate
        })
    }

    fn get<Q>(&self, key: &Q) -> Option<Arc<V>>
    where
        K: std::borrow::Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        self.entries.get(key).and_then(Weak::upgrade)
    }
}

/// Independent lifecycle publication shares admission, while destructive and
/// metadata mutations remain exclusive. Equal resume identities stay ordered.
#[derive(Default)]
pub(crate) struct ThreadListState {
    state: Arc<RwLock<()>>,
    mutation_delivery: Arc<RwLock<()>>,
    thread_delivery: Mutex<WeakGateRegistry<ThreadId, tokio::sync::Mutex<()>>>,
    resumes: Mutex<WeakGateRegistry<String, tokio::sync::Mutex<()>>>,
}

pub(super) struct ThreadDeliveryPermit {
    _shared: OwnedRwLockReadGuard<()>,
    _thread: OwnedMutexGuard<()>,
    _related_thread: Option<OwnedMutexGuard<()>>,
}

pub(super) const MAX_SUBTREE_DELIVERY_KEYS: usize = 256;

pub(super) enum SubtreeDelivery {
    Exclusive { _guard: OwnedRwLockWriteGuard<()> },
    Keyed {
        _shared: OwnedRwLockReadGuard<()>,
        _threads: Vec<OwnedMutexGuard<()>>,
    },
}

pub(super) enum PublicationDelivery {
    Global { _state: OwnedRwLockReadGuard<()> },
    Keyed { _delivery: ThreadDeliveryPermit },
}

pub(super) struct ThreadResumePermit {
    state: Arc<RwLock<()>>,
    _state: Option<OwnedRwLockReadGuard<()>>,
    _thread: OwnedMutexGuard<()>,
}

impl ThreadResumePermit {
    pub(super) fn release_state(&mut self) {
        self._state.take();
    }

    pub(super) fn finish_with_delivery(
        &mut self,
        list: &ThreadListState,
        thread_id: ThreadId,
    ) -> Option<PublicationDelivery> {
        self._state
            .take()
            .map(|state| list.into_publication_delivery(state, thread_id, None))
    }

    pub(super) async fn reacquire_state(&mut self) {
        let started = wait_start();
        self._state = Some(Arc::clone(&self.state).read_owned().await);
        record_wait("resume_revalidate", started);
    }
}

fn wait_start() -> Option<Instant> {
    tracing::enabled!(target: "codex_app_server::desktop_benchmark", tracing::Level::DEBUG)
        .then(Instant::now)
}

fn record_wait(gate: &'static str, started: Option<Instant>) {
    if let Some(started) = started {
        tracing::debug!(target: "codex_app_server::desktop_benchmark",
            kdr_desktop_event = "gate_wait", gate,
            wait_us = started.elapsed().as_micros() as u64);
    }
}

impl ThreadListState {
    /// Use the exclusive fallback when the affected thread set is not known
    /// in advance (e.g. subtrees and project membership changes). Mutators
    /// take their delivery guards before the state write guard, and keep the
    /// delivery guards through their actual sends.
    pub(super) async fn acquire_mutation_delivery(&self) -> OwnedRwLockWriteGuard<()> {
        Arc::clone(&self.mutation_delivery).write_owned().await
    }

    /// After the committed result fixes the affected IDs, allow unrelated
    /// keyed operations through while keeping each affected thread ordered.
    /// A rollback reader may already have a key; never wait for it while
    /// holding the exclusive delivery lock.
    pub(super) fn finish_subtree_delivery(
        &self,
        guard: OwnedRwLockWriteGuard<()>,
        root: ThreadId,
        threads: impl IntoIterator<Item = ThreadId>,
    ) -> SubtreeDelivery {
        let mut keys = HashSet::from([root]);
        for id in threads {
            keys.insert(id);
            // Large subtrees need not allocate one delivery gate per member.
            if keys.len() > MAX_SUBTREE_DELIVERY_KEYS {
                return SubtreeDelivery::Exclusive { _guard: guard };
            }
        }
        let threads = keys
            .into_iter()
            .map(|id| self.thread_delivery_gate(id).try_lock_owned())
            .collect::<Result<Vec<_>, _>>();
        match threads {
            Ok(threads) => SubtreeDelivery::Keyed {
                _shared: OwnedRwLockWriteGuard::downgrade(guard),
                _threads: threads,
            },
            Err(_) => SubtreeDelivery::Exclusive { _guard: guard },
        }
    }

    fn thread_delivery_gate(&self, thread_id: ThreadId) -> Arc<tokio::sync::Mutex<()>> {
        self.thread_delivery
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_or_insert_with(thread_id, || tokio::sync::Mutex::new(()))
    }

    pub(crate) async fn acquire_thread_delivery_key(
        &self,
        thread_id: ThreadId,
    ) -> OwnedMutexGuard<()> {
        self.thread_delivery_gate(thread_id).lock_owned().await
    }

    pub(super) async fn acquire_thread_mutation_delivery(
        &self,
        thread_id: ThreadId,
    ) -> ThreadDeliveryPermit {
        let shared = Arc::clone(&self.mutation_delivery).read_owned().await;
        let thread = self.acquire_thread_delivery_key(thread_id).await;
        ThreadDeliveryPermit {
            _shared: shared,
            _thread: thread,
            _related_thread: None,
        }
    }

    /// After setup commits, replace the state read guard before starting any
    /// sends. Never wait for delivery locks under state: a mutator may own one
    /// and be waiting for state. If the keys cannot be reserved immediately,
    /// retain the original guard through publication instead.
    pub(super) fn into_publication_delivery(
        &self,
        state: OwnedRwLockReadGuard<()>,
        thread_id: ThreadId,
        related_thread_id: Option<ThreadId>,
    ) -> PublicationDelivery {
        let delivery = (|| {
            let shared = Arc::clone(&self.mutation_delivery).try_read_owned().ok()?;
            let thread = self.thread_delivery_gate(thread_id).try_lock_owned().ok()?;
            let related_thread = match related_thread_id {
                Some(id) if id != thread_id => {
                    Some(self.thread_delivery_gate(id).try_lock_owned().ok()?)
                }
                _ => None,
            };
            Some(ThreadDeliveryPermit {
                _shared: shared,
                _thread: thread,
                _related_thread: related_thread,
            })
        })();
        match delivery {
            Some(delivery) => PublicationDelivery::Keyed { _delivery: delivery },
            None => PublicationDelivery::Global { _state: state },
        }
    }

    pub(super) async fn acquire_publication(&self) -> OwnedRwLockReadGuard<()> {
        let started = wait_start();
        let guard = Arc::clone(&self.state).read_owned().await;
        record_wait("publication", started);
        guard
    }

    pub(crate) async fn acquire(&self) -> RwLockWriteGuard<'_, ()> {
        let started = wait_start();
        let guard = self.state.write().await;
        record_wait("mutation", started);
        guard
    }

    pub(crate) async fn acquire_owned(
        self: Arc<Self>,
    ) -> OwnedRwLockWriteGuard<()> {
        let started = wait_start();
        let guard = Arc::clone(&self.state).write_owned().await;
        record_wait("owned_mutation", started);
        guard
    }

    pub(super) async fn acquire_resume(&self, identity: String) -> ThreadResumePermit {
        let gate = self
            .resumes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_or_insert_with(identity, || tokio::sync::Mutex::new(()));
        // Never wait on the same-thread queue while holding shared admission:
        // a queued exclusive mutation must be able to settle first.
        let started = wait_start();
        let thread = gate.lock_owned().await;
        record_wait("resume_identity", started);
        ThreadResumePermit {
            state: Arc::clone(&self.state),
            _state: Some(self.acquire_publication().await),
            _thread: thread,
        }
    }

    /// Observe an existing resume without creating a new admission or
    /// retaining any child/publication permit while waiting.
    pub(super) async fn wait_for_existing_resume(&self, identity: &str) {
        let gate = self
            .resumes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(identity);
        if let Some(gate) = gate {
            let started = wait_start();
            let _parent = gate.lock_owned().await;
            record_wait("resume_parent", started);
        }
    }
}
