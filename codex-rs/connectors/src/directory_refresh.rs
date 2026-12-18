//! Coordinate one in-flight refresh per directory cache key.

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::Mutex as StdMutex;

use tokio::sync::watch;

use crate::AppInfo;
use crate::ConnectorDirectoryCacheContext;
use crate::ConnectorDirectoryCacheKey;
use crate::DirectoryListResponse;
use crate::directory::fetch_directory;
use crate::directory_cache::SharedConnectorDirectory;
use crate::directory_cache::cache_directory_connectors;
use crate::directory_cache::unexpired_directory_connectors_in_memory;

/// A callback failure shared by the callers of one directory refresh.
#[derive(Clone)]
pub struct DirectoryRefreshError(Arc<anyhow::Error>);

impl DirectoryRefreshError {
    /// Access the original error, including its typed downcasts and contexts.
    pub fn original(&self) -> &anyhow::Error {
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
    StdMutex<HashMap<ConnectorDirectoryCacheKey, DirectoryRefreshReceiver>>,
> = LazyLock::new(|| StdMutex::new(HashMap::new()));

enum DirectoryRefreshAdmission {
    Cached(SharedConnectorDirectory),
    Join(DirectoryRefreshReceiver),
    Start(DirectoryRefresh),
}

struct DirectoryRefresh {
    cache_key: ConnectorDirectoryCacheKey,
    sender: Option<DirectoryRefreshSender>,
}

impl DirectoryRefresh {
    fn admit(cache_key: &ConnectorDirectoryCacheKey) -> DirectoryRefreshAdmission {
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

/// Lists and caches directory metadata for the scope in `cache_context`.
/// `fetch_page` must use the backend and authenticated identity represented by its key.
pub async fn list_connector_directory<F, Fut>(
    cache_context: ConnectorDirectoryCacheContext,
    mut fetch_page: F,
) -> anyhow::Result<Vec<AppInfo>>
where
    F: FnMut(String) -> Fut,
    Fut: Future<Output = anyhow::Result<DirectoryListResponse>>,
{
    if let Some(cached_connectors) =
        unexpired_directory_connectors_in_memory(&cache_context.cache_key)
    {
        return Ok(cached_connectors.as_ref().clone());
    }

    let refresh = loop {
        match DirectoryRefresh::admit(&cache_context.cache_key) {
            DirectoryRefreshAdmission::Cached(connectors) => {
                return Ok(connectors.as_ref().clone());
            }
            DirectoryRefreshAdmission::Join(receiver) => {
                if let Some(result) = wait_for_directory_refresh(receiver).await {
                    return result
                        .map(|connectors| connectors.as_ref().clone())
                        .map_err(anyhow::Error::new);
                }
            }
            DirectoryRefreshAdmission::Start(refresh) => break refresh,
        }
    };
    let result = fetch_directory(
        cache_context.cache_key.is_workspace_account,
        &mut fetch_page,
    )
    .await;
    let connectors = match result {
        Ok(connectors) => Arc::new(connectors),
        Err(error) => {
            let error = DirectoryRefreshError(Arc::new(error));
            refresh.complete(Err(error.clone()));
            return Err(anyhow::Error::new(error));
        }
    };

    // Enqueue before releasing refresh admission. The writer owns persistence
    // after this point, independently of the callers receiving this result.
    cache_directory_connectors(cache_context, Arc::clone(&connectors));
    refresh.complete(Ok(Arc::clone(&connectors)));
    Ok(connectors.as_ref().clone())
}
