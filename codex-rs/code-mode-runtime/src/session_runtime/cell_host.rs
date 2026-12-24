use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use codex_code_mode_protocol::NestedCancellation;
use serde_json::Value as JsonValue;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use super::CellEvent;
use super::CellId;
use super::Inner;
use super::NestedToolCall;
use super::OutputItem;
use super::RuntimeCellHost;
use super::SNAPSHOT_COMMIT_TIMEOUT;
use super::SessionRuntimeDelegate;
use super::terminal::CachedCellEvent;
use super::terminal::TERMINAL_CELL_CACHE_MAX_BYTES;
use super::terminal::cell_event_resident_bytes;
use super::terminal::drop_cached_on_blocking_thread;
use super::terminal::materialize_terminal_parts;
use super::terminal::output_items_resident_bytes;
use super::terminal::retire_spill;
use crate::cell_actor::CellHost;
use crate::cell_actor::CellState;
use crate::cell_actor::CellToolCall;
use crate::cell_actor::CompletionCommit;
use crate::runtime::StoredValue;
use crate::runtime::stored_value_limit_message;
use crate::runtime::stored_values_with_writes_within_limits;

const TERMINAL_SPILL_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(100);
// Bound durable preparation across sessions, not just through each session's
// one-at-a-time commit gate. Charge estimated additional resident output.
const SNAPSHOT_PREP_BYTES_LIMIT: usize = 384 * 1024 * 1024;
static SNAPSHOT_PREP_JOBS: Semaphore = Semaphore::const_new(4);
static SNAPSHOT_PREP_BYTES: Semaphore = Semaphore::const_new(SNAPSHOT_PREP_BYTES_LIMIT);

impl<D: SessionRuntimeDelegate> RuntimeCellHost<D> {
    fn admit_spill(&self, bytes: usize) -> Option<(OwnedSemaphorePermit, OwnedSemaphorePermit)> {
        let job = Arc::clone(&self.inner.spill_jobs).try_acquire_owned().ok()?;
        let weight = u32::try_from(bytes).ok()?;
        let bytes = Arc::clone(&self.inner.spill_bytes).try_acquire_many_owned(weight).ok()?;
        Some((job, bytes))
    }
}

// Owns the byte-accounting transition even if the close hook unwinds while
// calling its delegate. It never publishes over a newer receipt.
struct PendingTerminalSpill<'a, D: SessionRuntimeDelegate> {
    inner: &'a Inner<D>,
    cell_id: &'a CellId,
    inline: Arc<CachedCellEvent>,
    bytes: usize,
    settled: bool,
}

impl<D: SessionRuntimeDelegate> PendingTerminalSpill<'_, D> {
    fn finish(&mut self, replacement: (Arc<CachedCellEvent>, usize)) {
        let mut retired_spills = Vec::new();
        {
            let mut cache = self.inner.terminal_cells.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if cache.entry(self.cell_id).is_some_and(|entry| Arc::ptr_eq(&entry, &self.inline)) {
                cache.insert_cached(self.cell_id.clone(), replacement, &mut retired_spills);
            } else {
                retire_spill(replacement.0, &mut retired_spills);
            }
        }
        self.settled = true;
        self.inner.spawn_spill_cleanup(retired_spills);
    }
}

impl<D: SessionRuntimeDelegate> Drop for PendingTerminalSpill<'_, D> {
    fn drop(&mut self) {
        if !self.settled {
            self.finish((Arc::clone(&self.inline), self.bytes));
        }
    }
}

