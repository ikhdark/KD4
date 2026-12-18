use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use codex_protocol::ThreadId;
use codex_protocol::protocol::RolloutItem;
use tokio::sync::Mutex;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::Semaphore;

use super::LocalThreadProjection;
use super::LocalThreadStore;
use super::SharedLocalThreadProjection;
use super::projection_entry;
use super::projection_invariant_error;
use crate::LoadThreadHistoryParams;
use crate::ThreadStoreError;
use crate::ThreadStoreResult;

/// Projections of threads without a live writer are cached only so consecutive pages avoid
/// reloading history; each holds the thread's materialized history twice.
const MAX_UNLOADED_PROJECTIONS: usize = 4;

pub(super) async fn initialize_from_store(
    store: &LocalThreadStore,
    thread_id: ThreadId,
    include_archived: bool,
    rollout_path: Option<PathBuf>,
) -> ThreadStoreResult<(SharedLocalThreadProjection, OwnedSemaphorePermit, bool)> {
    // Declare cleanup before the state and operation locals, so cancellation
    // releases those pins before attempting an eviction pass.
    let mut cancelled_read = TrimUnloadedOnDrop(None);
    let projection = projection_entry(store, thread_id).await;
    cancelled_read.0 = TrimUnloadedOnDrop::new(store, &projection, true).0.take();
    let operation = projection.acquire_operation().await?;
    let has_live_recorder = store.live_recorders.lock().await.contains_key(&thread_id);
    if !has_live_recorder {
        // Bound idle cache growth before doing work that might fail or detach
        // on cancellation. Admission has pinned this operation's projection.
        evict_least_recent_unloaded_projections(store).await;
    }
    let rollout_path = if has_live_recorder {
        initialize_entry_from_store(store, thread_id, include_archived, &projection).await?;
        let can_revalidate = {
            let state = projection.state.lock().await;
            // A healthy writer projection is maintained incrementally. A degraded
            // resume seed can outlive a repaired payload, but only rebase after
            // the writer's barrier has settled its pending projection items.
            // An ordered append may already be on disk; including that tail here
            // could expose it early or replay it again at the next barrier.
            state.source_partial && state.pending_items.is_empty()
        };
        if !can_revalidate {
            cancelled_read.0 = None;
            return Ok((projection, operation, false));
        }
        Some(crate::local::live_writer::rollout_path(store, thread_id).await?)
    } else {
        rollout_path
    };
    {
        // Compare the durable source (physical plain or compressed file).
        // An unloaded rollout may have changed externally; a known live gap may
        // have been repaired while the writer and its projection stayed loaded.
        let source_path = match rollout_path {
            Some(path) => codex_rollout::existing_rollout_path(&path).await,
            None => None,
        };
        let source_version = if let Some(path) = source_path {
            tokio::fs::metadata(&path)
                .await
                .ok()
                .map(|metadata| (path, metadata.len(), metadata.modified().ok()))
        } else {
            None
        };
        // The operation permit serializes initialization; the version lock need
        // not stay held while loading the durable history.
        let dependencies = projection.payload_versions.lock().await.clone();
        let source_changed = source_version.is_none()
            || *projection.source_version.lock().await != source_version
            || projection.gap_retry_after.lock().await.is_some_and(|deadline| Instant::now() >= deadline)
            || !codex_rollout::payload_versions_match(&dependencies).await;
        if source_changed {
            // An interrupted reload may finish in its blocking worker after the
            // caller drops the operation permit. Never associate that state with
            // the old source stamp, even if the source later returns to it.
            *projection.source_version.lock().await = None;
            // The canonical reader stamps each named dependency before hydration.
            // A repair/replacement during replay still invalidates the next page.
            let mut dependencies = None;
            let history = store
                .load_history_with_payload_versions(
                    LoadThreadHistoryParams {
                        thread_id,
                        include_archived,
                    },
                    Some(&mut dependencies),
                )
                .await?;
            if has_live_recorder && history.thread_id != thread_id {
                return Err(projection_invariant_error(
                    "live projection recovery loaded a different thread",
                ));
            }
            let degraded = history.items.iter().any(|item| match item {
                RolloutItem::ResponseItem(item) => {
                    codex_rollout::is_rollout_reconstruction_notice(item)
                }
                RolloutItem::Compacted(item) => item
                    .replacement_history
                    .iter()
                    .any(codex_rollout::is_rollout_reconstruction_notice),
                _ => false,
            });
            // Metadata stamps cannot prove content readability. Even confirmed
            // gaps must retry periodically after transient sharing/I/O failures.
            *projection.gap_retry_after.lock().await = degraded.then(||
                Instant::now() + std::time::Duration::from_secs(30));
            let confirmed_gap = {
                let mut gap_source_version = projection.gap_source_version.lock().await;
                let confirmed = degraded
                    && source_version.is_some()
                    && *gap_source_version == source_version;
                *gap_source_version = if degraded {
                    source_version.clone()
                } else {
                    None
                };
                confirmed
            };
            let cacheable = match &dependencies {
                Some(versions) if confirmed_gap => {
                    codex_rollout::payload_versions_match(versions).await
                }
                Some(versions) if !degraded => {
                    codex_rollout::payload_dependencies_unchanged(versions).await
                }
                _ => false,
            };
            // Keep the live conflict until canonical replay is complete and its
            // payloads stayed unchanged. Do not rebuild the same partial index.
            if !has_live_recorder || (!degraded && cacheable) {
                projection.initialize(history.items).await?;
            }
            *projection.payload_versions.lock().await = dependencies.unwrap_or_default();
            *projection.source_version.lock().await = if cacheable { source_version } else { None };
        }
    }
    if !has_live_recorder {
        projection.mark_unloaded_read();
        initialize_entry_from_store(store, thread_id, include_archived, &projection).await?;
    }
    cancelled_read.0 = None;
    Ok((projection, operation, !has_live_recorder))
}

