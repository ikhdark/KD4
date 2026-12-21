//! Settle direct responses and attribute repeated failures across tool calls.

use codex_config::schema::canonicalize as canonicalize_json;
use codex_protocol::models::ResponseInputItem;
use codex_tools::ToolExecutor;
use codex_tools::ToolOutputOutcome;
use codex_tools::ToolOutputOutcomeContext;
use serde_json::Value;

use crate::tools::context::ToolDispatchSettlement;

use super::ExplicitCompletion;
use super::SamplingRequestSignalCollector;
use super::SamplingToolOutcome;
use super::SamplingToolOutcomeKind;
use super::StructuredActionIdentity;
use super::tool_outcomes::bounded_validation_detail;
use super::tool_outcomes::response_evidence_identity;
use super::tool_outcomes::response_output_text;
use super::tool_outcomes::sampling_plan;
use super::tool_outcomes::serialized_evidence_identity;
use super::tool_outcomes::unstructured_failure_recovery;
use super::tool_outcomes::validation_failure_excerpt;

impl SamplingRequestSignalCollector {
    pub(super) fn failure_recovery_evidence(&self) -> Vec<Value> {
        let state = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let wrappers = state.wrapper_ordinals();
        state.outcomes.iter()
            .filter(|outcome| outcome.is_failure_evidence() && !wrappers.contains(&outcome.ordinal))
            .map(|outcome| serde_json::json!({
                "ordinal": outcome.ordinal,
                "cell_id": outcome.code_mode_cell_id,
                "failure_fingerprint": outcome.failure_fingerprint,
                "action_identity": state.structured_actions.get(&outcome.ordinal).map(|action| &action.identity),
                "owner_receipt": outcome.failure_recovery,
                "recovery_evidence": if outcome.failure_recovery.is_some() { "observed" } else { "unavailable" },
            }))
            .collect()
    }

    /// Turn-scoped identity of a settled failure. Operation history proving an
    /// unchanged repeat (unchanged_failure_repeat_of) gives it the identity of
    /// the predecessor it repeats. A failure without an owner signature also
    /// repeats an earlier one with the same action and failure content against
    /// the same observed request state (`failure`: action and content). Every
    /// other failure keeps `own`. Only the registry's settlement can supply
    /// attempt history; producer content is compared as diagnostic data.
    pub(super) fn settle_failure_identity(
        &self,
        call_id: Option<&str>,
        settlement: Option<&ToolDispatchSettlement>,
        own: String,
        failure: Option<(&StructuredActionIdentity, &Value)>,
    ) -> (String, bool) {
        let previous = call_id
            .zip(settlement)
            .and_then(|(call_id, settlement)| unchanged_failure_repeat_of(settlement, call_id));
        let content_key = failure
            .filter(|_| is_unclassified_failure_instance(&own))
            .and_then(|(action, content)| {
                serialized_evidence_identity(&(
                    &action.evidence_identity,
                    canonicalize_json(content),
                    &self.observed_state,
                ))
            });
        let Some(ledger) = self.dispatch_ledger.as_ref() else {
            return (own, previous.is_some());
        };
        let mut ledger = ledger
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let content_previous = content_key
            .as_ref()
            .and_then(|key| ledger.content_failure_identities.get(key).cloned());
        let repeated = previous.is_some() || content_previous.is_some();
        let identity = previous
            .and_then(|previous| ledger.failure_identities.get(previous).cloned())
            .or(content_previous)
            .unwrap_or(own);
        if let Some(key) = content_key {
            ledger
                .content_failure_identities
                .entry(key)
                .or_insert_with(|| identity.clone());
        }
        if let Some(call_id) = call_id {
            ledger
                .failure_identities
                .insert(call_id.to_string(), identity.clone());
        }
        (identity, repeated)
    }

    /// The call ID and structured action registered for a direct call ordinal.
    fn registered_call(&self, ordinal: u64) -> (Option<String>, Option<StructuredActionIdentity>) {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let call_id = state.call_for_ordinal(ordinal).cloned();
        (call_id, state.structured_actions.get(&ordinal).cloned())
    }

