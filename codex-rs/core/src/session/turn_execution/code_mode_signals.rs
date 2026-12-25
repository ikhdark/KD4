//! Attribute nested Code Mode outcomes and source dependencies to their request.

use std::collections::BTreeSet;
use std::sync::atomic::Ordering;

use codex_tools::ToolName;
use codex_tools::ToolPayload;
use serde_json::Value;

use crate::tool_history::SourceDependencyV1;
use crate::tools::context::ToolDispatchSettlement;

use super::SamplingRequestSignalCollector;
use super::SamplingToolOutcome;
use super::SamplingToolOutcomeKind;
use super::WaitOwnerAdapter;
use super::action_identity::canonical_tool_action;
use super::action_identity::is_wait_tool;
use super::action_identity::structured_action_identity_from_canonical;
use super::action_identity::tool_name_matches;
use super::completion::authoritative_wait_observation;
use super::completion::delivered_agent_progress;
use super::response_settlement::dispatch_failure_fingerprint;
use super::response_settlement::dispatch_failure_value;
use super::tool_outcomes::sampling_plan;
use super::tool_outcomes::unstructured_failure_recovery;
use super::tool_outcomes::validation_failure_excerpt;
use super::tool_outcomes::value_evidence_identity;
use codex_protocol::protocol::TurnTimingDeterministicContinuationReceipt;
use codex_tools::ToolOutputOutcomeContext;

