//! Watches subscribed files or directories and routes coarse-grained change
//! notifications to the subscribers that own matching watched paths.

mod wait;

pub use wait::WaitOutcome;
pub use wait::Subscription;
pub use wait::wait_until;

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::RwLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use notify::Event;
use notify::EventKind;
use notify::RecommendedWatcher;
use notify::RecursiveMode;
use notify::Watcher;
use notify::event::ModifyKind;
use notify::event::RenameMode;
use tokio::runtime::Handle;
use tokio::sync::Mutex as AsyncMutex;
use tokio::sync::Notify;
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio::time::sleep;
use tokio::time::sleep_until;
use tracing::info;
use tracing::warn;

const RAW_EVENT_BUFFER_CAPACITY: usize = 1024;
/// Raw events reconciled in one pass. Draining a burst into one blocking hop
/// and one state-lock acquisition keeps the loop ahead of backend bursts
/// instead of overflowing the queue into a rescan of every subscriber.
const RAW_EVENT_BATCH_LIMIT: usize = RAW_EVENT_BUFFER_CAPACITY;
// Bound the queued and in-flight raw paths together, not just the number of
// events. The per-path charge also bounds the number of short or empty paths.
const RAW_EVENT_BYTE_BUDGET: usize = 8 * 1024 * 1024;
const RAW_EVENT_PATH_OVERHEAD: usize = 128;
const SUBSCRIBER_PATH_BUFFER_CAPACITY: usize = 4096;
const DEGRADED_RECONCILE_INITIAL_DELAY: Duration = Duration::from_millis(25);
const DEGRADED_RECONCILE_MAX_DELAY: Duration = Duration::from_secs(1);

/// Watchers returned by [`FileWatcher::shared`], keyed by the Tokio runtime
/// that runs their event loop.
type SharedWatcherSlot = Mutex<std::sync::Weak<FileWatcher>>;
static SHARED_WATCHERS: Mutex<Vec<(tokio::runtime::Id, std::sync::Weak<SharedWatcherSlot>)>> =
    Mutex::new(Vec::new());

#[derive(Debug, Clone, PartialEq, Eq)]
/// Coalesced file change notification for a subscriber.
pub struct FileWatcherEvent {
    /// Changed paths delivered in sorted order with duplicates removed.
    pub paths: Vec<PathBuf>,
    /// Whether one or more paths could not be retained and the subscriber must
    /// rescan its watched state instead of relying only on `paths`.
    pub rescan_required: bool,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
/// Path subscription registered by a [`FileWatcherSubscriber`].
pub struct WatchPath {
    /// Root path to watch.
    pub path: PathBuf,
    /// Whether events below `path` should match recursively.
    pub recursive: bool,
}

type SubscriberId = u64;

#[derive(Default)]
struct WatchState {
    terminal: bool,
    admission: Arc<RawEventAdmission>,
    admission_dirty: bool,
    pending_requests: HashSet<(SubscriberId, SubscriberWatchKey)>,
    next_subscriber_id: SubscriberId,
    path_ref_counts: HashMap<PathBuf, PathWatchCounts>,
    subscribers: HashMap<SubscriberId, SubscriberState>,
}

struct SubscriberState {
    watched_paths: HashMap<SubscriberWatchKey, SubscriberWatchState>,
    tx: WatchSender,
}

/// Stable per-subscriber watch identity.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct SubscriberWatchKey {
    /// Lexical path bound to the registration-time working directory. Resolve
    /// and reconcile this path without consulting the working directory again.
    requested: WatchPath,
    /// Original path requested by the subscriber, retained for delivery.
    reported_path: PathBuf,
    /// Namespace-only guards never widen delivered content invalidations.
    namespace_guard: bool,
}

/// Mutable per-subscriber watch state.
struct SubscriberWatchState {
    /// Existing path passed to the OS watcher and used for ref-counting: the
    /// canonical spelling of `requested`, or of its nearest existing directory
    /// ancestor while `requested` is missing (see `actual_watch_path`). On
    /// Windows that spelling carries the verbatim `\\?\` prefix, so it usually
    /// differs from `requested`.
    actual: WatchPath,
    /// Current canonical equivalent of `requested` used to match backend
    /// events. This can change when an initially missing path appears through
    /// a symlink or another canonical namespace.
    matched: WatchPath,
    count: usize,
    /// Whether the requested path existed the last time an ancestor event was
    /// handled. This preserves delete notifications for fallback watches.
    last_exists: bool,
    /// Whether this watch started from a missing path. Such watches normalize
    /// ancestor create/delete events back to `requested`.
    fallback: bool,
}

/// Registration-time watch data before it is merged into subscriber state.
///
/// The key is stable for unregistering while `actual` may later move closer
/// to the requested path as missing path components are created.
#[derive(Clone)]
struct SubscriberWatchRegistration {
    /// Immutable subscriber-visible identity for this registration.
    key: SubscriberWatchKey,
    /// Existing path initially passed to the OS watcher.
    actual: WatchPath,
    /// Canonical path namespace initially used for event matching.
    matched: WatchPath,
    /// Whether registration started from a missing path fallback.
    fallback: bool,
}

struct RegisteredPaths {
    newly_covered: Vec<PathBuf>,
    matched: Vec<(PathBuf, PathBuf)>,
}

/// Receives coalesced change notifications for a single subscriber.
pub struct Receiver {
    inner: Arc<ReceiverInner>,
}

struct WatchSender {
    inner: Arc<ReceiverInner>,
}

struct ReceiverInner {
    closed: AtomicBool,
    changed_paths: AsyncMutex<BTreeSet<PathBuf>>,
    rescan_required: AtomicBool,
    notify: Notify,
    sender_count: AtomicUsize,
}

impl Receiver {
    /// Waits for the next batch of changed paths, or returns `None` once the
    /// corresponding subscriber has been removed and no more events can arrive.
    pub async fn recv(&mut self) -> Option<FileWatcherEvent> {
        loop {
            let notified = self.inner.notify.notified();
            {
                let mut changed_paths = self.inner.changed_paths.lock().await;
                // Closing publishes its final rescan before setting closed.
                // Observe terminal state first, then drain all prior events.
                let terminal = self.inner.closed.load(Ordering::Acquire)
                    || self.inner.sender_count.load(Ordering::Acquire) == 0;
                let rescan_required = self.inner.rescan_required.swap(false, Ordering::AcqRel);
                if rescan_required || !changed_paths.is_empty() {
                    return Some(FileWatcherEvent {
                        paths: std::mem::take(&mut *changed_paths).into_iter().collect(),
                        rescan_required,
                    });
                }
                if terminal {
                    return None;
                }
            }
            notified.await;
        }
    }
}

impl WatchSender {
    fn close(&self) {
        self.mark_rescan_required();
        self.inner.closed.store(true, Ordering::Release);
        self.inner.notify.notify_one();
    }

    async fn add_changed_paths(&self, paths: &[PathBuf]) {
        if paths.is_empty() || self.inner.rescan_required.load(Ordering::Acquire) {
            return;
        }

        let mut changed_paths = self.inner.changed_paths.lock().await;
        if self.inner.rescan_required.load(Ordering::Acquire) {
            return;
        }
        let previous_len = changed_paths.len();
        for path in paths {
            if !insert_changed_path(&mut changed_paths, path.clone()) {
                changed_paths.clear();
                drop(changed_paths);
                // Distinct from backend or ingress loss: this subscriber's own
                // undrained path buffer could not retain an admitted change.
                info!("file watcher subscriber path buffer overflowed; that subscriber must rescan");
                self.mark_rescan_required();
                return;
            }
        }
        if changed_paths.len() != previous_len {
            self.inner.notify.notify_one();
        }
    }

    fn mark_rescan_required(&self) {
        self.inner.rescan_required.store(true, Ordering::Release);
        self.inner.notify.notify_one();
    }
}

impl Clone for WatchSender {
    fn clone(&self) -> Self {
        self.inner.sender_count.fetch_add(1, Ordering::Relaxed);
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl Drop for WatchSender {
    fn drop(&mut self) {
        if self.inner.sender_count.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.inner.notify.notify_waiters();
        }
    }
}

fn watch_channel() -> (WatchSender, Receiver) {
    let inner = Arc::new(ReceiverInner {
        closed: AtomicBool::new(false),
        changed_paths: AsyncMutex::new(BTreeSet::new()),
        rescan_required: AtomicBool::new(false),
        notify: Notify::new(),
        sender_count: AtomicUsize::new(1),
    });
    (
        WatchSender {
            inner: Arc::clone(&inner),
        },
        Receiver { inner },
    )
}

/// Coarsens the deepest retained paths until another distinct path fits.
///
/// Overflow is rare and already means an exact path list is too large. Keeping
/// directory-level evidence is preferable to replacing every known change with
/// a global rescan marker, because consumers can still preserve freshness for
/// unrelated paths.
fn compress_changed_paths(paths: &mut BTreeSet<PathBuf>, capacity: usize) -> bool {
    if capacity == 0 {
        return false;
    }
    if paths.len() < capacity {
        return true;
    }

    // Move paths into depth buckets once. Only the deepest bucket changes in
    // each round, and popping a component reuses the owned path allocation.
    let mut by_depth = BTreeMap::<usize, BTreeSet<PathBuf>>::new();
    let mut count = paths.len();
    for path in std::mem::take(paths) {
        by_depth
            .entry(path.components().count())
            .or_default()
            .insert(path);
    }
    while count >= capacity {
        let Some((depth, deepest)) = by_depth.pop_last() else {
            break;
        };
        count -= deepest.len();
        let mut changed = false;
        for mut path in deepest {
            let parent_depth = if path.pop() {
                changed = true;
                depth - 1
            } else {
                depth
            };
            if by_depth.entry(parent_depth).or_default().insert(path) {
                count += 1;
            }
        }
        if !changed {
            break;
        }
    }
    *paths = by_depth.into_values().flatten().collect();
    count < capacity
}

/// Adds one path to a bounded changed-path set, coarsening retained paths when
/// the set is full. Returns `false` when the path cannot be retained and the
/// owner must fall back to a rescan.
fn insert_changed_path(paths: &mut BTreeSet<PathBuf>, path: PathBuf) -> bool {
    if paths.len() >= SUBSCRIBER_PATH_BUFFER_CAPACITY
        && !paths.contains(&path)
        && !compress_changed_paths(paths, SUBSCRIBER_PATH_BUFFER_CAPACITY)
    {
        return false;
    }
    paths.insert(path);
    true
}

/// Changes a receiver wrapper has accumulated but not yet emitted.
#[derive(Default)]
struct PendingChanges {
    paths: BTreeSet<PathBuf>,
    rescan_required: bool,
}

impl PendingChanges {
    fn merge(&mut self, event: FileWatcherEvent) {
        self.rescan_required |= event.rescan_required;
        if self.rescan_required {
            self.paths.clear();
            return;
        }
        for path in event.paths {
            if !insert_changed_path(&mut self.paths, path) {
                self.paths.clear();
                self.rescan_required = true;
                return;
            }
        }
    }

    fn is_empty(&self) -> bool {
        self.paths.is_empty() && !self.rescan_required
    }