impl<D: SessionRuntimeDelegate> CellHost for RuntimeCellHost<D> {
    async fn invoke_tool(
        &self,
        invocation: CellToolCall,
        cancellation: NestedCancellation,
    ) -> Result<JsonValue, String> {
        self.inner
            .delegate
            .invoke_tool(
                NestedToolCall {
                    cell_id: self.cell_id.clone(),
                    parent_tool_call_id: self.parent_tool_call_id.clone(),
                    runtime_tool_call_id: invocation.id,
                    causal_predecessors: invocation.causal_predecessors,
                    buffered_output_bytes: invocation.buffered_output_bytes,
                    tool_name: invocation.name,
                    tool_kind: invocation.kind,
                    input: invocation.input,
                    nested_deadline: invocation.deadline,
                },
                cancellation,
            )
            .await
    }

    async fn notify(
        &self,
        call_id: String,
        text: String,
        cancellation_token: CancellationToken,
    ) -> Result<(), String> {
        self.inner
            .delegate
            .notify(call_id, self.cell_id.clone(), text, cancellation_token)
            .await
    }

    fn nested_parent_joined(
        &self,
        runtime_tool_call_id: &str,
        suspended_at: Instant,
        resumed_at: Instant,
    ) {
        self.inner.delegate.nested_parent_joined(
            &self.cell_id,
            runtime_tool_call_id,
            suspended_at,
            resumed_at,
        );
    }

