use std::collections::HashMap;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::Weak;

use codex_protocol::ThreadId;
use codex_protocol::protocol::DiagnosticOrigins;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::RolloutItem;
use codex_protocol::protocol::ThreadHistoryMode;
use codex_rollout::DiagnosticOriginSource;
use codex_rollout::RolloutPersistenceTelemetry;
use codex_rollout::ensure_rollout_source_integrity;
use codex_rollout::is_persisted_rollout_item_with_activity;
use codex_rollout::is_rollout_activity_event;
use codex_rollout::measure_and_filter_rollout_items_with_activity;
use codex_rollout::persisted_rollout_items_with_activity;
use codex_rollout::should_persist_event_msg;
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
use crate::types::ThreadGitInfoOrigin;

/// Handle for an active thread's persistence lifecycle.
///
/// `LiveThread` keeps lifecycle decisions with the caller while delegating storage details to
/// [`ThreadStore`]. Local stores may use a rollout file internally and remote stores may use a
/// service, but session code should only need this handle for the active thread.
#[derive(Clone)]
pub struct LiveThread {
    thread_id: ThreadId,
    history_mode: ThreadHistoryMode,
    thread_store: Arc<dyn ThreadStore>,
    metadata_sync: Arc<Mutex<ThreadMetadataSync>>,
    writer_retired: Arc<std::sync::atomic::AtomicBool>,
    terminal_events: Arc<StdMutex<TerminalEventIndex>>,
    fork_history: Arc<StdMutex<Weak<StoredThreadHistory>>>,
    persistence_telemetry: RolloutPersistenceTelemetry,
}

struct TerminalEventIndex {
    // The append owner takes the reducer while the pending fence is set.
    data: Option<TerminalEventData>,
    trusted: bool,
    pending_terminal_appends: usize,
    revision: u64,
}

impl TerminalEventIndex {
    fn new(data: TerminalEventData) -> Self {
        Self {
            data: Some(data),
            trusted: true,
            pending_terminal_appends: 0,
            revision: 0,
        }
    }

    fn trusted_data(&self) -> Option<&TerminalEventData> {
        if self.trusted && self.pending_terminal_appends == 0 {
            self.data.as_ref()
        } else {
            None
        }
    }

    // Outer None means the index needs recovery; inner None is a trusted miss.
    fn trusted_event(&self, turn_id: &str) -> Option<ThreadStoreResult<Option<Arc<EventMsg>>>> {
        Some(self.trusted_data()?.terminal_event(turn_id))
    }
}

struct TerminalEventData {
    by_turn_id: HashMap<String, Arc<EventMsg>>,
    input_turn_ids: HashSet<String>,
    current_turn_id: Option<String>,
    seen_input_owners: HashSet<String>,
    fresh_input_owners: HashSet<String>,
    inputs_trusted: bool,
    source_complete: bool,
}

impl TerminalEventData {
    fn trusted_empty() -> Self {
        Self {
            by_turn_id: HashMap::new(),
            input_turn_ids: HashSet::new(),
            current_turn_id: None,
            seen_input_owners: HashSet::new(),
            fresh_input_owners: HashSet::new(),
            inputs_trusted: true,
            source_complete: true,
        }
    }

    fn from_items(items: &[RolloutItem]) -> Self {
        let mut index = Self::trusted_empty();
        index.observe_items(items);
        index
    }

    fn terminal_event(&self, turn_id: &str) -> ThreadStoreResult<Option<Arc<EventMsg>>> {
        if !self.source_complete {
            return Err(ThreadStoreError::Internal {
                message: "rollout history has known reconstruction gaps; terminal custody is unknown".to_string(),
            });
        }
        Ok(self.by_turn_id.get(turn_id).cloned())
    }

