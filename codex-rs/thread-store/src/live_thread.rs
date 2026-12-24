mod append;
mod terminal_events;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::AtomicBool;

use codex_protocol::ThreadId;
use codex_protocol::protocol::GitInfo;
use codex_protocol::protocol::RolloutItem;
use codex_rollout::RolloutPersistenceTelemetry;
use tokio::sync::Mutex;
use tracing::warn;

use crate::CreateThreadParams;
use crate::LoadThreadHistoryParams;
use crate::LocalThreadStore;
use crate::ReadThreadParams;
use crate::ResumeThreadParams;
use crate::StoredThread;
use crate::StoredThreadHistory;
use crate::ThreadMetadataPatch;
use crate::ThreadStore;
use crate::ThreadStoreError;
use crate::ThreadStoreResult;
use crate::UpdateThreadMetadataParams;
use crate::thread_metadata_sync::PendingThreadMetadataPatch;
use crate::thread_metadata_sync::ThreadMetadataSync;

use terminal_events::TerminalEventData;
use terminal_events::TerminalEventIndex;

/// Handle for an active thread's persistence lifecycle.
///
/// `LiveThread` keeps lifecycle decisions with the caller while delegating storage details to
/// [`LocalThreadStore`], which owns canonical rollout and writer custody.
#[derive(Clone)]
pub struct LiveThread {
    thread_id: ThreadId,
    thread_store: Arc<LocalThreadStore>,
    creation_git_info: Option<Arc<GitInfo>>,
    metadata_sync: Arc<Mutex<ThreadMetadataSync>>,
    writer_retired: Arc<std::sync::atomic::AtomicBool>,
    // Shared by all clones. Only a fresh resume may reconcile an uncertain
    // replacement against the canonical prefix, never a later flush alone.
    compaction_uncertain: Arc<AtomicBool>,
    terminal_events: Arc<StdMutex<TerminalEventIndex>>,
    persistence_telemetry: RolloutPersistenceTelemetry,
}

/// Owns a live thread while session initialization is still fallible.
///
/// If initialization returns early after persistence has been opened, dropping this guard schedules
/// best-effort cleanup on the current Tokio runtime to discard
/// the live writer without forcing lazy in-memory state to become durable. Call [`commit`] once the
/// session owns the live thread for normal operation.
pub struct LiveThreadInitGuard {
    live_thread: Option<LiveThread>,
}

impl LiveThreadInitGuard {
    pub fn new(live_thread: LiveThread) -> Self {
        Self {
            live_thread: Some(live_thread),
        }
    }

    pub fn thread(&self) -> &LiveThread {
        self.live_thread
            .as_ref()
            .unwrap_or_else(|| unreachable!("initialization guard no longer owns a live thread"))
    }

    pub fn commit(&mut self) {
        self.live_thread = None;
    }

    pub async fn discard(&mut self) {
        let Some(live_thread) = self.live_thread.as_ref() else {
            return;
        };
        if let Err(err) = live_thread.discard().await {
            warn!("failed to discard thread persistence for failed session init: {err}");
        }
        self.commit();
    }
}

impl Drop for LiveThreadInitGuard {
    fn drop(&mut self) {
        let Some(live_thread) = self.live_thread.take() else {
            return;
        };
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            warn!("failed to discard thread persistence for failed session init: no Tokio runtime");
            return;
        };
        handle.spawn(async move {
            if let Err(err) = live_thread.discard().await {
                warn!("failed to discard thread persistence for failed session init: {err}");
            }
        });
    }
}

impl LiveThread {
    /// Creation-time fallback for live projections before the thread is materialized.
    /// Resumed threads use stored metadata, including any explicit clears.
    pub fn creation_git_info(&self) -> Option<&GitInfo> {
        self.creation_git_info.as_deref()
    }

    pub async fn create(
        thread_store: Arc<LocalThreadStore>,
        params: CreateThreadParams,
    ) -> ThreadStoreResult<Self> {
        Self::await_open(tokio::spawn(async move {
            let thread = Self::create_owned(thread_store, params).await?;
            Ok((LiveThreadInitGuard::new(thread.clone()), thread))
        })).await
    }