    fn nested_parent_unavailable(&self, call: &str, reason: codex_code_mode_protocol::host::NestedParentGap) {
        self.inner.delegate.nested_parent_unavailable(&self.cell_id, call, reason);
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "the values guard is explicitly dropped before staging and publication awaits, then reacquired for atomic value/receipt commit; reassignment confuses lexical await analysis"
    )]
    async fn commit_completion(
        &self,
        stored_value_writes: HashMap<String, StoredValue>,
        event: CellEvent,
        pending_initial_yield_items: Option<Vec<OutputItem>>,
        cell_state: Arc<CellState>,
    ) -> CompletionCommit {
        // Read-only in-memory cells publish only their own terminal event. They
        // need neither transaction admission nor the shared stored-values lock.
        // Active-cell admission prevents enabling durability underneath a cell;
        // durable read-only cells still use the transaction path for their receipt.
        if stored_value_writes.is_empty() && self.inner.durable_state.get().is_none() {
            return cell_state.commit_completion_with_event(
                event,
                pending_initial_yield_items,
                |event| event,
            );
        }
        let cancellation_token = cell_state.cancellation_token();
        let deadline = tokio::time::Instant::now() + SNAPSHOT_COMMIT_TIMEOUT;
        let gate = tokio::select! {
            biased;
            _ = cancellation_token.cancelled() => return CompletionCommit::Rejected(Arc::new(event)),
            gate = tokio::time::timeout_at(deadline, Arc::clone(&self.inner.commit_gate).lock_owned()) => {
                match gate {
                    Ok(gate) => gate,
                    Err(_) => return cell_state.commit_completion_with_event(event, pending_initial_yield_items,
                        |event| storage_failure_event(event, "snapshot commit admission timed out; no values committed".into())),
                }
            }
        };
        let mut stored_values = tokio::select! {
            biased;
            _ = cancellation_token.cancelled() => {
                return CompletionCommit::Rejected(Arc::new(event));
            }
            stored_values = self.inner.stored_values.lock() => stored_values,
        };
        let writes_fit =
            stored_values_with_writes_within_limits(&stored_values, &stored_value_writes);
        // Shared serialized-payload identity detects ABA and equal-valued writes.
        let changed = |key: &String| match (stored_values.get(key), self.snapshot.get(key)) {
            (None, None) => false,
            (Some(current), Some(original)) => match (&current.serialized, &original.serialized) {
                (Some(current), Some(original)) => !Arc::ptr_eq(current, original),
                _ => true,
            },
            _ => true,
        };
        // All writes from a cell share its captured read set. Read-only cells
        // retain snapshot semantics; cells committing state reject stale reads.
        let mut conflicts = std::collections::BTreeMap::<&String, (bool, bool)>::new();
        for key in stored_value_writes.keys().filter(|key| changed(key)) {
            conflicts.entry(key).or_default().1 = true;
        }
        if let Some(write) = stored_value_writes.values().next() {
            match &write.read_dependencies {
                Some(reads) => {
                    for key in reads.iter().filter(|key| changed(key)) {
                        conflicts.entry(key).or_default().0 = true;
                    }
                }
                None => {
                    for key in stored_values
                        .keys()
                        .chain(self.snapshot.keys())
                        .filter(|key| changed(key))
                    {
                        conflicts.entry(key).or_default().0 = true;
                    }
                }
            }
        }
        let conflicting_write = conflicts.values().any(|(_, write)| *write);
        let conflicting_read = conflicts.values().any(|(read, _)| *read);
        let event = if conflicting_write || conflicting_read {
            let mut event = storage_failure_event(event, "code-mode store conflict: another cell changed a read or written key; no stored values from this cell were committed. Nested tool effects may already have occurred; do not replay the cell blindly.".into());
            if let CellEvent::Completed {
                error_text: Some(error),
                ..
            } = &mut event
                && let Ok(mut receipt) = serde_json::from_str::<JsonValue>(error)
            {
                receipt["conflicting_keys"] = serde_json::json!(
                    conflicts
                        .iter()
                        .take(16)
                        .map(|(key, (read, write))| {
                            serde_json::json!({"key": key.chars().take(128).collect::<String>(),
                        "key_truncated": key.chars().count() > 128, "read": read, "write": write})
                        })
                        .collect::<Vec<_>>()
                );
                receipt["omitted_conflicting_key_count"] =
                    serde_json::json!(conflicts.len().saturating_sub(16));
                *error = receipt.to_string();
            }
            event
        } else if writes_fit {
            event
        } else {
            storage_rejected_event(event)
        };
        let durable = self.inner.durable_state.get().cloned();
        let event = Arc::new(event);
        let pending_initial_yield_items = pending_initial_yield_items.map(Arc::new);
        let staged = if let Some(durable) = durable.clone() {
            let values = stored_values.clone();
            let writes = if writes_fit && !conflicting_write && !conflicting_read {
                stored_value_writes.clone()
            } else {
                HashMap::new()
            };
            // A rejected transaction is still a completed cell with a
            // recovery receipt. Retain it without committing its writes.
            let call_id = self.parent_tool_call_id.clone();
            let cell_id = self.cell_id.to_string();
            drop(stored_values);
            let copy_bytes = cell_event_resident_bytes(&event).saturating_mul(2)
                .saturating_add(
                    pending_initial_yield_items.as_deref().map_or(0, output_items_resident_bytes)
                ).clamp(1, SNAPSHOT_PREP_BYTES_LIMIT) as u32;
            let prepare = async {
                let Ok(jobs) = SNAPSHOT_PREP_JOBS.acquire().await else {
                    unreachable!("static preparation slots are never closed");
                };
                let Ok(bytes) = SNAPSHOT_PREP_BYTES.acquire_many(copy_bytes).await else {
                    unreachable!("static preparation bytes are never closed");
                };
                (jobs, bytes)
            };
            let permits = tokio::select! {
                biased;
                _ = cancellation_token.cancelled() => {
                    return CompletionCommit::Rejected(event);
                }
                permits = tokio::time::timeout_at(deadline, prepare) => match permits {
                    Ok(permits) => permits,
                    Err(_) => {
                        let (event, pending_yield) =
                            materialize_terminal_parts(event, pending_initial_yield_items).await;
                        return cell_state.commit_completion_with_event(
                            event, pending_yield, snapshot_precommit_timeout,
                        );
                    }
                },
            };
            let stage_event = Arc::clone(&event);
            let stage_yield = pending_initial_yield_items.clone();
            let storage_owner = self.inner.storage_tasks.token();
            let staging = self.inner.storage_tasks.spawn_blocking(move || {
                // Hold the permits through copying and stage even if the async
                // waiter times out. With no initial yield the durable event
                // and the successful live event share the same allocation.
                let receipt = match stage_yield {
                    Some(items) => Arc::new(crate::cell_actor::prepend_initial_yield(
                        stage_event.as_ref().clone(), Some(Arc::unwrap_or_clone(items)),
                    )),
                    None => Arc::clone(&stage_event),
                };
                let staged = durable.stage(call_id, values, cell_id, receipt, writes)
                    .map(|staged| {
                        let pending = storage_failure_event_with_status(
                            stage_event.as_ref().clone(),
                            "snapshot publication is owned and pending; durability is unconfirmed".into(),
                            StoreCommitFailure::Unknown,
                        );
                        let timeout_error = match stage_event.as_ref() {
                            CellEvent::Completed { error_text, .. } => {
                                let timeout = snapshot_precommit_timeout(CellEvent::Completed {
                                    content_items: Vec::new(),
                                    error_text: error_text.clone(),
                                    output_loss: None,
                                });
                                match timeout {
                                    CellEvent::Completed { error_text, .. } => error_text,
                                    _ => unreachable!("completion annotation preserves event kind"),
                                }
                            }
                            _ => None,
                        };
                        (staged, (pending, timeout_error), permits)
                    });
                (gate, staged, storage_owner)
            });
            let staged = tokio::select! {
                biased;
                _ = cancellation_token.cancelled() => {
                    return CompletionCommit::Rejected(event);
                }
                staged = tokio::time::timeout_at(deadline, staging) => staged,
            };
            let (gate, staged, pending, permits, storage_owner) = match staged {
                Ok(Ok((gate, Ok((staged, pending, permits)), owner))) =>
                    (gate, staged, pending, permits, owner),
                result => {
                    let reason = match result {
                        Ok(Ok((_, Err(error), _))) => error,
                        Ok(Err(error)) => error.to_string(),
                        Err(_) => {
                            "deadline expired; staged files remain owned and cannot publish".into()
                        }
                        Ok(Ok((_, Ok(_), _))) => unreachable!(),
                    };
                    let (event, pending_yield) =
                        materialize_terminal_parts(event, pending_initial_yield_items).await;
                    return cell_state.commit_completion_with_event(
                        event,
                        pending_yield,
                        |event| {
                            storage_failure_event(
                                event,
                                format!("snapshot staging failed: {reason}"),
                            )
                        },
                    );
                }
            };
            let values = tokio::select! {
                biased;
                _ = cancellation_token.cancelled() => None,
                _ = tokio::time::sleep_until(deadline) => None,
                values = self.inner.stored_values.lock() => Some(values),
            };
            let Some(values) = values else {
                self.inner
                    .storage_tasks
                    .spawn_blocking(move || drop((gate, staged, pending, permits, storage_owner)));
                let (event, pending_yield) =
                    materialize_terminal_parts(event, pending_initial_yield_items).await;
                return cell_state.commit_completion_with_event(
                    event, pending_yield, snapshot_precommit_timeout,
                );
            };
            stored_values = values;
            Some((gate, staged, pending, permits, storage_owner))
        } else {
            drop(gate);
            None
        };
        let mut staged = staged.map(|(gate, staged, pending, permits, owner)| {
            (gate, staged, Some(pending), permits, owner)
        });
        let completed = staged.as_ref().map(|_| Arc::clone(&event));
        let mut publication_admitted = false;
        let commit = cell_state.commit_shared_completion(
            event, pending_initial_yield_items.map(Arc::unwrap_or_clone), |event| {
                // Check inside the phase barrier: staging and lock readiness
                // do not authorize a durable commit after its deadline.
                if staged.is_some() && tokio::time::Instant::now() >= deadline {
                    let (mut pending, timeout_error) = staged.as_mut()
                        .and_then(|(_, _, prepared, _, _)| prepared.take())
                        .unwrap_or_else(|| unreachable!("durable staging prepared the provisional event"));
                    if let CellEvent::Completed { error_text, .. } = &mut pending {
                        *error_text = timeout_error;
                    }
                    return Arc::new(pending);
                }
                publication_admitted = staged.is_some();
                if writes_fit && !conflicting_write && !conflicting_read {
                    crate::runtime::apply_stored_value_writes(
                        &mut stored_values,
                        stored_value_writes,
                    );
                }
                if let Some((_, _, pending, _, _)) = staged.as_mut() {
                    let (pending, _) = pending.take()
                        .unwrap_or_else(|| unreachable!("durable staging prepared the provisional event"));
                    Arc::new(pending)
                } else {
                    event
                }
            });
        drop(stored_values);
        if let (Some(durable), Some((gate, staged, pending, permits, storage_owner)), Some(completed)) =
            (durable, staged, completed)
        {
            if !publication_admitted {
                // Cancellation or expiry before the decision cannot publish.
                // Temporary-file cleanup is I/O too.
                self.inner
                    .storage_tasks
                    .spawn_blocking(move || drop((gate, staged, pending, permits, storage_owner)));
                return commit;
            }
            // The atomic decision has been made. Never label a later publication
            // cancelled: termination and timeout observe an uncertain receipt.
            let inner = Arc::clone(&self.inner);
            let cell_id = self.cell_id.clone();
            let publication = self.inner.storage_tasks.spawn_blocking(move || {
                let (_storage_owner, _permits) = (storage_owner, permits);
                let result = durable.publish(staged);
                let event = match &result {
                    Ok(()) => completed,
                    Err(error) => Arc::new(storage_failure_event_with_status(
                        Arc::unwrap_or_clone(completed),
                        format!("snapshot publication failed: {error}; in-memory values remain committed"),
                        StoreCommitFailure::Unknown,
                    )),
                };
                // Settlement owns refinement, even after the observation deadline.
                // No timed-out waiter may subsequently overwrite this receipt.
                let inline_bytes = cell_event_resident_bytes(&event);
                cell_state.refine_completion(Arc::clone(&event));
                let mut retired_spills = Vec::new();
                {
                    let mut cache = inner.terminal_cells.lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if cache.entry(&cell_id).is_some() {
                        let refined = if result.is_ok() && !cell_state.snapshot_has_initial_yield()
                            && let Some(durable) = durable.completed_cell(cell_id.as_str())
                        {
                            let bytes = durable.retained_bytes();
                            (Arc::new(CachedCellEvent::Durable(durable)), bytes)
                        } else {
                            (Arc::new(CachedCellEvent::Inline(event, inline_bytes)), inline_bytes)
                        };
                        cache.insert_cached(cell_id, refined, &mut retired_spills);
                    }
                }
                drop(gate);
                retired_spills.into_iter().for_each(drop_cached_on_blocking_thread);
                result
            });
            // Timeout leaves the already-published unknown receipt in place;
            // the blocking owner retains the gate and reconciles on settlement.
            let _ = tokio::time::timeout_at(deadline, publication).await;
        }
        commit
    }

    async fn closed(&self, state: &CellState) -> Option<Arc<CellEvent>> {
        let mut event = state.shared_terminal_event();
        let mut finalized_termination = None;
        // Nested callbacks have settled before this hook. Retain cancellation
        // evidence, but snapshot only committed values, never this cell's writes.
        if let Some(terminal) = &event
            && matches!(terminal.as_ref(), CellEvent::Terminated { .. })
            && let Some(durable) = self.inner.durable_state.get().cloned()
        {
            let deadline = tokio::time::Instant::now() + TERMINAL_SPILL_TIMEOUT;
            let admission = async {
                let gate = Arc::clone(&self.inner.commit_gate).lock_owned().await;
                let values = self.inner.stored_values.lock().await.clone();
                (gate, values)
            };
            let result = match tokio::time::timeout_at(deadline, admission).await {
                Ok((gate, values)) if tokio::time::Instant::now() < deadline => {
                    let call_id = self.parent_tool_call_id.clone();
                    let cell_id = self.cell_id.to_string();
                    let terminal = Arc::clone(terminal);
                    let publication = self.inner.storage_tasks.spawn_blocking(move || {
                        let _gate = gate;
                        let expired = || "snapshot publication deadline expired before commit".into();
                        if tokio::time::Instant::now() >= deadline {
                            return Err(expired());
                        }
                        let staged = durable.stage(call_id, values, cell_id, terminal, HashMap::new())?;
                        // Gate custody permits staging, not publication. Once
                        // this decision passes, the blocking owner must settle.
                        if tokio::time::Instant::now() >= deadline {
                            return Err(expired());
                        }
                        durable.publish(staged)
                    });
                    match tokio::time::timeout_at(deadline, publication).await {
                        Ok(Ok(result)) => result,
                        result => Err(format!("{result:?}")),
                    }
                }
                _ => Err(
                    "snapshot publication admission expired; no publisher was started".to_string(),
                ),
            };
            if let Err(reason) = result {
                // Only a changed termination receipt must go back to the actor.
                // Its active permit still bounds outstanding close preparations.
                let Some(original) = event.take() else {
                    unreachable!("termination has a receipt");
                };
                let prep = {
                    let original = Arc::clone(&original);
                    self.inner.storage_tasks.spawn_blocking(move || {
                        let mut annotated = original.as_ref().clone();
                        if let CellEvent::Terminated { content_items } = &mut annotated {
                            content_items.push(OutputItem::Text { text: format!(
                                "Termination receipt durability is unconfirmed ({reason}); do not replay external effects."
                            ) });
                        }
                        Arc::new(annotated)
                    })
                };
                match prep.await {
                    Ok(receipt) => {
                        finalized_termination = Some(Arc::clone(&receipt));
                        event = Some(receipt);
                    }
                    Err(error) => {
                        tracing::error!(target: super::TRACE_TARGET, %error, "termination receipt preparation failed");
                        event = Some(original);
                    }
                }
            }
        }
        // Pending spills share the live receipt and are charged against separate
        // job and byte admission. Do not evict old receipts for temporary bytes.
        let pending_yield_items = state.take_terminal_yield().await;
        let mut pending_spill = None;
        let mut durability_confirmed = false;
        let mut retired_spills = Vec::new();
        {
            let mut cells = self.inner.cells.lock().await;
            if cells.remove(&self.cell_id).is_none() {
                return finalized_termination;
            }
            if event.is_some() {
                let mut terminal = self
                    .inner
                    .terminal_cells
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                // Prefer confirmation if publication settled during transfer;
                // otherwise the publisher may replace the inline receipt later.
                // Snapshot recovery stores an unobserved yield attached to
                // completion. Live replay keeps the two observation boundaries.
                let candidate = if !state.snapshot_has_initial_yield()
                    && let Some(completed) = self.inner.durable_state.get()
                        .and_then(|durable| durable.completed_cell(self.cell_id.as_str()))
                {
                    durability_confirmed = true;
                    let bytes = completed.retained_bytes();
                    Some((Arc::new(CachedCellEvent::Durable(completed)), bytes))
                } else {
                    let inline = match event {
                        Some(ref fallback) if matches!(fallback.as_ref(), CellEvent::Completed { .. }) =>
                            state.shared_terminal_event().or(event),
                        _ => event,
                    };
                    inline.map(|event| {
                        let bytes = cell_event_resident_bytes(&event);
                        let inline = Arc::new(CachedCellEvent::Inline(event, bytes));
                        if let Some(admission) = (bytes > TERMINAL_CELL_CACHE_MAX_BYTES)
                            .then(|| self.admit_spill(bytes)).flatten()
                        {
                            pending_spill = Some((Arc::clone(&inline), bytes, admission));
                            (inline, 0)
                        } else {
                            (inline, bytes)
                        }
                    })
                };
                if let Some(candidate) = candidate {
                    if let Some(items) = pending_yield_items {
                        terminal.retain_initial_yield(self.cell_id.clone(), items);
                    }
                    terminal.insert_cached(self.cell_id.clone(), candidate, &mut retired_spills);
                }
            }
        }
        state.mark_terminal_transferred();
        let pending_spill = pending_spill.map(|(inline, bytes, admission)| (
            PendingTerminalSpill {
                inner: &self.inner,
                cell_id: &self.cell_id,
                inline,
                bytes,
                settled: false,
            },
            admission,
        ));
        if durability_confirmed {
            finalized_termination = None;
        }
        self.cell_permit.lock().await.take();
        self.inner.spawn_spill_cleanup(retired_spills);
        self.inner.delegate.cell_closed(&self.cell_id);
        if let Some((mut pending, admission)) = pending_spill {
            let source = Arc::clone(&pending.inline);
            let bytes = pending.bytes;
            let storage_tasks = self.inner.storage_tasks.clone();
            let byte_budget = Arc::clone(&self.inner.spill_bytes);
            let spill = self.inner.storage_tasks.spawn_blocking(move || {
                (source.spill(&storage_tasks, &byte_budget), admission)
            });
            let settled = tokio::time::timeout(TERMINAL_SPILL_TIMEOUT, spill).await;
            let replacement = match &settled {
                Ok(Ok((Ok(Some(spilled)), _))) => (Arc::clone(spilled), 0),
                Ok(Ok((Err(error), _))) => {
                    tracing::warn!(target: super::TRACE_TARGET, %error, bytes, "terminal cache spill failed; retaining inline");
                    (Arc::clone(&pending.inline), bytes)
                }
                _ => (Arc::clone(&pending.inline), bytes),
            };
            // A timed-out worker owns cleanup, not cache publication. Keep any
            // returned admission until the pending entry settles.
            pending.finish(replacement);
        }
        finalized_termination
    }
}

