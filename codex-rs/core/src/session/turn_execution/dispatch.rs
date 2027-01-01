//! Register deterministic dispatch and record suppressed calls and accepted continuations.

use std::sync::atomic::Ordering;

use codex_protocol::protocol::TurnTimingDeterministicContinuationReceipt;
use codex_tools::ToolName;
use codex_tools::ToolPayload;
use serde_json::Value;

use super::SamplingRequestSignalCollector;
use super::SamplingRequestSignalState;
use super::action_identity::canonical_tool_action;
use super::action_identity::deterministic_action_identity;
use super::action_identity::is_wait_tool;
use super::action_identity::structured_action_identity_from_canonical;
use super::action_identity::tool_name_matches;
use crate::turn_timing::TurnTimingState;
use std::collections::BTreeMap;
use std::sync::Arc;

impl SamplingRequestSignalState {
    pub(super) fn register_tool_action(
        &mut self,
        ordinal: u64,
        tool_name: &ToolName,
        arguments: &Value,
        semantics: crate::tools::registry::ToolSemanticCapabilities,
    ) {
        self.register_wait_action(ordinal, tool_name, arguments);
        self.saw_artifact_read |= tool_name_matches(tool_name, "read_tool_output");
        self.saw_mutation |= semantics.mutation;
        self.saw_coordination |= semantics.coordination;
    }

    fn register_wait_action(
        &mut self,
        ordinal: u64,
        tool_name: &ToolName,
        arguments: &Value,
    ) {
        let interact = tool_name_matches(tool_name, "write_stdin");
        let group_wait = tool_name_matches(tool_name, "wait_processes");
        if interact || group_wait {
            self.process_monitor_ordinals.insert(ordinal);
        }
        // Sending EOF and terminating a process both require empty chars,
        // but neither is a passive wait. A group wait is observation only:
        // it never collects the result of a command.
        let passive_interaction = interact
            && arguments.is_object()
            && arguments.get("chars").is_none_or(|chars| chars == "")
            && arguments["terminate"] != true
            && arguments["close_stdin"] != true;
        if is_wait_tool(tool_name) || group_wait || passive_interaction {
            self.wait_call_count = self.wait_call_count.saturating_add(1);
        }
    }
}

impl SamplingRequestSignalCollector {
    pub(crate) fn register_deterministic_tool_call(
        &self,
        tool_name: &ToolName,
        payload: &ToolPayload,
        current_call_id: &str,
    ) -> SamplingToolCallRegistration {
        let ordinal = self.next_ordinal.fetch_add(1, Ordering::Relaxed);
        let direct_code_mode_exec = crate::tools::code_mode::is_exec_tool_name(tool_name);
        let canonical = canonical_tool_action(payload);
        let action_identity = deterministic_action_identity(tool_name, &canonical);
        let structured_action =
            structured_action_identity_from_canonical(tool_name, payload, &canonical);
        let semantics = self.runtime_semantics(tool_name);

        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.registered_count = state.registered_count.saturating_add(1);
        state.register_call_ordinal(current_call_id, ordinal);

        state.register_tool_action(ordinal, tool_name, &canonical.value, semantics);
        if semantics.coordination && tool_name_matches(tool_name, "wait_agent") {
            state.dependency_wait_ordinals.insert(ordinal);
            state.wait_call_count = state.wait_call_count.saturating_add(1);
        }
        if direct_code_mode_exec {
            state.direct_code_mode_exec_count = state.direct_code_mode_exec_count.saturating_add(1);
            state
                .code_mode_call_ordinals
                .insert(current_call_id.to_string(), ordinal);
        } else if crate::tools::code_mode::is_orchestration_tool_name(tool_name)
            && let Some(cell_id) = canonical.value.get("cell_id").and_then(Value::as_str)
        {
            state
                .code_mode_cell_owners
                .insert(cell_id.to_string(), ordinal);
        }
        if let Some(structured_action) = structured_action {
            state.structured_actions.insert(ordinal, structured_action);
        }

        SamplingToolCallRegistration {
            ordinal,

        }
    }

    pub(crate) fn record_accepted_deterministic_continuation_receipts(
        &self,
        receipts: &[TurnTimingDeterministicContinuationReceipt],
    ) {
        if receipts.is_empty() {
            return;
        }
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state
                .deterministic_continuation_receipts
                .extend(receipts.iter().filter_map(|receipt| {
                    (receipt.suppressed_continuation_count > 0)
                        .then(|| receipt.runtime_identity())
                        .flatten()
                }));
        }
        if let Some(ledger) = &self.dispatch_ledger {
            let ledger = ledger
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            ledger
                .timing
                .record_accepted_deterministic_continuation_receipts(receipts);
        }
    }
}

pub(super) struct DeterministicDispatchLedger {

    /// Settled failure call ID -> failure identity. A proven unchanged repeat
    /// takes its predecessor's identity, so a chain of repeats stays one cycle.
    pub(super) failure_identities: BTreeMap<String, String>,
    /// Failures without an owner signature: (action, failure content, observed
    /// state at request start) -> first identity. History cannot prove these
    /// repeats because every command advances its observed-state revision.
    pub(super) content_failure_identities: BTreeMap<String, String>,

    pub(super) timing: Arc<TurnTimingState>,
}

impl DeterministicDispatchLedger {
    pub(super) fn new(timing: Arc<TurnTimingState>) -> Self {
        Self {

            failure_identities: BTreeMap::new(),
            content_failure_identities: BTreeMap::new(),

            timing,
        }
    }
}

pub(crate) struct SamplingToolCallRegistration {
    pub(crate) ordinal: u64,

}