    async fn create_owned(
        thread_store: Arc<LocalThreadStore>,
        params: CreateThreadParams,
    ) -> ThreadStoreResult<Self> {
        let thread_id = params.thread_id;
        let repository_context =
            ThreadMetadataSync::collect_repository_context_for_create(&params).await;
        let git_info = repository_context
            .as_ref()
            .map(ThreadMetadataSync::git_info_from_repository_context);
        let metadata_sync = ThreadMetadataSync::for_create_with_git_info(&params, git_info.clone());
        thread_store
            .create_thread_with_repository_context(params, repository_context)
            .await?;
        Ok(Self {
            thread_id,
            thread_store,
            creation_git_info: git_info.map(Arc::new),
            metadata_sync: Arc::new(Mutex::new(metadata_sync)),
            writer_retired: Default::default(),
            compaction_uncertain: Default::default(),
            terminal_events: Arc::new(StdMutex::new(TerminalEventIndex::new(
                TerminalEventData::trusted_empty(),
            ))),
            persistence_telemetry: RolloutPersistenceTelemetry::new(thread_id),
        })
    }

    /// Open writer custody and return the same startup history used by the live reducers.
    pub async fn resume_with_history(
        thread_store: Arc<LocalThreadStore>,
        params: ResumeThreadParams,
    ) -> ThreadStoreResult<(Self, Arc<Vec<RolloutItem>>)> {
        let (mut guard, thread, history) = tokio::spawn(async move {
            Self::resume_owned(thread_store, params).await
        })
        .await
        .map_err(|error| ThreadStoreError::Internal {
            message: format!("live thread open owner failed: {error}"),
        })??;
        guard.commit();
        Ok((thread, history))
    }

    async fn await_open(
        open: tokio::task::JoinHandle<ThreadStoreResult<(LiveThreadInitGuard, Self)>>,
    ) -> ThreadStoreResult<Self> {
        // A dropped join handle detaches an accepted open. Its result carries
        // cleanup ownership until the caller synchronously receives the handle.
        let (mut guard, thread) = open.await.map_err(|error| ThreadStoreError::Internal {
            message: format!("live thread open owner failed: {error}"),
        })??;
        guard.commit();
        Ok(thread)
    }

    async fn resume_owned(
        thread_store: Arc<LocalThreadStore>,
        params: ResumeThreadParams,
    ) -> ThreadStoreResult<(LiveThreadInitGuard, Self, Arc<Vec<RolloutItem>>)> {
        let thread_id = params.thread_id;
        let metadata_sync = ThreadMetadataSync::for_resume(&params);
        let opened_history = thread_store.resume_thread_with_history(params).await?;
        let live_thread = Self {
            thread_id,
            thread_store,
            creation_git_info: None,
            metadata_sync: Arc::new(Mutex::new(metadata_sync)),
            writer_retired: Default::default(),
            compaction_uncertain: Default::default(),
            terminal_events: Arc::new(StdMutex::new(TerminalEventIndex::new(
                TerminalEventData::trusted_empty(),
            ))),
            persistence_telemetry: RolloutPersistenceTelemetry::new(thread_id),
        };
        let init_guard = LiveThreadInitGuard::new(live_thread.clone());
        let history = opened_history.ok_or_else(|| ThreadStoreError::Internal {
            message: format!("local resume did not return writer-owned history for {thread_id}"),
        })?;
        live_thread.metadata_sync.lock().await.record_resume_history(&history);
        let data = TerminalEventData::from_items(&history);
        let previous = live_thread
            .terminal_events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .data
            .replace(data);
        drop(previous);
        Ok((init_guard, live_thread, history))
    }

    /// Keep a new thread lazy until its first real write. Forks and resumes
    /// instead own their reconstructed settings and never call this method.
    pub async fn defer_creation_settings(&self, event: codex_protocol::protocol::ThreadSettingsAppliedEvent) {
        self.metadata_sync.lock().await.defer_creation_settings(event);
    }

    pub async fn history_changed_since_open(&self) -> bool {
        self.metadata_sync.lock().await.history_changed_since_open
    }