    /// Request ordinals restart at zero, so they alone do not identify an instance.
    fn direct_failure_instance(&self, call_id: Option<&str>, ordinal: u64) -> String {
        match call_id {
            Some(call_id) => format!("direct_tool.unclassified_instance.{call_id}"),
            None => format!(
                "direct_tool.unclassified_instance.{}.{ordinal}",
                self.request_ordinal
            ),
        }
    }

    pub(crate) fn record_failure(
        &self,
        ordinal: u64,
        failure: &str,
        failure_is_terminal: bool,
        settlement: Option<&ToolDispatchSettlement>,
        owner_failure: Option<&codex_protocol::tool_failure::ToolFailure>,
    ) {
        let mut outcome =
            SamplingToolOutcome::plain(ordinal, SamplingToolOutcomeKind::Failure, None);
        let (call_id, action) = self.registered_call(ordinal);
        let own = dispatch_failure_fingerprint(settlement, call_id.as_deref())
            .unwrap_or_else(|| self.direct_failure_instance(call_id.as_deref(), ordinal));
        let owner_failure = dispatch_failure_value(settlement, owner_failure);
        let content = owner_failure.clone().unwrap_or_else(|| Value::String(failure.to_string()));
        let (fingerprint, repeated) = self.settle_failure_identity(
            call_id.as_deref(),
            settlement,
            own,
            action.as_ref().map(|action| (action, &content)),
        );
        outcome.failure_fingerprint = Some(fingerprint);
        outcome.failure_is_terminal = failure_is_terminal;
        outcome.failure_recovery = Some(owner_failure.unwrap_or_else(|| unstructured_failure_recovery(failure)));
        outcome.failure_repeats_unchanged_attempt = repeated;
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // A handler error has no native execution result. Preserve the tool
        // failure, but do not manufacture an executed validation failure from
        // its launch-time command classification.
        state.validation_ordinals.remove(&ordinal);
        state.outcomes.push(outcome);
    }

    /// The task owner supplies the message, never the model-visible tool output.
    /// Check the resolved runtime only after all dispatches have drained: the
    /// turn seal alone cannot attribute a handoff to one of several calls.
    pub(crate) fn offer_direct_receipt_handoff(
        &self,
        sealed: &crate::agent::task_coordinator::AuthoredReceiptSealed,
        hooks: &codex_hooks::Hooks,
    ) {
        let submit = crate::tools::handlers::multi_agents_v2::SubmitAgentReceiptHandler.tool_name();
        // Tool hooks can attach context or reject a result without changing
        // its success status. Leave their interpretation to the worker.
        if hooks.has_pre_tool_use_handler_for(&submit.name, &[])
            || !hooks.plan_post_tool_use(&submit.name, &[]).is_empty()
        {
            return;
        }
        let mut state = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let [outcome] = state.outcomes.as_slice() else {
            return;
        };
        if state.registered_count != 1
            || state.runtime_semantics.len() != 1
            || !state.runtime_semantics.contains_key(&submit)
            || state.code_mode_nested_tool_count != 0
            || outcome.nested_in_code_mode
            || outcome.kind != SamplingToolOutcomeKind::Success
            || state.call_for_ordinal(outcome.ordinal).is_none()
            || state.explicit_completion.is_some()
        {
            return;
        }
        state.explicit_completion = Some(ExplicitCompletion {
            ordinal: outcome.ordinal,
            message: sealed.handoff.clone(),
            text_tokens: codex_utils_output_truncation::model_token_count(&sealed.handoff),
            delivery_verified: false,
        });
    }

