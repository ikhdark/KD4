//! Owns the evidence held for each cell between deliveries.

use std::collections::HashMap;
use std::sync::Arc;

use codex_protocol::models::FunctionCallOutputContentItem;
use serde::Serialize;
use serde_json::Value as JsonValue;

use crate::tools::parallel::required_terminal::RequiredToolTerminalCause;
use super::delivery::CodeModeDeliveryIntent;
use super::delivery::DeliveryObservation;
use super::delivery::RetainedDeliveryAnswer;
use super::delivery_recovery::DeliveryArtifactCoverage;
use super::receipt_status::no_effects;
use super::runtime_response::plan_notes::PlanNotes;
use super::runtime_response::silent_failures::ReturnedFailure;

#[derive(Default)]
pub(super) struct CodeModePacketAdmission {
    pub(super) cells: HashMap<String, CodeModePacketMetrics>,
    pub(super) terminal_cells: HashMap<String, CodeModePacketMetrics>,
    // Closed cells release execution state, not unresolved evidence. Keep only
    // exact recovery descriptors; the artifact owner retains the actual bytes.
    pub(super) closed_recovery: HashMap<String, Vec<HashMap<String, DeliveryArtifactCoverage>>>,
    // By turn: the latest answer refused only for pending evidence recovery.
    pub(super) retained_answers: HashMap<String, RetainedDeliveryAnswer>,
}

impl CodeModePacketAdmission {
    /// Move a sealed cell's packet back into `cells`. Callers that then read
    /// `cells` must do so under the same guard; otherwise a concurrent seal can
    /// move the packet back to `terminal_cells` in between.
    pub(super) fn restore_terminal(&mut self, cell_id: &str) {
        if let Some(packet) = self.terminal_cells.remove(cell_id) {
            self.cells.insert(cell_id.to_string(), packet);
        }
    }

    pub(super) fn metrics(&self, cell_id: &str) -> Option<&CodeModePacketMetrics> {
        self.cells.get(cell_id).or_else(|| self.terminal_cells.get(cell_id))
    }

    pub(super) fn metrics_mut(&mut self, cell_id: &str) -> Option<&mut CodeModePacketMetrics> {
        self.cells.get_mut(cell_id).or_else(|| self.terminal_cells.get_mut(cell_id))
    }

    pub(super) fn turn_cells<'a>(&'a self, turn_id: &'a str) -> impl Iterator<Item = &'a CodeModePacketMetrics> {
        self.cells.values().chain(self.terminal_cells.values())
            .filter(move |cell| cell.turn_id.as_deref() == Some(turn_id))
    }

    pub(super) fn turn_recovery_maps<'a>(
        &'a self,
        turn_id: &'a str,
    ) -> impl Iterator<Item = &'a HashMap<String, DeliveryArtifactCoverage>> {
        self.turn_cells(turn_id)
            .map(|metrics| &metrics.delivery_recovery)
            .chain(self.closed_recovery.get(turn_id).into_iter().flatten())
    }

    pub(super) fn turn_cells_mut<'a>(&'a mut self, turn_id: &'a str) -> impl Iterator<Item = &'a mut CodeModePacketMetrics> {
        self.cells.values_mut().chain(self.terminal_cells.values_mut())
            .filter(move |cell| cell.turn_id.as_deref() == Some(turn_id))
    }
}

pub(super) type PacketRetentionTail = futures::future::Shared<futures::future::BoxFuture<'static, ()>>;

#[derive(Default)]
pub(super) struct CodeModePacketMetrics {
    pub(super) receipt_permit: Option<Arc<tokio::sync::OwnedSemaphorePermit>>,
    pub(super) archive_tail: Option<PacketRetentionTail>,
    pub(super) archive_pending: Option<Arc<std::sync::atomic::AtomicUsize>>,
    // Stays with the receipt across yields, sealing and later observation.
    pub(super) parent_call_id: Option<String>,
    pub(super) edit_draft: Option<String>,
    pub(super) retention_tail: Option<PacketRetentionTail>,
    pub(super) turn_id: Option<String>,
    pub(super) delivery_retired: bool,
    pub(super) output_budget: Option<usize>,
    pub(super) output_budget_explicit: bool,
    pub(super) delivery_intent: Option<CodeModeDeliveryIntent>,
    pub(super) delivery_blocked: bool,
    pub(super) pending_delivery_observations: std::collections::HashSet<(u32, uuid::Uuid)>,
    pub(super) delivery_recovery: HashMap<String, DeliveryArtifactCoverage>,
    pub(super) command_states: Vec<JsonValue>,
    pub(super) process_handles: std::collections::BTreeSet<(u32, uuid::Uuid)>,
    pub(super) next_nested_ordinal: usize,
    /// When the cell sent its first nested call.
    pub(super) first_call_at: Option<std::time::SystemTime>,
    // Cumulative owner proof, independent of bounded packet presentation.
    pub(super) settled_calls: SettledCalls,
    // Pre-admission steering is neither a started call nor a failed tool.
    pub(super) input_change_refusals: usize,
    pub(super) post_tool_use_feedback: Vec<FunctionCallOutputContentItem>,
    pub(super) nested_results: Vec<CodeModeNestedResultEvidence>,
    pub(super) nested_recovery: std::collections::BTreeMap<usize, JsonValue>,
    pub(super) inline_recovery_bytes: usize,
    pub(super) recovery_metadata_bytes: usize,
    /// Reservations of settled calls whose artifact reference is not final yet.
    pub(super) unsettled_reservations: HashMap<usize, usize>,
    /// Charge and name each admitted call until the callback settles.
    pub(super) pending_calls: std::collections::BTreeMap<usize, PendingNestedCall>,
    pub(super) settled_call_transitions: Vec<JsonValue>,
    /// Settled outcomes the script never observed: its wait was cancelled
    /// (wrapper deadline or cell end) and it saw only an error.
    pub(super) unobserved_settlements: Vec<FunctionCallOutputContentItem>,
    pub(super) omitted_unobserved_settlement_count: usize,
    pub(super) returned_failures: Vec<ReturnedFailure>,
    pub(super) plan_notes: Vec<PlanNotes>,
    pub(super) omitted_nested_result_count: usize,
    pub(super) first_required_terminal: Option<CodeModeNestedTerminal>,
    /// `read_tool_output` recoveries completed in this cell since its last
    /// delivered packet. That delivery is the only projection the recovered
    /// evidence crosses after its own bounded read.
    pub(super) tool_output_recovery_count: u32,
}