    async fn queue_creation_settings(&self, sync: &mut ThreadMetadataSync) -> ThreadStoreResult<()> {
        if sync.creation_settings.is_none() {
            return Ok(());
        }
        // Resolve a cancelled previous append before deciding whether another
        // snapshot is needed. Recovery observes any already accepted settings.
        self.recover_uncertain_metadata(sync).await?;
        let Some(settings) = sync.creation_settings.as_deref() else {
            return Ok(());
        };
        if sync.publication.is_none() {
            sync.publication = self.thread_store.begin_rollout_publication(self.thread_id).await?;
        }
        sync.history_observation_uncertain = true;
        sync.append_ordering_uncertain = true;
        self.thread_store
            .append_persisted_items_ordered_with_origins(
                self.thread_id,
                std::slice::from_ref(settings),
                codex_rollout::DiagnosticOriginSource::Fresh(self.thread_id),
            )
            .await?;
        sync.append_ordering_uncertain = false;
        sync.history_observation_uncertain = false;
        if let Some(settings) = sync.creation_settings.take() {
            sync.observe_appended_items(
                std::slice::from_ref(settings.as_ref()),
                crate::types::ThreadGitInfoOrigin::LiveObservation,
            );
        }
        Ok(())
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Serializes canonical history, metadata commits and recovery across asynchronous store operations"
    )]
    pub async fn persist(&self) -> ThreadStoreResult<()> {
        let mut metadata_sync = self.metadata_sync.lock().await;
        self.queue_creation_settings(&mut metadata_sync).await?;
        // Persisting a created thread publishes its header before any row exists.
        if metadata_sync.publication.is_none() && metadata_sync.may_publish_header() {
            metadata_sync.publication = self
                .thread_store
                .begin_rollout_publication(self.thread_id)
                .await?;
        }
        self.thread_store.persist_thread(self.thread_id).await?;
        self.settle_uncertain_history_after_barrier(&mut metadata_sync)
            .await?;
        let update = metadata_sync.take_due_pending_update();
        self.apply_pending_metadata_update(&mut metadata_sync, update)
            .await
    }

    pub async fn flush(&self) -> ThreadStoreResult<()> {
        self.flush_with_metadata_result().await?
    }

    /// An outer success confirms the store flushed the canonical history. An inner
    /// error is from metadata settlement after that barrier: retry settlement with
    /// a later barrier, not by appending the same items again.
    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Serializes canonical history, metadata commits and recovery across asynchronous store operations"
    )]
    pub async fn flush_with_metadata_result(&self) -> ThreadStoreResult<ThreadStoreResult<()>> {
        let mut metadata_sync = self.metadata_sync.lock().await;
        self.thread_store.flush_thread(self.thread_id).await?;
        Ok(self.settle_due_metadata_after_barrier(&mut metadata_sync).await)
    }

    /// [`Self::flush`] with the store's stable-storage barrier, for terminal checkpoints.
    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Serializes canonical history, metadata commits and recovery across asynchronous store operations"
    )]
    pub async fn flush_durable(&self) -> ThreadStoreResult<()> {
        let mut metadata_sync = self.metadata_sync.lock().await;
        self.thread_store
            .flush_thread_durable(self.thread_id)
            .await?;
        self.settle_due_metadata_after_barrier(&mut metadata_sync).await
    }

    async fn settle_due_metadata_after_barrier(
        &self,
        sync: &mut ThreadMetadataSync,
    ) -> ThreadStoreResult<()> {
        self.settle_uncertain_history_after_barrier(sync).await?;
        let update = sync.take_due_pending_update_for_existing_history();
        self.apply_pending_metadata_update(sync, update).await
    }

    pub async fn shutdown(&self) -> ThreadStoreResult<()> {
        let thread = self.clone();
        // Keep phase publication with the accepted retirement, even when its
        // observer is cancelled between writer exit and metadata settlement.
        tokio::spawn(async move { thread.shutdown_owned().await }).await
            .map_err(|error| crate::ThreadStoreError::Internal { message: error.to_string() })?
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Serializes canonical history, metadata commits and recovery across asynchronous store operations"
    )]
    async fn shutdown_owned(&self) -> ThreadStoreResult<()> {
        let mut metadata_sync = self.metadata_sync.lock().await;
        let recovery = self.recover_uncertain_metadata(&mut metadata_sync).await;
        let retirement = if self.writer_retired.load(std::sync::atomic::Ordering::Acquire) {
            Ok(())
        } else {
            let result = self.thread_store.shutdown_thread(self.thread_id).await;
            if result.is_ok() {
                self.writer_retired.store(true, std::sync::atomic::Ordering::Release);
                metadata_sync.append_ordering_uncertain = false;
            }
            result
        };
        if let Err(error) = recovery {
            if let Err(retirement_error) = retirement {
                warn!(
                    thread_id = %self.thread_id,
                    %retirement_error,
                    "writer retirement also failed during metadata recovery"
                );
            }
            return Err(error);
        }
        retirement?;
        let update = metadata_sync.take_pending_update_for_existing_history();
        self.apply_pending_metadata_update(&mut metadata_sync, update).await?;
        if metadata_sync.take_pending_update_for_existing_history().is_some() {
            return Err(ThreadStoreError::Conflict {
                message: format!("thread {} history is retired but final metadata is still pending; retry shutdown", self.thread_id),
            });
        }
        Ok(())
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Serializes canonical history, metadata commits and recovery across asynchronous store operations"
    )]
    pub async fn discard(&self) -> ThreadStoreResult<()> {
        let _metadata_sync = self.metadata_sync.lock().await;
        self.thread_store.discard_thread(self.thread_id).await
    }

    pub async fn load_history(
        &self,
        include_archived: bool,
    ) -> ThreadStoreResult<StoredThreadHistory> {
        ThreadStore::load_history(
            self.thread_store.as_ref(),
            LoadThreadHistoryParams {
                thread_id: self.thread_id,
                include_archived,
            },
        )
        .await
    }

    pub async fn read_thread(
        &self,
        include_archived: bool,
        include_history: bool,
    ) -> ThreadStoreResult<StoredThread> {
        self.thread_store
            .read_thread(ReadThreadParams {
                thread_id: self.thread_id,
                include_archived,
                include_history,
            })
            .await
    }

    pub async fn update_metadata(
        &self,
        patch: ThreadMetadataPatch,
        include_archived: bool,
    ) -> ThreadStoreResult<StoredThread> {
        // Waiting for admission stays cancellable. Once admitted, the store mutation and
        // live observation must share an owner: local compatibility finalizers can still
        // be pending after SQLite commits, even if the caller stops waiting.
        let mut metadata_sync = Arc::clone(&self.metadata_sync).lock_owned().await;
        let live_thread = self.clone();
        let thread_id = self.thread_id;
        tokio::spawn(async move {
            let result: ThreadStoreResult<_> = async {
                live_thread
                    .recover_uncertain_metadata(&mut metadata_sync)
                    .await?;
                if metadata_sync.creation_settings.is_some()
                    && (patch.name.is_some() || patch.git_info.is_some())
                {
                    live_thread.queue_creation_settings(&mut metadata_sync).await?;
                    live_thread.thread_store.persist_thread(thread_id).await?;
                }
                let update = metadata_sync.take_pending_update();
                live_thread
                    .apply_pending_metadata_update(&mut metadata_sync, update)
                    .await
                    .map_err(|err| match err {
                        // This intent belongs to observed history, not the requested patch.
                        // Do not tell callers their patch committed before it was submitted.
                        err @ ThreadStoreError::GitCompatibilityPending { .. } => {
                            ThreadStoreError::Conflict {
                                message: format!(
                                    "requested metadata update not submitted: {err}"
                                ),
                            }
                        }
                        err => err,
                    })?;
                let explicit_patch = patch.clone();
                let result = live_thread
                    .thread_store
                    .update_thread_metadata(UpdateThreadMetadataParams {
                        thread_id,
                        patch,
                        include_archived,
                    })
                    .await;
                if matches!(
                    &result,
                    Ok(_) | Err(ThreadStoreError::GitCompatibilityPending { .. })
                ) {
                    metadata_sync.record_explicit_update(explicit_patch);
                }
                result
            }
            .await;
            if let Err(error) = &result {
                warn!(%thread_id, %error, "live metadata update did not settle successfully");
            }
            result
        })
        .await
        .map_err(|error| crate::ThreadStoreError::Internal {
            message: format!("live metadata update owner failed for {thread_id}: {error}"),
        })?
    }

    /// Returns the live local rollout path for file-backed callers.
    pub async fn local_rollout_path(&self) -> ThreadStoreResult<PathBuf> {
        self.thread_store.live_rollout_path(self.thread_id).await
    }

    async fn recover_uncertain_metadata(&self, sync: &mut ThreadMetadataSync) -> ThreadStoreResult<()> {
        if !sync.history_observation_uncertain {
            return Ok(());
        }
        if !self.writer_retired.load(std::sync::atomic::Ordering::Acquire) {
            self.thread_store.flush_thread(self.thread_id).await?;
        }
        self.settle_uncertain_history_after_barrier(sync).await
    }

    async fn settle_uncertain_history_after_barrier(
        &self,
        sync: &mut ThreadMetadataSync,
    ) -> ThreadStoreResult<()> {
        self.recover_uncertain_history_after_barrier(
            sync,
            /*include_archived*/ true,
            /*require_history*/ false,
        )
        .await
        .map(drop)
    }

    // Called by the canonical append owner only after the store made the
    // accepted prefix readable. Recover both projections from the same read;
    // never replay the ambiguous batch or issue a second writer barrier here.
    async fn recover_uncertain_history_after_barrier(
        &self,
        sync: &mut ThreadMetadataSync,
        include_archived: bool,
        require_history: bool,
    ) -> ThreadStoreResult<Option<StoredThreadHistory>> {
        sync.append_ordering_uncertain = false;
        if !sync.history_observation_uncertain && !require_history {
            return Ok(None);
        }

        let history = match self.load_history(include_archived).await {
            Ok(history) => history,
            // A flush with no accepted items can leave a lazy rollout without
            // a file. Preserve metadata deferral, but don't publish a terminal
            // result without the authoritative history.
            Err(ThreadStoreError::RolloutNotMaterialized { path, .. })
                if !require_history && matches!(tokio::fs::try_exists(&path).await, Ok(false)) =>
            {
                sync.clear_live_git_attempts();
                sync.history_observation_uncertain = false;
                return Ok(None);
            }
            Err(error) => return Err(error),
        };

        if sync.history_observation_uncertain {
            sync.observe_recovered_history(&history.items);
        }
        self.recover_terminal_index(&history.items);
        sync.history_observation_uncertain = false;
        Ok(Some(history))
    }

    async fn apply_pending_metadata_update(
        &self,
        metadata_sync: &mut ThreadMetadataSync,
        update: Option<PendingThreadMetadataPatch>,
    ) -> ThreadStoreResult<()> {
        if let Some(PendingThreadMetadataPatch { patch, receipt }) = update {
            let applied = self
                .thread_store
                .update_thread_metadata_applied(UpdateThreadMetadataParams {
                    thread_id: self.thread_id,
                    patch,
                    include_archived: true,
                })
                .await;
            if matches!(
                &applied,
                Ok(true) | Err(ThreadStoreError::GitCompatibilityPending { .. })
            ) {
                // Once SQLite commits, the store owns recovery; never replay this patch.
                metadata_sync.mark_pending_update_applied(receipt);
            }
            applied?;
        }
        self.settle_rollout_publication(metadata_sync).await;
        Ok(())
    }

    /// Every barrier ends here. Retire this owner's witness once the index covers
    /// all that it published; a failure only leaves it for the maintenance owner.
    async fn settle_rollout_publication(&self, metadata_sync: &mut ThreadMetadataSync) {
        let Some(generation) = metadata_sync.publication else {
            return;
        };
        if !metadata_sync.index_settled() {
            return;
        }
        match self
            .thread_store
            .settle_rollout_publication(self.thread_id, generation)
            .await
        {
            Ok(()) => metadata_sync.publication = None,
            Err(error) => warn!(
                thread_id = %self.thread_id,
                %error,
                "rollout publication witness remains pending"
            ),
        }
    }
}

