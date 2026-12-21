//! Nonblocking callback admission, queued and in-flight byte accounting, and
//! overflow signaling. Reconciliation owns the drain and subscriber state.

use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::RwLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use notify::Event;
use notify::RecommendedWatcher;
use notify::Watcher;
use tokio::sync::Notify;
use tokio::sync::mpsc;

use super::SUBSCRIBER_PATH_BUFFER_CAPACITY;
use super::WatchState;
use super::paths::canonical_guard_child;
use super::paths::guard_aliases;
use super::is_mutating_event;

// Bound the queued and in-flight raw paths together, not just the number of
// events. The per-path charge also bounds the number of short or empty paths.
const RAW_EVENT_BYTE_BUDGET: usize = 8 * 1024 * 1024;
const RAW_EVENT_PATH_OVERHEAD: usize = 128;

pub(super) fn create_backend(
    raw_tx: mpsc::Sender<QueuedRawEvent>,
    ingress: Arc<RawEventIngress>,
) -> notify::Result<RecommendedWatcher> {
    RecommendedWatcher::new(
        move |event| ingress.enqueue(&raw_tx, event),
        notify::Config::default().with_event_kinds(notify::EventKindMask::CORE),
    )
}

/// The backend callback must never acquire the logical-state or backend lock:
/// native watch/unwatch can wait for the callback while those locks are held.
#[derive(Default)]
pub(super) struct RawEventAdmission {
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
    pub(super) fn suspend(&self) {
        self.suspended.store(true, Ordering::Release);
    }

    pub(super) fn finish_update(&self, state: &WatchState, filter_changed: bool) {
        if filter_changed {
            self.refresh(state);
        }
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
    }
}

pub(super) struct RawEventIngress {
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
pub(super) enum RawOverflowCause {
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

pub(super) struct QueuedRawEvent {
    pub(super) event: notify::Result<Event>,
    pub(super) charge: RawEventCharge,
}

pub(super) struct RawEventCharge {
    ingress: Arc<RawEventIngress>,
    bytes: usize,
}

impl Drop for RawEventCharge {
    fn drop(&mut self) {
        self.ingress.reserved_bytes.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

impl RawEventIngress {
    pub(super) fn new(admission: Arc<RawEventAdmission>) -> Self {
        Self {
            admission,
            overflow: AtomicBool::new(false),
            overflow_causes: std::array::from_fn(|_| AtomicUsize::new(0)),
            wake: Notify::new(),
            reserved_bytes: AtomicUsize::new(0),
        }
    }

    pub(super) fn overflow_notified(&self) -> impl Future<Output = ()> + '_ {
        self.wake.notified()
    }

    pub(super) fn take_overflow(&self) -> bool {
        self.overflow.swap(false, Ordering::AcqRel)
    }

    fn mark_overflow(&self, cause: RawOverflowCause) {
        // Count before publishing the marker, so the pass that consumes the
        // marker can attribute it. Relaxed: these never gate the rescan.
        self.overflow_causes[cause as usize].fetch_add(1, Ordering::Relaxed);
        self.overflow.store(true, Ordering::Release);
        self.wake.notify_one();
    }

    /// Causes recorded since the previous drain, indexed by [`RawOverflowCause`].
    pub(super) fn take_overflow_causes(&self) -> [usize; RawOverflowCause::COUNT] {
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