    pub(crate) fn record_response_result(
        &self,
        ordinal: u64,
        outcome_context: ToolOutputOutcomeContext,
        signal: Option<Value>,
        response: &ResponseInputItem,
        canonical_artifact_required: bool,
        settlement: Option<&ToolDispatchSettlement>,
    ) {
        if signal.as_ref().is_some_and(|signal| signal["validation_policy_refusal"] == true) {
            // Policy denial did not execute. It is neither a failed check nor
            // busy admission, and cannot create repair or replay authority.
            let mut state = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            state.validation_ordinals.remove(&ordinal);
            let mut outcome = SamplingToolOutcome::from_signal(
                ordinal, ToolOutputOutcomeContext::new(ToolOutputOutcome::Skipped), None, None,
            );
            outcome.kind = SamplingToolOutcomeKind::Skipped;
            state.outcomes.push(outcome);
            return;
        }
        let plan = sampling_plan(signal.as_ref());
        let mut outcome =
            SamplingToolOutcome::from_signal(ordinal, outcome_context, plan, signal.as_ref());
        if outcome.is_failure_evidence()
            && let Some(text) = response_output_text(response)
        {
            outcome.validation_failure_excerpt = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|value| validation_failure_excerpt(&value))
                .or_else(|| Some(bounded_validation_detail(&text)));
            outcome.failure_recovery = dispatch_failure_value(settlement, None)
                .or(outcome.failure_recovery)
                .or_else(|| Some(unstructured_failure_recovery(&text)));
        }
        if outcome.is_failure_evidence() {
            let call_id = response_call_id(response);
            let own = dispatch_failure_fingerprint(settlement, call_id)
                .unwrap_or_else(|| self.direct_failure_instance(call_id, ordinal));
            let content = outcome.source_evidence.clone().or_else(|| response_failure_content(response));
            let action = self.registered_call(ordinal).1;
            let (fingerprint, repeated) = self.settle_failure_identity(
                call_id,
                settlement,
                own,
                action.as_ref().zip(content.as_ref()),
            );
            outcome.failure_fingerprint = Some(fingerprint);
            outcome.failure_repeats_unchanged_attempt = repeated;
        }
        let evidence_identity = outcome
            .observation_identity()
            .or_else(|| response_evidence_identity(response));
        outcome.canonical_artifact_required = canonical_artifact_required;
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.observe_command_validation(ordinal, signal.as_ref());
        if outcome.kind == SamplingToolOutcomeKind::Success
            && (state
                .code_mode_call_ordinals
                .values()
                .any(|value| *value == ordinal)
                || state
                    .code_mode_cell_owners
                    .values()
                    .any(|value| *value == ordinal))
            && let Some(message) = signal
                .as_ref()
                .and_then(|signal| signal.get("explicit_completion_message"))
                .and_then(Value::as_str)
                .filter(|message| !message.trim().is_empty())
            && let Some(text_tokens) = signal
                .as_ref()
                .and_then(|signal| signal.get("explicit_completion_text_tokens"))
                .and_then(Value::as_u64)
                .and_then(|tokens| usize::try_from(tokens).ok())
        {
            if state
                .explicit_completion
                .as_ref()
                .is_some_and(|completion| completion.ordinal != ordinal)
            {
                state.conflicting_explicit_completions = true;
            }
            state.explicit_completion = Some(ExplicitCompletion {
                ordinal,
                message: message.to_string(),
                text_tokens,
                delivery_verified: signal.as_ref().is_some_and(|signal| {
                    signal["explicit_completion_delivery_verified"] == true
                }),
            });
        }

        if outcome.kind == SamplingToolOutcomeKind::Success
            && let Some(id) = signal.as_ref()
                .and_then(|signal| signal.get("accepted_decision_id"))
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
        {
            state.accepted_decisions.insert(id.to_owned());
        }

        if outcome.kind == SamplingToolOutcomeKind::Success
            && !canonical_artifact_required
            && let Some(message) = signal.as_ref()
                .and_then(|signal| signal.get("artifact_handoff_completion"))
                .and_then(Value::as_str)
            && !message.is_empty()
        {
            state.artifact_handoff_completion = Some((ordinal, message.to_owned()));
        }

        state.saw_canonical_artifact_requirement |= canonical_artifact_required;
        state.outcomes.push(outcome);
        if let Some(evidence_identity) = evidence_identity {
            state.evidence_items.insert(ordinal, evidence_identity);
        }
    }
}

pub(super) fn dispatch_failure_fingerprint(
    settlement: Option<&ToolDispatchSettlement>,
    call_id: Option<&str>,
) -> Option<String> {
    settlement?
        .operation_history(call_id?)?
        .pointer("/instance/fingerprint")
        .and_then(Value::as_str)
        .filter(|fingerprint| !fingerprint.is_empty())
        .map(str::to_owned)
}