    fn take(&mut self) -> Option<FileWatcherEvent> {
        if self.is_empty() {
            return None;
        }
        Some(FileWatcherEvent {
            paths: std::mem::take(&mut self.paths).into_iter().collect(),
            rescan_required: std::mem::take(&mut self.rescan_required),
        })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct PathWatchCounts {
    non_recursive: usize,
    recursive: usize,
}

impl PathWatchCounts {
    fn increment(&mut self, recursive: bool, amount: usize) {
        if recursive {
            self.recursive += amount;
        } else {
            self.non_recursive += amount;
        }
    }

    fn decrement(&mut self, recursive: bool, amount: usize) {
        if recursive {
            self.recursive = self.recursive.saturating_sub(amount);
        } else {
            self.non_recursive = self.non_recursive.saturating_sub(amount);
        }
    }

    fn effective_mode(self) -> Option<RecursiveMode> {
        if self.recursive > 0 {
            Some(RecursiveMode::Recursive)
        } else if self.non_recursive > 0 {
            Some(RecursiveMode::NonRecursive)
        } else {
            None
        }
    }

    fn is_empty(self) -> bool {
        self.non_recursive == 0 && self.recursive == 0
    }
}

struct FileWatcherInner {
    watcher: RecommendedWatcher,
    raw_tx: mpsc::WeakSender<QueuedRawEvent>,
    raw_ingress: Arc<RawEventIngress>,
    native_paths: HashMap<PathBuf, RecursiveMode>,
    needs_rebuild: bool,
    #[cfg(windows)]
    native_reattach: HashSet<PathBuf>,
    #[cfg(windows)]
    native_ids: HashMap<PathBuf, u64>,
    #[cfg(windows)]
    next_native_id: u64,
    /// Explicit logical roots reconciled with the effective native coverage.
    watched_paths: HashMap<PathBuf, RecursiveMode>,
    /// Paths whose backend mode could not be reconciled with logical state.
    degraded_paths: HashSet<PathBuf>,
}

/// Coalesces bursts of watch notifications and emits at most once per interval.
pub struct ThrottledWatchReceiver {
    rx: Receiver,
    interval: Duration,
    next_allowed: Option<Instant>,
    pending: PendingChanges,
}

impl ThrottledWatchReceiver {
    /// Creates a throttling wrapper around a raw watcher [`Receiver`].
    pub fn new(rx: Receiver, interval: Duration) -> Self {
        Self {
            rx,
            interval,
            next_allowed: None,
            pending: PendingChanges::default(),
        }
    }

    /// Receives the next event immediately, then coalesces later events until
    /// the configured interval has elapsed since the previous emission.
    pub async fn recv(&mut self) -> Option<FileWatcherEvent> {
        self.recv_with_observer(|_| {}).await
    }

    /// Receives throttled events while exposing each raw event as soon as it is
    /// observed. This lets callers invalidate state immediately without also
    /// emitting externally visible notifications more than once per interval.
    pub async fn recv_with_observer(
        &mut self,
        mut observe: impl FnMut(&FileWatcherEvent),
    ) -> Option<FileWatcherEvent> {
        loop {
            let Some(next_allowed) = self.next_allowed else {
                let event = self.rx.recv().await?;
                observe(&event);
                self.next_allowed = Some(Instant::now() + self.interval);
                return Some(event);
            };

            tokio::select! {
                biased;
                _ = sleep_until(next_allowed) => {
                    self.next_allowed = None;
                    if let Some(event) = self.pending.take() {
                        self.next_allowed = Some(Instant::now() + self.interval);
                        return Some(event);
                    }
                },
                event = self.rx.recv() => match event {
                    Some(event) => {
                        observe(&event);
                        self.pending.merge(event);
                    }
                    None => return self.pending.take(),
                },
            }
        }
    }
}

/// Coalesces file watcher notifications that arrive within a fixed debounce
/// window after the first event in each batch.
pub struct DebouncedWatchReceiver {
    rx: Receiver,
    interval: Duration,
    pending: PendingChanges,
    deadline: Option<Instant>,
}

impl DebouncedWatchReceiver {
    /// Creates a debouncing wrapper around a raw watcher [`Receiver`].
    pub fn new(rx: Receiver, interval: Duration) -> Self {
        Self {
            rx,
            interval,
            pending: PendingChanges::default(),
            deadline: None,
        }
    }

    /// Receives the next debounced event batch.
    pub async fn recv(&mut self) -> Option<FileWatcherEvent> {
        while self.pending.is_empty() {
            let event = self.rx.recv().await?;
            self.pending.merge(event);
        }
        // Retain the first-event boundary when a caller cancels and recreates
        // recv (for example in select!), just as we retain its pending paths.
        let deadline = *self.deadline.get_or_insert(Instant::now() + self.interval);

        loop {
            tokio::select! {
                event = self.rx.recv() => match event {
                    Some(event) => self.pending.merge(event),
                    None => break,
                },
                _ = sleep_until(deadline) => break,
            }
        }

        // Merging never empties pending changes, so this batch is non-empty.
        self.deadline = None;
        self.pending.take()
    }
}

/// Handle used to register watched paths for one logical consumer.
pub struct FileWatcherSubscriber {
    id: SubscriberId,
    file_watcher: Arc<FileWatcher>,
}

impl FileWatcherSubscriber {
    /// Registers the provided paths for this subscriber and returns an RAII
    /// guard that unregisters them on drop.
    pub fn register_paths(
        &self,
        watched_paths: Vec<WatchPath>,
    ) -> notify::Result<WatchRegistration> {
        self.register_paths_until_abandoned(watched_paths, None)
    }

    fn register_paths_until_abandoned(
        &self,
        watched_paths: Vec<WatchPath>,
        abandoned: Option<&AtomicBool>,
    ) -> notify::Result<WatchRegistration> {
        check_registration_active(abandoned)?;
        // Shared, nonrecursive guards cover each relocatable namespace component.
        // Include both spellings: an alias and its target can move independently.
        let mut guards = BTreeSet::new();
        let mut requests = Vec::new();
        for mut requested in dedupe_watched_paths(watched_paths) {
            check_registration_active(abandoned)?;
            let reported_path = requested.path.clone();
            if !requested.path.is_absolute() {
                requested.path = std::path::absolute(&requested.path).map_err(notify::Error::io)?;
            }
            for root in [
                requested.path.clone(),
                canonical_watch_path(&requested.path),
            ] {
                guards.extend(root.ancestors().skip(1).map(Path::to_path_buf));
            }
            requests.push(SubscriberWatchKey {
                requested,
                reported_path,
                namespace_guard: false,
            });
        }
        requests.extend(guards.into_iter().map(|path| SubscriberWatchKey {
            reported_path: path.clone(),
            requested: WatchPath {
                path,
                recursive: false,
            },
            namespace_guard: true,
        }));
        let mut watched_paths = Vec::new();
        for key in requests {
            check_registration_active(abandoned)?;
            let (actual, matched, fallback) = actual_watch_path(&key.requested);
            watched_paths.push(SubscriberWatchRegistration {
                key,
                actual,
                matched,
                fallback,
            });
        }
        let registered = self
            .file_watcher
            .register_paths(self.id, &watched_paths, abandoned)?;

        Ok(WatchRegistration {
            file_watcher: Arc::downgrade(&self.file_watcher),
            subscriber_id: self.id,
            newly_covered_paths: registered.newly_covered,
            matched_paths: registered.matched,
            watched_paths: watched_paths
                .iter()
                .map(|watch| watch.key.clone())
                .collect(),
        })
    }

}

impl Drop for FileWatcherSubscriber {
    fn drop(&mut self) {
        self.file_watcher.remove_subscriber(self.id);
    }
}

/// RAII guard for a set of active path registrations.
pub struct WatchRegistration {
    file_watcher: std::sync::Weak<FileWatcher>,
    subscriber_id: SubscriberId,
    watched_paths: Vec<SubscriberWatchKey>,
    newly_covered_paths: Vec<PathBuf>,
    matched_paths: Vec<(PathBuf, PathBuf)>,
}

impl WatchRegistration {
    /// Match path at registration time. For an absent target this is the
    /// canonical existing ancestor with the remaining components appended.
    pub fn matched_path(&self, requested: &Path) -> Option<&Path> {
        self.matched_paths
            .iter()
            .find(|(path, _)| path == requested)
            .map(|(_, matched)| matched.as_path())
    }

    /// Requested roots that had no continuously registered content owner before
    /// this lease. Consumers must reconcile snapshots made before acquisition.
    pub fn newly_covered_paths(&self) -> &[PathBuf] {
        &self.newly_covered_paths
    }
}

impl Default for WatchRegistration {
    fn default() -> Self {
        Self {
            file_watcher: std::sync::Weak::new(),
            subscriber_id: 0,
            watched_paths: Vec::new(),
            newly_covered_paths: Vec::new(),
            matched_paths: Vec::new(),
        }
    }
}

impl Drop for WatchRegistration {
    fn drop(&mut self) {
        if let Some(file_watcher) = self.file_watcher.upgrade() {
            file_watcher.unregister_paths(self.subscriber_id, &self.watched_paths);
        }
    }
}

/// Multi-subscriber file watcher built on top of `notify`.
pub struct FileWatcher {
    // Keep only this runtime's initialization slot alive while the watcher lives.
    _shared_slot: Option<Arc<SharedWatcherSlot>>,
    inner: Option<Arc<Mutex<FileWatcherInner>>>,
    state: Arc<RwLock<WatchState>>,
    reconcile_tx: Option<mpsc::Sender<()>>,
}

impl FileWatcher {
    /// Creates a live filesystem watcher and starts its background event loop
    /// on the current Tokio runtime.
    pub fn new() -> notify::Result<Self> {
        let handle = Handle::try_current().map_err(|err| {
            let message = format!("no Tokio runtime available for file watcher: {err}");
            notify::Error::generic(&message)
        })?;
        let state = WatchState::default();
        let raw_ingress = Arc::new(RawEventIngress {
            admission: Arc::clone(&state.admission),
            overflow: AtomicBool::new(false),
            overflow_causes: std::array::from_fn(|_| AtomicUsize::new(0)),
            wake: Notify::new(),
            reserved_bytes: AtomicUsize::new(0),
        });
        let (raw_tx, raw_rx) = mpsc::channel(RAW_EVENT_BUFFER_CAPACITY);
        let watcher = create_backend(raw_tx.clone(), Arc::clone(&raw_ingress))?;
        let inner = FileWatcherInner {
            watcher,
            raw_tx: raw_tx.downgrade(),
            raw_ingress: Arc::clone(&raw_ingress),
            native_paths: HashMap::new(),
            needs_rebuild: false,
            #[cfg(windows)]
            native_reattach: HashSet::new(),
            #[cfg(windows)]
            native_ids: HashMap::new(),
            #[cfg(windows)]
            next_native_id: 0,
            watched_paths: HashMap::new(),
            degraded_paths: HashSet::new(),
        };
        let state = Arc::new(RwLock::new(state));
        let inner = Arc::new(Mutex::new(inner));
        let (reconcile_tx, reconcile_rx) = mpsc::channel(1);
        let file_watcher = Self {
            _shared_slot: None,
            inner: Some(Arc::clone(&inner)),
            state,
            reconcile_tx: Some(reconcile_tx),
        };
        file_watcher.spawn_event_loop(&handle, raw_rx, raw_ingress);
        file_watcher.spawn_reconcile_loop(&handle, reconcile_rx, &inner);
        Ok(file_watcher)
    }

    /// Returns the live watcher shared by callers on the current Tokio
    /// runtime, creating it on first use.
    ///
    /// Subscribers stay independent, while overlapping registrations share a
    /// single backend watch and each backend event is reconciled once for all
    /// of them. The registry holds watchers weakly, so a shared watcher stops
    /// once its last user releases it.
    pub fn shared() -> notify::Result<Arc<Self>> {
        Self::shared_until_abandoned(None)
    }

    fn shared_until_abandoned(abandoned: Option<&AtomicBool>) -> notify::Result<Arc<Self>> {
        check_registration_active(abandoned)?;
        let runtime_id = Handle::try_current()
            .map_err(|err| {
                let message = format!("no Tokio runtime available for file watcher: {err}");
                notify::Error::generic(&message)
            })?
            .id();
        let slot = {
            let mut watchers = SHARED_WATCHERS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            watchers.retain(|(_, slot)| slot.strong_count() != 0);
            if let Some(slot) = watchers
                .iter()
                .find(|(id, _)| *id == runtime_id)
                .and_then(|(_, slot)| slot.upgrade())
            {
                slot
            } else {
                // A slot may have expired since retain(). Replace it rather
                // than leaving a stale entry ahead of the live slot.
                watchers.retain(|(id, _)| *id != runtime_id);
                let slot = Arc::new(SharedWatcherSlot::default());
                watchers.push((runtime_id, Arc::downgrade(&slot)));
                slot
            }
        };
        let mut watcher = slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        check_registration_active(abandoned)?;
        if let Some(watcher) = watcher.upgrade().filter(|watcher| watcher.is_live()) {
            return Ok(watcher);
        }
        check_registration_active(abandoned)?;
        let live = Arc::new(Self {
            _shared_slot: Some(Arc::clone(&slot)),
            ..Self::new()?
        });
        *watcher = Arc::downgrade(&live);
        Ok(live)
    }

    /// Creates an inert watcher that only supports test-driven synthetic
    /// notifications.
    pub fn noop() -> Self {
        Self {
            _shared_slot: None,
            inner: None,
            state: Arc::new(RwLock::new(WatchState::default())),
            reconcile_tx: None,
        }
    }

    /// Adds a new subscriber and returns both its registration handle and its
    /// dedicated event receiver.
    pub fn add_subscriber(self: &Arc<Self>) -> (FileWatcherSubscriber, Receiver) {
        let (tx, rx) = watch_channel();
        let mut state = self
            .state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.terminal {
            tx.close();
        }
        let subscriber_id = state.next_subscriber_id;
        state.next_subscriber_id += 1;
        state.subscribers.insert(
            subscriber_id,
            SubscriberState {
                watched_paths: HashMap::new(),
                tx,
            },
        );

        let subscriber = FileWatcherSubscriber {
            id: subscriber_id,
            file_watcher: self.clone(),
        };
        (subscriber, rx)
    }

    fn register_paths(
        &self,
        subscriber_id: SubscriberId,
        watched_paths: &[SubscriberWatchRegistration],
        abandoned: Option<&AtomicBool>,
    ) -> notify::Result<RegisteredPaths> {
        check_registration_active(abandoned)?;
        let mut state = self
            .state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        check_registration_active(abandoned)?;
        let admission = Arc::clone(&state.admission);
        admission.suspend();
        let result = self.register_paths_locked(&mut state, subscriber_id, watched_paths, abandoned);
        if std::mem::take(&mut state.admission_dirty) {
            admission.refresh(&state);
        } else {
            admission.resume();
        }
        result
    }

    fn register_paths_locked<'a>(
        &'a self,
        state: &mut WatchState,
        subscriber_id: SubscriberId,
        watched_paths: &[SubscriberWatchRegistration],
        abandoned: Option<&AtomicBool>,
    ) -> notify::Result<RegisteredPaths> {
        if state.terminal {
            return Err(notify::Error::generic("filesystem observer has terminated"));
        }
        let mut inner_guard = self.inner.as_ref().map(|inner| {
            inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        });
        check_registration_active(abandoned)?;
        if inner_guard
            .as_ref()
            .is_some_and(|guard| guard.raw_tx.upgrade().is_none_or(|tx| tx.is_closed()))
        {
            state.terminal = true;
            for subscriber in state.subscribers.values() {
                subscriber.tx.close();
            }
            return Err(notify::Error::generic("filesystem observer has terminated"));
        }
        let mut newly_covered_paths = Vec::new();
        for registration in watched_paths {
            check_registration_active(abandoned)?;
            if registration.key.namespace_guard {
                continue;
            }
            let needs_refresh = inner_guard.as_ref().is_some_and(|guard| {
                guard.needs_rebuild
                    || Self::native_reattach_overlaps(guard, &registration.actual.path)
                    || guard.degraded_paths.iter().any(|path| {
                        path_namespaces_overlap(path, &registration.actual.path)
                    })
            }) || state.pending_requests.iter().any(|(_, key)| {
                path_namespaces_overlap(&key.requested.path, &registration.key.requested.path)
            });
            let has_owner = !needs_refresh && state.subscribers.values().any(|subscriber| {
                subscriber.watched_paths.iter().any(|(key, watch)| {
                    !key.namespace_guard
                        && (key.requested.path == registration.key.requested.path
                            || (key.requested.recursive
                                && registration.key.requested.path.starts_with(&key.requested.path)))
                        && (watch.matched == registration.matched
                            || (watch.matched.recursive
                                && registration.matched.path.starts_with(&watch.matched.path)))
                })
            });
            if !has_owner {
                newly_covered_paths.push(registration.key.reported_path.clone());
            }
        }
        let subscriber = state
            .subscribers
            .get(&subscriber_id)
            .ok_or_else(|| notify::Error::generic("file watcher subscriber was removed"))?;
        let mut staged_counts = HashMap::new();
        let mut staged_watches = Vec::with_capacity(watched_paths.len());
        let mut moved_keys = Vec::new();

        for registration in watched_paths {
            check_registration_active(abandoned)?;
            let previous = subscriber.watched_paths.get(&registration.key);
            let registration = if previous.is_some_and(|watch| watch.actual != registration.actual)
            {
                let (actual, matched, fallback) = actual_watch_path(&registration.key.requested);
                SubscriberWatchRegistration {
                    key: registration.key.clone(),
                    actual,
                    matched,
                    fallback,
                }
            } else {
                registration.clone()
            };
            if let Some(watch) = previous
                && watch.actual != registration.actual
            {
                change_path_count(state, &mut staged_counts, &watch.actual)
                    .decrement(watch.actual.recursive, watch.count);
                change_path_count(state, &mut staged_counts, &registration.actual)
                    .increment(registration.actual.recursive, watch.count);
                moved_keys.push(registration.key.clone());
                if !registration.key.namespace_guard {
                    newly_covered_paths.push(registration.key.reported_path.clone());
                }
            }
            change_path_count(state, &mut staged_counts, &registration.actual)
                .increment(registration.actual.recursive, 1);
            staged_watches.push(registration);
        }

        check_registration_active(abandoned)?;
        let modes = changed_watch_modes(&staged_counts);
        if let Err(err) = self.configure_registration_watches(state, &modes, &mut inner_guard) {
            for path in modes.keys() {
                Self::mark_watch_degraded(path, &mut inner_guard);
                Self::mark_subscribers_rescan_for_path(state, path);
            }
            state.admission_dirty |= !moved_keys.is_empty();
            state
                .pending_requests
                .extend(moved_keys.into_iter().map(|key| (subscriber_id, key)));
            self.request_degraded_reconciliation();
            return Err(err);
        }

        commit_path_counts(state, staged_counts);
        if let Some(subscriber) = state.subscribers.get_mut(&subscriber_id) {
            if !moved_keys.is_empty() {
                subscriber.tx.mark_rescan_required();
            }
            for registration in staged_watches {
                match subscriber.watched_paths.entry(registration.key) {
                    std::collections::hash_map::Entry::Occupied(mut entry) => {
                        let watch = entry.get_mut();
                        watch.count += 1;
                        state.admission_dirty |= registration.fallback && !watch.fallback;
                        watch.fallback |= registration.fallback;
                        if watch.actual != registration.actual
                            || watch.matched != registration.matched
                        {
                            state.admission_dirty = true;
                            watch.last_exists = registration.matched.path.exists();
                            watch.actual = registration.actual;
                            watch.matched = registration.matched;
                        }
                    }
                    std::collections::hash_map::Entry::Vacant(entry) => {
                        state.admission_dirty = true;
                        entry.insert(SubscriberWatchState {
                            actual: registration.actual,
                            last_exists: registration.matched.path.exists(),
                            matched: registration.matched,
                            count: 1,
                            fallback: registration.fallback,
                        });
                    }
                }
            }
        }

        // Re-resolve after attaching all namespace guards. An alias may have
        // retargeted between the initial resolution and installation.
        if let Err(err) = self.reconcile_registered_paths_locked(
            state,
            subscriber_id,
            watched_paths,
            &mut newly_covered_paths,
            &mut inner_guard,
            abandoned,
        ) {
            let mut retired = HashMap::new();
            for registration in watched_paths {
                let removed =
                    Self::stage_unregister_path(state, subscriber_id, &registration.key, &mut retired);
                state.admission_dirty |= removed;
            }
            self.commit_unregistration(state, retired, &mut inner_guard);
            return Err(err);
        }

        newly_covered_paths.sort_unstable();
        newly_covered_paths.dedup();
        // Reconciliation can change which target the native watcher follows.
        // Snapshot installed matches under the same lock, not the setup guesses.
        let watches = &state.subscribers[&subscriber_id].watched_paths;
        let matched = watched_paths
            .iter()
            .filter(|watch| !watch.key.namespace_guard)
            .map(|watch| {
                (
                    watch.key.reported_path.clone(),
                    watches[&watch.key].matched.path.clone(),
                )
            })
            .collect();
        Ok(RegisteredPaths {
            newly_covered: newly_covered_paths,
            matched,
        })
    }

    fn reconcile_registered_paths_locked<'a>(
        &'a self,
        state: &mut WatchState,
        subscriber_id: SubscriberId,
        registrations: &[SubscriberWatchRegistration],
        newly_covered_paths: &mut Vec<PathBuf>,
        inner_guard: &mut Option<std::sync::MutexGuard<'a, FileWatcherInner>>,
        abandoned: Option<&AtomicBool>,
    ) -> notify::Result<()> {
        // Moving to a previously uncovered canonical namespace installs its
        // target guards too. Verify once after those moves; do not loop under
        // the state lock indefinitely if the caller's namespace keeps moving.
        for verify_only in [false, true] {
            let mut staged_counts = HashMap::new();
            let mut resolutions = Vec::with_capacity(registrations.len());
            for registration in registrations {
                check_registration_active(abandoned)?;
                let key = &registration.key;
                let (actual, matched, fallback) = actual_watch_path(&key.requested);
                let Some(watch) = state
                    .subscribers
                    .get(&subscriber_id)
                    .and_then(|subscriber| subscriber.watched_paths.get(key))
                else {
                    return Err(notify::Error::generic("file watcher subscriber was removed"));
                };
                let moved = watch.actual != actual;
                let changed = moved || watch.matched != matched;
                if verify_only && changed {
                    state.admission_dirty = true;
                    state.pending_requests.insert((subscriber_id, key.clone()));
                    if let Some(subscriber) = state.subscribers.get(&subscriber_id) {
                        subscriber.tx.mark_rescan_required();
                    }
                    self.request_degraded_reconciliation();
                    return Err(notify::Error::generic(
                        "failed to reconcile the requested watch namespace",
                    ));
                }
                if moved {
                    change_path_count(state, &mut staged_counts, &watch.actual)
                        .decrement(watch.actual.recursive, watch.count);
                    change_path_count(state, &mut staged_counts, &actual)
                        .increment(actual.recursive, watch.count);
                }
                resolutions.push((key, actual, matched, fallback, moved, changed));
            }

            check_registration_active(abandoned)?;
            let coverage_moved = !staged_counts.is_empty();
            let modes = changed_watch_modes(&staged_counts);
            if let Err(err) = self.configure_registration_watches(state, &modes, inner_guard) {
                for path in modes.keys() {
                    Self::mark_watch_degraded(path, inner_guard);
                    Self::mark_subscribers_rescan_for_path(state, path);
                }
                for (key, _, _, _, moved, _) in resolutions {
                    if moved {
                        state.admission_dirty = true;
                        state.pending_requests.insert((subscriber_id, key.clone()));
                    }
                }
                if let Some(subscriber) = state.subscribers.get(&subscriber_id) {
                    subscriber.tx.mark_rescan_required();
                }
                self.request_degraded_reconciliation();
                return Err(err);
            }
            commit_path_counts(state, staged_counts);
            for (key, actual, matched, fallback, _, changed) in resolutions {
                if let Some(subscriber) = state.subscribers.get_mut(&subscriber_id) {
                    if let Some(watch) = subscriber.watched_paths.get_mut(key) {
                        state.admission_dirty |= changed || (fallback && !watch.fallback);
                        watch.actual = actual;
                        if changed {
                            watch.last_exists = matched.path.exists();
                        }
                        watch.matched = matched;
                        watch.fallback |= fallback;
                    }
                    if changed && !key.namespace_guard {
                        // Existing owners and the acquiring consumer must
                        // reconcile snapshots of the pre-coverage namespace.
                        newly_covered_paths.push(key.reported_path.clone());
                        subscriber.tx.mark_rescan_required();
                    }
                }
                state.admission_dirty |=
                    state.pending_requests.remove(&(subscriber_id, key.clone()));
            }
            if !coverage_moved {
                break;
            }
        }
        Ok(())
    }

