use std::path::PathBuf;
use std::sync::Arc;

use codex_git_utils::RepositoryContext;
use codex_protocol::ThreadId;
use codex_protocol::protocol::RolloutItem;
use codex_rollout::RolloutConfig;
use codex_rollout::RolloutRecorder;
use tracing::Instrument;
use tracing::debug_span;
use tracing::warn;

use super::LocalThreadStore;
use super::create_thread;
use super::git_compatibility::recover_git_compatibility_before_write;
use crate::CreateThreadParams;
use crate::ReadThreadParams;
use crate::ResumeThreadParams;
use crate::ThreadStoreError;
use crate::ThreadStoreResult;
use crate::error::thread_store_io_error;

const ROLLOUT_SIZE_BYTES_METRIC: &str = "codex.rollout.size_bytes";

pub(super) struct StartedRecorder {
    recorder: RolloutRecorder,
    history: Option<Arc<Vec<RolloutItem>>>,
}

/// Keep startup custody until the observer actually receives the initialized
/// writer. Dropping an unreceived result cleans up only this append owner.
struct InitializationGuard {
    store: LocalThreadStore,
    thread_id: ThreadId,
    recorder: Option<RolloutRecorder>,
}

impl Drop for InitializationGuard {
    fn drop(&mut self) {
        let Some(recorder) = self.recorder.take() else {
            return;
        };
        let store = self.store.clone();
        let thread_id = self.thread_id;
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            warn!(%thread_id, "cannot discard unclaimed recorder without a Tokio runtime");
            return;
        };
        runtime.spawn(async move {
            let _order = store.lock_rollout_publication(thread_id).await;
            if let Err(error) = discard_and_retire(&store, thread_id, &recorder).await {
                warn!(%thread_id, %error, "failed to discard unclaimed recorder initialization");
            }
        });
    }
}

pub(super) async fn initialize<F, Fut>(
    store: LocalThreadStore,
    thread_id: ThreadId,
    start: F,
) -> ThreadStoreResult<Option<Arc<Vec<RolloutItem>>>>
where
    F: FnOnce(LocalThreadStore) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ThreadStoreResult<StartedRecorder>> + Send + 'static,
{
    let (send, receive) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let result = async {
            // Match the mutation lock order: projection operation, then publication.
            // A retirement while acquiring order can detach the entry; retry before opening.
            let (_operation, _order, projection) = loop {
                let projection = super::projection::projection_entry(&store, thread_id).await;
                let operation = projection.acquire_operation().await?;
                let order = store.lock_rollout_publication(thread_id).await;
                if super::projection::existing_entry(&store, thread_id)
                    .await
                    .is_some_and(|current| Arc::ptr_eq(&current, &projection))
                {
                    break (operation, order, projection);
                }
            };
            let StartedRecorder { recorder, history } = start(store.clone()).await?;
            let guard = InitializationGuard {
                recorder: Some(recorder.clone()),
                store: store.clone(),
                thread_id,
            };
            super::projection::initialize_deferred(
                &projection,
                store.config.codex_home.clone(),
                history.clone(),
            )
            .await?;
            store.insert_live_recorder(thread_id, recorder).await?;
            Ok::<_, ThreadStoreError>((guard, history))
        }
        .await;
        // Failed send drops the guard too; a detached successful worker cannot
        // leave a registered writer without an initialization owner.
        let _ = send.send(result);
    });
    let (mut guard, history) = receive.await.map_err(|error| ThreadStoreError::Internal {
        message: format!("recorder initialization failed: {error}"),
    })??;
    guard.recorder.take();
    Ok(history)
}

#[expect(
    clippy::await_holding_invalid_type,
    reason = "Writer and projection maps settle together in live-recorders -> projections order; eviction only try-locks the writer map"
)]
pub(super) async fn remove_current_recorder(
    store: &LocalThreadStore,
    thread_id: ThreadId,
    recorder: &RolloutRecorder,
) {
    let removed = {
        let mut entries = store.live_recorders.lock().await;
        if !entries
            .get(&thread_id)
            .is_some_and(|entry| entry.recorder.same_writer(recorder))
        {
            return;
        }
        let projection = store.projections.lock().await.remove(&thread_id);
        (entries.remove(&thread_id), projection)
    };
    // A projection may own a large history. Never destroy it under either map lock.
    drop(removed);
}

