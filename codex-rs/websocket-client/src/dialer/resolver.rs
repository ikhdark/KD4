use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::net::ToSocketAddrs;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::Mutex as StdMutex;
use std::time::Duration;

use tokio::runtime::Handle;
use tokio::runtime::Id;
use tokio::sync::Semaphore;
use tokio::sync::SemaphorePermit;
use tokio::sync::watch;

/// System resolver calls this crate runs at once; the HTTP clients keep the same bound.
const MAX_SYSTEM_LOOKUPS: usize = 8;
/// A dial joins a lookup of the same name only this soon after it started. A later dial starts
/// its own, so it cannot wait on a call that began before a network or hosts-file change.
const LOOKUP_JOIN_WINDOW: Duration = Duration::from_secs(1);

#[derive(Clone)]
struct LookupFailure {
    kind: io::ErrorKind,
    message: Arc<str>,
}

type LookupOutcome = Result<Arc<[SocketAddr]>, LookupFailure>;
type LookupKey = (Id, String);

struct PendingLookup {
    started_at: std::time::Instant,
    outcome: Arc<watch::Sender<Option<LookupOutcome>>>,
}

/// Only lookups still in flight: a finished one leaves at once, so no address outlives its call.
static PENDING_LOOKUPS: LazyLock<StdMutex<HashMap<LookupKey, PendingLookup>>> =
    LazyLock::new(|| StdMutex::new(HashMap::new()));
static SYSTEM_LOOKUPS: Semaphore = Semaphore::const_new(MAX_SYSTEM_LOOKUPS);

// Keep the slot in the blocking job: shutting down a runtime can drop the
// awaiting owner while Windows is still resolving on behalf of that runtime.
async fn system_lookup(
    address: String,
    slot: SemaphorePermit<'static>,
) -> io::Result<impl Iterator<Item = SocketAddr>> {
    tokio::task::spawn_blocking(move || {
        let _slot = slot;
        address.to_socket_addrs()
    })
    .await?
}

fn pending_lookups() -> std::sync::MutexGuard<'static, HashMap<LookupKey, PendingLookup>> {
    PENDING_LOOKUPS.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Owns one system lookup on behalf of every dial that joined it. It runs detached, so a dial
/// that gives up neither cancels the others nor frees the resolver slot of a running call.
struct LookupOwner {
    key: LookupKey,
    outcome: Arc<watch::Sender<Option<LookupOutcome>>>,
}

impl LookupOwner {
    async fn run(self) {
        let Ok(slot) = SYSTEM_LOOKUPS.acquire().await else {
            return;
        };
        // Dials subscribe under the same lock, so none can join a lookup retired here.
        if !self.retire_if(|outcome| outcome.receiver_count() == 0) {
            let outcome = system_lookup(self.key.1.clone(), slot)
                .await
                .map(Iterator::collect)
                .map_err(|error| LookupFailure {
                    kind: error.kind(),
                    message: error.to_string().into(),
                });
            self.retire_if(|_| true);
            let _ = self.outcome.send(Some(outcome));
        }
    }

    /// Removes this lookup's entry, never a newer one for the same name.
    fn retire_if(&self, retire: impl FnOnce(&watch::Sender<Option<LookupOutcome>>) -> bool) -> bool {
        let mut pending = pending_lookups();
        let retire = retire(&self.outcome);
        if retire
            && pending
                .get(&self.key)
                .is_some_and(|entry| Arc::ptr_eq(&entry.outcome, &self.outcome))
        {
            pending.remove(&self.key);
        }
        retire
    }
}

impl Drop for LookupOwner {
    fn drop(&mut self) {
        // Also covers a task dropped unpolled at runtime shutdown.
        self.retire_if(|_| true);
    }
}

/// Resolves through the system resolver. Dials of one name that start together share one call.
pub(super) async fn resolve_host(address: String) -> io::Result<Vec<SocketAddr>> {
    // A numeric address never reaches the system resolver.
    if address.parse::<SocketAddr>().is_ok() {
        return Ok(tokio::net::lookup_host(address).await?.collect());
    }
    let runtime = Handle::current();
    let key = (runtime.id(), address);
    let (mut outcome, owner) = {
        let mut pending = pending_lookups();
        match pending
            .get(&key)
            .filter(|entry| entry.started_at.elapsed() < LOOKUP_JOIN_WINDOW)
        {
            Some(entry) => (entry.outcome.subscribe(), None),
            None => {
                let outcome = Arc::new(watch::channel(None).0);
                let subscription = outcome.subscribe();
                pending.insert(
                    key.clone(),
                    PendingLookup {
                        started_at: std::time::Instant::now(),
                        outcome: Arc::clone(&outcome),
                    },
                );
                (subscription, Some(LookupOwner { key: key.clone(), outcome }))
            }
        }
    };
    // Spawn outside the lock: a runtime that is shutting down drops the owner at once.
    if let Some(owner) = owner {
        runtime.spawn(owner.run());
    }
    let shared = match outcome.wait_for(Option::is_some).await {
        Ok(published) => (*published).clone(),
        Err(_) => None,
    };
    match shared {
        Some(Ok(addresses)) => Ok(addresses.to_vec()),
        Some(Err(failure)) => Err(io::Error::new(failure.kind, failure.message.to_string())),
        // The owner ended without an answer; resolve for this dial alone.
        None => {
            let slot = SYSTEM_LOOKUPS.acquire().await.map_err(io::Error::other)?;
            Ok(system_lookup(key.1, slot).await?.collect())
        }
    }
}
