//! Coordinate one in-flight refresh per directory cache key.

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::Mutex as StdMutex;

use tokio::sync::watch;
use tokio::time::Instant;
use tokio::time::timeout_at;

use crate::AppInfo;
use crate::account_snapshot::ChatgptAccountScope;
use crate::ConnectorDirectoryCacheContext;
use crate::DirectoryListResponse;
use super::budget::DirectoryPageBudget;
use super::budget::LISTING_TIMEOUT;
use super::budget::LISTING_TIMED_OUT;
use super::budget::page_budgets;
use super::DirectoryRows;
use super::fetch_directory;
use super::cache::SharedConnectorDirectory;
use super::cache::FALLBACK_CACHE_TTL;
use super::cache::cache_directory_connectors;
use super::cache::cached_directory_connectors_async;
use super::cache::unexpired_directory_connectors_in_memory;
use super::cache::write_cached_directory_connectors_in_memory;

/// A callback failure shared by the callers of one directory refresh.
#[derive(Clone)]
struct DirectoryRefreshError(Arc<anyhow::Error>);

impl DirectoryRefreshError {
    /// Access the original error, including its typed downcasts and contexts.
    fn original(&self) -> &anyhow::Error {
        &self.0
    }
}

impl fmt::Debug for DirectoryRefreshError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.original(), formatter)
    }
}

impl fmt::Display for DirectoryRefreshError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self.original(), formatter)
    }
}

impl std::error::Error for DirectoryRefreshError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        // The wrapper already displays the top-level diagnostic.
        self.original().chain().nth(1)
    }
}

type DirectoryRefreshResult = Result<SharedConnectorDirectory, DirectoryRefreshError>;
type DirectoryRefreshReceiver = watch::Receiver<Option<DirectoryRefreshResult>>;
type DirectoryRefreshSender = watch::Sender<Option<DirectoryRefreshResult>>;

static DIRECTORY_REFRESHES: LazyLock<
    StdMutex<HashMap<ChatgptAccountScope, DirectoryRefreshReceiver>>,
> = LazyLock::new(|| StdMutex::new(HashMap::new()));

enum DirectoryRefreshAdmission {
    Cached(SharedConnectorDirectory),
    Join(DirectoryRefreshReceiver),
    Start(DirectoryRefresh),
}

struct DirectoryRefresh {
    cache_key: ChatgptAccountScope,
    sender: Option<DirectoryRefreshSender>,
}

impl DirectoryRefresh {
    fn admit(cache_key: &ChatgptAccountScope) -> DirectoryRefreshAdmission {
        let mut active = DIRECTORY_REFRESHES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Recheck after acquiring admission in case another refresh just completed.
        if let Some(connectors) = unexpired_directory_connectors_in_memory(cache_key) {
            return DirectoryRefreshAdmission::Cached(connectors);
        }
        if let Some(receiver) = active.get(cache_key) {
            return DirectoryRefreshAdmission::Join(receiver.clone());
        }

        let (sender, receiver) = watch::channel(None);
        active.insert(cache_key.clone(), receiver);
        DirectoryRefreshAdmission::Start(Self {
            cache_key: cache_key.clone(),
            sender: Some(sender),
        })
    }

    fn remove(&self) {
        DIRECTORY_REFRESHES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.cache_key);
    }

    fn complete(mut self, result: DirectoryRefreshResult) {
        if let Some(sender) = self.sender.take() {
            // Close admission before handing the result to this refresh's subscribers.
            self.remove();
            let _ = sender.send_replace(Some(result));
        }
    }
}

impl Drop for DirectoryRefresh {
    fn drop(&mut self) {
        if self.sender.is_some() {
            // Cancellation closes the channel without a result; subscribers may retry.
            self.remove();
        }
    }
}

async fn wait_for_directory_refresh(
    mut receiver: DirectoryRefreshReceiver,
) -> Option<DirectoryRefreshResult> {
    let result = receiver.wait_for(Option::is_some).await.ok()?;
    (*result).clone()
}


/// Lists and caches directory metadata for the scope in `cache_context`. If a fresh
/// listing fails, the last stored one for the same account stands in for a short
/// time, and without one the rows that arrived before the failure.
/// `fetch_page` must use the backend and authenticated identity represented by its key
/// and charge each decoded body chunk before buffering it.
pub async fn list_connector_directory<F, Fut>(
    cache_context: ConnectorDirectoryCacheContext,
    mut fetch_page: F,
) -> anyhow::Result<Vec<AppInfo>>
where
    F: FnMut(String, DirectoryPageBudget) -> Fut,
    Fut: Future<Output = anyhow::Result<DirectoryListResponse>>,
{
    if let Some(cached_connectors) =
        unexpired_directory_connectors_in_memory(&cache_context.cache_key)
    {
        return Ok(cached_connectors.as_ref().clone());
    }

    // A cancelled owner may cause a subscriber to take over, not restart its clock.
    let deadline = Instant::now() + LISTING_TIMEOUT;
    let refresh = loop {
        anyhow::ensure!(Instant::now() < deadline, LISTING_TIMED_OUT);
        match DirectoryRefresh::admit(&cache_context.cache_key) {
            DirectoryRefreshAdmission::Cached(connectors) => {
                return Ok(connectors.as_ref().clone());
            }
            DirectoryRefreshAdmission::Join(receiver) => {
                let joined = timeout_at(deadline, wait_for_directory_refresh(receiver))
                    .await
                    .map_err(|_| anyhow::anyhow!(LISTING_TIMED_OUT))?;
                anyhow::ensure!(Instant::now() < deadline, LISTING_TIMED_OUT);
                if let Some(result) = joined {
                    return result
                        .map(|connectors| connectors.as_ref().clone())
                        .map_err(anyhow::Error::new);
                }
            }
            DirectoryRefreshAdmission::Start(refresh) => break refresh,
        }
    };
    let mut next_page = page_budgets(deadline);
    let mut bounded_fetch = |path| {
        let request = next_page().map(|page| fetch_page(path, page));
        async move { request?.await }
    };
    let rows = StdMutex::new(DirectoryRows::default());
    let listing = fetch_directory(
        cache_context.cache_key.is_workspace_account,
        &mut bounded_fetch,
        &rows,
    );
    let result = match timeout_at(deadline, listing).await {
        // Inline decoding and merging can finish in the poll that crossed the deadline.
        Ok(result) if Instant::now() < deadline => result,
        _ => Err(anyhow::anyhow!(LISTING_TIMED_OUT)),
    };
    let connectors = rows
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .into_connectors();
    if let Err(error) = result {
        let fallback = match cached_directory_connectors_async(cache_context.clone()).await {
            Some(stored) => stored,
            None => connectors,
        };
        if fallback.is_empty() {
            let error = DirectoryRefreshError(Arc::new(error));
            refresh.complete(Err(error.clone()));
            return Err(anyhow::Error::new(error));
        }
        tracing::warn!(error = %format_args!("{error:#}"), "using an older or incomplete connector directory");
        let fallback = Arc::new(fallback);
        write_cached_directory_connectors_in_memory(
            cache_context.cache_key,
            Arc::clone(&fallback),
            FALLBACK_CACHE_TTL,
        );
        refresh.complete(Ok(Arc::clone(&fallback)));
        return Ok(fallback.as_ref().clone());
    }
    let connectors = Arc::new(connectors);

    // Enqueue before releasing refresh admission. The writer owns persistence
    // after this point, independently of the callers receiving this result.
    cache_directory_connectors(cache_context, Arc::clone(&connectors));
    refresh.complete(Ok(Arc::clone(&connectors)));
    Ok(connectors.as_ref().clone())
}