pub(super) async fn create_thread(
    store: &LocalThreadStore,
    params: CreateThreadParams,
) -> ThreadStoreResult<StartedRecorder> {
    let thread_id = params.thread_id;
    store.ensure_live_recorder_absent(thread_id).await?;
    let recorder = create_thread::create_thread(store, params).await?;
    reject_pending_git_on_create(store, thread_id).await?;
    Ok(StartedRecorder {
        recorder,
        history: None,
    })
}

pub(super) async fn create_thread_with_repository_context(
    store: &LocalThreadStore,
    params: CreateThreadParams,
    repository_context: Option<RepositoryContext>,
) -> ThreadStoreResult<StartedRecorder> {
    let thread_id = params.thread_id;
    store.ensure_live_recorder_absent(thread_id).await?;
    let recorder =
        create_thread::create_thread_with_repository_context(store, params, repository_context)
            .await?;
    reject_pending_git_on_create(store, thread_id).await?;
    Ok(StartedRecorder {
        recorder,
        history: None,
    })
}

/// A newly allocated ID should have no persisted intent. Check under the
/// created recorder's lease before exposing it to ordinary append admission.
async fn reject_pending_git_on_create(
    store: &LocalThreadStore,
    thread_id: ThreadId,
) -> ThreadStoreResult<()> {
    if let Some(state_db) = store.state_db.as_ref()
        && state_db
            .next_thread_git_compatibility_intent(thread_id)
            .await
            .map_err(|error| ThreadStoreError::Internal {
                message: format!("could not check new thread {thread_id} for pending Git compatibility: {error}"),
            })?
            .is_some()
    {
        return Err(ThreadStoreError::Conflict {
            message: format!("thread {thread_id} already has a pending Git compatibility intent"),
        });
    }
    Ok(())
}

pub(super) async fn resume_thread(
    store: &LocalThreadStore,
    params: ResumeThreadParams,
) -> ThreadStoreResult<StartedRecorder> {
    resume_thread_owned(store, params).await
}

async fn resume_thread_owned(
    store: &LocalThreadStore,
    params: ResumeThreadParams,
) -> ThreadStoreResult<StartedRecorder> {
    store.ensure_live_recorder_absent(params.thread_id).await?;
    let lease = store
        .acquire_writer_lease(params.thread_id, false)
        .instrument(debug_span!("resume_writer.lease"))
        .await?;
    let cwd = params
        .metadata
        .cwd
        .clone()
        .ok_or_else(|| ThreadStoreError::InvalidRequest {
            message: "local thread store requires a cwd".to_string(),
        })?;
    let thread = async {
        if let Some(rollout_path) = params.rollout_path {
            super::read_thread::read_thread_by_rollout_path(
                store,
                rollout_path,
                params.include_archived,
                false,
            )
            .await
        } else {
            super::read_thread::read_thread(
                store,
                ReadThreadParams {
                    thread_id: params.thread_id,
                    include_archived: params.include_archived,
                    include_history: false,
                },
            )
            .await
        }
    }
    .instrument(debug_span!("resume_writer.authoritative_thread"))
    .await?;
    if thread.thread_id != params.thread_id {
        return Err(ThreadStoreError::InvalidRequest {
            message: "resume rollout belongs to a different thread".to_string(),
        });
    }
    let rollout_path = thread
        .rollout_path
        .ok_or_else(|| ThreadStoreError::Internal {
            message: format!("thread {} does not have a rollout path", params.thread_id),
        })?;
    let config = RolloutConfig {
        codex_home: store.config.codex_home.clone(),
        sqlite_home: store.config.sqlite_home.clone(),
        cwd,
    };
    let validate_history = |history: &[RolloutItem]| -> ThreadStoreResult<()> {
        if let Some(RolloutItem::SessionMeta(meta)) = history
            .iter()
            .find(|item| matches!(item, RolloutItem::SessionMeta(_)))
            && meta.meta.id != params.thread_id
        {
            return Err(ThreadStoreError::InvalidRequest {
                message: "resume history belongs to a different thread".to_string(),
            });
        }
        Ok(())
    };
    // Reject supplied history before any repair or writer materialization.
    if let Some(history) = params.history.as_ref() {
        validate_history(history)?;
    }
    if let Some(state_db) = store.state_db.as_ref() {
        // A prepared checkpoint owns interpretation of an unterminated tail.
        // The ordinary recorder opener can repair newlines, so it must wait.
        recover_git_compatibility_before_write(store, state_db, params.thread_id, &rollout_path)
            .await?;
    }
    // A supplied snapshot may predate acquisition of this writer lease. Seed
    // pagination from the prefix opened under that lease, not from the hint.
    let (recorder, history) = RolloutRecorder::resume_and_load_with_writer_lease(
        &config,
        rollout_path,
        params.thread_id,
        Some(lease),
    )
    .instrument(debug_span!("resume_writer.open_and_load"))
    .await
    .map_err(thread_store_io_error)?;
    validate_history(&history)?;
    repair_resume_discovery_metadata(
        store,
        params.thread_id,
        recorder.rollout_path(),
        Some(history.as_slice()),
    )
    .instrument(debug_span!("resume_writer.discovery_repair"))
    .await;
    Ok(StartedRecorder {
        recorder,
        history: Some(Arc::new(history)),
    })
}

