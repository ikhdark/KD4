//! Packet observation custody, output budgeting, and terminal settlement.

use std::sync::Arc;

use codex_code_mode::CellId;
use codex_code_mode::WaitOutcome;

use super::CodeModePacketReceipt;
use super::CodeModeService;

#[derive(Clone)]
pub(super) struct CellDispatchLease {
    state: Arc<CellDispatchLeaseState>,
}

struct CellDispatchLeaseState {
    session: Arc<crate::session::session::Session>,
    cell_id: CellId,
    keep_open: std::sync::atomic::AtomicBool,
}

impl CellDispatchLease {
    pub(super) fn new(
        session: Arc<crate::session::session::Session>,
        cell_id: CellId,
    ) -> Self {
        Self {
            state: Arc::new(CellDispatchLeaseState {
                session,
                cell_id,
                keep_open: std::sync::atomic::AtomicBool::new(false),
            }),
        }
    }

    /// Decide custody before fallible presentation. Missing cells have no
    /// live dispatch, but neither a miss nor an observation error proves that
    /// the script never ran. A transport error leaves the cell recoverable.
    pub(super) fn observe(&self, result: Result<WaitOutcome, String>) -> (WaitOutcome, bool) {
        let (outcome, observation_failed) = match result {
            Ok(outcome @ WaitOutcome::LiveCell(_)) => (outcome, false),
            Ok(outcome @ WaitOutcome::MissingCell(_)) => (outcome, true),
            Err(error) => {
                let response = super::runtime_response::observation_error_response(
                    &self.state.cell_id,
                    error,
                );
                (WaitOutcome::LiveCell(response), true)
            }
        };
        if let WaitOutcome::LiveCell(response) = &outcome
            && (observation_failed || !response.is_terminal())
        {
            self.state.keep_open.store(true, std::sync::atomic::Ordering::Release);
        }
        (outcome, observation_failed)
    }
}

impl Drop for CellDispatchLeaseState {
    fn drop(&mut self) {
        if !self.keep_open.load(std::sync::atomic::Ordering::Acquire) {
            self.session
                .services
                .code_mode_service
                .finish_cell_dispatch(&self.cell_id);
        }
    }
}

impl CodeModeService {
    pub(crate) fn record_cell_parent_call_id(&self, cell_id: &CellId, call_id: &str, source: Option<&str>) {
        // A local guard can skip publication without throwing. The runtime's
        // error-only draft store never sees that case. Keep large candidates
        // off the user's store and out of the packet until terminal observation.
        // Syntax is only a hint, never evidence of what actually ran.
        let draft = source.filter(|code| {
            (2048..=128 * 1024).contains(&code.len())
                && (code.contains("apply_patch_plan") || code.contains("tools.apply_patch"))
                && (code.contains("load(") || code.contains("read_files(") || code.contains("read_sources("))
                && code.split("if").skip(1).any(|tail| tail.trim_start().starts_with('('))
        }).map(str::to_owned);
        // A fast cell can already have been sealed by a concurrent observer.
        // Never shadow its receipt with an empty packet in the active map.
        if let Some(metrics) = self.lock_packets()
            .metrics_mut(cell_id.as_str())
        {
            metrics.parent_call_id = Some(call_id.to_string());
            metrics.edit_draft = draft;
        }
    }

    pub(super) fn seal_completed_cells(&self) {
        for cell_id in self.dispatch_broker.take_closed_cells() {
            // Move the packet and its parent together under the admission guard.
            let mut admission = self.lock_packets();
            if let Some(packet) = admission.cells.remove(cell_id.as_str()) {
                admission.terminal_cells.insert(cell_id.to_string(), packet);
            }
        }
    }

    // This transfers observation custody only. The broker/runtime remain closed
    // and cannot dispatch new actions on behalf of a terminal receipt.
    pub(super) fn restore_terminal_packet(&self, cell_id: &str) {
        self.lock_packets()
            .restore_terminal(cell_id);
    }

    pub(crate) fn record_output_budget(&self, cell_id: &CellId, budget: Option<usize>, explicit: bool) {
        let mut admission = self.lock_packets();
        admission.restore_terminal(cell_id.as_str());
        if let Some(metrics) = admission.cells.get_mut(cell_id.as_str())
            && budget.is_some()
        {
            metrics.output_budget = budget;
            metrics.output_budget_explicit = explicit;
        }
    }

    /// Gives a `cell_recovery` read's `tokens` room beyond the cell's own
    /// budget, up to the exec ceiling. Kept for the cell like a pragma.
    pub(crate) fn raise_output_budget(&self, cell_id: &str, tokens: usize) {
        if let Some(metrics) = self.lock_packets()
            .cells
            .get_mut(cell_id)
        {
            let base = metrics
                .output_budget
                .unwrap_or_default()
                .max(codex_code_mode::DEFAULT_MAX_OUTPUT_TOKENS_PER_EXEC_CALL);
            metrics.output_budget = Some(
                base.saturating_add(tokens)
                    .min(codex_code_mode::MAX_OUTPUT_TOKENS_PER_EXEC_CALL),
            );
        }
    }