    fn configure_registration_watches<'a>(
        &'a self,
        state: &WatchState,
        modes: &HashMap<PathBuf, Option<RecursiveMode>>,
        inner_guard: &mut Option<std::sync::MutexGuard<'a, FileWatcherInner>>,
    ) -> notify::Result<()> {
        let Err(err) = Self::reconfigure_watches_inner(self.inner.as_ref(), modes, inner_guard)
        else {
            return Ok(());
        };
        let Some(guard) = inner_guard.as_ref() else {
            return Err(err);
        };
        // A namespace move must acquire its new target even if narrowing a
        // previous root fails (for example, a still-shared old root disappeared).
        // Try keeping only the old coverage this transaction wanted to narrow.
        let retained = modes
            .iter()
            .filter_map(|(path, mode)| {
                let previous = guard.watched_paths.get(path).copied()?;
                match (previous, *mode) {
                    (_, None) | (RecursiveMode::Recursive, Some(RecursiveMode::NonRecursive)) => {
                        Some((path.clone(), Some(previous)))
                    }
                    _ => None,
                }
            })
            .collect::<Vec<_>>();
        if retained.is_empty() {
            return Err(err);
        }
        let mut expanded = modes.clone();
        expanded.extend(retained);
        Self::reconfigure_watches_inner(self.inner.as_ref(), &expanded, inner_guard)?;
        warn!("failed to retire previous filesystem coverage while registering: {err}");
        for (path, mode) in modes {
            if Self::set_watch_degraded(path, *mode, inner_guard) {
                Self::mark_subscribers_rescan_for_path(state, path);
            }
        }
        self.request_degraded_reconciliation();
        Ok(())
    }

    fn unregister_paths(&self, subscriber_id: SubscriberId, watched_paths: &[SubscriberWatchKey]) {
        let mut state = self
            .state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !state.subscribers.contains_key(&subscriber_id) || watched_paths.is_empty() {
            return;
        }
        let admission = Arc::clone(&state.admission);
        admission.suspend();
        let mut retired = HashMap::new();
        let mut filter_changed = false;
        for key in watched_paths {
            filter_changed |=
                Self::stage_unregister_path(&mut state, subscriber_id, key, &mut retired);
        }
        self.commit_unregistration(&mut state, retired, &mut None);
        if filter_changed {
            admission.refresh(&state);
        } else {
            admission.resume();
        }
    }

    fn stage_unregister_path(
        state: &mut WatchState,
        subscriber_id: SubscriberId,
        key: &SubscriberWatchKey,
        retired: &mut HashMap<PathBuf, PathWatchCounts>,
    ) -> bool {
        let Some(subscriber) = state.subscribers.get_mut(&subscriber_id) else {
            return false;
        };
        let Some(watch) = subscriber.watched_paths.get_mut(key) else {
            return false;
        };
        let actual = watch.actual.clone();
        watch.count -= 1;
        let removed = watch.count == 0;
        if removed {
            subscriber.watched_paths.remove(key);
            state.pending_requests.remove(&(subscriber_id, key.clone()));
        }
        change_path_count(state, retired, &actual).decrement(actual.recursive, 1);
        removed
    }