pub(super) struct TrimUnloadedOnDrop(Option<TrimUnloadedRead>);

struct TrimUnloadedRead {
    store: LocalThreadStore,
    pins: Option<(Arc<Semaphore>, Arc<Mutex<LocalThreadProjection>>)>,
}

impl TrimUnloadedOnDrop {
    pub(super) fn new(store: &LocalThreadStore, projection: &SharedLocalThreadProjection, unloaded: bool) -> Self {
        Self(unloaded.then(|| TrimUnloadedRead {
            store: store.clone(),
            pins: Some((Arc::clone(&projection.operation_gate), Arc::clone(&projection.state))),
        }))
    }
}

impl Drop for TrimUnloadedOnDrop {
    fn drop(&mut self) {
        if let Some(TrimUnloadedRead { store, pins }) = self.0.take()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            runtime.spawn(async move {
                if let Some((operation_gate, state)) = pins {
                    // A cancelled blocking worker can still own either pin.
                    let Ok(operation) = operation_gate.acquire().await else { return };
                    drop(state.lock().await);
                    drop(state);
                    drop(operation);
                }
                evict_least_recent_unloaded_projections(&store).await;
            });
        }
    }
}

#[expect(
    clippy::await_holding_invalid_type,
    reason = "Match recorder/projection admission and retirement order; only registry locks are nested"
)]
async fn evict_least_recent_unloaded_projections(store: &LocalThreadStore) {
    let evicted = {
        // Do not abandon the only post-cancellation sweep on transient writer
        // map contention. Take both maps in the common live -> projection order.
        let live_recorders = store.live_recorders.lock().await;
        let mut projections = store.projections.lock().await;
        let mut unloaded = projections
            .iter()
            .filter(|(thread_id, _)| !live_recorders.contains_key(thread_id))
            .map(|(thread_id, projection)| (projection.last_unloaded_read(), *thread_id))
            .collect::<Vec<_>>();
        if unloaded.len() <= MAX_UNLOADED_PROJECTIONS {
            return;
        }
        unloaded.sort_unstable_by_key(|(last_read, _)| std::cmp::Reverse(*last_read));
        let mut evicted = Vec::new();
        for (_, thread_id) in unloaded.into_iter().skip(MAX_UNLOADED_PROJECTIONS) {
            let idle = projections.get(&thread_id).is_some_and(|projection| {
                // The map is the only source of new holders. A detached blocking
                // worker may still own the state guard or permit after cancellation.
                Arc::strong_count(projection) == 1
                    && Arc::strong_count(&projection.state) == 1
                    && projection.operation_gate.available_permits() == 1
            });
            if idle && let Some(projection) = projections.remove(&thread_id) {
                evicted.push(projection);
            }
        }
        evicted
    };
    // A projection can hold a large history; destroy it after releasing both maps.
    drop(evicted);
}

async fn initialize_entry_from_store(
    store: &LocalThreadStore,
    thread_id: ThreadId,
    include_archived: bool,
    projection: &SharedLocalThreadProjection,
) -> ThreadStoreResult<()> {
    if projection.is_initialized().await {
        return Ok(());
    }
    {
        let mut state = Arc::clone(&projection.state).lock_owned().await;
        if state.deferred.is_some() {
            return tokio::task::spawn_blocking(move || {
                let deferred = state.deferred.as_mut().ok_or_else(|| {
                    projection_invariant_error("deferred projection replay disappeared")
                })?;
                // Failure leaves the replay log and the unsettled queue intact.
                let mut replacement = deferred.materialize()?;
                replacement.pending_items = std::mem::take(&mut state.pending_items);
                *state = replacement;
                Ok(())
            })
            .await
            .map_err(|error| ThreadStoreError::Internal {
                message: format!("deferred thread projection initialization failed: {error}"),
            })?;
        }
    }
    let history = store
        .load_history(LoadThreadHistoryParams {
            thread_id,
            include_archived,
        })
        .await?;
    projection.initialize(history.items).await
}

pub(super) async fn release_read_projection(
    store: &LocalThreadStore,
    projection: SharedLocalThreadProjection,
    mut cancelled_read: TrimUnloadedOnDrop,
) {
    // Release projection pins but leave retry armed until the sweep settles.
    drop(projection);
    if let Some(trim) = cancelled_read.0.as_mut() {
        trim.pins = None;
        evict_least_recent_unloaded_projections(store).await;
        cancelled_read.0 = None;
    }
}

pub(super) async fn validate_thread_visibility(
    store: &LocalThreadStore,
    thread_id: ThreadId,
    include_archived: bool,
) -> ThreadStoreResult<Option<PathBuf>> {
    // Every projection read runs this check, so it resolves only the rollout path rather than a summary.
    crate::local::read_thread::read_thread_rollout_path(store, thread_id, include_archived).await
}