/// Canonical history is the restart receipt for deferred index facts. Repair
/// only missing discovery facts on resume; never overwrite current settings,
/// assignments or an explicitly cleared/custom title with an old observation.
async fn repair_resume_discovery_metadata(
    store: &LocalThreadStore,
    id: ThreadId,
    path: &std::path::Path,
    writer_history: Option<&[RolloutItem]>,
) {
    let Some(db) = store.state_db.as_deref() else {
        return;
    };
    let result = async {
        let current = db
            .get_thread(id)
            .await
            .map_err(|error| ThreadStoreError::Internal {
                message: error.to_string(),
            })?;
        let Some(current) = current else {
            // A full row rebuild needs file-version reconciliation and rollout
            // timestamps. It also retains the archived state on resume.
            let archived =
                super::rollout_path::rollout_path_is_archived(store.config.codex_home.as_path(), path);
            if !codex_rollout::state_integration::reconcile_rollout(db, path, Some(archived)).await {
                return Err(thread_store_io_error(std::io::Error::other(
                    "resume metadata reconciliation remains deferred",
                )));
            }
            return Ok::<_, ThreadStoreError>(());
        };
        if current.first_user_message.is_some()
            && current
                .preview
                .as_ref()
                .is_some_and(|text| !text.is_empty())
        {
            return Ok(());
        }
        // Only the writer opener's verified, lease-held observation can
        // stand in for the canonical read, never the caller's cached history.
        let loaded;
        let history = if let Some(history) = writer_history {
            history
        } else {
            let (items, actual, _) = RolloutRecorder::load_rollout_items(path)
                .await
                .map_err(thread_store_io_error)?;
            if actual != Some(id) {
                return Err(thread_store_io_error(std::io::Error::other(
                    "resume metadata identity mismatch",
                )));
            }
            loaded = items;
            &loaded
        };
        let Some(builder) = codex_rollout::builder_from_items(history, path) else {
            return Ok(());
        };
        if builder.id != id {
            return Err(thread_store_io_error(std::io::Error::other(
                "resume metadata identity mismatch",
            )));
        }
        let mut facts = builder.build();
        codex_state::apply_rollout_items(&mut facts, history);
        db.patch_existing_thread_metadata(id, |row| {
            if row.first_user_message.is_none() {
                row.first_user_message = facts.first_user_message;
            }
            if row
                .preview
                .as_ref()
                .is_none_or(std::string::String::is_empty)
            {
                row.preview = facts.preview;
            }
        })
        .await
        .map_err(|error| ThreadStoreError::Internal {
            message: error.to_string(),
        })?;
        Ok(())
    }
    .await;
    if let Err(error) = result {
        warn!(%id, %error, "resume discovery repair deferred");
    }
}