    fn remove_subscriber(&self, subscriber_id: SubscriberId) {
        let mut state = self
            .state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let admission = Arc::clone(&state.admission);
        admission.suspend();
        let pending_count = state.pending_requests.len();
        state.pending_requests.retain(|(id, _)| *id != subscriber_id);
        let Some(subscriber) = state.subscribers.remove(&subscriber_id) else {
            if pending_count != state.pending_requests.len() {
                admission.refresh(&state);
            } else {
                admission.resume();
            }
            return;
        };

        let has_watches = !subscriber.watched_paths.is_empty();
        let mut retired = HashMap::new();
        for watch in subscriber.watched_paths.into_values() {
            change_path_count(&state, &mut retired, &watch.actual)
                .decrement(watch.actual.recursive, watch.count);
        }
        self.commit_unregistration(&mut state, retired, &mut None);
        if has_watches || pending_count != state.pending_requests.len() {
            admission.refresh(&state);
        } else {
            admission.resume();
        }
    }

    fn commit_unregistration<'a>(
        &'a self,
        state: &mut WatchState,
        retired: HashMap<PathBuf, PathWatchCounts>,
        inner_guard: &mut Option<std::sync::MutexGuard<'a, FileWatcherInner>>,
    ) {
        let modes = changed_watch_modes(&retired);
        commit_path_counts(state, retired);
        if let Err(err) = Self::reconfigure_watches_inner(self.inner.as_ref(), &modes, inner_guard) {
            warn!("failed to reconfigure filesystem coverage while unregistering: {err}");
            for (path, desired_mode) in modes {
                if Self::set_watch_degraded(&path, desired_mode, inner_guard)
                    || inner_guard.as_ref().is_some_and(|guard| guard.needs_rebuild)
                {
                    Self::mark_watch_degraded(&path, inner_guard);
                    Self::mark_subscribers_rescan_for_path(state, &path);
                }
            }
            self.request_degraded_reconciliation();
        }
    }

    fn request_degraded_reconciliation(&self) {
        if let Some(reconcile_tx) = &self.reconcile_tx {
            request_reconciliation(reconcile_tx);
        }
    }

    fn reconfigure_watch_inner<'a>(
        inner: Option<&'a Arc<Mutex<FileWatcherInner>>>,
        path: &Path,
        next_mode: Option<RecursiveMode>,
        inner_guard: &mut Option<std::sync::MutexGuard<'a, FileWatcherInner>>,
    ) -> notify::Result<()> {
        let modes = HashMap::from([(path.to_path_buf(), next_mode)]);
        Self::reconfigure_watches_inner(inner, &modes, inner_guard)
    }

    fn reconfigure_watches_inner<'a>(
        inner: Option<&'a Arc<Mutex<FileWatcherInner>>>,
        modes: &HashMap<PathBuf, Option<RecursiveMode>>,
        inner_guard: &mut Option<std::sync::MutexGuard<'a, FileWatcherInner>>,
    ) -> notify::Result<()> {
        if modes.is_empty() {
            return Ok(());
        }
        let Some(inner) = inner else {
            return Ok(());
        };
        if inner_guard.is_none() {
            let guard = inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *inner_guard = Some(guard);
        }
        let Some(guard) = inner_guard.as_mut() else {
            return Ok(());
        };

        let mut changed = false;
        for (path, next_mode) in modes {
            let existing_mode = guard.watched_paths.get(path).copied();
            if existing_mode == *next_mode
                && !guard.needs_rebuild
                && !guard.degraded_paths.contains(path)
            {
                continue;
            }
            changed = true;
            if next_mode.is_some() && !path.exists() {
                let message = format!("watch path no longer exists: {}", path.display());
                return Err(notify::Error::generic(&message));
            }
        }
        if !changed {
            return Ok(());
        }

        let mut desired = guard.watched_paths.clone();
        for (path, next_mode) in modes {
            if let Some(mode) = next_mode {
                desired.insert(path.clone(), *mode);
            } else {
                desired.remove(path);
            }
        }
        let effective = effective_native_paths(&desired);
        let retires_coverage = guard
            .native_paths
            .iter()
            .any(|(path, mode)| effective.get(path) != Some(mode));
        // The injected failure models stopping a native root that leaves the
        // effective set. A mode change stages the root's replacement instead.
        if guard.needs_rebuild || retires_coverage {
            #[cfg(windows)]
            let retired_in_place = modes.iter().all(|(path, mode)| {
                mode.is_none() || guard.watched_paths.get(path) == mode.as_ref()
            }) && Self::retire_disjoint_native_paths(guard, &effective)?;
            #[cfg(not(windows))]
            let retired_in_place = false;
            if !retired_in_place {
                Self::rebuild_backend(guard, &effective)?;
            }
        } else {
            for (root, mode) in namespace_ordered_native_paths(&effective) {
                if guard.native_paths.get(root) != Some(&mode) {
                    if let Err(err) = Self::watch_backend(guard, root, mode) {
                        // A failed recursive add may already have installed descendants.
                        // Replace that uncertain instance, never accept its idempotent fast path.
                        guard.needs_rebuild = true;
                        let previous = effective_native_paths(&guard.watched_paths);
                        if let Err(cleanup) = Self::rebuild_backend(guard, &previous) {
                            warn!("failed to clean partial native registration: {cleanup}");
                        }
                        return Err(err);
                    }
                    guard.native_paths.insert(root.clone(), mode);
                }
            }
        }
        guard.watched_paths = desired;
        for path in modes.keys() {
            guard.degraded_paths.remove(path);
        }
        Ok(())
    }

    /// Windows acknowledges exact retirement. Keep the fast path disjoint.
    #[cfg(windows)]
    fn retire_disjoint_native_paths(
        guard: &mut FileWatcherInner,
        remaining: &HashMap<PathBuf, RecursiveMode>,
    ) -> notify::Result<bool> {
        if guard.needs_rebuild || !guard.degraded_paths.is_empty()
            || remaining.iter().any(|(root, mode)| guard.native_paths.get(root) != Some(mode))
        {
            return Ok(false);
        }
        let retired = guard
            .native_paths
            .keys()
            .filter(|root| !remaining.contains_key(*root))
            .cloned()
            .collect::<HashSet<_>>();
        if retired.is_empty()
            || remaining.keys().any(|root| {
                root.ancestors().any(|ancestor| retired.contains(ancestor))
            })
            || retired.iter().any(|root| {
                root.ancestors()
                    .any(|ancestor| remaining.get(ancestor) == Some(&RecursiveMode::Recursive))
            })
        {
            return Ok(false);
        }
        for root in retired {
            if let Err(error) = guard.watcher.unwatch(&root)
                && !matches!(&error.kind, notify::ErrorKind::WatchNotFound)
            {
                // Some exact removals may already have completed. Restore the
                // previous committed coverage before reporting the failed retire;
                // a failed restore keeps the existing degraded retry obligation.
                guard.needs_rebuild = true;
                let previous = effective_native_paths(&guard.watched_paths);
                if let Err(cleanup) = Self::rebuild_backend(guard, &previous) {
                    warn!("failed to restore partially retired native registration: {cleanup}");
                }
                return Err(error);
            }
            guard.native_reattach.remove(&root);
            guard.native_ids.remove(&root);
        }
        guard.native_paths = remaining.clone();
        Ok(true)
    }

    /// Stage complete coverage on one replacement instance before retiring the old
    /// instance. This bypasses notify's same-mode no-op and subtree unwatch hazards.
    fn rebuild_backend(
        guard: &mut FileWatcherInner,
        roots: &HashMap<PathBuf, RecursiveMode>,
    ) -> notify::Result<()> {
        let tx = guard
            .raw_tx
            .upgrade()
            .ok_or_else(|| notify::Error::generic("filesystem observer has terminated"))?;
        let mut watcher = create_backend(tx, Arc::clone(&guard.raw_ingress))?;
        #[cfg(windows)]
        let mut native_ids = HashMap::with_capacity(roots.len());
        for (root, mode) in namespace_ordered_native_paths(roots) {
            #[cfg(windows)]
            native_ids.insert(
                root.clone(),
                Self::watch_with_native_id(&mut watcher, &mut guard.next_native_id, root, mode)?,
            );
            #[cfg(not(windows))]
            watcher.watch(root, mode)?;
        }
        guard.watcher = watcher;
        guard.native_paths = roots.clone();
        guard.needs_rebuild = false;
        #[cfg(windows)]
        {
            guard.native_ids = native_ids;
            // Keep the retry obligation for surviving roots so a subscriber
            // that already consumed a loss hint learns coverage was restored.
            guard.native_reattach.retain(|path| roots.contains_key(path));
        }
        Ok(())
    }

    pub fn is_live(&self) -> bool {
        !self
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .terminal
            && self.inner.as_ref().is_none_or(|inner| {
                inner
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .raw_tx
                    .upgrade()
                    .is_some_and(|tx| !tx.is_closed())
            })
    }

    /// Whether this watcher's own bookkeeping shows every native watch the
    /// subscriber relies on installed right now: no pending namespace, no
    /// outstanding rebuild and no degraded path overlapping its coverage. This
    /// is deliberately conservative and blocks on the watcher locks, so an
    /// in-flight reconciliation pass finishes before the answer is read.
    fn subscriber_coverage_live(&self, subscriber_id: SubscriberId) -> bool {
        let state = self
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.terminal {
            return false;
        }
        let Some(subscriber) = state.subscribers.get(&subscriber_id) else {
            return false;
        };
        if state
            .pending_requests
            .iter()
            .any(|(id, _)| *id == subscriber_id)
        {
            return false;
        }
        // An inert watcher has no native coverage to vouch for.
        let Some(inner) = self.inner.as_ref() else {
            return false;
        };
        let guard = inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        !guard.needs_rebuild
            && guard.raw_tx.upgrade().is_some_and(|tx| !tx.is_closed())
            && !subscriber.watched_paths.values().any(|watch| {
                Self::native_reattach_overlaps(&guard, &watch.actual.path)
                    || guard
                    .degraded_paths
                    .iter()
                    .any(|path| path_namespaces_overlap(path, &watch.actual.path))
            })
    }

    #[cfg(windows)]
    fn native_reattach_overlaps(guard: &FileWatcherInner, path: &Path) -> bool {
        guard
            .native_reattach
            .iter()
            .any(|root| path.starts_with(root))
    }

    #[cfg(not(windows))]
    fn native_reattach_overlaps(_: &FileWatcherInner, _: &Path) -> bool {
        false
    }

    #[cfg(windows)]
    fn queue_native_reattach(
        guard: &mut FileWatcherInner,
        lost_roots: &HashSet<&Path>,
        rescan_roots: &HashSet<&Path>,
        rearm_all: bool,
    ) {
        guard.native_reattach.extend(
            guard
                .native_paths
                .keys()
                .filter(|path| {
                    rearm_all
                        || path.ancestors().any(|ancestor| lost_roots.contains(ancestor))
                        // The registration supplying an overflow re-armed unless a
                        // separate error says otherwise. Its lost reports could
                        // still have hidden replacement of descendant native roots.
                        || path.ancestors().skip(1).any(|ancestor| rescan_roots.contains(ancestor))
                })
                .cloned(),
        );
    }

    #[cfg(windows)]
    fn reconcile_native_reattach(
        state: &WatchState,
        guard: &mut FileWatcherInner,
        retry: bool,
    ) {
        let pending = guard
            .native_reattach
            .iter()
            .filter_map(|path| guard.native_paths.get(path).map(|mode| (path.clone(), *mode)))
            .collect::<HashMap<_, _>>();
        let mut affected_paths = Vec::new();
        for (path, mode) in namespace_ordered_native_paths(&pending) {
            // Windows opens the replacement before stopping the exact old
            // registration. A failed open changes neither sibling coverage
            // nor the bookkeeping for another root that was already restored.
            let failed = match Self::watch_backend(guard, path, mode) {
                Ok(()) => {
                    guard.native_reattach.remove(path);
                    false
                }
                Err(err) => {
                    warn!(
                        "failed to re-establish native filesystem coverage at {}: {err}",
                        path.display()
                    );
                    true
                }
            };
            // A fresh observation after successful retry covers events lost
            // while this native handle was missing. A failed reattach also
            // notifies immediately, even if the caller had a precise path.
            if !retry || !failed {
                affected_paths.push(path);
            }
        }
        if !affected_paths.is_empty() {
            for subscriber in state.subscribers.values() {
                if subscriber.watched_paths.values().any(|watch| {
                    affected_paths.iter().any(|root| watch.actual.path.starts_with(root))
                }) {
                    subscriber.tx.mark_rescan_required();
                }
            }
        }
    }

    fn watch_backend(
        guard: &mut FileWatcherInner,
        path: &Path,
        mode: RecursiveMode,
    ) -> notify::Result<()> {
        #[cfg(windows)]
        {
            let id =
                Self::watch_with_native_id(&mut guard.watcher, &mut guard.next_native_id, path, mode)?;
            guard.native_ids.insert(path.to_path_buf(), id);
            Ok(())
        }
        #[cfg(not(windows))]
        guard.watcher.watch(path, mode)
    }

    #[cfg(windows)]
    fn watch_with_native_id(
        watcher: &mut RecommendedWatcher,
        next_id: &mut u64,
        path: &Path,
        mode: RecursiveMode,
    ) -> notify::Result<u64> {
        let id = *next_id;
        *next_id = id
            .checked_add(1)
            .ok_or_else(|| notify::Error::generic("filesystem watch identity exhausted"))?;
        watcher.watch_with(path, notify::WatchPathConfig::new(mode).with_user_data(id))?;
        Ok(id)
    }

    fn set_watch_degraded(
        path: &Path,
        desired_mode: Option<RecursiveMode>,
        inner_guard: &mut Option<std::sync::MutexGuard<'_, FileWatcherInner>>,
    ) -> bool {
        let Some(guard) = inner_guard.as_mut() else {
            return false;
        };
        if guard.watched_paths.get(path).copied() == desired_mode {
            guard.degraded_paths.remove(path);
            false
        } else {
            guard.degraded_paths.insert(path.to_path_buf());
            true
        }
    }

    fn mark_watch_degraded(
        path: &Path,
        inner_guard: &mut Option<std::sync::MutexGuard<'_, FileWatcherInner>>,
    ) {
        if let Some(guard) = inner_guard.as_mut() {
            guard.degraded_paths.insert(path.to_path_buf());
        }
    }

    fn mark_subscribers_rescan_for_path(state: &WatchState, path: &Path) {
        for subscriber in state.subscribers.values() {
            if subscriber
                .watched_paths
                .values()
                .any(|watch| watch.actual.path == path)
            {
                subscriber.tx.mark_rescan_required();
            }
        }
    }

    fn spawn_reconcile_loop(
        &self,
        handle: &Handle,
        mut reconcile_rx: mpsc::Receiver<()>,
        inner: &Arc<Mutex<FileWatcherInner>>,
    ) {
        let state = Arc::clone(&self.state);
        let inner = Arc::downgrade(inner);
        handle.spawn(async move {
            while reconcile_rx.recv().await.is_some() {
                let mut retry_delay = DEGRADED_RECONCILE_INITIAL_DELAY;
                loop {
                    let Some(inner) = inner.upgrade() else {
                        return;
                    };
                    let reconcile_state = Arc::clone(&state);
                    let retry = tokio::task::spawn_blocking(move || {
                        Self::reconcile_degraded_paths(&reconcile_state, &inner)
                    })
                    .await;
                    match retry {
                        Ok(false) => break,
                        Ok(true) => {}
                        Err(err) => {
                            warn!("file watcher reconciliation worker failed: {err}");
                            break;
                        }
                    }

                    sleep(retry_delay).await;
                    retry_delay = retry_delay
                        .saturating_mul(2)
                        .min(DEGRADED_RECONCILE_MAX_DELAY);
                    // Capacity is one; a live producer can refill it indefinitely.
                    let _ = reconcile_rx.try_recv();
                }
            }
        });
    }

    fn reconcile_degraded_paths(
        state: &RwLock<WatchState>,
        inner: &Arc<Mutex<FileWatcherInner>>,
    ) -> bool {
        let pending = {
            let state = state
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.terminal {
                return false;
            }
            state
                .pending_requests
                .iter()
                .map(|(_, key)| key.requested.path.clone())
                .collect::<Vec<_>>()
        };
        if !pending.is_empty() {
            let mut changes = ObservedChanges {
                paths: pending,
                ..Default::default()
            };
            changes.normalize();
            for (subscriber, _) in Self::reconcile_subscribers(state, Some(inner), None, &changes) {
                // Coverage is restored before the refresh hint. Retry only
                // pending namespaces, not every unrelated recursive tree.
                subscriber.mark_rescan_required();
            }
        }
        let state = state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut inner_guard = Some(
            inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        let degraded_paths = inner_guard
            .as_ref()
            .map(|guard| guard.degraded_paths.iter().cloned().collect::<Vec<_>>())
            .unwrap_or_default();

        for path in degraded_paths {
            let desired_mode = state
                .path_ref_counts
                .get(&path)
                .copied()
                .and_then(PathWatchCounts::effective_mode);
            if let Err(err) =
                Self::reconfigure_watch_inner(Some(inner), &path, desired_mode, &mut inner_guard)
            {
                warn!(
                    "failed to reconcile degraded file watch {}: {err}",
                    path.display()
                );
                Self::mark_watch_degraded(&path, &mut inner_guard);
            } else {
                Self::set_watch_degraded(&path, desired_mode, &mut inner_guard);
                if desired_mode.is_some() {
                    // Changes made while the backend watch was missing produced
                    // no events, and the rescan signalled at degradation may
                    // already have been consumed.
                    Self::mark_subscribers_rescan_for_path(&state, &path);
                }
            }
        }

        #[cfg(windows)]
        if let Some(guard) = inner_guard.as_mut() {
            Self::reconcile_native_reattach(&state, guard, /* retry */ true);
            if !guard.native_reattach.is_empty() {
                return true;
            }
        }

        inner_guard
            .as_ref()
            .is_some_and(|guard| !guard.degraded_paths.is_empty())
            || !state.pending_requests.is_empty()
    }

    fn apply_actual_watch_move<'a>(
        state: &mut WatchState,
        old_actual: &WatchPath,
        new_actual: &WatchPath,
        count: usize,
        inner: Option<&'a Arc<Mutex<FileWatcherInner>>>,
        reconcile_tx: Option<&mpsc::Sender<()>>,
        inner_guard: &mut Option<std::sync::MutexGuard<'a, FileWatcherInner>>,
    ) -> bool {
        if old_actual == new_actual {
            return true;
        }
        if old_actual.path == new_actual.path {
            let Some(previous_counts) = state.path_ref_counts.get(&old_actual.path).copied() else {
                return false;
            };
            let mut next_counts = previous_counts;
            next_counts.decrement(old_actual.recursive, count);
            next_counts.increment(new_actual.recursive, count);
            let next_mode = next_counts.effective_mode();
            if let Err(err) =
                Self::reconfigure_watch_inner(inner, &old_actual.path, next_mode, inner_guard)
            {
                warn!(
                    "failed to change file watch mode for {}: {err}",
                    old_actual.path.display()
                );
                Self::mark_watch_degraded(&old_actual.path, inner_guard);
                Self::mark_subscribers_rescan_for_path(state, &old_actual.path);
                if let Some(reconcile_tx) = reconcile_tx {
                    request_reconciliation(reconcile_tx);
                }
                return false;
            }
            state
                .path_ref_counts
                .insert(old_actual.path.clone(), next_counts);
            return true;
        }

        let Some(previous_old_counts) = state.path_ref_counts.get(&old_actual.path).copied() else {
            return false;
        };
        let mut next_old_counts = previous_old_counts;
        next_old_counts.decrement(old_actual.recursive, count);
        let next_old_mode = next_old_counts.effective_mode();

        let previous_new_counts = state
            .path_ref_counts
            .get(&new_actual.path)
            .copied()
            .unwrap_or_default();
        let mut next_new_counts = previous_new_counts;
        next_new_counts.increment(new_actual.recursive, count);
        let next_new_mode = next_new_counts.effective_mode();

        if let Err(err) =
            Self::reconfigure_watch_inner(inner, &new_actual.path, next_new_mode, inner_guard)
        {
            warn!(
                "failed to move file watch to {}: {err}",
                new_actual.path.display()
            );
            Self::mark_watch_degraded(&new_actual.path, inner_guard);
            Self::mark_subscribers_rescan_for_path(state, &new_actual.path);
            if let Some(reconcile_tx) = reconcile_tx {
                request_reconciliation(reconcile_tx);
            }
            return false;
        }

        let old_reconfigure_result =
            Self::reconfigure_watch_inner(inner, &old_actual.path, next_old_mode, inner_guard);

        if next_old_counts.is_empty() {
            state.path_ref_counts.remove(&old_actual.path);
        } else {
            state
                .path_ref_counts
                .insert(old_actual.path.clone(), next_old_counts);
        }
        state
            .path_ref_counts
            .insert(new_actual.path.clone(), next_new_counts);

        if let Err(err) = &old_reconfigure_result {
            warn!(
                "failed to release previous file watch {} after moving to {}: {err}",
                old_actual.path.display(),
                new_actual.path.display()
            );
        }
        if old_reconfigure_result.is_err() {
            Self::mark_watch_degraded(&old_actual.path, inner_guard);
            Self::mark_subscribers_rescan_for_path(state, &old_actual.path);
            if let Some(reconcile_tx) = reconcile_tx {
                request_reconciliation(reconcile_tx);
            }
        } else {
            Self::set_watch_degraded(&old_actual.path, next_old_mode, inner_guard);
        }
        true
    }

    // Bridge `notify`'s callback-based events into the Tokio runtime and
    // notify the matching subscribers.
    fn spawn_event_loop(
        &self,
        handle: &Handle,
        mut raw_rx: mpsc::Receiver<QueuedRawEvent>,
        raw_ingress: Arc<RawEventIngress>,
    ) {
        let state = Arc::clone(&self.state);
        let inner = self.inner.as_ref().map(Arc::downgrade);
        let reconcile_tx = self.reconcile_tx.clone();
        handle.spawn(async move {
            loop {
                let mut raw_events = Vec::new();
                let closed = tokio::select! {
                    biased;
                    raw_event = raw_rx.recv() => match raw_event {
                        Some(raw_event) => {
                            raw_events.push(raw_event);
                            for _ in 1..RAW_EVENT_BATCH_LIMIT {
                                let Ok(raw_event) = raw_rx.try_recv() else {
                                    break;
                                };
                                raw_events.push(raw_event);
                            }
                            false
                        }
                        None => true,
                    },
                    _ = raw_ingress.wake.notified() => false,
                };
                let overflow = raw_ingress.overflow.swap(false, Ordering::AcqRel);
                if overflow || !raw_events.is_empty() {
                    // Attribution only: the rescan below is conservative for every
                    // cause. A mark racing this drain can leave a later pass
                    // with nothing new to report; its cause was counted here.
                    let causes = raw_ingress.take_overflow_causes();
                    if causes.iter().any(|count| *count != 0) {
                        info!(
                            backend_rescan = causes[RawOverflowCause::BackendRescan as usize],
                            ingress_event_paths = causes[RawOverflowCause::IngressEventPaths as usize],
                            ingress_queued_bytes = causes[RawOverflowCause::IngressQueuedBytes as usize],
                            ingress_channel_full = causes[RawOverflowCause::IngressChannelFull as usize],
                            "file watcher lost exact changes; affected subscribers must rescan"
                        );
                    }
                }
                if overflow || !raw_events.is_empty() {
                    let inner = inner.as_ref().and_then(std::sync::Weak::upgrade);
                    Self::reconcile_changes(
                        &state,
                        inner.as_ref(),
                        reconcile_tx.as_ref(),
                        raw_events,
                        overflow,
                    )
                    .await;
                }
                if closed {
                    let mut state = state
                        .write()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    state.terminal = true;
                    state.pending_requests.clear();
                    for subscriber in state.subscribers.values() {
                        subscriber.tx.close();
                    }
                    break;
                }
            }
        });
    }

    async fn reconcile_changes(
        state: &Arc<RwLock<WatchState>>,
        inner: Option<&Arc<Mutex<FileWatcherInner>>>,
        reconcile_tx: Option<&mpsc::Sender<()>>,
        raw_events: Vec<QueuedRawEvent>,
        overflow: bool,
    ) {
        let state = Arc::clone(state);
        let inner = inner.cloned();
        let reconcile_tx = reconcile_tx.cloned();
        let subscribers_to_notify = tokio::task::spawn_blocking(move || {
            let mut changes = ObservedChanges {
                rescan_required: overflow,
                #[cfg(windows)]
                rearm_all: overflow,
                ..Default::default()
            };
            let mut charges = Vec::with_capacity(raw_events.len());
            for QueuedRawEvent { event, charge } in raw_events {
                charges.push(charge);
                changes.record(event);
            }
            if changes.is_empty() {
                return Vec::new();
            }
            changes.normalize();
            Self::reconcile_subscribers(&state, inner.as_ref(), reconcile_tx.as_ref(), &changes)
        })
        .await;
        match subscribers_to_notify {
            Ok(subscribers) => {
                for (subscriber, changed_paths) in subscribers {
                    subscriber.add_changed_paths(&changed_paths).await;
                }
            }
            Err(err) => warn!("file watcher event reconciliation worker failed: {err}"),
        }
    }

    fn reconcile_subscribers(
        state: &RwLock<WatchState>,
        inner: Option<&Arc<Mutex<FileWatcherInner>>>,
        reconcile_tx: Option<&mpsc::Sender<()>>,
        changes: &ObservedChanges,
    ) -> Vec<(WatchSender, Vec<PathBuf>)> {
        let event_paths = EventPathIndex::new(&changes.paths);
        let mut state = state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut inner_guard: Option<std::sync::MutexGuard<'_, FileWatcherInner>> = None;
        #[cfg(windows)]
        let native_loss_paths = if let Some(inner) = inner
            && !changes.native_loss.is_empty()
        {
            let guard = inner_guard.insert(
                inner
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            );
            // Resolve IDs before this pass can move or replace watches.
            guard
                .native_ids
                .iter()
                .filter_map(|(path, id)| {
                    changes.native_loss.get(id).map(|failed| (path.clone(), *failed))
                })
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        #[cfg(windows)]
        let unknown_native_loss = native_loss_paths.len() != changes.native_loss.len();
        #[cfg(windows)]
        let rescan_roots = native_loss_paths
            .iter()
            .map(|(path, _)| path.as_path())
            .collect::<HashSet<_>>();
        let lost_roots = changes.lost_watch_roots.iter().map(PathBuf::as_path);
        #[cfg(windows)]
        let lost_roots = lost_roots.chain(
            native_loss_paths
                .iter()
                .filter_map(|(path, failed)| failed.then_some(path.as_path())),
        );
        let lost_roots = lost_roots.collect::<HashSet<_>>();
        let rescan = changes.rescan_required;
        // An ID retired before this pass cannot establish a narrower scope.
        #[cfg(windows)]
        let rescan = rescan || unknown_native_loss;
        let mut actual_watch_moves = Vec::new();
        let mut subscribers_to_rescan = Vec::new();
        let mut subscribers_to_notify = Vec::new();
        let mut relevant_paths = Vec::new();
        let admission = Arc::clone(&state.admission);
        let mut filtering_suspended = false;
        let mut filter_changed = false;
        // Subscribers sharing a requested path can share its resolution within
        // this pass. Never retain filesystem observations across event batches.
        let mut resolved_paths = HashMap::new();

        let WatchState {
            subscribers,
            path_ref_counts,
            pending_requests,
            ..
        } = &mut *state;
        for (subscriber_id, subscriber) in subscribers {
            let mut changed_paths = BTreeSet::new();
            // A lost namespace guard may hide a retargeted alias whose content
            // watch is on a different native root. Resolve the subscriber's
            // watches together, before moving any of its registrations.
            let watch_rescan = rescan;
            #[cfg(windows)]
            let watch_rescan = watch_rescan
                || (!rescan_roots.is_empty()
                    && subscriber.watched_paths.values().any(|watch| {
                        watch.actual.path.ancestors().any(|path| rescan_roots.contains(path))
                    }));
            let mut rescan_required = watch_rescan;
            let guard_mapped_paths = if watch_rescan {
                HashMap::new()
            } else {
                guard_mapped_event_paths(&subscriber.watched_paths, &event_paths)
            };
            let mut requested_namespace_paths = Vec::new();
            for (subscriber_watch, subscriber_watch_state) in &mut subscriber.watched_paths {
                relevant_paths.clear();
                requested_namespace_paths.clear();
                if !watch_rescan {
                    // Strict descendants cannot change a stable guard's
                    // resolution or be delivered to its owner. Do not walk a
                    // shared root guard's whole subtree for every subscriber.
                    let stable_guard = subscriber_watch.namespace_guard
                        && subscriber_watch_is_stable(subscriber_watch_state)
                        && (pending_requests.is_empty()
                            || !pending_requests.contains(&(*subscriber_id, subscriber_watch.clone())));
                    event_paths.add_overlapping(
                        &subscriber_watch.requested.path,
                        !stable_guard,
                        &mut relevant_paths,
                    );
                    if subscriber_watch.requested.path != subscriber_watch_state.matched.path {
                        event_paths.add_overlapping(
                            &subscriber_watch_state.matched.path,
                            !stable_guard,
                            &mut relevant_paths,
                        );
                    }
                    if subscriber_watch_state.fallback
                        && !stable_guard
                        && subscriber_watch_state.actual.path != subscriber_watch_state.matched.path
                    {
                        let actual = subscriber_watch_state.actual.path.as_path();
                        relevant_paths.extend(event_paths.exact(actual));
                        relevant_paths.extend_from_slice(event_paths.children(actual));
                    }
                    // Preserve event order and apply each path at most once
                    // when the requested, canonical and fallback sets overlap.
                    relevant_paths.sort_unstable();
                    relevant_paths.dedup();
                    relevant_paths.retain(|event_path| {
                        // A shared ancestor can report a stable directory's
                        // own timestamp on Windows. Preserve structural and
                        // descendant events.
                        !(changes.root_metadata_paths.contains(*event_path)
                            && subscriber_watch_is_stable(subscriber_watch_state)
                            && (*event_path == subscriber_watch_state.matched.path
                                || *event_path == subscriber_watch.requested.path)
                            && event_path.is_dir())
                    });
                    // Reports only a namespace guard places, such as the entry
                    // of an alias on the requested path. As below, a timestamp
                    // report for a watched directory above a stable watch is
                    // left out: the entry leading to the watch reports itself.
                    requested_namespace_paths.extend(
                        subscriber_watch
                            .requested
                            .path
                            .ancestors()
                            .filter_map(|requested_path| {
                                guard_mapped_paths.get_key_value(requested_path)
                            })
                            .filter(|(requested_path, event_paths)| {
                                event_paths.iter().any(|event_path| {
                                    !event_may_affect_watch(
                                        subscriber_watch,
                                        subscriber_watch_state,
                                        event_path,
                                    ) && !(changes.root_metadata_paths.contains(*event_path)
                                        && subscriber_watch_is_stable(
                                            subscriber_watch_state,
                                        )
                                        && **requested_path != subscriber_watch.requested.path
                                        && path_ref_counts.contains_key(*event_path)
                                        && event_path.is_dir())
                                })
                            })
                            .map(|(requested_path, _)| requested_path),
                    );
                    if relevant_paths.is_empty() && requested_namespace_paths.is_empty() {
                        continue;
                    }
                }
                // Lost events can hide a removed or replaced root, so
                // re-resolve even stable watches within the loss scope.
                let stable_descendant_event = !watch_rescan
                    && requested_namespace_paths.is_empty()
                    && subscriber_watch_is_stable(subscriber_watch_state)
                    && relevant_paths.iter().all(|event_path| {
                        is_strict_descendant(event_path, &subscriber_watch_state.matched.path)
                            || is_strict_descendant(event_path, &subscriber_watch.requested.path)
                    });
                let (new_actual, new_matched, fallback) = if stable_descendant_event {
                    (
                        subscriber_watch_state.actual.clone(),
                        subscriber_watch_state.matched.clone(),
                        false,
                    )
                } else {
                    if !filtering_suspended {
                        admission.suspend();
                        filtering_suspended = true;
                    }
                    resolved_paths
                        .entry(subscriber_watch.requested.clone())
                        .or_insert_with(|| {
                            actual_watch_path(&subscriber_watch.requested)
                        })
                        .clone()
                };
                // A Windows timestamp report for a directory above a stable
                // watch says only that the directory's entries changed. While
                // that directory is itself watched, the entry leading to this
                // watch reports its own creation, removal, or rename, and the
                // resolution above has already caught a retargeted link.
                let unmoved_stable_watch =
                    subscriber_watch_is_stable(subscriber_watch_state)
                        && subscriber_watch_state.actual == new_actual
                        && subscriber_watch_state.matched == new_matched;
                for event_path in relevant_paths
                    .iter()
                    .filter(|_| !subscriber_watch.namespace_guard)
                {
                    if unmoved_stable_watch
                        && changes.root_metadata_paths.contains(*event_path)
                        && path_ref_counts.contains_key(*event_path)
                        && (is_strict_descendant(&subscriber_watch_state.matched.path, event_path)
                            || is_strict_descendant(&subscriber_watch.requested.path, event_path))
                        && event_path.is_dir()
                    {
                        continue;
                    }
                    let changed_path = changed_path_for_event(
                        subscriber_watch,
                        subscriber_watch_state,
                        event_path,
                    )
                    .or_else(|| {
                        if subscriber_watch_state.matched == new_matched {
                            None
                        } else {
                            changed_path_for_matched_path(
                                subscriber_watch,
                                subscriber_watch_state,
                                &new_matched,
                                event_path,
                            )
                        }
                    });
                    if let Some(path) = changed_path
                        && !rescan_required
                        && !insert_changed_path(&mut changed_paths, path)
                    {
                        changed_paths.clear();
                        rescan_required = true;
                    }
                }
                // A guard placed these reports at or above the requested path.
                for requested_path in requested_namespace_paths
                    .iter()
                    .filter(|_| !subscriber_watch.namespace_guard)
                {
                    let changed_path = changed_path_for_matched_path(
                        subscriber_watch,
                        subscriber_watch_state,
                        &subscriber_watch.requested,
                        requested_path,
                    );
                    if let Some(path) = changed_path
                        && !rescan_required
                        && !insert_changed_path(&mut changed_paths, path)
                    {
                        changed_paths.clear();
                        rescan_required = true;
                    }
                }

                filter_changed |= (fallback && !subscriber_watch_state.fallback)
                    || subscriber_watch_state.matched != new_matched
                    || subscriber_watch_state.actual != new_actual;
                subscriber_watch_state.fallback |= fallback;
                if subscriber_watch_state.actual == new_actual {
                    // Re-resolution may find the target absent again. Its
                    // existing fallback/guards now own future promotion.
                    filter_changed |=
                        pending_requests.remove(&(*subscriber_id, subscriber_watch.clone()));
                    if watch_rescan || subscriber_watch_state.matched != new_matched {
                        subscriber_watch_state.last_exists = new_matched.path.exists();
                    }
                    subscriber_watch_state.matched = new_matched;
                } else {
                    actual_watch_moves.push((
                        *subscriber_id,
                        subscriber_watch.clone(),
                        subscriber_watch_state.actual.clone(),
                        new_actual,
                        new_matched,
                        subscriber_watch_state.count,
                    ));
                }
            }
            if rescan_required {
                subscribers_to_rescan.push(subscriber.tx.clone());
            } else if !changed_paths.is_empty() {
                subscribers_to_notify
                    .push((subscriber.tx.clone(), changed_paths.into_iter().collect()));
            }
        }

        let mut promoted_watches = Vec::new();
        for (subscriber_id, subscriber_watch, old_actual, new_actual, new_matched, count) in
            actual_watch_moves
        {
            let moved = Self::apply_actual_watch_move(
                &mut state,
                &old_actual,
                &new_actual,
                count,
                inner,
                reconcile_tx,
                &mut inner_guard,
            );
            let Some(subscriber) = state.subscribers.get_mut(&subscriber_id) else {
                continue;
            };
            if moved {
                if let Some(watch_state) = subscriber.watched_paths.get_mut(&subscriber_watch)
                    && watch_state.actual == old_actual
                {
                    watch_state.actual = new_actual;
                    watch_state.last_exists = new_matched.path.exists();
                    watch_state.matched = new_matched;
                }
                promoted_watches.push((subscriber_id, subscriber_watch));
            } else {
                subscriber.tx.mark_rescan_required();
                state
                    .pending_requests
                    .insert((subscriber_id, subscriber_watch));
            }
        }

        #[cfg(windows)]
        let rearm_all = changes.rearm_all || unknown_native_loss;
        #[cfg(windows)]
        if let Some(inner) = inner
            && (rearm_all || !lost_roots.is_empty() || !rescan_roots.is_empty())
        {
            let guard = inner_guard.get_or_insert_with(|| {
                inner
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
            });
            // A callback path can name a containing namespace entry that
            // disappeared and came back with the same spelling. Its native
            // descendants may still be attached to the previous object.
            Self::queue_native_reattach(
                guard,
                &lost_roots,
                &rescan_roots,
                rearm_all,
            );
            Self::reconcile_native_reattach(&state, guard, /* retry */ false);
            if !guard.native_reattach.is_empty()
                && let Some(reconcile_tx) = reconcile_tx
            {
                request_reconciliation(reconcile_tx);
            }
        }

        #[cfg(not(windows))]
        if let Some(inner) = inner
            && (rescan || !lost_roots.is_empty())
        {
            let guard = inner_guard.get_or_insert_with(|| {
                inner
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
            });
            let overlaps_loss = |path: &Path| {
                path.ancestors().any(|ancestor| lost_roots.contains(ancestor))
            };
            // An explicitly installed root may have been dropped. Keep
            // conservative recovery for referenced directories implicit in a
            // native recursive root too (some backends attach to each dir).
            // A regular file subsumed by surviving recursive coverage has
            // no such installation to re-arm.
            let needs_rearm = if rescan {
                !guard.native_paths.is_empty() || !state.path_ref_counts.is_empty()
            } else {
                lost_roots.iter().any(|root| {
                    guard.native_paths.contains_key(*root)
                        || (state.path_ref_counts.contains_key(*root) && !root.is_file())
                })
            };
            if needs_rearm {
                guard.needs_rebuild = true;
                let roots = effective_native_paths(&guard.watched_paths);
                if let Err(err) = Self::rebuild_backend(guard, &roots) {
                    warn!("failed to re-establish native filesystem coverage: {err}");
                    let affected = |path: &Path| rescan || overlaps_loss(path);
                    guard.degraded_paths.extend(
                        state
                            .path_ref_counts
                            .keys()
                            .filter(|path| affected(path))
                            .cloned(),
                    );
                    for subscriber in state.subscribers.values() {
                        if subscriber
                            .watched_paths
                            .values()
                            .any(|watch| affected(&watch.actual.path))
                        {
                            subscriber.tx.mark_rescan_required();
                        }
                    }
                    if let Some(reconcile_tx) = reconcile_tx {
                        request_reconciliation(reconcile_tx);
                    }
                }
            }
        }
        // A fallback ancestor may not have observed an alias retarget between
        // resolution and installation. Re-read after *all* target and guard
        // moves have been installed, regardless of their iteration order.
        for (subscriber_id, key) in promoted_watches {
            let stable = state
                .subscribers
                .get(&subscriber_id)
                .and_then(|subscriber| subscriber.watched_paths.get(&key))
                .is_some_and(|watch| {
                    let (actual, matched, _) = actual_watch_path(&key.requested);
                    watch.actual == actual && watch.matched == matched
                });
            filter_changed = true;
            if stable {
                state.pending_requests.remove(&(subscriber_id, key));
            } else {
                state.pending_requests.insert((subscriber_id, key));
                if let Some(subscriber) = state.subscribers.get(&subscriber_id) {
                    subscriber.tx.mark_rescan_required();
                }
                if let Some(tx) = reconcile_tx {
                    request_reconciliation(tx);
                }
            }
        }
        if filter_changed {
            admission.refresh(&state);
        } else if filtering_suspended {
            admission.resume();
        }

        // Only after every watch is re-resolved and re-armed: a subscriber
        // must not finish its rescan before the watches it relies on exist.
        if rescan {
            for subscriber in state.subscribers.values() {
                subscriber.tx.mark_rescan_required();
            }
        } else {
            for subscriber in subscribers_to_rescan {
                subscriber.mark_rescan_required();
            }
        }
        subscribers_to_notify
    }
}