pub(super) fn dispatch_failure_value(
    settlement: Option<&ToolDispatchSettlement>,
    typed_fallback: Option<&codex_protocol::tool_failure::ToolFailure>,
) -> Option<Value> {
    serde_json::to_value(settlement.and_then(ToolDispatchSettlement::failure).or(typed_fallback)?).ok()
}

/// Fallback identities given to failures without an owner failure signature
/// (registry, direct dispatch and Code Mode); each names one call or instance.
fn is_unclassified_failure_instance(fingerprint: &str) -> bool {
    [
        "tool_failure.unclassified_instance.",
        "direct_tool.unclassified_instance.",
        "code_mode.unclassified_instance.",
    ]
    .iter()
    .any(|prefix| fingerprint.starts_with(prefix))
}

fn response_call_id(response: &ResponseInputItem) -> Option<&str> {
    match response {
        ResponseInputItem::FunctionCallOutput { call_id, .. }
        | ResponseInputItem::McpToolCallOutput { call_id, .. }
        | ResponseInputItem::CustomToolCallOutput { call_id, .. }
        | ResponseInputItem::ToolSearchOutput { call_id, .. } => Some(call_id.as_str()),
        ResponseInputItem::Message { .. } => None,
    }
}

/// Compare producer content as data, before the registry adds display advice.
fn response_failure_content(response: &ResponseInputItem) -> Option<Value> {
    match response {
        ResponseInputItem::FunctionCallOutput { output, .. }
        | ResponseInputItem::CustomToolCallOutput { output, .. } => match &output.body {
            codex_protocol::models::FunctionCallOutputBody::Text(text) => Some(
                serde_json::from_str::<Value>(text)
                    .ok()
                    .filter(Value::is_object)
                    .unwrap_or_else(|| Value::String(text.clone())),
            ),
            codex_protocol::models::FunctionCallOutputBody::ContentItems(items) => {
                serde_json::to_value(items).ok()
            }
        },
        ResponseInputItem::McpToolCallOutput { output, .. } => {
            serde_json::to_value((&output.content, &output.structured_content, &output.is_error)).ok()
        }
        ResponseInputItem::ToolSearchOutput { .. } | ResponseInputItem::Message { .. } => None,
    }
}

/// Operation history (grouped by exact operation and input) proves that this
/// call's failure repeats its predecessor: same observed state and
/// configuration, no success since, the same outcome and an identical settled
/// typed owner failure (code, message and effect state). Returns the
/// predecessor's call ID. History is accepted only for `call_id`. Failures
/// without a typed owner failure carry no comparable content in the history,
/// so it cannot prove them; the caller compares their content instead.
/// Similar diagnostics never qualify, and the history's coarse-failure
/// fingerprint policy is unchanged.
fn unchanged_failure_repeat_of<'a>(
    settlement: &'a ToolDispatchSettlement,
    call_id: &str,
) -> Option<&'a str> {
    let history = settlement.operation_history(call_id)?;
    let instance = history.get("instance")?;
    let previous = history.get("last_unsuccessful_attempt")?;
    let owner = previous.get("owner_failure").filter(|owner| !owner.is_null());
    let count = |key: &str| history.get(key).and_then(Value::as_u64);
    let identical = match (dispatch_failure_value(Some(settlement), None), owner) {
        (Some(failure), Some(owner)) => ["code", "message"]
            .iter()
            .all(|key| failure.get(*key).is_some() && failure.get(*key) == owner.get(*key))
            && ["execution_state", "effects", "live_operations", "retry_safe"]
                .iter()
                .all(|key| failure.get(*key) == owner.get(*key)),
        _ => false,
    };
    let repeated = identical
        && instance["outcome"].is_string()
        && previous["outcome"] == instance["outcome"]
        && instance["effective_input_known"] == true
        && previous["same_observed_state"] == true
        && count("unchanged_unsuccessful_attempt_count").is_some_and(|count| count > 0)
        && count("previous_attempt_count") == count("previous_unsuccessful_attempt_count")
        && !instance["input_revision"].is_null()
        && previous["parameters_revision"] == instance["input_revision"]
        && previous["strategy"] == instance["strategy"]
        && previous["failure_code"] == instance["failure_code"];
    repeated.then(|| previous["call_id"].as_str()).flatten()
}
