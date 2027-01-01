//! Owns the index of a thread's durable history and the versions of the source it was built from.

mod deferred_history;
mod pagination;
mod read_cache;
mod registry;

use std::borrow::Cow;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::time::Instant;

use codex_app_server_protocol_projection::ThreadHistoryBuilder;
use codex_app_server_protocol_projection::TurnItemIndex;
use codex_protocol::protocol::RolloutItem;
use codex_rollout::is_persisted_rollout_item;
use codex_rollout::persisted_rollout_items;
use tokio::sync::Mutex;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::Semaphore;

use super::LocalThreadStore;
use crate::ThreadStoreError;
use crate::ThreadStoreResult;

pub(super) use pagination::command_output_artifact_id;
pub(super) use pagination::list_items;
pub(super) use pagination::list_turns;
pub(super) use pagination::require_positive_page_size;
pub(super) use deferred_history::appended_since_open;
pub(super) use deferred_history::initialize_deferred;
pub(super) use registry::existing_entry;
pub(super) use registry::live_entry;
pub(super) use registry::projection_entry;
use deferred_history::DeferredHistory;

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

pub(super) type SharedLocalThreadProjection = Arc<LocalThreadProjectionEntry>;

pub(super) struct LocalThreadProjectionEntry {
    state: Arc<Mutex<LocalThreadProjection>>,
    operation_gate: Arc<Semaphore>,
    source_version: Mutex<Option<codex_rollout::RolloutHistoryVersion>>,
    payload_versions: Mutex<Vec<codex_rollout::PayloadDependencyVersion>>,
    /// Source version whose last unloaded read had reconstruction gaps.
    gap_source_version: Mutex<Option<codex_rollout::RolloutHistoryVersion>>,
    gap_retry_after: Mutex<Option<Instant>>,
    last_unloaded_read: StdMutex<Option<Instant>>,
}

pub(super) struct LocalThreadProjection {
    builder: ThreadHistoryBuilder,
    initialized: bool,
    deferred: Option<DeferredHistory>,
    source_error: Option<std::io::Error>,
    index: TurnItemIndex,
    pending_items: Vec<RolloutItem>,
}

impl Default for LocalThreadProjection {
    fn default() -> Self {
        Self {
            builder: ThreadHistoryBuilder::new(),
            initialized: false,
            deferred: None,
            source_error: None,
            index: TurnItemIndex::default(),
            pending_items: Vec::new(),
        }
    }
}

impl LocalThreadProjection {
    fn initialize(&mut self, items: Cow<'_, [RolloutItem]>) -> ThreadStoreResult<()> {
        let mut replacement = Self {
            source_error: codex_rollout::ensure_rollout_source_integrity(&items).err(),
            ..Default::default()
        };
        let persisted_items = match items {
            Cow::Owned(mut items) => {
                items.retain(is_persisted_rollout_item);
                Cow::Owned(items)
            }
            Cow::Borrowed(items) if items.iter().all(is_persisted_rollout_item) => {
                Cow::Borrowed(items)
            }
            Cow::Borrowed(items) => Cow::Owned(persisted_rollout_items(items)),
        };
        replacement.apply_persisted_items(&persisted_items)?;
        replacement.initialized = true;
        *self = replacement;
        Ok(())
    }

    fn apply_persisted_items(&mut self, items: &[RolloutItem]) -> ThreadStoreResult<()> {
        if let Err(error) = codex_rollout::ensure_rollout_source_integrity(items) {
            self.source_error = Some(error);
        }
        if items.is_empty() {
            return Ok(());
        }
        let changes = self.builder.handle_rollout_items_with_changes(items);
        // Never publish a merged index, but do not fail the writer barrier
        // because this history cannot be represented by an ID-keyed view.
        if self.builder.ensure_unambiguous_turn_ids().is_err() {
            return Ok(());
        }
        self.index.apply_changes(changes);
        Ok(())
    }

    pub(super) fn append_pending(&mut self, items: Vec<RolloutItem>) {
        // Replay captures are persisted by the writer, but the history builder
        // ignores them. A lazy projection must not retain every full request
        // snapshot until its first pagination read.
        self.pending_items.extend(
            items
                .into_iter()
                .filter(|item| !matches!(item, RolloutItem::ContextReplay { .. })),
        );
    }

    fn commit_pending(&mut self) -> ThreadStoreResult<()> {
        if let Some(deferred) = &mut self.deferred {
            match deferred.append_committed(&self.pending_items) {
                Ok(()) => {
                    self.pending_items = Vec::new();
                    return Ok(());
                }
                Err(error) => {
                    // An auxiliary file must not make an otherwise successful
                    // writer barrier fail. Fall back to the existing eager view.
                    tracing::debug!(%error, "materializing deferred projection after spill failure");
                    let mut replacement = deferred.materialize()?;
                    replacement.apply_persisted_items(&self.pending_items)?;
                    *self = replacement;
                    return Ok(());
                }
            }
        }
        let pending_items = std::mem::take(&mut self.pending_items);
        self.apply_persisted_items(&pending_items)
    }
}

impl LocalThreadProjectionEntry {
    fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(LocalThreadProjection::default())),
            operation_gate: Arc::new(Semaphore::new(1)),
            source_version: Mutex::new(None),
            payload_versions: Mutex::new(Vec::new()),
            gap_source_version: Mutex::new(None),
            gap_retry_after: Mutex::new(None),
            last_unloaded_read: StdMutex::new(None),
        }
    }

    fn last_unloaded_read(&self) -> Option<Instant> {
        *self
            .last_unloaded_read
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn mark_unloaded_read(&self) {
        *self
            .last_unloaded_read
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Instant::now());
    }

    pub(super) async fn acquire_operation(&self) -> ThreadStoreResult<OwnedSemaphorePermit> {
        Arc::clone(&self.operation_gate)
            .acquire_owned()
            .await
            .map_err(|_| ThreadStoreError::Internal {
                message: "local thread projection operation gate was closed".to_string(),
            })
    }

    async fn is_initialized(&self) -> bool {
        self.state.lock().await.initialized
    }

    async fn initialize(&self, items: Vec<RolloutItem>) -> ThreadStoreResult<()> {
        let mut state = Arc::clone(&self.state).lock_owned().await;
        // Replaying a large rollout is CPU-bound. Retain the state guard in the
        // worker so cancellation cannot publish a half-built index or let a
        // following operation mutate it before reconstruction finishes.
        tokio::task::spawn_blocking(move || state.initialize(Cow::Owned(items)))
            .await
            .map_err(|error| ThreadStoreError::Internal {
                message: format!("local thread projection initialization failed: {error}"),
            })?
    }

    pub(super) async fn append_pending(&self, items: Vec<RolloutItem>) {
        self.state.lock().await.append_pending(items);
    }

    pub(super) async fn mark_incomplete(&self) {
        self.state.lock().await.source_error.get_or_insert_with(|| {
            std::io::Error::other("durable history projection could not be committed")
        });
    }

    pub(super) async fn commit_pending(&self) -> ThreadStoreResult<()> {
        let mut state = Arc::clone(&self.state).lock_owned().await;
        if state.pending_items.is_empty() {
            return Ok(());
        }
        tokio::task::spawn_blocking(move || state.commit_pending())
            .await
            .map_err(|error| ThreadStoreError::Internal {
                message: format!("local thread projection commit failed: {error}"),
            })?
    }
}

fn projection_invariant_error(message: &str) -> ThreadStoreError {
    ThreadStoreError::Internal {
        message: format!("local thread projection invariant failed: {message}"),
    }
}
