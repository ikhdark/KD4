//! Owns opening a live recorder for a new or resumed thread.

use std::sync::Arc;

use codex_git_utils::RepositoryContext;
use codex_protocol::ThreadId;
use codex_protocol::protocol::RolloutItem;
use codex_rollout::RolloutConfig;
use codex_rollout::RolloutRecorder;
use tracing::Instrument;
use tracing::debug_span;
use tracing::warn;

use crate::CreateThreadParams;
use crate::ReadThreadParams;
use crate::ResumeThreadParams;
use crate::ThreadStoreError;
use crate::ThreadStoreResult;
use crate::error::thread_store_io_error;
use super::discard_and_retire;
use super::resume_row_repair::repair_resume_discovery_metadata;
use super::super::LocalThreadStore;
use super::super::create_thread;
use super::super::git_compatibility::recover_git_compatibility_before_write;

pub(in crate::local) struct StartedRecorder {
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
            warn!(target: super::LOG_TARGET, %thread_id, "cannot discard unclaimed recorder without a Tokio runtime");
            return;
        };
        runtime.spawn(async move {
            let _order = store.lock_rollout_publication(thread_id).await;
            if let Err(error) = discard_and_retire(&store, thread_id, &recorder).await {
                warn!(target: super::LOG_TARGET, %thread_id, %error, "failed to discard unclaimed recorder initialization");
            }
        });
    }
}

pub(in crate::local) async fn initialize<F, Fut>(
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
                let projection = super::super::projection::projection_entry(&store, thread_id).await;
                let operation = projection.acquire_operation().await?;
                let order = store.lock_rollout_publication(thread_id).await;
                if super::super::projection::existing_entry(&store, thread_id)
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
            super::super::projection::initialize_deferred(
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

pub(in crate::local) async fn create_thread_with_repository_context(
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

pub(in crate::local) async fn resume_thread(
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
        .instrument(debug_span!(target: super::LOG_TARGET, "resume_writer.lease"))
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
            super::super::read_thread::read_thread_by_rollout_path(
                store,
                rollout_path,
                params.include_archived,
                false,
            )
            .await
        } else {
            super::super::read_thread::read_thread(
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
    .instrument(debug_span!(target: super::LOG_TARGET, "resume_writer.authoritative_thread"))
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
        lease,
    )
    .instrument(debug_span!(target: super::LOG_TARGET, "resume_writer.open_and_load"))
    .await
    .map_err(thread_store_io_error)?;
    validate_history(&history)?;
    repair_resume_discovery_metadata(
        store,
        params.thread_id,
        recorder.rollout_path(),
        Some(history.as_slice()),
    )
    .instrument(debug_span!(target: super::LOG_TARGET, "resume_writer.discovery_repair"))
    .await;
    Ok(StartedRecorder {
        recorder,
        history: Some(Arc::new(history)),
    })
}
