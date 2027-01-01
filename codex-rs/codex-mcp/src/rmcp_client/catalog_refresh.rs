//! Owns freshness of a connection's tool list, independently of content equality.

use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;

use async_channel::Receiver;
use async_channel::Sender;
use codex_async_utils::CurrentValue;
use tokio::sync::watch;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::NegotiatedCatalog;

/// What a caller does with the tool list decides how sure it must be of it and how long it
/// waits for a listing that is under way.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CatalogUse {
    /// Show the tools. A list that is still being confirmed may be shown.
    Listing,
    /// Call a tool, or let its approval stand.
    Call,
}

impl CatalogUse {
    pub(crate) fn limit(self) -> Duration {
        match self {
            // A listing usually takes milliseconds. Less than what a sampling step waits for all
            // of its servers together, so that one slow server cannot cost the others their tools.
            Self::Listing => Duration::from_millis(1500),
            // Giving up here discards a granted approval. A server that cannot list its tools
            // is asked again after 1, 2, 4 ... seconds.
            Self::Call => Duration::from_secs(60),
        }
    }

    /// The same for a list that is only borrowed: the client can start a server of its own.
    pub(crate) fn borrowed_limit(self) -> Duration {
        self.limit().min(Duration::from_secs(5))
    }
}

const REFRESHING: &str =
    "the server announced a changed tool list and has not finished sending it. Try again shortly";
const REFRESH_FAILED: &str =
    "the server announced a changed tool list, but it could not be read or kept changing. It is read again in the background";
const UNAVAILABLE: &str = "the server is not available";

/// Why a server's tool list is unknown right now. An absent tool is not a gap.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum McpCatalogGap {
    #[error("{}", REFRESHING)]
    Refreshing,
    #[error("{}", REFRESH_FAILED)]
    RefreshFailed,
    #[error("{}", UNAVAILABLE)]
    Unavailable,
}

impl McpCatalogGap {
    pub fn refusal(self, server: &str, tool: &str) -> String {
        format!("MCP tool `{server}/{tool}` was not called: {self}")
    }
}

#[derive(Default)]
struct Generations {
    requested: u64,
    refreshed: Option<u64>,
    /// The worker sleeps after a failed listing. Only a call waits for the next one.
    is_backing_off: bool,
    /// All who wait for the same listing share one limit, however often they look again.
    pending_since: Option<Instant>,
    /// Accepted although an invalidation came in between. That one can have been about a change
    /// that the listing did not have yet, so it is listed once more while it is shown.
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

    fn allows(&self, purpose: CatalogUse) -> bool {
        self.is_current() && (purpose == CatalogUse::Listing || !self.is_doubtful)
    }
}

/// Shared by startup, the live client, its donors and the notification handler.
/// Only transitions into and out of pending change the aggregate revision:
/// a noisy server cannot keep invalidating healthy siblings during a retry.
pub(crate) struct CatalogRefresh {
    generations: watch::Sender<Generations>,
    revision: Arc<AtomicU64>,
    wake: Sender<()>,
}

impl CatalogRefresh {
    pub(super) fn new(revision: Arc<AtomicU64>) -> (Arc<Self>, Receiver<()>) {
        let (wake, notifications) = async_channel::bounded(1);
        (Arc::new(Self {
            generations: watch::Sender::new(Generations::default()),
            revision,
            wake,
        }), notifications)
    }

    pub(super) fn invalidate(&self) {
        self.generations.send_modify(|state| {
            if state.is_current() {
                state.pending_since = Some(Instant::now());
                self.revision.fetch_add(1, Ordering::AcqRel);
            }
            state.requested += 1;
        });
        // Coalesce wakeups, never generations. Startup owns the receiver even
        // before the notification callback and retry worker are installed.
        let _ = self.wake.try_send(());
    }

    pub(super) fn pending_generation(&self) -> Option<u64> {
        let state = self.generations.borrow();
        (!state.allows(CatalogUse::Call)).then_some(state.requested)
    }

    pub(super) fn is_doubtful(&self) -> bool {
        self.generations.borrow().is_doubtful
    }

    /// Never let an earlier discovery clear an invalidation received in flight, unless the
    /// listing itself provokes one each time: then no generation would ever be the newest.
    /// No network call, schema comparison or validation runs under this lock.
    pub(super) fn publish(&self, generation: u64, repeats: Repeats, install: impl FnOnce()) -> bool {
        self.generations.send_if_modified(|state| {
            let is_newest = state.requested == generation;
            if !is_newest && repeats == Repeats::Nothing {
                // Until now startup used the time, not the refresh that follows it.
                state.pending_since.get_or_insert_with(Instant::now);
                return false;
            }
            install();
            state.refreshed = Some(state.requested);
            state.is_doubtful = !is_newest && repeats == Repeats::LastListing;
            state.pending_since = state.is_doubtful.then(Instant::now);
            state.is_backing_off = false;
            self.revision.fetch_add(1, Ordering::AcqRel);
            true
        })
    }

    pub(super) fn set_backing_off(&self, is_backing_off: bool) {
        self.generations.send_modify(|state| state.is_backing_off = is_backing_off);
    }

    /// Wait for a listing that is under way. What it replaces may no longer be used, and
    /// without it a server whose tools have not changed at all would seem to have none.
    pub(crate) async fn settled(&self, purpose: CatalogUse, limit: Duration, cancel: &CancellationToken) {
        let mut changes = self.generations.subscribe();
        let since = changes.borrow().pending_since.unwrap_or_else(Instant::now);
        let settle = changes.wait_for(|state| {
            state.allows(purpose) || (state.is_backing_off && purpose == CatalogUse::Listing)
        });
        tokio::select! {
            () = cancel.cancelled() => {}
            _ = tokio::time::timeout_at(since + limit, settle) => {}
        }
    }

    pub(crate) fn observe(
        &self,
        purpose: CatalogUse,
        catalog: &CurrentValue<Arc<NegotiatedCatalog>>,
    ) -> Result<Arc<NegotiatedCatalog>, McpCatalogGap> {
        let state = self.generations.borrow();
        if state.allows(purpose) {
            Ok(catalog.load())
        } else if state.is_backing_off {
            Err(McpCatalogGap::RefreshFailed)
        } else {
            Err(McpCatalogGap::Refreshing)
        }
    }
}
