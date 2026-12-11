use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use codex_http_client::HttpClientFactory;
use codex_models_manager::manager::SharedModelsManager;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

const MODELS_REFRESH_INTERVAL: Duration = Duration::from_secs(3 * 60);
// Spacing between attempts once the catalog is inside its refresh-ahead
// margin. A failed revalidation is retried at this pace only until the catalog
// expires; after that the ordinary interval applies again.
const MODELS_REFRESH_AHEAD_RETRY_INTERVAL: Duration = Duration::from_secs(15);

#[derive(Debug)]
pub(crate) struct ModelsRefreshWorker {
    shutdown: CancellationToken,
    task: Mutex<Option<JoinHandle<()>>>,
}

impl ModelsRefreshWorker {
    pub(crate) fn shutdown(&self) {
        self.shutdown.cancel();
    }

    pub(crate) async fn shutdown_and_wait(&self) {
        self.shutdown.cancel();
        let task = self
            .task
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(task) = task {
            let _ = task.await;
        }
    }
}

impl Drop for ModelsRefreshWorker {
    fn drop(&mut self) {
        self.shutdown();
        if let Some(task) = self
            .task
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            task.abort();
        }
    }
}

pub(crate) fn spawn(
    models_manager: &SharedModelsManager,
    http_client_factory: HttpClientFactory,
) -> ModelsRefreshWorker {
    let model_catalog_activity = models_manager.model_catalog_activity();
    let mut activity_rx = model_catalog_activity.subscribe();
    let models_manager = Arc::downgrade(models_manager);
    let shutdown = CancellationToken::new();
    let worker_shutdown = shutdown.clone();
    let first_refresh_at = Instant::now() + MODELS_REFRESH_INTERVAL;
    let task = tokio::spawn(async move {
        loop {
            let catalog_was_used = *activity_rx.borrow_and_update();
            if catalog_was_used {
                break;
            }
            tokio::select! {
                _ = worker_shutdown.cancelled() => {
                    return;
                },
                result = activity_rx.changed() => {
                    if result.is_err() {
                        return;
                    }
                }
            }
        }
        let mut next_refresh_at = first_refresh_at;
        loop {
            // Model-dependent requests refresh an empty cache on demand. Wait
            // before checking freshness so app-server startup does not issue an
            // otherwise unused network request.
            tokio::select! {
                _ = worker_shutdown.cancelled() => break,
                _ = tokio::time::sleep_until(next_refresh_at) => {}
            }
            if worker_shutdown.is_cancelled() {
                break;
            }
            let Some(models_manager) = models_manager.upgrade() else {
                break;
            };
            let refresh = models_manager.refresh_models_for_background(http_client_factory.clone());
            tokio::select! {
                _ = worker_shutdown.cancelled() => break,
                result = refresh => {
                    if let Err(error) = result {
                        tracing::warn!(?error, "periodic model catalog refresh failed");
                    }
                }
            }
            // Wake just ahead of the catalog's own expiry. A fixed interval
            // checks while the catalog is still fresh, which does nothing, and
            // again only after it expired, leaving a gap in which a
            // model-dependent request owns the fetch.
            let due_at = tokio::select! {
                _ = worker_shutdown.cancelled() => break,
                due_at = models_manager.background_refresh_due_at() => due_at,
            };
            drop(models_manager);
            let now = Instant::now();
            next_refresh_at = match due_at {
                Some(due_at) => due_at.max(now + MODELS_REFRESH_AHEAD_RETRY_INTERVAL),
                None => now + MODELS_REFRESH_INTERVAL,
            };
        }
    });
    ModelsRefreshWorker {
        shutdown,
        task: Mutex::new(Some(task)),
    }
}