fn check_registration_active(abandoned: Option<&AtomicBool>) -> notify::Result<()> {
    if abandoned.is_some_and(|flag| flag.load(Ordering::Acquire)) {
        return Err(notify::Error::generic("file subscription setup was abandoned"));
    }
    Ok(())
}

fn change_path_count<'a>(
    state: &WatchState,
    changes: &'a mut HashMap<PathBuf, PathWatchCounts>,
    path: &WatchPath,
) -> &'a mut PathWatchCounts {
    changes
        .entry(path.path.clone())
        .or_insert_with(|| state.path_ref_counts.get(&path.path).copied().unwrap_or_default())
}

fn changed_watch_modes(
    counts: &HashMap<PathBuf, PathWatchCounts>,
) -> HashMap<PathBuf, Option<RecursiveMode>> {
    counts
        .iter()
        .map(|(path, counts)| (path.clone(), counts.effective_mode()))
        .collect()
}

fn commit_path_counts(state: &mut WatchState, counts: HashMap<PathBuf, PathWatchCounts>) {
    for (path, count) in counts {
        if count.is_empty() {
            state.path_ref_counts.remove(&path);
        } else {
            state.path_ref_counts.insert(path, count);
        }
    }
}

fn request_reconciliation(reconcile_tx: &mpsc::Sender<()>) {
    let _ = reconcile_tx.try_send(());
}