pub(super) async fn append_persisted_items_ordered(
    store: &LocalThreadStore,
    thread_id: ThreadId,
    expected: &RolloutRecorder,
    items: Vec<RolloutItem>,
) -> ThreadStoreResult<Vec<RolloutItem>> {
    append_persisted_items_ordered_with_origins(
        store, thread_id, expected, items, &codex_rollout::DiagnosticOriginSource::Unknown,
    ).await
}

pub(super) async fn append_persisted_items_ordered_with_origins(
    store: &LocalThreadStore,
    thread_id: ThreadId,
    expected: &RolloutRecorder,
    items: Vec<RolloutItem>,
    origins: &codex_rollout::DiagnosticOriginSource,
) -> ThreadStoreResult<Vec<RolloutItem>> {
    if items.is_empty() {
        return Ok(items);
    }
    let _order = store.lock_rollout_publication(thread_id).await;
    let recorder = recorder_before_rollout_write(store, thread_id, Some(expected)).await?;
    recorder
        .record_owned_canonical_items_ordered(items, origins)
        .await
        .map_err(thread_store_io_error)
}

/// Called only while the local publication order is held. The flag avoids
/// a SQLite read per ordinary append when no Git commit could be pending.
async fn current_recorder_and_git_fence(
    store: &LocalThreadStore,
    thread_id: ThreadId,
) -> ThreadStoreResult<(RolloutRecorder, bool)> {
    let entries = store.live_recorders.lock().await;
    let entry = entries
        .get(&thread_id)
        .ok_or(ThreadStoreError::ThreadNotFound { thread_id })?;
    Ok((entry.recorder.clone(), entry.git_compatibility_needs_check))
}

pub(super) async fn recorder_before_rollout_write(
    store: &LocalThreadStore,
    thread_id: ThreadId,
    expected: Option<&RolloutRecorder>,
) -> ThreadStoreResult<RolloutRecorder> {
    let (recorder, needs_check) = current_recorder_and_git_fence(store, thread_id).await?;
    if expected.is_some_and(|expected| !recorder.same_writer(expected)) {
        return Err(ThreadStoreError::Conflict {
            message: format!("the rollout writer for thread {thread_id} changed during admission"),
        });
    }
    if needs_check {
        let _lease = recorder.writer_lease().ok_or_else(|| ThreadStoreError::Conflict {
            message: format!("thread {thread_id} no longer owns the current rollout writer"),
        })?;
        let Some(state_db) = store.state_db.as_ref() else {
            return Err(ThreadStoreError::Internal {
                message: format!("missing SQLite handle for Git compatibility fence on thread {thread_id}"),
            });
        };
        recover_git_compatibility_before_write(store, state_db, thread_id, recorder.rollout_path())
            .await?;
    }
    Ok(recorder)
}

pub(super) async fn persist_thread(
    store: &LocalThreadStore,
    thread_id: ThreadId,
    expected: &RolloutRecorder,
) -> ThreadStoreResult<()> {
    let _order = store.lock_rollout_publication(thread_id).await;
    let recorder = recorder_before_rollout_write(store, thread_id, Some(expected)).await?;
    persist_recorder(store, thread_id, &recorder).await
}

/// The metadata owner already holds publication order. A later metadata
/// patch may commit independently without flushing across an earlier fence.
pub(super) async fn persist_thread_for_metadata(
    store: &LocalThreadStore,
    thread_id: ThreadId,
) -> ThreadStoreResult<()> {
    let (recorder, needs_check) = current_recorder_and_git_fence(store, thread_id).await?;
    if needs_check {
        return Ok(());
    }
    persist_recorder(store, thread_id, &recorder).await
}

pub(super) async fn persist_recorder(
    store: &LocalThreadStore,
    thread_id: ThreadId,
    recorder: &RolloutRecorder,
) -> ThreadStoreResult<()> {
    cover_first_publication(store, thread_id, recorder).await?;
    recorder.persist().await.map_err(thread_store_io_error)?;
    sync_materialized_rollout_path(store, thread_id, recorder).await
}

