//! Limits the blocking Windows system resolver used by the KD4 HTTP builders.

use std::io;
use std::net::ToSocketAddrs;
use std::sync::Arc;
use std::sync::LazyLock;
use std::time::Duration;

use reqwest::dns::Addrs;
use reqwest::dns::Name;
use reqwest::dns::Resolve;
use reqwest::dns::Resolving;
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;

const MAX_SYSTEM_LOOKUPS: usize = 8;
const SYSTEM_LOOKUP_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) static SYSTEM_RESOLVER: LazyLock<Arc<SystemResolver>> =
    LazyLock::new(|| Arc::new(SystemResolver::new(MAX_SYSTEM_LOOKUPS, SYSTEM_LOOKUP_TIMEOUT)));

pub(crate) struct SystemResolver {
    permits: Arc<Semaphore>,
    timeout: Duration,
}

impl SystemResolver {
    fn new(max_lookups: usize, timeout: Duration) -> Self {
        Self {
            permits: Arc::new(Semaphore::new(max_lookups)),
            timeout,
        }
    }
}

impl Resolve for SystemResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let permits = Arc::clone(&self.permits);
        let timeout = self.timeout;
        Box::pin(async move {
            let addrs = run_lookup(permits, timeout, move || (name.as_str(), 0).to_socket_addrs())
                .await?;
            Ok(Box::new(addrs) as Addrs)
        })
    }
}

struct AbortQueuedLookup<T>(JoinHandle<T>);

impl<T> Drop for AbortQueuedLookup<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn run_lookup<T: Send + 'static>(
    permits: Arc<Semaphore>,
    timeout: Duration,
    lookup: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    tokio::time::timeout(timeout, async move {
        let permit = permits.acquire_owned().await.map_err(io::Error::other)?;
        let mut task = AbortQueuedLookup(tokio::task::spawn_blocking(move || {
            // The async waiter may time out or be dropped. Don't release a
            // running system call's slot until that call actually returns.
            let _permit = permit;
            lookup()
        }));
        (&mut task.0).await.map_err(io::Error::other)?
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "system DNS lookup timed out"))?
}