fn create_backend(
    raw_tx: mpsc::Sender<QueuedRawEvent>,
    ingress: Arc<RawEventIngress>,
) -> notify::Result<RecommendedWatcher> {
    RecommendedWatcher::new(
        move |event| ingress.enqueue(&raw_tx, event),
        notify::Config::default().with_event_kinds(notify::EventKindMask::CORE),
    )
}

/// Native recursive coverage subsumes child registrations, not their delivery scope.
fn effective_native_paths(
    paths: &HashMap<PathBuf, RecursiveMode>,
) -> HashMap<PathBuf, RecursiveMode> {
    let mut paths = paths.clone();
    // Derived target guards move with canonical content roots, including after
    // an alias retarget. Explicit requested guards protect the alias namespace.
    let parents = paths
        .keys()
        .flat_map(|path| path.ancestors().skip(1).map(Path::to_path_buf))
        .collect::<HashSet<_>>();
    for parent in parents {
        if parent.is_dir() {
            paths.entry(parent).or_insert(RecursiveMode::NonRecursive);
        }
    }
    paths
        .iter()
        .filter(|(path, _)| {
            !path.ancestors().skip(1).any(|ancestor| {
                paths.get(ancestor) == Some(&RecursiveMode::Recursive)
            })
        })
        .map(|(path, mode)| (path.clone(), *mode))
        .collect()
}