    fn observe_items(&mut self, items: &[RolloutItem]) {
        self.source_complete &= ensure_rollout_source_integrity(items).is_ok();
        for item in items {
            let RolloutItem::EventMsg(event) = item else {
                continue;
            };
            match event {
                EventMsg::TurnStarted(event) => {
                    if self.seen_input_owners.insert(event.turn_id.clone()) && !self.inputs_trusted {
                        self.fresh_input_owners.insert(event.turn_id.clone());
                    }
                    self.current_turn_id = Some(event.turn_id.clone());
                }
                EventMsg::TurnComplete(event) | EventMsg::ImportedTurnClosed(event)
                    if self.current_turn_id.as_deref() == Some(event.turn_id.as_str()) =>
                {
                    self.current_turn_id = None;
                }
                EventMsg::TurnAborted(event)
                    if event.turn_id.is_none() || event.turn_id == self.current_turn_id =>
                {
                    self.current_turn_id = None;
                }
                EventMsg::UserMessage(_) => {
                    if let Some(turn_id) = &self.current_turn_id
                        && (self.inputs_trusted || self.fresh_input_owners.contains(turn_id))
                    {
                        self.input_turn_ids.insert(turn_id.clone());
                    }
                }
                EventMsg::ItemCompleted(event)
                    if matches!(&event.item, codex_protocol::items::TurnItem::UserMessage(_)) =>
                {
                    self.seen_input_owners.insert(event.turn_id.clone());
                    if self.inputs_trusted || self.fresh_input_owners.contains(&event.turn_id) {
                        self.input_turn_ids.insert(event.turn_id.clone());
                    }
                }
                EventMsg::ThreadRolledBack(_) => {
                    // A receipt from a removed prefix is not custody evidence.
                    // Leave historical rollback reconstruction to the fallback.
                    self.input_turn_ids.clear();
                    self.fresh_input_owners.clear();
                    self.current_turn_id = None;
                    self.inputs_trusted = false;
                }
                _ => {}
            }
            let Some(turn_id) = terminal_event_turn_id(event) else {
                continue;
            };
            self.seen_input_owners.insert(turn_id.to_string());
            self.by_turn_id
                .entry(turn_id.to_string())
                .or_insert_with(|| Arc::new(event.clone()));
        }
    }
}

struct TerminalAppendGuard {
    index: Arc<StdMutex<TerminalEventIndex>>,
    data: Option<TerminalEventData>,
    active: bool,
}

impl TerminalAppendGuard {
    fn new(index: Arc<StdMutex<TerminalEventIndex>>, items: &[RolloutItem]) -> Self {
        let active = ensure_rollout_source_integrity(items).is_err() || items.iter().any(|item| {
            matches!(item, RolloutItem::EventMsg(event) if terminal_event_turn_id(event).is_some()
                || matches!(event, EventMsg::TurnStarted(_) | EventMsg::UserMessage(_) | EventMsg::ThreadRolledBack(_) | EventMsg::ImportedTurnClosed(_) | EventMsg::TurnAborted(_))
                || matches!(event, EventMsg::ItemCompleted(event) if matches!(&event.item, codex_protocol::items::TurnItem::UserMessage(_))))
        });
        let data = if active {
            let mut terminal_events = index
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            terminal_events.pending_terminal_appends += 1;
            terminal_events.revision = terminal_events.revision.wrapping_add(1);
            terminal_events.data.take()
        } else {
            None
        };
        Self {
            index,
            data,
            active,
        }
    }

    fn commit(mut self, items: &[RolloutItem]) {
        // The caller holds metadata_sync until settlement, so no other append
        // or recovery can modify the reducer while it is detached.
        if let Some(data) = self.data.as_mut() {
            data.observe_items(items);
        }
        self.settle(true);
    }

    fn settle(&mut self, accepted: bool) {
        if !self.active {
            return;
        }
        let displaced = {
            let mut terminal_events = self
                .index
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let displaced = std::mem::replace(&mut terminal_events.data, self.data.take());
            terminal_events.pending_terminal_appends -= 1;
            terminal_events.trusted &= accepted;
            terminal_events.revision = terminal_events.revision.wrapping_add(1);
            displaced
        };
        self.active = false;
        drop(displaced);
    }
}

impl Drop for TerminalAppendGuard {
    fn drop(&mut self) {
        // Cancellation, store errors and unwinding may leave the canonical
        // prefix ambiguous. Restore ownership without restoring trust.
        self.settle(false);
    }
}

