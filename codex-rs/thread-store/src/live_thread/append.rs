use std::sync::Arc;
use std::sync::atomic::Ordering;

use codex_protocol::protocol::DiagnosticOrigins;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::RolloutItem;
use codex_rollout::DiagnosticOriginSource;
use codex_rollout::is_persisted_rollout_item;
use codex_rollout::measure_and_filter_rollout_items;
use codex_rollout::persisted_rollout_items;
use codex_rollout::should_persist_event_msg;
use tracing::warn;

use super::LiveThread;
use super::terminal_events::TerminalAppendGuard;
use crate::ThreadStore;
use crate::ThreadStoreError;
use crate::ThreadStoreResult;
use crate::types::ThreadGitInfoOrigin;

#[derive(Clone, Copy, PartialEq, Eq)]
enum AppendBarrier {
    Ordered,
    Flush,
    Compaction,
}

impl LiveThread {
    #[tracing::instrument(
        target = "codex_thread_store::live_thread",
        level = "trace",
        skip_all,
        fields(item_count = raw_items.len())
    )]
    /// Append history and apply its metadata. A metadata failure can occur after history
    /// was accepted; retry pending metadata with a barrier instead of replaying the batch.
    pub async fn append_items(&self, raw_items: &[RolloutItem]) -> ThreadStoreResult<()> {
        self.append_items_with_durability(raw_items, AppendBarrier::Flush, None)
            .await
    }

    /// Queue items in canonical order and defer rollout plus metadata durability to the next
    /// persist/flush/shutdown barrier.
    pub async fn append_items_ordered(&self, raw_items: &[RolloutItem]) -> ThreadStoreResult<()> {
        self.append_items_with_durability(raw_items, AppendBarrier::Ordered, None)
            .await
    }

    /// Keep checkpoint admission and its durability decision under one append
    /// lock. If the writer may own the checkpoint but cannot confirm it, never
    /// append history derived from the old live window behind that checkpoint.
    pub async fn append_compaction_checkpoint_durable(
        &self,
        items: &[RolloutItem],
    ) -> ThreadStoreResult<()> {
        if !matches!(items, [RolloutItem::Compacted(_), RolloutItem::AdditionalContextState { .. }]) {
            return Err(ThreadStoreError::InvalidRequest {
                message: "expected a compaction and its source checkpoint".to_string(),
            });
        }
        self.append_items_with_durability(items, AppendBarrier::Compaction, None)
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
            AppendBarrier::Ordered,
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
            AppendBarrier::Ordered,
            Some(DiagnosticOriginSource::Captured(origin)),
        )
        .await
    }

    /// The origin describes only the first item. A synthetic response or
    /// recovery notice in the same atomic batch does not inherit its identity.
    pub async fn append_sampled_items_ordered(
        &self,
        items: &[RolloutItem],
        origin: codex_protocol::protocol::DiagnosticOrigin,
    ) -> ThreadStoreResult<()> {
        self.append_items_with_durability(
            items,
            AppendBarrier::Ordered,
            Some(DiagnosticOriginSource::Sampled(origin)),
        )
        .await
    }

    pub fn should_persist_event(&self, event: &EventMsg) -> bool {
        should_persist_event_msg(event)
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Serializes canonical history, metadata commits and recovery across asynchronous store operations"
    )]
    async fn append_items_with_durability(
        &self,
        raw_items: &[RolloutItem],
        barrier: AppendBarrier,
        origins: Option<DiagnosticOriginSource>,
    ) -> ThreadStoreResult<()> {
        // Empty appends are intentionally ignored rather than represented as zero-sized batches.
        if raw_items.is_empty() {
            return Ok(());
        }
        let (items, measurement) = if self.persistence_telemetry.is_enabled() {
            let (items, measurement) = measure_and_filter_rollout_items(raw_items);
            (items, Some(measurement))
        } else {
            (persisted_rollout_items(raw_items), None)
        };
        if items.is_empty() {
            if let Some(measurement) = measurement.as_ref() {
                let _order = self.metadata_sync.lock().await;
                self.persistence_telemetry.record_batch(raw_items, measurement);
            }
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
                    if is_persisted_rollout_item(item) {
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
        if self.compaction_uncertain.load(Ordering::Acquire) {
            return Err(ThreadStoreError::Conflict {
                message: format!(
                    "resume thread {} before appending after an uncertain compaction",
                    self.thread_id
                ),
            });
        }
        // A first-turn snapshot already incorporates overrides. Otherwise
        // record the resolved creation policy before anything can publish a header.
        if metadata_sync.creation_settings.is_some()
            && !items.iter().any(|item| matches!(item, RolloutItem::EventMsg(EventMsg::ThreadSettingsApplied(_))))
        {
            self.queue_creation_settings(&mut metadata_sync).await?;
        }
        let observation_was_uncertain = metadata_sync.history_observation_uncertain;
        if metadata_sync.append_ordering_uncertain {
            // Settle any previously admitted write before submitting a successor,
            // even when rebuilding its metadata projection is unavailable.
            self.thread_store.persist_thread(self.thread_id).await?;
            metadata_sync.append_ordering_uncertain = false;
        }
        // Commit the publication witness before the recorder can publish any byte that
        // the indexed row will not cover until the next metadata barrier. Without a
        // witness nothing is written: an append never outruns its recovery record.
        if metadata_sync.needs_publication_witness(items.as_slice()) {
            metadata_sync.publication = self
                .thread_store
                .begin_rollout_publication(self.thread_id)
                .await?;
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
        // Startup can recover accepted input and close unfinished turns. A
        // failed or cancelled append may still have reached the writer.
        if !metadata_sync.history_changed_since_open {
            metadata_sync.history_changed_since_open = items.iter().any(|item| matches!(
                item,
                RolloutItem::ResponseItem(_)
                    | RolloutItem::EventMsg(
                        EventMsg::ItemStarted(_) | EventMsg::ItemCompleted(_)
                            | EventMsg::TurnStarted(_) | EventMsg::TurnAborted(_)
                            | EventMsg::TurnComplete(_) | EventMsg::ImportedTurnClosed(_)
                            | EventMsg::ThreadRolledBack(_) | EventMsg::Error(_)
                            | EventMsg::TokenCount(_)
                    )
            ));
        }
        metadata_sync.history_observation_uncertain = true;
        metadata_sync.append_ordering_uncertain = true;
        match barrier {
            AppendBarrier::Compaction => {
                self.thread_store.commit_checkpoint(
                    self.thread_id, items.to_vec(), &origins, &self.compaction_uncertain,
                ).await?;
            }
            AppendBarrier::Ordered | AppendBarrier::Flush => {
                self.thread_store
                    .append_persisted_items_ordered_with_origins(self.thread_id, items.as_slice(), origins)
                    .await?;
            }
        }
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
        match barrier {
            AppendBarrier::Ordered => {}
            AppendBarrier::Compaction => {
                // The checkpoint is now canonical. A metadata failure must not leave
                // the live owner on the previous window. Retain settlement for retry.
                if let Err(error) = self.settle_due_metadata_after_barrier(&mut metadata_sync).await {
                    warn!(
                        target: "codex_thread_store::live_thread",
                        %error, thread_id = %self.thread_id, "compaction durable; metadata settlement pending"
                    );
                }
                self.compaction_uncertain.store(false, Ordering::Release);
            }
            AppendBarrier::Flush => {
                // Acceptance and durability are separate: a failed barrier retains
                // observations for recovery without resubmitting the batch.
                self.thread_store.flush_thread(self.thread_id).await?;
                self.settle_due_metadata_after_barrier(&mut metadata_sync).await?;
            }
        }
        Ok(())
    }
}