/// Cover a root's namespace before attaching to its current object. A removal
/// and recreation during attachment must be observable even at the same path.
fn namespace_ordered_native_paths(
    paths: &HashMap<PathBuf, RecursiveMode>,
) -> Vec<(&PathBuf, RecursiveMode)> {
    let mut paths = paths
        .iter()
        .map(|(path, mode)| (path, *mode))
        .collect::<Vec<_>>();
    paths.sort_unstable_by_key(|(path, _)| path.components().count());
    paths
}

fn canonical_watch_path(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

/// The backend callback must never acquire the logical-state or backend lock:
/// native watch/unwatch can wait for the callback while those locks are held.
#[derive(Default)]
struct RawEventAdmission {
    snapshot: RwLock<Option<RawEventNamespaces>>,
    suspended: AtomicBool,
}

#[derive(Default)]
struct RawEventNamespaces {
    exact: HashSet<PathBuf>,
    subtrees: HashSet<PathBuf>,
    children: HashSet<PathBuf>,
}

impl RawEventAdmission {
    fn suspend(&self) {
        self.suspended.store(true, Ordering::Release);
    }

    fn resume(&self) {
        self.suspended.store(false, Ordering::Release);
    }

    fn allows(&self, paths: &[PathBuf]) -> bool {
        if paths.is_empty() {
            return false;
        }
        if self.suspended.load(Ordering::Acquire) {
            return true;
        }
        // If setup/recovery is publishing a new snapshot, fail open instead
        // of dropping a report from coverage not represented in the old one.
        self.snapshot.try_read().map_or(true, |snapshot| {
            snapshot.as_ref().is_none_or(|snapshot| {
                paths.iter().any(|path| {
                    snapshot.exact.contains(path)
                        || path.ancestors().any(|ancestor| snapshot.subtrees.contains(ancestor))
                        || path.parent().is_some_and(|parent| snapshot.children.contains(parent))
                })
            }) || self.suspended.load(Ordering::Acquire)
        })
    }

    fn refresh(&self, state: &WatchState) {
        let snapshot = state.pending_requests.is_empty().then(|| {
            let mut namespaces = RawEventNamespaces::default();
            for actual in state.path_ref_counts.keys() {
                namespaces.exact.extend(actual.ancestors().map(Path::to_path_buf));
            }
            for subscriber in state.subscribers.values() {
                let guards = guard_aliases(&subscriber.watched_paths);
                for (key, watch) in &subscriber.watched_paths {
                    let requested = key.requested.path.as_path();
                    let matched = watch.matched.path.as_path();
                    for path in [requested, matched] {
                        namespaces.exact.extend(path.ancestors().map(Path::to_path_buf));
                        if !key.namespace_guard {
                            namespaces.subtrees.insert(path.to_path_buf());
                        }
                    }
                    if watch.fallback {
                        namespaces.children.insert(watch.actual.path.clone());
                    }
                    // A covered case-insensitive Windows guard must admit
                    // child spellings other than those in the request. The
                    // event worker still matches only the requested leaf.
                    #[cfg(windows)]
                    if key.namespace_guard
                        && matches!(
                            codex_file_system::directory_case_sensitive(matched),
                            Ok(Some(false))
                        )
                    {
                        namespaces.children.insert(matched.to_path_buf());
                    }
                    // Guard aliases can report a watched namespace component
                    // under the canonical name of its containing directory
                    // (not under the final target's canonical spelling).
                    for path in requested.ancestors() {
                        if let Some(path) = canonical_guard_child(&guards, path) {
                            namespaces.exact.insert(path);
                        }
                    }
                }
            }
            namespaces
        });
        *self
            .snapshot
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = snapshot;
        self.resume();
    }
}

struct RawEventIngress {
    admission: Arc<RawEventAdmission>,
    overflow: AtomicBool,
    /// Attribution only, indexed by [`RawOverflowCause`]. Every cause sets the
    /// same `overflow` marker and forces the same rescan.
    overflow_causes: [AtomicUsize; RawOverflowCause::COUNT],
    wake: Notify,
    reserved_bytes: AtomicUsize,
}

/// Where exact changes were lost before reconciliation. A backend rescan is
/// loss inside the native watcher, reported before any admission filtering
/// here, so harness filters and budgets cannot prevent it. The other causes
/// are this ingress refusing an event the backend did deliver.
#[derive(Clone, Copy)]
enum RawOverflowCause {
    /// The native backend dropped changes without naming their paths.
    BackendRescan,
    /// One admitted event named more paths than a subscriber can retain.
    IngressEventPaths,
    /// Queued and in-flight raw paths exhausted `RAW_EVENT_BYTE_BUDGET`.
    IngressQueuedBytes,
    /// The bounded raw event channel was full.
    IngressChannelFull,
}

impl RawOverflowCause {
    const COUNT: usize = 4;
}

struct QueuedRawEvent {
    event: notify::Result<Event>,
    charge: RawEventCharge,
}

struct RawEventCharge {
    ingress: Arc<RawEventIngress>,
    bytes: usize,
}

impl Drop for RawEventCharge {
    fn drop(&mut self) {
        self.ingress.reserved_bytes.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

impl RawEventIngress {
    fn mark_overflow(&self, cause: RawOverflowCause) {
        // Count before publishing the marker, so the pass that consumes the
        // marker can attribute it. Relaxed: these never gate the rescan.
        self.overflow_causes[cause as usize].fetch_add(1, Ordering::Relaxed);
        self.overflow.store(true, Ordering::Release);
        self.wake.notify_one();
    }

    /// Causes recorded since the previous drain, indexed by [`RawOverflowCause`].
    fn take_overflow_causes(&self) -> [usize; RawOverflowCause::COUNT] {
        std::array::from_fn(|cause| self.overflow_causes[cause].swap(0, Ordering::Relaxed))
    }

    fn enqueue(self: &Arc<Self>, raw_tx: &mpsc::Sender<QueuedRawEvent>, event: notify::Result<Event>) {
        let paths = match &event {
            Ok(event) => {
                // For example, Windows ReadDirectoryChangesW overflow
                // discards changes without identifying their paths.
                if event.need_rescan() {
                    #[cfg(windows)]
                    let scoped_rescan = event.attrs.user_data().is_some();
                    #[cfg(not(windows))]
                    let scoped_rescan = false;
                    if !scoped_rescan {
                        self.mark_overflow(RawOverflowCause::BackendRescan);
                        return;
                    }
                    // Keep the registration ID in the bounded queue. If it
                    // cannot be retained, the ingress-overflow fallback rechecks
                    // every registration.
                    self.overflow_causes[RawOverflowCause::BackendRescan as usize]
                        .fetch_add(1, Ordering::Relaxed);
                } else if !is_mutating_event(event) || !self.admission.allows(&event.paths) {
                    return;
                }
                &event.paths
            }
            Err(err) => &err.paths,
        };
        if paths.len() > SUBSCRIBER_PATH_BUFFER_CAPACITY {
            self.mark_overflow(RawOverflowCause::IngressEventPaths);
            return;
        }
        let bytes = paths.iter().fold(RAW_EVENT_PATH_OVERHEAD, |bytes, path| {
            bytes
                .saturating_add(RAW_EVENT_PATH_OVERHEAD)
                .saturating_add(path.as_os_str().len())
        });
        if self
            .reserved_bytes
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                used.checked_add(bytes)
                    .filter(|total| *total <= RAW_EVENT_BYTE_BUDGET)
            })
            .is_err()
        {
            self.mark_overflow(RawOverflowCause::IngressQueuedBytes);
            return;
        }
        let charge = RawEventCharge {
            ingress: Arc::clone(self),
            bytes,
        };
        if let Err(mpsc::error::TrySendError::Full(_)) =
            raw_tx.try_send(QueuedRawEvent { event, charge })
        {
            self.mark_overflow(RawOverflowCause::IngressChannelFull);
        }
    }
}

fn is_mutating_event(event: &Event) -> bool {
    matches!(
        event.kind,
        EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
    )
}

/// Returns whether the object previously at each event path may be gone. A
/// backend watch rooted at such a path can be dropped: notify's Windows backend
/// unwatches a watched directory once it reports that directory's removal.
fn event_may_drop_watch_root(event: &Event) -> bool {
    match event.kind {
        EventKind::Remove(_) => true,
        EventKind::Modify(ModifyKind::Name(mode)) => mode != RenameMode::To,
        _ => false,
    }
}

/// Backend observations reconciled in one pass.
#[derive(Default)]
struct ObservedChanges {
    /// Changed paths reported by the backend.
    paths: Vec<PathBuf>,
    /// Windows directory metadata reports from a shared ancestor watch must
    /// not broaden a stable directory-rooted subscription to its own metadata.
    root_metadata_paths: HashSet<PathBuf>,
    structural_paths: HashSet<PathBuf>,
    /// Paths whose previous object was removed or renamed away, or that a
    /// backend error named; a backend watch rooted there may be gone.
    lost_watch_roots: Vec<PathBuf>,
    /// Whether changes were lost, so every watch is re-resolved and every
    /// subscriber must rescan instead of relying on `paths`.
    rescan_required: bool,
    /// Whether loss could have hidden a native registration failure.
    #[cfg(windows)]
    rearm_all: bool,
    /// Registration IDs that lost events, with true when the native watch
    /// also stopped delivering. A successful rearm still needs a refresh.
    #[cfg(windows)]
    native_loss: HashMap<u64, bool>,
}

impl ObservedChanges {
    fn record(&mut self, raw_event: notify::Result<Event>) {
        match raw_event {
            Ok(event) => {
                #[cfg(windows)]
                if event.need_rescan() {
                    if let Some(id) = event.attrs.user_data() {
                        self.native_loss.entry(id).or_insert(false);
                    } else {
                        self.rescan_required = true;
                        self.rearm_all = true;
                    }
                    return;
                }
                if !is_mutating_event(&event) || event.paths.is_empty() {
                    return;
                }
                if event_may_drop_watch_root(&event) {
                    self.lost_watch_roots.extend(event.paths.iter().cloned());
                }
                if self.rescan_required {
                    return;
                }
                if cfg!(windows) && event.kind == EventKind::Modify(ModifyKind::Any) {
                    self.root_metadata_paths.extend(event.paths.iter().cloned());
                } else {
                    self.structural_paths.extend(event.paths.iter().cloned());
                }
                self.paths.extend(event.paths);
            }
            Err(err) => {
                warn!("file watcher error requiring rescan: {err}");
                #[cfg(windows)]
                {
                    // A pathless decoder error reports incomplete details,
                    // not a stopped watch. A separate error with the same
                    // ID reports failed rearm, even in a later batch.
                    let failed = !err.paths.is_empty()
                        || !matches!(&err.kind, notify::ErrorKind::Io(error)
                            if error.kind() == std::io::ErrorKind::InvalidData);
                    if let Some(id) = err.user_data() {
                        *self.native_loss.entry(id).or_default() |= failed;
                        return;
                    }
                    if err.paths.is_empty() && failed {
                        self.rearm_all = true;
                    }
                }
                self.lost_watch_roots.extend(err.paths);
                self.rescan_required = true;
            }
        }
    }

    fn is_empty(&self) -> bool {
        #[cfg(windows)]
        if !self.native_loss.is_empty() {
            return false;
        }
        self.paths.is_empty() && self.lost_watch_roots.is_empty() && !self.rescan_required
    }

    fn normalize(&mut self) {
        self.root_metadata_paths
            .retain(|path| !self.structural_paths.contains(path));
        self.paths.sort_unstable();
        self.paths.dedup();
        self.lost_watch_roots.sort_unstable();
        self.lost_watch_roots.dedup();
    }
}

fn dedupe_watched_paths(mut watched_paths: Vec<WatchPath>) -> Vec<WatchPath> {
    watched_paths.sort_unstable_by(|a, b| {
        a.path
            .as_os_str()
            .cmp(b.path.as_os_str())
            .then(a.recursive.cmp(&b.recursive))
    });
    watched_paths.dedup();
    watched_paths
}

/// Returns the actual OS watch path and canonical match path for a request.
///
/// Missing targets are watched non-recursively through the nearest existing
/// directory ancestor. As path components appear, the actual watch is moved
/// closer to the requested path so broad recursive ancestor watches are never
/// needed.
fn actual_watch_path(requested: &WatchPath) -> (WatchPath, WatchPath, bool) {
    if requested.path.exists() {
        let matched_path = requested
            .path
            .canonicalize()
            .unwrap_or_else(|_| requested.path.clone());
        let matched = WatchPath {
            path: matched_path,
            recursive: requested.recursive,
        };
        return (matched.clone(), matched, false);
    }

    let requested_parent = requested.path.parent();
    let mut ancestor = requested_parent;
    while let Some(path) = ancestor {
        if path.is_dir() {
            let actual_path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
            let matched_path = requested
                .path
                .strip_prefix(path)
                .map(|suffix| actual_path.join(suffix))
                .unwrap_or_else(|_| requested.path.clone());
            let actual = WatchPath {
                path: actual_path,
                recursive: false,
            };
            let matched = WatchPath {
                path: matched_path,
                recursive: requested.recursive,
            };
            return (actual, matched, true);
        }
        ancestor = path.parent();
    }

    (requested.clone(), requested.clone(), false)
}

fn path_namespaces_overlap(left: &Path, right: &Path) -> bool {
    left.starts_with(right) || right.starts_with(left)
}

fn is_strict_descendant(path: &Path, root: &Path) -> bool {
    path != root && path.starts_with(root)
}

/// Returns whether a backend event can change one subscriber watch.
///
/// Every watch cares about its requested and canonical namespaces. A fallback
/// watch also re-resolves for events its non-recursive ancestor watch reports:
/// the ancestor or a direct child, where a missing component or symlink target
/// can appear. `actual` is already that ancestor's canonical location, the
/// spelling the backend reports, so those checks cover it directly.
/// Unrelated events elsewhere in the watcher must not cost every fallback
/// watch a filesystem resolution under the state lock. Reports that only a
/// namespace guard can place are matched separately; see
/// `guard_mapped_event_paths`.
fn event_may_affect_watch(
    subscriber_watch: &SubscriberWatchKey,
    subscriber_watch_state: &SubscriberWatchState,
    event_path: &Path,
) -> bool {
    if path_namespaces_overlap(event_path, &subscriber_watch.requested.path)
        || path_namespaces_overlap(event_path, &subscriber_watch_state.matched.path)
    {
        return true;
    }
    if !subscriber_watch_state.fallback {
        return false;
    }
    let actual = subscriber_watch_state.actual.path.as_path();
    event_path == actual || event_path.parent() == Some(actual)
}

fn guard_aliases(
    watched_paths: &HashMap<SubscriberWatchKey, SubscriberWatchState>,
) -> HashMap<&Path, &Path> {
    watched_paths
        .iter()
        .filter_map(|(key, watch)| {
            let requested = key.requested.path.as_path();
            let canonical = watch.matched.path.as_path();
            (key.namespace_guard && (cfg!(windows) || requested != canonical))
                .then_some((requested, canonical))
        })
        .collect()
}

fn canonical_guard_child(guards: &HashMap<&Path, &Path>, requested: &Path) -> Option<PathBuf> {
    let (parent, name) = requested.parent().zip(requested.file_name())?;
    Some(guards.get(parent)?.join(name))
}

/// Maps backend reports into requested spellings through namespace guards.
///
/// A native watch reports an entry in its directory's canonical spelling. When
/// a request differs from that spelling above an alias on its path (a Windows
/// path without `\\?\`, macOS `/var` for `/private/var`, or an alias inside an
/// aliased directory), the report of that alias entry, such as a retarget,
/// matches neither the requested namespace nor the canonical one, which is the
/// alias's target. A guard pairs a requested directory with its canonical
/// location, so it maps a report of that directory or of one of its entries
/// back to the requested spelling. The result maps each requested-spelling
/// path to the reports that name it.
fn guard_mapped_event_paths<'a>(
    watched_paths: &HashMap<SubscriberWatchKey, SubscriberWatchState>,
    event_paths: &EventPathIndex<'a>,
) -> HashMap<PathBuf, Vec<&'a Path>> {
    let guards = guard_aliases(watched_paths);
    let mut mapped = HashMap::<PathBuf, Vec<&'a Path>>::new();
    if guards.is_empty() {
        return mapped;
    }
    let mut considered = HashSet::new();
    for key in watched_paths.keys() {
        // Only paths later queried by a requested watch can affect delivery.
        // Look up their projected exact reports, not every child of a guard.
        for requested in key.requested.path.ancestors() {
            if !considered.insert(requested) {
                break;
            }
            if let Some(path) = guards
                .get(requested)
                .and_then(|canonical| event_paths.exact(canonical))
            {
                mapped.entry(requested.to_path_buf()).or_default().push(path);
            }
            if let Some(projected) = canonical_guard_child(&guards, requested) {
                if let Some(path) = event_paths.exact(&projected) {
                    mapped.entry(requested.to_path_buf()).or_default().push(path);
                }
                #[cfg(windows)]
                if let Some(parent) = projected.parent()
                    && let Some(name) = projected.file_name()
                {
                    let mut variants = event_paths.children(parent).iter().copied().filter(|event| {
                        *event != projected && event.file_name().is_some_and(|event_name| {
                            windows_child_names_match(name, event_name)
                        })
                    }).peekable();
                    if variants.peek().is_some()
                        && matches!(
                            codex_file_system::directory_case_sensitive(parent),
                            Ok(Some(false))
                        )
                    {
                        mapped.entry(requested.to_path_buf()).or_default().extend(variants);
                    }
                }
            }
        }
    }
    mapped
}

