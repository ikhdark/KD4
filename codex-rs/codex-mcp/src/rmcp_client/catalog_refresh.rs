//! Owns freshness of a connection's tool list, independently of content equality.

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;

use codex_async_utils::CurrentValue;
use async_channel::Receiver;
use async_channel::Sender;
use tokio::sync::watch;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::NegotiatedCatalog;

/// A listing usually takes milliseconds. Less than what a sampling step waits for all of its
/// servers together, so that one slow server cannot cost the others their tools.
pub(crate) const SETTLE_TIMEOUT: Duration = Duration::from_millis(1500);

#[derive(Default)]
struct Generations {
    requested: u64,
    refreshed: Option<u64>,
    /// The worker sleeps after a failed listing. No publication is close, so nobody waits for it.
    is_backing_off: bool,
    /// All who wait for the same listing share one limit, however often they look again.
    pending_since: Option<Instant>,
    /// Accepted although an invalidation came in between. That one can have been about a change
    /// that the listing did not have yet, so it is listed once more while it is served.
    is_doubtful: bool,
}

/// What a listing agrees with that an invalidation outran.
#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum Repeats {
    Nothing,
    LastListing,
    /// It was made only to confirm these.
    ServedTools,
}

impl Generations {
    fn is_current(&self) -> bool {
        self.refreshed == Some(self.requested)
    }
}

/// Shared by startup, the live client, its donors and the notification handler.
/// Only transitions into and out of pending change the aggregate revision:
/// a noisy server cannot keep invalidating healthy siblings during a retry.
pub(crate) struct CatalogRefresh {
    generations: Mutex<Generations>,
    revision: Arc<AtomicU64>,
    wake: Sender<()>,
    settled: watch::Sender<()>,
}

impl CatalogRefresh {
    pub(super) fn new(revision: Arc<AtomicU64>) -> (Arc<Self>, Receiver<()>) {
        let (wake, notifications) = async_channel::bounded(1);
        (Arc::new(Self {
            generations: Mutex::default(),
            revision,
            wake,
            settled: watch::Sender::new(()),
        }), notifications)
    }

    fn generations(&self) -> std::sync::MutexGuard<'_, Generations> {
        self.generations.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) fn invalidate(&self) {
        let mut state = self.generations();
        let was_current = state.is_current();
        state.requested += 1;
        if was_current {
            state.pending_since = Some(Instant::now());
            self.revision.fetch_add(1, Ordering::AcqRel);
        }
        // Coalesce wakeups, never generations. Startup owns the receiver even
        // before the notification callback and retry worker are installed.
        let _ = self.wake.try_send(());
    }

    pub(super) fn pending_generation(&self) -> Option<u64> {
        let state = self.generations();
        (!state.is_current() || state.is_doubtful).then_some(state.requested)
    }

    pub(super) fn is_doubtful(&self) -> bool {
        self.generations().is_doubtful
    }

    /// Never let an earlier discovery clear an invalidation received in flight, unless the
    /// listing itself provokes one each time: then no generation would ever be the newest.
    /// No network call, schema comparison or validation runs under this lock.
    pub(super) fn publish(&self, generation: u64, repeats: Repeats, install: impl FnOnce()) -> bool {
        let mut state = self.generations();
        let is_newest = state.requested == generation;
        if !is_newest && repeats == Repeats::Nothing {
            return false;
        }
        install();
        state.refreshed = Some(state.requested);
        state.is_doubtful = !is_newest && repeats == Repeats::LastListing;
        state.pending_since = None;
        state.is_backing_off = false;
        self.revision.fetch_add(1, Ordering::AcqRel);
        drop(state);
        self.settled.send_replace(());
        true
    }

    pub(super) fn set_backing_off(&self, is_backing_off: bool) {
        self.generations().is_backing_off = is_backing_off;
        self.settled.send_replace(());
    }

    pub(crate) fn is_pending(&self) -> bool {
        !self.generations().is_current()
    }

    /// Wait for a listing that is under way. What it replaces may no longer be served, and
    /// without it a server whose tools have not changed at all would seem to have none.
    pub(crate) async fn settled(&self, limit: Duration, cancel: &CancellationToken) {
        let mut changes = self.settled.subscribe();
        let since = self.generations().pending_since.unwrap_or_else(Instant::now);
        let settle = async {
            loop {
                {
                    let state = self.generations();
                    if state.is_current() || state.is_backing_off {
                        return;
                    }
                }
                if changes.changed().await.is_err() {
                    return;
                }
            }
        };
        tokio::select! {
            () = cancel.cancelled() => {}
            _ = tokio::time::timeout_at(since + limit, settle) => {}
        }
    }

    pub(crate) fn current(&self, catalog: &CurrentValue<Arc<NegotiatedCatalog>>) -> Option<Arc<NegotiatedCatalog>> {
        let state = self.generations();
        state.is_current().then(|| catalog.load())
    }
}