/// How the finished calls of a cell ended. It covers the whole cell, while one
/// packet holds only the results since the last yield.
#[derive(Clone, Default)]
pub(super) struct SettledCalls {
    /// Calls whose owner proved that they changed nothing.
    pub(super) without_effects: usize,
    /// Names of the other calls, in the order they finished.
    pub(super) with_possible_effects: Vec<String>,
    pub(super) any_failed: bool,
}

impl SettledCalls {
    pub(super) fn count(&self) -> usize {
        self.without_effects + self.with_possible_effects.len()
    }
}

pub(super) struct PendingNestedCall {
    pub(super) continuation_reserved: bool,
    pub(super) metadata_bytes: usize,
    pub(super) inline_bytes: usize,
    pub(super) identity: JsonValue,
    pub(super) dispatch: Arc<crate::tools::context::ToolDispatchState>,
    pub(super) last_observation: Option<JsonValue>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct CodeModeNestedTerminal {
    pub(super) ordinal: usize,
    pub(super) cause: RequiredToolTerminalCause,
    pub(super) message: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(super) struct CodeModeNestedResultEvidence {
    pub(super) failed: bool,
    #[serde(skip)]
    pub(super) patch_advisory: Option<String>,
    #[serde(skip)]
    pub(super) returned_failure: Option<ReturnedFailure>,
    #[serde(skip)]
    pub(super) plan_notes: Option<PlanNotes>,
    #[serde(skip)]
    pub(super) command_state: Option<JsonValue>,
    #[serde(skip)]
    pub(super) output_fingerprints: Vec<(String, usize, [u8; 32])>,
    #[serde(skip)]
    pub(super) printed_read_projection: Option<String>,
    #[serde(skip)]
    pub(super) failure_identity: Option<JsonValue>,
    #[serde(skip)]
    pub(super) delivery_observation: Option<DeliveryObservation>,
    #[serde(skip)]
    pub(super) ordinal: usize,
    pub(super) call_id: String,
    pub(super) parent_call_id: Option<String>,
    pub(super) parent_cell_id: String,
    pub(super) runtime_tool_call_id: String,
    pub(super) tool_name: String,
    pub(super) output: String,
    pub(super) output_truncated: bool,
}

pub(super) struct CodeModePacketReceipt {
    pub(super) owner_observed: bool,
    pub(super) edit_draft: Option<String>,
    pub(super) command_states: Vec<JsonValue>,
    pub(super) process_handles: std::collections::BTreeSet<(u32, uuid::Uuid)>,
    pub(super) post_tool_use_feedback: Vec<FunctionCallOutputContentItem>,
    pub(super) nested_results: Vec<CodeModeNestedResultEvidence>,
    pub(super) nested_recovery: std::collections::BTreeMap<usize, JsonValue>,
    pub(super) omitted_nested_result_count: usize,
    pub(super) first_required_terminal: Option<CodeModeNestedTerminal>,
    pub(super) tool_output_recovery_count: u32,
    pub(super) output_budget: Option<usize>,
    pub(super) output_budget_explicit: bool,
    pub(super) unsettled_nested_calls: Vec<JsonValue>,
    pub(super) nested_call_transitions: Vec<JsonValue>,
    pub(super) unobserved_settlements: Vec<FunctionCallOutputContentItem>,
    pub(super) omitted_unobserved_settlement_count: usize,
    pub(super) returned_failures: Vec<ReturnedFailure>,
    pub(super) plan_notes: Vec<PlanNotes>,
    /// Nested calls this cell has admitted so far; zero proves none ever started.
    pub(super) nested_calls_admitted: usize,
    pub(super) first_call_at: Option<std::time::SystemTime>,
    pub(super) settled_calls: SettledCalls,
}

impl CodeModePacketReceipt {
    pub(super) fn pending_effects_possible(&self) -> bool {
        !self.unsettled_nested_calls.iter().all(no_effects)
    }
}