#[cfg(windows)]
fn windows_child_names_match(left: &std::ffi::OsStr, right: &std::ffi::OsStr) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Globalization::CSTR_EQUAL;
    use windows_sys::Win32::Globalization::CompareStringOrdinal;

    let left: Vec<_> = left.encode_wide().collect();
    let right: Vec<_> = right.encode_wide().collect();
    let (Ok(left_len), Ok(right_len)) = (i32::try_from(left.len()), i32::try_from(right.len()))
    else {
        return false;
    };
    // SAFETY: both UTF-16 buffers live through the call, with explicit lengths.
    let result = unsafe { CompareStringOrdinal(left.as_ptr(), left_len, right.as_ptr(), right_len, 1) };
    result == CSTR_EQUAL
}

/// Per-batch lexical index: Path ordering is component-based so a subtree is
/// contiguous in normalized event order. Parent buckets support guard/fallback
/// watches without scanning deep descendants or unrelated event paths.
struct EventPathIndex<'a> {
    paths: &'a [PathBuf],
    children_by_parent: HashMap<&'a Path, Vec<&'a Path>>,
}

impl<'a> EventPathIndex<'a> {
    fn new(paths: &'a [PathBuf]) -> Self {
        let mut children_by_parent = HashMap::<&Path, Vec<&Path>>::new();
        for path in paths {
            if let Some(parent) = path.parent() {
                children_by_parent.entry(parent).or_default().push(path);
            }
        }
        Self {
            paths,
            children_by_parent,
        }
    }

    fn exact(&self, path: &Path) -> Option<&'a Path> {
        let idx = self
            .paths
            .binary_search_by(|candidate| candidate.as_path().cmp(path))
            .ok()?;
        Some(&self.paths[idx])
    }

    fn children(&self, path: &Path) -> &[&'a Path] {
        self.children_by_parent
            .get(path)
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    fn add_overlapping(&self, path: &Path, descendants: bool, events: &mut Vec<&'a Path>) {
        events.extend(
            path.ancestors()
                .filter_map(|ancestor| self.exact(ancestor)),
        );
        if !descendants {
            return;
        }
        let start = self.paths.partition_point(|candidate| candidate.as_path() <= path);
        events.extend(
            self.paths[start..]
                .iter()
                .take_while(|candidate| candidate.starts_with(path))
                .map(PathBuf::as_path),
        );
    }
}

fn subscriber_watch_is_stable(
    subscriber_watch_state: &SubscriberWatchState,
) -> bool {
    subscriber_watch_state.last_exists
        && subscriber_watch_state.actual == subscriber_watch_state.matched
}

/// Converts one raw backend event path into the subscriber-visible path.
///
/// Matching first uses the canonical path namespace reported by many OS
/// backends, then falls back to the originally requested namespace for
/// synthetic tests and backends that preserve the input spelling.
fn changed_path_for_event(
    subscriber_watch: &SubscriberWatchKey,
    subscriber_watch_state: &mut SubscriberWatchState,
    event_path: &Path,
) -> Option<PathBuf> {
    if let Some(path) = changed_path_for_matched_path(
        subscriber_watch,
        subscriber_watch_state,
        &subscriber_watch_state.matched.clone(),
        event_path,
    ) {
        return Some(path);
    }
    if subscriber_watch_state.matched.path == subscriber_watch.requested.path {
        return None;
    }
    changed_path_for_matched_path(
        subscriber_watch,
        subscriber_watch_state,
        &subscriber_watch.requested,
        event_path,
    )
}

/// Applies the watch matching rules in one path namespace and maps any emitted
/// path back into the subscriber's requested namespace.
fn changed_path_for_matched_path(
    subscriber_watch: &SubscriberWatchKey,
    subscriber_watch_state: &mut SubscriberWatchState,
    matched: &WatchPath,
    event_path: &Path,
) -> Option<PathBuf> {
    let reported_path = &subscriber_watch.reported_path;
    if event_path == matched.path {
        subscriber_watch_state.last_exists = matched.path.exists();
        return Some(reported_path.clone());
    }
    if matched.path.starts_with(event_path) {
        let now_exists = matched.path.exists();
        if subscriber_watch_state.fallback {
            let should_notify = now_exists || subscriber_watch_state.last_exists;
            subscriber_watch_state.last_exists = now_exists;
            return should_notify.then(|| reported_path.clone());
        }
        if subscriber_watch_state.actual.path != matched.path || *reported_path != matched.path {
            let should_notify = now_exists || subscriber_watch_state.last_exists;
            subscriber_watch_state.last_exists = now_exists;
            return should_notify.then(|| reported_path.clone());
        }
        subscriber_watch_state.last_exists = now_exists;
        return Some(event_path.to_path_buf());
    }
    if !event_path.starts_with(&matched.path) {
        return None;
    }
    if !(matched.recursive || event_path.parent() == Some(matched.path.as_path())) {
        return None;
    }
    subscriber_watch_state.last_exists =
        if subscriber_watch_is_stable(subscriber_watch_state) {
            true
        } else {
            matched.path.exists()
        };
    Some(
        event_path
            .strip_prefix(&matched.path)
            .map(|suffix| reported_path.join(suffix))
            .unwrap_or_else(|_| event_path.to_path_buf()),
    )
}