fn terminal_event_turn_id(event: &EventMsg) -> Option<&str> {
    match event {
        EventMsg::TurnComplete(event) => Some(event.turn_id.as_str()),
        EventMsg::TurnAborted(event) => event.turn_id.as_deref(),
        _ => None,
    }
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
    pub fn new(live_thread: Option<LiveThread>) -> Self {
        Self { live_thread }
    }

    pub fn as_ref(&self) -> Option<&LiveThread> {
        self.live_thread.as_ref()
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
    pub async fn create(
        thread_store: Arc<dyn ThreadStore>,
        params: CreateThreadParams,
    ) -> ThreadStoreResult<Self> {
        Self::await_open(tokio::spawn(async move {
            let thread = Self::create_owned(thread_store, params).await?;
            Ok((LiveThreadInitGuard::new(Some(thread.clone())), thread))
        })).await
    }

    async fn create_owned(
        thread_store: Arc<dyn ThreadStore>,
        params: CreateThreadParams,
    ) -> ThreadStoreResult<Self> {
        let thread_id = params.thread_id;
        let history_mode = params.history_mode;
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
            history_mode,
            thread_store,
            metadata_sync: Arc::new(Mutex::new(metadata_sync)),
            writer_retired: Default::default(),
            terminal_events: Arc::new(StdMutex::new(TerminalEventIndex::new(
                TerminalEventData::trusted_empty(),
            ))),
            fork_history: Arc::default(),
            persistence_telemetry: RolloutPersistenceTelemetry::new(thread_id),
        })
    }

    pub async fn resume(
        thread_store: Arc<dyn ThreadStore>,
        history_mode: ThreadHistoryMode,
        params: ResumeThreadParams,
    ) -> ThreadStoreResult<Self> {
        Self::resume_with_history(thread_store, history_mode, params)
            .await
            .map(|(thread, _)| thread)
    }

    /// Open writer custody and return the same startup history used by the live reducers.
    pub async fn resume_with_history(
        thread_store: Arc<dyn ThreadStore>,
        history_mode: ThreadHistoryMode,
        params: ResumeThreadParams,
    ) -> ThreadStoreResult<(Self, Arc<Vec<RolloutItem>>)> {
        let (mut guard, thread, history) = tokio::spawn(async move {
            Self::resume_owned(thread_store, history_mode, params).await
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
        thread_store: Arc<dyn ThreadStore>,
        history_mode: ThreadHistoryMode,
        params: ResumeThreadParams,
    ) -> ThreadStoreResult<(LiveThreadInitGuard, Self, Arc<Vec<RolloutItem>>)> {
        let thread_id = params.thread_id;
        let include_archived = params.include_archived;
        let metadata_sync = ThreadMetadataSync::for_resume(&params);
        let opened_history = if let Some(local_store) = thread_store.as_any().downcast_ref::<LocalThreadStore>() {
            local_store.resume_thread_with_history(params).await?
        } else {
            thread_store.resume_thread(params).await?;
            None
        };
        let live_thread = Self {
            thread_id,
            history_mode,
            thread_store,
            metadata_sync: Arc::new(Mutex::new(metadata_sync)),
            writer_retired: Default::default(),
            terminal_events: Arc::new(StdMutex::new(TerminalEventIndex::new(
                TerminalEventData::trusted_empty(),
            ))),
            fork_history: Arc::default(),
            persistence_telemetry: RolloutPersistenceTelemetry::new(thread_id),
        };
        let mut init_guard = LiveThreadInitGuard::new(Some(live_thread.clone()));
        let history = if let Some(history) = opened_history {
            history
        } else {
            // Stores without an open-time snapshot must observe history after
            // acquiring writer custody, even if the caller supplied a hint.
            match live_thread.load_history(include_archived).await {
                Ok(history) => history.items.into(),
                Err(err) => {
                    init_guard.discard().await;
                    return Err(err);
                }
            }
        };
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

    #[tracing::instrument(
        level = "trace",
        skip_all,
        fields(item_count = raw_items.len())
    )]
    /// Append history and apply its metadata. A metadata failure can occur after history
    /// was accepted; retry pending metadata with a barrier instead of replaying the batch.
    pub async fn append_items(&self, raw_items: &[RolloutItem]) -> ThreadStoreResult<()> {
        self.append_items_with_durability(raw_items, true, false, None)
            .await
    }

    /// Queue items in canonical order and defer rollout plus metadata durability to the next
    /// persist/flush/shutdown barrier.
    pub async fn append_items_ordered(&self, raw_items: &[RolloutItem]) -> ThreadStoreResult<()> {
        self.append_items_with_durability(raw_items, false, false, None)
            .await
    }

    /// Copy inherited history through the same append owner. An empty sidecar
    /// still denotes a copy: historical diagnostics of unknown origin stay unknown.
    pub async fn append_copied_items_ordered(
        &self,
        raw_items: &[RolloutItem],
        diagnostic_origins: DiagnosticOrigins,
    ) -> ThreadStoreResult<()> {
        self.append_items_with_durability(
            raw_items,
            false,
            false,
            Some(DiagnosticOriginSource::Copied(diagnostic_origins)),
        )
        .await
    }

    /// Append one diagnostic without losing its original event timestamp and dispatch ID.
    pub async fn append_diagnostic_event_ordered(
        &self,
        event: &EventMsg,
        origin: codex_protocol::protocol::DiagnosticOrigin,
    ) -> ThreadStoreResult<()> {
        self.append_items_with_durability(
            &[RolloutItem::EventMsg(event.clone())],
            false,
            false,
            Some(DiagnosticOriginSource::Captured(origin)),
        )
        .await
    }

    /// Capture an optional live-view mirror through the same ordered writer.
    pub async fn append_activity_event_ordered(&self, event: &EventMsg) -> ThreadStoreResult<()> {
        if !is_rollout_activity_event(event) {
            return Ok(());
        }
        self.append_items_with_durability(&[RolloutItem::EventMsg(event.clone())], false, true, None)
            .await
    }

    pub fn should_persist_event(&self, event: &EventMsg) -> bool {
        should_persist_event_msg(event, self.history_mode)
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Serializes canonical history, metadata commits and recovery across asynchronous store operations"
    )]
    async fn append_items_with_durability(
        &self,
        raw_items: &[RolloutItem],
        durable: bool,
        capture_activity: bool,
        origins: Option<DiagnosticOriginSource>,
    ) -> ThreadStoreResult<()> {
        // Empty appends are intentionally ignored rather than represented as zero-sized batches.
        if raw_items.is_empty() {
            return Ok(());
        }
        let (items, measurement) = if self.persistence_telemetry.is_enabled() {
            let (items, measurement) = measure_and_filter_rollout_items_with_activity(
                raw_items,
                self.history_mode,
                capture_activity,
            );
            (items, Some(measurement))
        } else {
            (
                persisted_rollout_items_with_activity(
                    raw_items,
                    self.history_mode,
                    capture_activity,
                ),
                None,
            )
        };
        if items.is_empty() {
            return Ok(());
        }
        let git_origin = if matches!(&origins, Some(DiagnosticOriginSource::Copied(_))) {
            ThreadGitInfoOrigin::HistoricalFill
        } else {
            ThreadGitInfoOrigin::LiveObservation
        };
        let origins = match origins {
            None => DiagnosticOriginSource::Fresh(self.thread_id),
            Some(DiagnosticOriginSource::Copied(origins))
                if origins.is_empty() || items.len() == raw_items.len() => {
                DiagnosticOriginSource::Copied(origins)
            }
            Some(DiagnosticOriginSource::Copied(mut origins)) => {
                let mut retained = DiagnosticOrigins::new();
                let mut next = 0;
                for (index, item) in raw_items.iter().enumerate() {
                    if is_persisted_rollout_item_with_activity(item, self.history_mode, capture_activity) {
                        if let Some(origin) = origins.remove(&index) {
                            retained.insert(next, origin);
                        }
                        next += 1;
                    }
                }
                DiagnosticOriginSource::Copied(retained)
            }
            Some(origins) => origins,
        };
        // Keep canonical submission, observation and metadata acknowledgement in one
        // per-thread critical section, shared with explicit updates and barriers.
        let mut metadata_sync = self.metadata_sync.lock().await;
        let observation_was_uncertain = metadata_sync.history_observation_uncertain;
        // Invalidate before submitting: cancellation or an uncertain append
        // must never leave a reusable snapshot of an older accepted prefix.
        self.invalidate_fork_history();
        if metadata_sync.append_ordering_uncertain {
            // Settle any previously admitted write before submitting a successor,
            // even when rebuilding its metadata projection is unavailable.
            self.thread_store.persist_thread(self.thread_id).await?;
            metadata_sync.append_ordering_uncertain = false;
        }
        if git_origin == ThreadGitInfoOrigin::LiveObservation {
            let candidates = items.iter().filter_map(|item| {
                match item {
                    RolloutItem::SessionMeta(line) if line.meta.id == self.thread_id && line.git.is_some() => {
                        Some(serde_json::to_value(line))
                    }
                    _ => None,
                }
            }).collect::<Result<Vec<_>, _>>().map_err(|error| ThreadStoreError::Internal {
                message: format!("could not capture Git observation: {error}"),
            })?;
            if !candidates.is_empty() {
                // Only Git-bearing appends need this checkpoint; ordinary
                // item/turn appends still take the existing fast path.
                self.thread_store.flush_thread(self.thread_id).await?;
                let boundary = match self.load_history(true).await {
                    Ok(history) => history.items.len(),
                    Err(ThreadStoreError::RolloutNotMaterialized { path, .. })
                        if matches!(tokio::fs::try_exists(&path).await, Ok(false)) => 0,
                    Err(error) => return Err(error),
                };
                metadata_sync.note_live_git_attempt(boundary, candidates);
            }
        }
        let terminal_append =
            TerminalAppendGuard::new(Arc::clone(&self.terminal_events), items.as_slice());
        // A failed projection recovery must not prevent a distinct canonical
        // append. The store still owns stream ordering; do not replay the
        // uncertain batch or acknowledge metadata derived from a partial prefix.
        metadata_sync.history_observation_uncertain = true;
        metadata_sync.append_ordering_uncertain = true;
        self.thread_store
            .append_persisted_items_ordered_with_origins(self.thread_id, items.as_slice(), origins)
            .await?;
        metadata_sync.append_ordering_uncertain = false;
        // Commit measurements in canonical acceptance order, not arrival order.
        // A later durability failure does not undo an accepted append.
        if let Some(measurement) = measurement.as_ref() {
            self.persistence_telemetry
                .record_batch(raw_items, measurement);
        }
        terminal_append.commit(items.as_slice());
        if !observation_was_uncertain {
            metadata_sync.clear_live_git_attempts();
            metadata_sync.observe_appended_items(items.as_slice(), git_origin);
            metadata_sync.history_observation_uncertain = false;
        }
        if durable {
            // Acceptance and durability are separate: a failed barrier retains
            // observations for recovery without resubmitting the batch.
            self.thread_store.flush_thread(self.thread_id).await?;
            self.settle_uncertain_history_after_barrier(&mut metadata_sync)
                .await?;
            let update = metadata_sync.take_due_pending_update_for_existing_history();
            self.apply_pending_metadata_update(&mut metadata_sync, update)
                .await?;
        }
        Ok(())
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Serializes canonical history, metadata commits and recovery across asynchronous store operations"
    )]
    pub async fn persist(&self) -> ThreadStoreResult<()> {
        let mut metadata_sync = self.metadata_sync.lock().await;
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
        let metadata_result = async {
            self.settle_uncertain_history_after_barrier(&mut metadata_sync)
                .await?;
            let update = metadata_sync.take_due_pending_update_for_existing_history();
            self.apply_pending_metadata_update(&mut metadata_sync, update)
                .await
        }
        .await;
        Ok(metadata_result)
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
        self.settle_uncertain_history_after_barrier(&mut metadata_sync)
            .await?;
        let update = metadata_sync.take_due_pending_update_for_existing_history();
        self.apply_pending_metadata_update(&mut metadata_sync, update)
            .await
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
        self.invalidate_fork_history();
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
        self.invalidate_fork_history();
        self.thread_store.discard_thread(self.thread_id).await
    }

    pub async fn load_history(
        &self,
        include_archived: bool,
    ) -> ThreadStoreResult<StoredThreadHistory> {
        self.thread_store
            .load_history(LoadThreadHistoryParams {
                thread_id: self.thread_id,
                include_archived,
            })
            .await
    }

    /// Proves input custody without materializing history on the trusted live
    /// path. Serialize the readable persistence barrier with canonical appends;
    /// an accepted in-memory append alone is never a durable receipt.
    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Binds the input receipt to the successfully flushed canonical prefix"
    )]
    pub async fn durable_input_recorded(&self, turn_id: &str) -> ThreadStoreResult<Option<bool>> {
        let mut metadata_sync = self.metadata_sync.lock().await;
        self.thread_store.flush_thread(self.thread_id).await?;
        self.settle_uncertain_history_after_barrier(&mut metadata_sync)
            .await?;
        let update = metadata_sync.take_due_pending_update_for_existing_history();
        self.apply_pending_metadata_update(&mut metadata_sync, update).await?;
        let authoritative;
        let index;
        let data = if self.is_local_store() {
            index = self.terminal_events.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(data) = index.trusted_data() else { return Ok(None) };
            data
        } else {
            authoritative = TerminalEventData::from_items(&self.load_history(true).await?.items);
            &authoritative
        };
        if !data.source_complete {
            return Ok(None);
        }
        let recorded = data.input_turn_ids.contains(turn_id);
        // An exact new turn witnessed after the last rollback has no
        // ambiguous earlier prefix. Old owners, including late scoped input
        // for a removed turn, must still use rollback-aware reconstruction.
        Ok((data.inputs_trusted || data.fresh_input_owners.contains(turn_id)).then_some(recorded))
    }

    /// Returns the first terminal event accepted into the canonical stream for `turn_id`.
    /// An indexed result does not itself establish durability.
    ///
    /// Successful live appends and resume history keep this lookup process-local. A full history
    /// read is reserved for an ambiguous append whose future was cancelled or returned an error.
    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Serializes canonical history, metadata commits and recovery across asynchronous store operations"
    )]
    pub async fn terminal_event(
        &self,
        turn_id: &str,
        include_archived: bool,
    ) -> ThreadStoreResult<Option<EventMsg>> {
        if !self.is_local_store() {
            let _admission = self.metadata_sync.lock().await;
            if !self.writer_retired.load(std::sync::atomic::Ordering::Acquire) {
                self.thread_store.persist_thread(self.thread_id).await?;
            }
            let history = self.load_history(include_archived).await?;
            let data = TerminalEventData::from_items(&history.items);
            return data.terminal_event(turn_id).map(|event| event.as_deref().cloned());
        }
        if let Some(event) = self.trusted_terminal_event(turn_id) {
            return event.map(|event| event.as_deref().cloned());
        }

        let mut metadata_sync = self.metadata_sync.lock().await;
        if let Some(event) = self.trusted_terminal_event(turn_id) {
            // An append or another recovery may have repaired the index while we waited.
            return event.map(|event| event.as_deref().cloned());
        }
        // Persist lazy writers on this cold path; a trusted lookup never
        // forces persistence. Successful retirement already flushed the prefix.
        if !self.writer_retired.load(std::sync::atomic::Ordering::Acquire) {
            self.thread_store.persist_thread(self.thread_id).await?;
        }
        self.recover_uncertain_history_after_barrier(
            &mut metadata_sync,
            include_archived,
            /*require_history*/ true,
        )
        .await?;
        let event = self.trusted_terminal_event(turn_id).ok_or_else(|| {
            ThreadStoreError::Internal {
                message: format!("terminal index did not settle for thread {}", self.thread_id),
            }
        })??;
        Ok(event.as_deref().cloned())
    }

    fn trusted_terminal_event(
        &self,
        turn_id: &str,
    ) -> Option<ThreadStoreResult<Option<Arc<EventMsg>>>> {
        self.terminal_events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .trusted_event(turn_id)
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

    /// Share one flushed immutable history among overlapping sibling forks.
    /// The weak entry retains no history once consumers retire. The canonical
    /// append lock binds reuse to the accepted prefix, including failed or
    /// cancelled append attempts; filesystem timestamps are not involved.
    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Binds a fork snapshot to the canonical accepted history prefix"
    )]
    pub async fn fork_history_snapshot(&self) -> ThreadStoreResult<Arc<StoredThreadHistory>> {
        let mut metadata_sync = self.metadata_sync.lock().await;
        if !metadata_sync.history_observation_uncertain
            && !metadata_sync.append_ordering_uncertain
            && !metadata_sync.has_pending_update()
            && let Some(history) = self.cached_fork_history()
        {
            return Ok(history);
        }

        self.thread_store.flush_thread(self.thread_id).await?;
        let recovered = self
            .recover_uncertain_history_after_barrier(
                &mut metadata_sync,
                /*include_archived*/ true,
                /*require_history*/ false,
            )
            .await?;
        let update = metadata_sync.take_pending_update();
        // Local append-derived metadata doesn't change canonical history. For
        // other stores, refresh the read after submitting a pending patch.
        let can_reuse_recovered = update.is_none() || self.is_local_store();
        self.apply_pending_metadata_update(&mut metadata_sync, update)
            .await?;
        if let Some(history) = self.cached_fork_history() {
            return Ok(history);
        }
        let history = if let Some(history) = recovered.filter(|_| can_reuse_recovered) {
            history
        } else {
            self.read_thread(true, true).await?.history.ok_or_else(|| {
                ThreadStoreError::Internal {
                    message: format!("thread history unavailable for fork: {}", self.thread_id),
                }
            })?
        };
        let history = Arc::new(history);
        *self
            .fork_history
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::downgrade(&history);
        Ok(history)
    }

    fn cached_fork_history(&self) -> Option<Arc<StoredThreadHistory>> {
        if !self.is_local_store() {
            // Independent handles may mutate this store. Only the local
            // backend's writer lease currently proves exclusivity.
            return None;
        }
        self.fork_history
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .upgrade()
    }

    fn invalidate_fork_history(&self) {
        *self
            .fork_history
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Weak::new();
    }

    fn is_local_store(&self) -> bool {
        self.thread_store.as_any().is::<LocalThreadStore>()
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
                // Local name edits publish a separate index, and other
                // non-Git, non-path fields only update the metadata row.
                // Git compatibility may append to the rollout even if the
                // final acknowledgement fails. Other stores are conservative.
                if !live_thread.is_local_store()
                    || patch.rollout_path.is_some()
                    || patch.git_info.is_some()
                {
                    live_thread.invalidate_fork_history();
                }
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

    /// Returns the live local rollout path for legacy local-only callers.
    ///
    /// Remote stores do not expose rollout files, so they return `Ok(None)`.
    pub async fn local_rollout_path(&self) -> ThreadStoreResult<Option<PathBuf>> {
        let Some(local_store) = self
            .thread_store
            .as_any()
            .downcast_ref::<LocalThreadStore>()
        else {
            return Ok(None);
        };
        local_store
            .live_rollout_path(self.thread_id)
            .await
            .map(Some)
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

    fn recover_terminal_index(&self, items: &[RolloutItem]) {
        let revision = {
            let index = self
                .terminal_events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if index.trusted_data().is_some() {
                return;
            }
            index.revision
        };
        let mut replacement = Some(TerminalEventData::from_items(items));
        {
            let mut index = self
                .terminal_events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if index.revision == revision && index.pending_terminal_appends == 0 {
                std::mem::swap(&mut index.data, &mut replacement);
                index.trusted = true;
            }
        }
        // Construction and destruction of the full reducer stay off the index mutex.
        drop(replacement);
    }

    async fn apply_pending_metadata_update(
        &self,
        metadata_sync: &mut ThreadMetadataSync,
        update: Option<PendingThreadMetadataPatch>,
    ) -> ThreadStoreResult<()> {
        let Some(PendingThreadMetadataPatch { patch, receipt }) = update else {
            return Ok(());
        };
        // Invalidate at submission, not acknowledgement: a backend can modify
        // its canonical history before an error or a cancelled observation.
        if !self.is_local_store() {
            self.invalidate_fork_history();
        }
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
        applied.map(|_| ())
    }
}