    /// Attributes a completed in-cell `read_tool_output` recovery to the
    /// cell's next delivered packet. A closed packet is not recreated.
    pub(crate) fn record_packet_tool_output_recovery(&self, cell_id: &str) {
        if let Some(metrics) = self.lock_packets()
            .cells
            .get_mut(cell_id)
        {
            metrics.tool_output_recovery_count =
                metrics.tool_output_recovery_count.saturating_add(1);
        }
    }

    pub(crate) fn output_budget(&self, cell_id: &str) -> Option<usize> {
        let admission = self.lock_packets();
        admission.metrics(cell_id).and_then(|metrics| metrics.output_budget)
    }

    pub(crate) fn cell_parent_call_id(&self, cell_id: &CellId) -> Option<String> {
        self.lock_packets()
            .metrics(cell_id.as_str())
            .and_then(|metrics| metrics.parent_call_id.clone())
    }

    pub(crate) fn finish_cell_dispatch(&self, cell_id: &CellId) {
        self.dispatch_broker.close_cell(cell_id);
        // Only registration creates packet state. Accepted child operations
        // keep their own cleanup owner, but cannot recreate a closed packet.
        {
            let mut admission = self.lock_packets();
            if let Some(metrics) = admission.cells.remove(cell_id.as_str()).or_else(|| admission.terminal_cells.remove(cell_id.as_str()))
                && !metrics.delivery_retired
                && !metrics.delivery_recovery.is_empty()
                && let Some(turn_id) = metrics.turn_id
            {
                let closed = admission.closed_recovery.entry(turn_id).or_default();
                if let Some(primary) = closed.first_mut() {
                    let mut conflicting = std::collections::HashMap::new();
                    for (id, coverage) in metrics.delivery_recovery {
                        match primary.entry(id) {
                            std::collections::hash_map::Entry::Vacant(entry) => {
                                entry.insert(coverage);
                            }
                            std::collections::hash_map::Entry::Occupied(mut entry)
                                if entry.get().sha256 == coverage.sha256
                                    && entry.get().bytes == coverage.bytes =>
                            {
                                entry.get_mut().merge_matching(coverage);
                                if entry.get().recovered() {
                                    entry.remove();
                                }
                            }
                            std::collections::hash_map::Entry::Occupied(entry) => {
                                // Disagreeing canonical spaces can never
                                // satisfy each other, even for the same ID.
                                conflicting.insert(entry.key().clone(), coverage);
                            }
                        }
                    }
                    if !conflicting.is_empty() {
                        closed.push(conflicting);
                    }
                } else {
                    closed.push(metrics.delivery_recovery);
                }
            }
        }
    }

    async fn flush_packet_retention(&self, cell_id: &CellId) {
        // Snapshot without removing the tail: cancellation of a wait must not
        // break ordering, and a live cell may enqueue more work during a yield.
        let tail = self.lock_packets()
            .metrics(cell_id.as_str())
            .and_then(|metrics| metrics.retention_tail.clone());
        if let Some(tail) = tail {
            tail.await;
        }
    }

    pub(super) async fn observe_packet_retention(
        &self,
        cell_id: &CellId,
        terminating: bool,
        cancellation: &tokio_util::sync::CancellationToken,
    ) -> bool {
        let flush = self.flush_packet_retention(cell_id);
        tokio::pin!(flush);
        tokio::select! {
            biased;
            _ = &mut flush => true,
            _ = cancellation.cancelled() => false,
            _ = async {
                if terminating { tokio::time::sleep(std::time::Duration::from_millis(100)).await; }
                else { std::future::pending::<()>().await; }
            } => false,
        }
    }

    pub(super) fn record_input_refusal(&self, cell_id: &CellId) {
        if let Some(metrics) = self.lock_packets().metrics_mut(cell_id.as_str()) {
            metrics.input_change_refusals += 1;
            metrics.delivery_blocked = true;
        }
    }