impl SamplingRequestSignalCollector {
    pub(crate) fn record_code_mode_parent(&self, cell_id: &str, parent_call_id: Option<&str>) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(ordinal) = parent_call_id
            .and_then(|parent| state.code_mode_call_ordinals.get(parent))
            .copied()
        {
            state
                .code_mode_cell_owners
                .insert(cell_id.to_string(), ordinal);
        }
    }


    pub(crate) fn record_code_mode_result_for_call(
        &self,
        call_id: Option<&str>,
        result: CodeModeToolResult<'_>,
    ) {
        let CodeModeToolResult {
            cell_id,
            tool_name,
            payload,
            source_dependencies,
            outcome_context,
            signal,
            result,
            settlement,
            canonical_artifact_required,
            scoped_artifact_recovery,
            scoped_wait_recovery,
        } = result;
        let ordinal = self.next_ordinal.fetch_add(1, Ordering::Relaxed);
        let plan = sampling_plan(signal);
        let mut outcome = SamplingToolOutcome::from_signal(ordinal, outcome_context, plan, signal);
        let canonical = canonical_tool_action(payload);
        let structured_action =
            structured_action_identity_from_canonical(tool_name, payload, &canonical);
        if outcome.is_failure_evidence() {
            outcome.validation_failure_excerpt = validation_failure_excerpt(result);
            outcome.failure_recovery = dispatch_failure_value(settlement, None).or(outcome.failure_recovery);
            let own = dispatch_failure_fingerprint(settlement, call_id).unwrap_or_else(|| {
                format!("code_mode.unclassified_instance.{}.{ordinal}", call_id.unwrap_or(cell_id))
            });
            let content = outcome
                .source_evidence
                .clone()
                .unwrap_or_else(|| result.clone());
            let (fingerprint, repeated) = self.settle_failure_identity(
                call_id,
                settlement,
                own,
                structured_action.as_ref().map(|action| (action, &content)),
            );
            outcome.failure_fingerprint = Some(fingerprint);
            outcome.failure_repeats_unchanged_attempt = repeated;
        }
        outcome.canonical_artifact_required = canonical_artifact_required;
        outcome.nested_in_code_mode = true;
        outcome.scoped_artifact_recovery = scoped_artifact_recovery;
        outcome.scoped_wait_recovery = scoped_wait_recovery;
        outcome.code_mode_cell_id = Some(cell_id.to_string());
        let semantics = self.runtime_semantics(tool_name);
        let validation = Self::validation_semantics(semantics, &canonical.value);
        let evidence_identity = outcome
            .observation_identity()
            .or_else(|| value_evidence_identity(result));
        // As on the direct path, only the registered agent wait owner delivers
        // child progress; a same-named tool without that semantics does not.
        let agent_deliveries = if semantics.coordination
            && tool_name_matches(tool_name, "wait_agent")
            && outcome.kind == SamplingToolOutcomeKind::Success
        {
            delivered_agent_progress(result)
        } else {
            Vec::new()
        };
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.code_mode_nested_tool_count = state.code_mode_nested_tool_count.saturating_add(1);
        state.agent_deliveries.extend(agent_deliveries);
        if let Some(call_id) = call_id {
            state.register_call_ordinal(call_id, ordinal);
        }
        state.register_tool_action(ordinal, tool_name, &canonical.value, semantics, validation);
        if semantics.coordination && tool_name_matches(tool_name, "wait_agent") {
            state.dependency_wait_ordinals.insert(ordinal);
        }
        state.accumulate_code_mode_source_dependencies(cell_id, source_dependencies);
        if state.settled && (semantics.native_command || tool_name_matches(tool_name, "write_stdin")) {
            self.late_commands.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
                .push((self.request_ordinal, std::sync::Arc::clone(&self.state), state.outcomes.len()));
        }
        state.record_response_outcome(outcome, signal, evidence_identity);
        if let Some(structured_action) = structured_action {
            state.structured_actions.insert(ordinal, structured_action);
        }
        if !is_wait_tool(tool_name) {
            return;
        }
        if let Some(observation) = authoritative_wait_observation(
            WaitOwnerAdapter::CodeModeCell,
            tool_name,
            payload,
            signal,
            Some(result),
        ) {
            state.authoritative_wait_observations.push(observation);
        }
    }

    pub(crate) fn code_mode_source_dependencies(
        &self,
        cell_id: &str,
    ) -> Option<BTreeSet<SourceDependencyV1>> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .code_mode_source_dependencies
            .get(cell_id)
            .cloned()
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "a nested failure carries its call, action, dependencies and failure evidence together"
    )]
    pub(crate) fn record_code_mode_failure(
        &self,
        cell_id: &str,
        call_id: &str,
        tool_name: &ToolName,
        payload: Option<&ToolPayload>,
        source_dependencies: Option<BTreeSet<SourceDependencyV1>>,
        settlement: Option<&ToolDispatchSettlement>,
        failure_message: &str,
        failure: Option<&codex_protocol::tool_failure::ToolFailure>,
        scoped_wait_recovery: bool,
    ) {
        let ordinal = self.next_ordinal.fetch_add(1, Ordering::Relaxed);
        let mut outcome =
            SamplingToolOutcome::plain(ordinal, SamplingToolOutcomeKind::Failure, None);
        outcome.scoped_wait_recovery = scoped_wait_recovery;
        let canonical = payload.map(canonical_tool_action);
        let structured_action = payload
            .zip(canonical.as_ref())
            .and_then(|(payload, canonical)| {
                structured_action_identity_from_canonical(tool_name, payload, canonical)
            });
        let failure_fingerprint = dispatch_failure_fingerprint(settlement, Some(call_id))
            .unwrap_or_else(|| format!("code_mode.unclassified_instance.{call_id}"));
        let owner_failure = dispatch_failure_value(settlement, failure);
        let content = owner_failure.clone().unwrap_or_else(|| Value::String(failure_message.to_string()));
        let (failure_fingerprint, repeated) = self.settle_failure_identity(
            Some(call_id),
            settlement,
            failure_fingerprint,
            structured_action.as_ref().map(|action| (action, &content)),
        );
        outcome.failure_fingerprint = Some(failure_fingerprint);
        outcome.failure_recovery = Some(owner_failure.unwrap_or_else(|| unstructured_failure_recovery(failure_message)));
        outcome.failure_repeats_unchanged_attempt = repeated;
        outcome.nested_in_code_mode = true;
        outcome.code_mode_cell_id = Some(cell_id.to_string());
        let semantics = self.runtime_semantics(tool_name);
        let validation = canonical
            .as_ref()
            .map(|canonical| Self::validation_semantics(semantics, &canonical.value))
            .unwrap_or_default();
        let mutation = payload.is_some() && semantics.mutation;
        let coordination = payload.is_some() && semantics.coordination;
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.code_mode_nested_tool_count = state.code_mode_nested_tool_count.saturating_add(1);
        state.saw_artifact_read |= tool_name_matches(tool_name, "read_tool_output");
        state.saw_validation |= validation;
        state.saw_mutation |= mutation;
        state.saw_coordination |= coordination;
        if semantics.native_command
            && let Some(canonical) = canonical.as_ref()
        {
            state.record_validation_check(ordinal, tool_name, &canonical.value);
        }
        // As in `record_failure`: a nested handler error has no native
        // execution result, so it is a tool failure, not a failed check.
        state.validation_ordinals.remove(&ordinal);
        state.accumulate_code_mode_source_dependencies(cell_id, source_dependencies);
        state.outcomes.push(outcome);
        if let Some(structured_action) = structured_action {
            state.structured_actions.insert(ordinal, structured_action);
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct PendingOwnerDrainedContinuation {
    pub(crate) preserved_content: Vec<Value>,
    pub(crate) receipt: TurnTimingDeterministicContinuationReceipt,
}

pub(crate) struct CodeModeToolResult<'a> {
    pub(crate) cell_id: &'a str,
    pub(crate) tool_name: &'a ToolName,
    pub(crate) payload: &'a ToolPayload,
    pub(crate) source_dependencies: Option<BTreeSet<SourceDependencyV1>>,
    pub(crate) outcome_context: ToolOutputOutcomeContext,
    pub(crate) signal: Option<&'a Value>,
    pub(crate) result: &'a Value,
    pub(crate) settlement: Option<&'a ToolDispatchSettlement>,
    pub(crate) canonical_artifact_required: bool,
    pub(crate) scoped_artifact_recovery: bool,
    pub(crate) scoped_wait_recovery: bool,
}