/// The barrier that creates a deferred rollout publishes a file that has no
/// indexed row. A live-thread owner commits its own witness before that; a
/// direct store caller has none, so commit one here, before any byte exists.
async fn cover_first_publication(
    store: &LocalThreadStore,
    thread_id: ThreadId,
    recorder: &RolloutRecorder,
) -> ThreadStoreResult<()> {
    let Some(state_db) = store.state_db.as_ref() else {
        return Ok(());
    };
    if codex_rollout::existing_rollout_path(recorder.rollout_path()).await.is_some() {
        return Ok(());
    }
    let witnessed = state_db
        .has_rollout_publication(thread_id)
        .await
        .map_err(|error| publication_error(thread_id, error))?;
    if !witnessed {
        state_db
            .begin_rollout_publication(thread_id, recorder.rollout_path())
            .await
            .map_err(|error| publication_error(thread_id, error))?;
    }
    Ok(())
}

fn publication_error(thread_id: ThreadId, error: impl std::fmt::Display) -> ThreadStoreError {
    ThreadStoreError::Internal {
        message: format!("rollout publication witness for {thread_id}: {error}"),
    }
}

/// Commit the witness before the rollout of this live thread can run ahead of its
/// indexed row. The caller owns the returned epoch; `None` means no index exists.
pub(super) async fn begin_rollout_publication(
    store: &LocalThreadStore,
    thread_id: ThreadId,
) -> ThreadStoreResult<Option<i64>> {
    let Some(state_db) = store.state_db.as_ref() else {
        return Ok(None);
    };
    let path = rollout_path(store, thread_id).await?;
    state_db
        .begin_rollout_publication(thread_id, &path)
        .await
        .map(Some)
        .map_err(|error| publication_error(thread_id, error))
}

/// Retire exactly the epoch the caller settled; a newer epoch stays untouched.
pub(super) async fn settle_rollout_publication(
    store: &LocalThreadStore,
    thread_id: ThreadId,
    generation: i64,
) -> ThreadStoreResult<()> {
    let Some(state_db) = store.state_db.as_ref() else {
        return Ok(());
    };
    state_db
        .finish_rollout_publication(thread_id, generation)
        .await
        .map_err(|error| publication_error(thread_id, error))
}

pub(super) async fn flush_thread(
    store: &LocalThreadStore,
    thread_id: ThreadId,
    expected: &RolloutRecorder,
    durable: bool,
) -> ThreadStoreResult<()> {
    let _order = store.lock_rollout_publication(thread_id).await;
    let recorder = recorder_before_rollout_write(store, thread_id, Some(expected)).await?;
    if durable {
        recorder.flush_durable().await
    } else {
        recorder.flush().await
    }
    .map_err(thread_store_io_error)?;
    sync_materialized_rollout_path(store, thread_id, &recorder).await
}

pub(super) async fn shutdown_thread(
    store: &LocalThreadStore,
    thread_id: ThreadId,
    expected: Option<RolloutRecorder>,
) -> ThreadStoreResult<()> {
    let store = store.clone();
    tokio::spawn(async move { shutdown_thread_owned(&store, thread_id, expected.as_ref()).await })
        .await
        .map_err(|error| ThreadStoreError::Internal {
            message: error.to_string(),
        })?
}

async fn shutdown_thread_owned(
    store: &LocalThreadStore,
    thread_id: ThreadId,
    expected: Option<&RolloutRecorder>,
) -> ThreadStoreResult<()> {
    let _order = store.lock_rollout_publication(thread_id).await;
    let recorder = recorder_before_rollout_write(store, thread_id, expected).await?;
    let rollout_path = recorder.rollout_path().to_path_buf();
    recorder.shutdown().await.map_err(thread_store_io_error)?;
    sync_materialized_rollout_path(store, thread_id, &recorder).await?;
    if let Some(metrics) = codex_otel::global()
        && let Ok(metadata) = tokio::fs::metadata(rollout_path).await
    {
        let size_bytes = i64::try_from(metadata.len()).unwrap_or(i64::MAX);
        let _ = metrics.histogram(ROLLOUT_SIZE_BYTES_METRIC, size_bytes, &[]);
    }
    remove_current_recorder(store, thread_id, &recorder).await;
    Ok(())
}