    pub(super) fn finish_packet(&self, cell_id: &str, retain_terminal: bool) -> CodeModePacketReceipt {
        let mut admission = self.lock_packets();
        admission.restore_terminal(cell_id);
        // Piggyback meaningful transitions on an already-requested packet.
        // No polling task, notification, model wakeup, or guessed queue rank.
        let mut unsettled_nested_calls = Vec::new();
        let mut nested_call_transitions = Vec::new();
        if let Some(metrics) = admission.cells.get_mut(cell_id) {
            for pending in metrics.pending_calls.values_mut() {
                let observation = pending.dispatch.execution_observation();
                let mut entry = pending.identity.clone();
                entry["execution"] = observation.clone();
                if pending.native_read_without_hooks {
                    entry["effects"] = serde_json::json!(codex_protocol::tool_failure::ToolEffectsState::None);
                }
                if pending.last_observation.as_ref() != Some(&observation) {
                    nested_call_transitions.push(entry.clone());
                    pending.last_observation = Some(observation);
                }
                unsettled_nested_calls.push(entry);
            }
        }
        let metrics = admission
            .cells
            .get_mut(cell_id)
            .map(|metrics| {
                let next_nested_ordinal = metrics.next_nested_ordinal;
                let mut packet = std::mem::take(metrics);
                metrics.receipt_permit = packet.receipt_permit.take();
                metrics.parent_call_id = packet.parent_call_id.take();
                // Preserve a candidate through intermediate yields, including
                // a guard awaiting read-only lookups. Only the terminal packet
                // can prove that every admitted operation was effect-free.
                if retain_terminal {
                    metrics.edit_draft = packet.edit_draft.take();
                }
                // A steered observer may leave storage or native callbacks
                // pending. Keep their reservations until an observed drain;
                // a slow disk must not let a new packet over-admit effects.
                metrics.recovery_metadata_bytes = if packet
                    .retention_tail
                    .as_ref()
                    .is_some_and(|tail| tail.peek().is_none())
                {
                    packet.recovery_metadata_bytes
                } else {
                    packet.pending_calls.values().map(|call| call.metadata_bytes).sum()
                };
                metrics.pending_calls = std::mem::take(&mut packet.pending_calls);
                // A result may be recorded before its callback can publish the
                // preview. Keep both with the same packet, including the inline
                // charge, across yields or interrupted observation.
                if retain_terminal {
                    for (&ordinal, call) in &metrics.pending_calls {
                        if let Some(entry) = packet.nested_recovery.remove(&ordinal) {
                            metrics.inline_recovery_bytes += call.inline_bytes;
                            metrics.nested_recovery.insert(ordinal, entry);
                        }
                    }
                }
                metrics.retention_tail = packet.retention_tail.take();
                metrics.archive_tail = packet.archive_tail.take();
                metrics.archive_pending = packet.archive_pending.take();
                // Live output and steering can cross outstanding child calls.
                // Drain response data, but keep registration order for the cell.
                metrics.next_nested_ordinal = next_nested_ordinal;
                metrics.settled_no_effect_calls = packet.settled_no_effect_calls;
                metrics.output_budget = packet.output_budget;
                metrics.output_budget_explicit = packet.output_budget_explicit;
                metrics.turn_id = packet.turn_id.take();
                metrics.delivery_retired = packet.delivery_retired;
                metrics.delivery_intent = packet.delivery_intent.take();
                metrics.delivery_blocked = packet.delivery_blocked;
                metrics.pending_delivery_observations =
                    std::mem::take(&mut packet.pending_delivery_observations);
                metrics.delivery_recovery = std::mem::take(&mut packet.delivery_recovery);
                if metrics.delivery_intent.is_some() {
                    metrics.command_states = packet.command_states.iter()
                        .filter(|state| !super::command_control::command_state_proven_success(state))
                        .cloned()
                        .collect();
                }
                if retain_terminal {
                    // The eventual failure may be observed by a later wait.
                    metrics.process_handles.clone_from(&packet.process_handles);
                    metrics.first_required_terminal = packet.first_required_terminal.clone();
                }
                packet
            });
        let owner_observed = metrics.is_some();
        let mut metrics = metrics.unwrap_or_default();
        if metrics.input_change_refusals != 0 {
            metrics.post_tool_use_feedback.push(super::FunctionCallOutputContentItem::InputText {
                text: format!(
                    "Input changed. Calls stopped before dispatch: {}. Preserve prior results; reconcile the new input before resuming unfinished work in a new cell.",
                    metrics.input_change_refusals,
                ),
            });
        }
        metrics
            .nested_results
            .sort_unstable_by_key(|result| result.ordinal);
        nested_call_transitions.append(&mut metrics.settled_call_transitions);
        CodeModePacketReceipt {
            owner_observed,
            edit_draft: metrics.edit_draft,
            command_states: metrics.command_states,
            process_handles: metrics.process_handles,
            post_tool_use_feedback: metrics.post_tool_use_feedback,
            nested_results: metrics.nested_results,
            nested_recovery: metrics.nested_recovery,
            omitted_nested_result_count: metrics.omitted_nested_result_count,
            first_required_terminal: metrics.first_required_terminal,
            tool_output_recovery_count: metrics.tool_output_recovery_count,
            output_budget: metrics.output_budget,
            output_budget_explicit: metrics.output_budget_explicit,
            unsettled_nested_calls,
            nested_call_transitions,
            unobserved_settlements: metrics.unobserved_settlements,
            omitted_unobserved_settlement_count: metrics.omitted_unobserved_settlement_count,
            nested_calls_admitted: metrics.next_nested_ordinal,
            settled_no_effect_calls: metrics.settled_no_effect_calls,
        }
    }
}
