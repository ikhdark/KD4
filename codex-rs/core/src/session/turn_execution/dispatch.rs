//! Register deterministic dispatch and record suppressed calls and accepted continuations.

use std::sync::atomic::Ordering;

use codex_protocol::models::ResponseInputItem;
use codex_protocol::protocol::TurnTimingDeterministicContinuationReceipt;
use codex_tools::ToolName;
use codex_tools::ToolPayload;
use serde_json::Value;

use super::SamplingRequestSignalCollector;
use super::SamplingRequestSignalState;
use super::SamplingToolOutcome;
use super::SamplingToolOutcomeKind;
use super::StructuredActionClass;
use super::action_identity::canonical_tool_action;
use super::action_identity::deterministic_action_identity;
use super::action_identity::is_wait_tool;
use super::action_identity::structured_action_identity_from_canonical;
use super::action_identity::tool_name_matches;
use super::tool_outcomes::response_evidence_identity;
use crate::turn_timing::TurnTimingState;
use std::collections::BTreeMap;
use std::sync::Arc;
use super::wait_owner::BlockedWaitGuard;

impl SamplingRequestSignalState {
    pub(super) fn register_tool_action(
        &mut self,
        ordinal: u64,
        tool_name: &ToolName,
        arguments: &Value,
        semantics: crate::tools::registry::ToolSemanticCapabilities,
        validation: bool,
    ) {
        self.register_wait_action(ordinal, tool_name, arguments);
        self.saw_artifact_read |= tool_name_matches(tool_name, "read_tool_output");
        self.saw_validation |= validation;
        self.saw_mutation |= semantics.mutation;
        self.saw_coordination |= semantics.coordination;
        if semantics.native_command || tool_name_matches(tool_name, "write_stdin") {
            self.record_validation_check(ordinal, tool_name, arguments);
        }
        if validation {
            self.validation_ordinals.insert(ordinal);
        }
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
        // it never supplies the command collection proof used by validation.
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
    pub(crate) fn register_deterministic_tool_call_with_reuse(
        &self,
        tool_name: &ToolName,
        payload: &ToolPayload,
        current_call_id: &str,
        failure_reuse: crate::tools::registry::TerminalFailureReuse,
    ) -> SamplingToolCallRegistration {
        let ordinal = self.next_ordinal.fetch_add(1, Ordering::Relaxed);
        let direct_code_mode_exec = crate::tools::code_mode::is_exec_tool_name(tool_name);
        let canonical = canonical_tool_action(payload);
        let action_identity = deterministic_action_identity(tool_name, &canonical);
        let structured_action =
            structured_action_identity_from_canonical(tool_name, payload, &canonical);
        let semantics = self.runtime_semantics(tool_name);
        let validation = Self::validation_semantics(semantics, &canonical.value);

        let (blocked_wait_guard, suppressed_failure) = self
            .dispatch_ledger
            .as_ref()
            .map(|ledger| {
                let ledger = ledger
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let blocked_wait_guard = action_identity.as_ref().and_then(|action_identity| {
                    ledger
                        .blocked_wait_gate
                        .as_ref()
                        .filter(|gate| gate.action_identity == *action_identity)
                        .map(|gate| gate.guard.clone())
                });
                let suppressed_failure = structured_action
                    .as_ref()
                    .filter(|_| failure_reuse != crate::tools::registry::TerminalFailureReuse::Never)
                    .and_then(|action| {
                        ledger
                            .repeated_failure_gate
                            .as_ref()
                            .filter(|gate| gate.state_revision == self.request_state_revision)
                            .filter(|gate| gate.action_identity == action.identity)
                            .map(|gate| SuppressedFailureGuard {
                                failure_fingerprint: gate.failure_fingerprint.clone(),
                            })
                            .or_else(|| {
                                (failure_reuse == crate::tools::registry::TerminalFailureReuse::RequestRevisionAndJsonSyntax
                                    && action.class == StructuredActionClass::InvalidArguments)
                                    .then(|| ledger.argument_syntax_failures.get(&action.identity))
                                    .flatten()
                                    .map(|fingerprint| SuppressedFailureGuard {
                                        failure_fingerprint: fingerprint.clone(),
                                    })
                            })
                    });
                (blocked_wait_guard, suppressed_failure)
            })
            .unwrap_or_default();

        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.registered_count = state.registered_count.saturating_add(1);
        state.register_call_ordinal(current_call_id, ordinal);

        state.register_tool_action(ordinal, tool_name, &canonical.value, semantics, validation);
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
            blocked_wait_guard,
            suppressed_failure,

        }
    }

    pub(crate) fn clear_blocked_wait_guard(&self, owner: &str, state_revision: &str) {
        let Some(ledger) = self.dispatch_ledger.as_ref() else {
            return;
        };
        let mut ledger = ledger
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if ledger.blocked_wait_gate.as_ref().is_some_and(|gate| {
            gate.guard.owner == owner && gate.guard.state_revision == state_revision
        }) {
            ledger.blocked_wait_gate = None;
        }
    }

    pub(crate) fn record_suppressed_result(&self, ordinal: u64, response: &ResponseInputItem) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.outcomes.push(SamplingToolOutcome::plain(
            ordinal,
            SamplingToolOutcomeKind::Blocked,
            None,
        ));
        if let Some(evidence_identity) = response_evidence_identity(response) {
            state.evidence_items.insert(ordinal, evidence_identity);
        }
        state.suppressed_blocked_wait = true;
    }

    pub(crate) fn record_suppressed_failure(&self, ordinal: u64, failure_fingerprint: &str) {
        let mut outcome =
            SamplingToolOutcome::plain(ordinal, SamplingToolOutcomeKind::Failure, None);
        outcome.failure_fingerprint = Some(failure_fingerprint.to_string());
        outcome.failure_is_terminal = true;
        outcome.failure_diagnosis_reused = true;
        outcome.failure_recovery = self.dispatch_ledger.as_ref().and_then(|ledger| {
            ledger.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
                .repeated_failure_gate.as_ref()
                .filter(|gate| gate.failure_fingerprint == failure_fingerprint)
                .and_then(|gate| gate.failure_recovery.clone())
        });
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.outcomes.push(outcome);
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

#[derive(Clone, Debug)]
pub(super) struct BlockedWaitGate {
    pub(super) action_identity: String,
    pub(super) guard: BlockedWaitGuard,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct SuppressedFailureGuard {
    pub(crate) failure_fingerprint: String,
}

#[derive(Clone, Debug)]
pub(super) struct RepeatedFailureGate {
    pub(super) state_revision: String,
    pub(super) action_identity: String,
    pub(super) failure_fingerprint: String,
    pub(super) failure_recovery: Option<Value>,
}

pub(super) struct DeterministicDispatchLedger {
    pub(super) blocked_wait_gate: Option<BlockedWaitGate>,
    pub(super) repeated_failure_gate: Option<RepeatedFailureGate>,
    pub(super) argument_syntax_failures: BTreeMap<String, String>,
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
            blocked_wait_gate: None,
            repeated_failure_gate: None,
            argument_syntax_failures: BTreeMap::new(),
            failure_identities: BTreeMap::new(),
            content_failure_identities: BTreeMap::new(),

            timing,
        }
    }
}

pub(crate) struct SamplingToolCallRegistration {
    pub(crate) ordinal: u64,
    pub(crate) blocked_wait_guard: Option<BlockedWaitGuard>,
    pub(crate) suppressed_failure: Option<SuppressedFailureGuard>,

}