async fn discard_and_retire(
    store: &LocalThreadStore,
    thread_id: ThreadId,
    recorder: &RolloutRecorder,
) -> ThreadStoreResult<()> {
    let result = recorder.discard_owned().await;
    if result.is_ok() || recorder.wait_for_writer_retirement().await {
        remove_current_recorder(store, thread_id, recorder).await;
    }
    // Retiring an already failed writer does not turn the failure into success.
    result.map_err(thread_store_io_error)
}

pub(super) async fn discard_thread(
    store: &LocalThreadStore,
    thread_id: ThreadId,
) -> ThreadStoreResult<()> {
    let store = store.clone();
    let completion = tokio::spawn(async move {
        let _order = store.lock_rollout_publication(thread_id).await;
        let recorder = store.live_recorder(thread_id).await?;
        discard_and_retire(&store, thread_id, &recorder).await
    });
    // Timing out only the observer keeps eventual terminal/map settlement owned.
    tokio::time::timeout(std::time::Duration::from_secs(30), completion)
        .await
        .map_err(|_| ThreadStoreError::Internal {
            message: "timed out waiting for rollout discard settlement".into(),
        })?
        .map_err(|error| ThreadStoreError::Internal {
            message: error.to_string(),
        })?
}

pub(super) async fn rollout_path(
    store: &LocalThreadStore,
    thread_id: ThreadId,
) -> ThreadStoreResult<PathBuf> {
    Ok(store
        .live_recorders
        .lock()
        .await
        .get(&thread_id)
        .ok_or(ThreadStoreError::ThreadNotFound { thread_id })?
        .recorder
        .rollout_path()
        .to_path_buf())
}

pub(super) async fn sync_materialized_rollout_path(
    store: &LocalThreadStore,
    thread_id: ThreadId,
    recorder: &RolloutRecorder,
) -> ThreadStoreResult<()> {
    // Publication order already binds the caller to this writer generation.
    let rollout_path = recorder.rollout_path();
    // Preserve the first maintenance trigger, which used to require a
    // materialized rollout. After it, only a path mismatch can require repair.
    let first_observation = store.deletion_recovery.get().is_none();
    if first_observation && codex_rollout::existing_rollout_path(rollout_path).await.is_none() {
        return Ok(());
    }
    let Some(state_db) = store.state_db().await else {
        return Ok(());
    };
    let result: ThreadStoreResult<()> = async {
        // Read repair and other processes can change the row independently of
        // this recorder's lifetime; do not memoize the DB comparison.
        let matches = state_db.thread_rollout_path_matches(thread_id, rollout_path).await;
        if matches.as_ref().is_ok_and(|matches| *matches) {
            return Ok(());
        }
        if !first_observation && codex_rollout::existing_rollout_path(rollout_path).await.is_none() {
            return Ok(());
        }
        matches.map_err(|err| ThreadStoreError::Internal {
            message: format!("failed to update thread metadata for {thread_id}: {err}"),
        })?;
        let updated = state_db
            .patch_existing_thread_metadata(thread_id, |current| {
                if !rollout_path.exists() && !rollout_path.with_extension("jsonl.zst").exists() {
                    return;
                }
                current.rollout_path = rollout_path.to_path_buf();
            })
            .await
            .map_err(|err| ThreadStoreError::Internal {
                message: format!("failed to update thread metadata for {thread_id}: {err}"),
            })?;
        if !updated {
            // The first bytes of a live writer can precede its first metadata
            // barrier, which creates the row. Its witness covers that gap and the
            // maintenance owner settles it; withdrawing coverage would only add a pass.
            if state_db.has_rollout_publication(thread_id).await.unwrap_or(false) {
                return Ok(());
            }
            return Err(ThreadStoreError::Internal {
                message: format!("materialized rollout {thread_id} has no indexed row"),
            });
        }
        Ok(())
    }
    .await;
    if let Err(err) = result {
        warn!("failed to sync materialized rollout path for thread {thread_id}: {err}");
        if let Err(error) = state_db.invalidate_thread_index().await {
            warn!(%thread_id, %error, "failed to withdraw coverage after rollout publication");
        }
        return Err(err);
    }
    Ok(())
}