fn snapshot_precommit_timeout(event: CellEvent) -> CellEvent {
    storage_failure_event(
        event,
        "snapshot commit deadline expired; no values committed".into(),
    )
}

fn storage_rejected_event(event: CellEvent) -> CellEvent {
    storage_failure_event(event, stored_value_limit_message())
}

#[derive(serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum StoreCommitFailure {
    Rejected,
    Unknown,
}

fn storage_failure_event(event: CellEvent, limit_error: String) -> CellEvent {
    storage_failure_event_with_status(event, limit_error, StoreCommitFailure::Rejected)
}

fn storage_failure_event_with_status(
    event: CellEvent,
    limit_error: String,
    status: StoreCommitFailure,
) -> CellEvent {
    match event {
        CellEvent::Completed {
            content_items,
            error_text,
            output_loss,
        } => {
            let recovery = match status {
                StoreCommitFailure::Rejected =>
                    "inspect retained nested call receipts; recompute only the rejected named-state transaction",
                StoreCommitFailure::Unknown =>
                    "inspect current named state and retained nested call receipts; durability is unconfirmed, so do not assume a rejected transaction or replay the cell",
            };
            // This is a rejected local transaction, not rollback of nested
            // tools, or an uncertain durable publication of committed values.
            // Preserve the distinction across both session transports.
            let error_text = Some(serde_json::json!({
                "kind": "code_mode_store_commit_failure",
                "version": 1,
                "store_commit": status,
                "message": limit_error,
                "script_error": error_text,
                "external_effects_rolled_back": false,
                "automatic_replay_allowed": false,
                "recovery": recovery,
            }).to_string());
            CellEvent::Completed {
                content_items,
                error_text,
                output_loss,
            }
        }
        event => event,
    }
}
