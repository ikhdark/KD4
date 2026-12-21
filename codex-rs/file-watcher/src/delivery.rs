//! Bounded subscriber channels and throttled or debounced delivery.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;

use tokio::sync::Mutex as AsyncMutex;
use tokio::sync::Notify;
use tokio::sync::watch;
use tokio::time::Instant;
use tokio::time::sleep_until;
use tracing::info;

use super::FileWatcherEvent;
use super::SUBSCRIBER_PATH_BUFFER_CAPACITY;
use super::TRACE_TARGET;

/// Receives coalesced change notifications for a single subscriber.
pub struct Receiver {
    inner: Arc<ReceiverInner>,
    observer: Option<watch::Receiver<()>>,
    finished: bool,
}

pub(super) struct WatchSender {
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
    /// subscriber is removed or its observer ends. Observer loss requires one
    /// final rescan, even if the event loop was dropped before its first poll.
    pub async fn recv(&mut self) -> Option<FileWatcherEvent> {
        if self.finished {
            return None;
        }
        loop {
            let notified = self.inner.notify.notified();
            {
                let mut changed_paths = self.inner.changed_paths.lock().await;
                // Drain queued paths on both exits. Normal unsubscribe needs no
                // rescan; observer loss and explicit close can race, but the
                // single receiver publishes their final rescan only once.
                let removed = self.inner.sender_count.load(Ordering::Acquire) == 0;
                let closed = self.inner.closed.load(Ordering::Acquire)
                    || (!removed
                        && self.observer.as_ref().is_some_and(|rx| rx.has_changed().is_err()));
                self.finished = removed || closed;
                let rescan_required =
                    self.inner.rescan_required.swap(false, Ordering::AcqRel) || closed;
                if rescan_required || !changed_paths.is_empty() {
                    return Some(FileWatcherEvent {
                        paths: std::mem::take(&mut *changed_paths).into_iter().collect(),
                        rescan_required,
                    });
                }
                if self.finished {
                    return None;
                }
            }
            if let Some(observer) = &mut self.observer {
                tokio::select! {
                    _ = notified => {}
                    _ = observer.changed() => {}
                }
            } else {
                notified.await;
            }
        }
    }
}

impl WatchSender {
    pub(super) fn close(&self) {
        self.inner.closed.store(true, Ordering::Release);
        self.inner.notify.notify_one();
    }

    pub(super) async fn add_changed_paths(&self, paths: &[PathBuf]) {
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
                info!(
                    target: TRACE_TARGET,
                    "file watcher subscriber path buffer overflowed; that subscriber must rescan"
                );
                self.mark_rescan_required();
                return;
            }
        }
        if changed_paths.len() != previous_len {
            self.inner.notify.notify_one();
        }
    }

    pub(super) fn mark_rescan_required(&self) {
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

pub(super) fn watch_channel(observer: Option<watch::Receiver<()>>) -> (WatchSender, Receiver) {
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
        Receiver {
            inner,
            observer,
            finished: false,
        },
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
pub(super) fn insert_changed_path(paths: &mut BTreeSet<PathBuf>, path: PathBuf) -> bool {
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
