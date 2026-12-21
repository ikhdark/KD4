//! Watches subscribed files or directories and routes coarse-grained change
//! notifications to the subscribers that own matching watched paths.

mod backend;
mod delivery;
mod ingress;
mod paths;
mod reconcile;
mod registration;
mod wait;

pub use delivery::DebouncedWatchReceiver;
pub use delivery::Receiver;
pub use delivery::ThrottledWatchReceiver;
pub use registration::FileWatcherSubscriber;
pub use registration::WatchRegistration;
pub use wait::WaitOutcome;
pub use wait::Subscription;
pub use wait::wait_until;

use std::collections::HashMap;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::RwLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

use notify::Event;
use notify::EventKind;
use notify::RecommendedWatcher;
use notify::RecursiveMode;
use notify::event::ModifyKind;
use notify::event::RenameMode;
use tokio::runtime::Handle;
use tokio::sync::mpsc;
use tokio::sync::watch;
use tokio::time::sleep;
use tracing::info;
use tracing::warn;

use delivery::WatchSender;
use delivery::watch_channel;
use ingress::QueuedRawEvent;
use ingress::RawEventAdmission;
use ingress::RawEventIngress;
use ingress::RawOverflowCause;
use ingress::create_backend;

// Keep the original crate-level target when logging from worker modules.
const TRACE_TARGET: &str = module_path!();
const RAW_EVENT_BUFFER_CAPACITY: usize = 1024;
/// Raw events reconciled in one pass. Draining a burst into one blocking hop
/// and one state-lock acquisition keeps the loop ahead of backend bursts
/// instead of overflowing the queue into a rescan of every subscriber.
const RAW_EVENT_BATCH_LIMIT: usize = RAW_EVENT_BUFFER_CAPACITY;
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

impl WatchState {
    fn terminate(&mut self) {
        self.terminal = true;
        self.pending_requests.clear();
        for subscriber in self.subscribers.values() {
            subscriber.tx.close();
        }
    }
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

/// Multi-subscriber file watcher built on top of `notify`.
pub struct FileWatcher {
    // Keep only this runtime's initialization slot alive while the watcher lives.
    _shared_slot: Option<Arc<SharedWatcherSlot>>,
    inner: Option<Arc<Mutex<FileWatcherInner>>>,
    state: Arc<RwLock<WatchState>>,
    reconcile_tx: Option<mpsc::Sender<()>>,
    observer: Option<watch::Receiver<()>>,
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
        let raw_ingress = Arc::new(RawEventIngress::new(Arc::clone(&state.admission)));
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
        let (lifetime, observer) = watch::channel(());
        let file_watcher = Self {
            _shared_slot: None,
            inner: Some(Arc::clone(&inner)),
            state,
            reconcile_tx: Some(reconcile_tx.clone()),
            observer: Some(observer),
        };
        file_watcher.spawn_event_loop(&handle, raw_rx, raw_ingress, reconcile_tx, lifetime);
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
            observer: None,
        }
    }

    /// Adds a new subscriber and returns both its registration handle and its
    /// dedicated event receiver.
    pub fn add_subscriber(self: &Arc<Self>) -> (FileWatcherSubscriber, Receiver) {
        let (tx, rx) = watch_channel(self.observer.clone());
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
                    .observer_live()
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
        guard.observer_live()
            && !guard.coverage_needs_refresh(
                subscriber.watched_paths.values().map(|watch| watch.actual.path.as_path()),
            )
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
                            // Dropping the retry receiver also stops the event
                            // loop. Its subscribers can no longer assume repair.
                            return;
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

    // Bridge `notify`'s callback-based events into the Tokio runtime and
    // notify the matching subscribers.
    fn spawn_event_loop(
        &self,
        handle: &Handle,
        mut raw_rx: mpsc::Receiver<QueuedRawEvent>,
        raw_ingress: Arc<RawEventIngress>,
        reconcile_tx: mpsc::Sender<()>,
        lifetime: watch::Sender<()>,
    ) {
        let state = Arc::clone(&self.state);
        let inner = self.inner.as_ref().map(Arc::downgrade);
        handle.spawn(async move {
            // The sole sender drops even if the task is cancelled before its first poll.
            let _lifetime = lifetime;
            loop {
                let mut raw_events = Vec::new();
                let closed = tokio::select! {
                    biased;
                    _ = reconcile_tx.closed() => break,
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
                    _ = raw_ingress.overflow_notified() => false,
                };
                let overflow = raw_ingress.take_overflow();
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
                    let inner = inner.as_ref().and_then(std::sync::Weak::upgrade);
                    if let Err(err) = Self::reconcile_changes(
                        &state,
                        inner.as_ref(),
                        &reconcile_tx,
                        raw_events,
                        overflow,
                    )
                    .await
                    {
                        warn!("file watcher event reconciliation worker failed: {err}");
                        break;
                    }
                }
                if closed {
                    break;
                }
            }
            state
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .terminate();
        });
    }

    async fn reconcile_changes(
        state: &Arc<RwLock<WatchState>>,
        inner: Option<&Arc<Mutex<FileWatcherInner>>>,
        reconcile_tx: &mpsc::Sender<()>,
        raw_events: Vec<QueuedRawEvent>,
        overflow: bool,
    ) -> Result<(), tokio::task::JoinError> {
        let state = Arc::clone(state);
        let inner = inner.cloned();
        let reconcile_tx = reconcile_tx.clone();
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
            Self::reconcile_subscribers(&state, inner.as_ref(), Some(&reconcile_tx), &changes)
        })
        .await?;
        for (subscriber, changed_paths) in subscribers_to_notify {
            subscriber.add_changed_paths(&changed_paths).await;
        }
        Ok(())
    }
}

fn check_registration_active(abandoned: Option<&AtomicBool>) -> notify::Result<()> {
    if abandoned.is_some_and(|flag| flag.load(Ordering::Acquire)) {
        return Err(notify::Error::generic("file subscription setup was abandoned"));
    }
    Ok(())
}

fn request_reconciliation(reconcile_tx: Option<&mpsc::Sender<()>>) {
    if let Some(tx) = reconcile_tx {
        let _ = tx.try_send(());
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
