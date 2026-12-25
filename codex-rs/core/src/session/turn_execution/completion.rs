//! Resolve authoritative waits and tool-owned completion candidates.

use std::collections::BTreeSet;

use codex_config::schema::canonicalize as canonicalize_json;
use codex_protocol::models::ResponseInputItem;
use codex_tools::ToolName;
use codex_tools::ToolPayload;
use serde::Deserialize;
use serde_json::Value;
use sha2::Digest;
use sha2::Sha256;

use super::AuthoritativeWaitDisposition;
use super::AuthoritativeWaitObservation;
use super::AuthoritativeWaitOwnerResult;
use super::SamplingRequestSignalCollector;
use super::SamplingRequestSignalState;
use super::SamplingToolOutcome;
use super::SamplingToolOutcomeKind;
use super::WaitOwnerAdapter;
use super::action_identity::canonical_tool_action;
use super::action_identity::canonical_tool_payload;
use super::action_identity::tool_name_matches;
use super::tool_outcomes::canonical_authoritative_result;

impl SamplingRequestSignalState {
    /// A duplicate outcome must not stand in for a still-pending sibling or nested call.
    fn all_outcomes_recorded(&self) -> bool {
        let expected = self.registered_count.saturating_add(self.code_mode_nested_tool_count);
        self.outcomes.len() == expected
            && self.outcomes.iter().map(|outcome| outcome.ordinal).collect::<BTreeSet<_>>().len()
                == expected
    }
}

impl SamplingRequestSignalCollector {
    pub(crate) fn record_direct_wait_owner_result(
        &self,
        validated_owner_path: bool,
        tool_name: &ToolName,
        payload: &ToolPayload,
        signal: Option<&Value>,
        response: &ResponseInputItem,
    ) {
        if !validated_owner_path || !tool_name_matches(tool_name, "wait_agent") {
            return;
        }
        let result = canonical_authoritative_result(response);
        let deliveries = result
            .as_ref()
            .map(delivered_agent_progress)
            .unwrap_or_default();
        if !deliveries.is_empty() {
            self.state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .agent_deliveries
                .extend(deliveries);
        }
        if let Some(observation) = authoritative_wait_observation(
            WaitOwnerAdapter::MultiAgentV2,
            tool_name,
            payload,
            signal,
            result.as_ref(),
        ) {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.direct_wait_agent_count = state.direct_wait_agent_count.saturating_add(1);
            state.authoritative_wait_observations.push(observation);
        }
    }

    pub(super) fn authoritative_wait_observation(&self) -> Option<AuthoritativeWaitObservation> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let plan_calls = state
            .outcomes
            .iter()
            .filter(|outcome| {
                outcome.kind == SamplingToolOutcomeKind::Success && outcome.plan.is_some()
            })
            .count();
        let observation = state.authoritative_wait_observations.first()?;
        let owner_calls = state.authoritative_wait_observations.len();
        // Identical owner/revision/action/acceptance receipts can be joined
        // without another semantic decision. Different owners or partial
        // receipts require an explicit parent (for example an opt-in delivery
        // cell that awaits every dependency and constructs the final result).
        if !state
            .authoritative_wait_observations
            .iter()
            .all(|other| other == observation)
        {
            return None;
        }
        let direct_owner = state.registered_count == owner_calls + plan_calls
            && state.direct_wait_agent_count == owner_calls
            && state.direct_code_mode_exec_count == 0
            && state.code_mode_nested_tool_count == 0;
        let code_mode_owner = state.registered_count == 1
            && state.direct_wait_agent_count == 0
            && state.direct_code_mode_exec_count == 1
            && state.code_mode_nested_tool_count == owner_calls + plan_calls;
        if !(direct_owner || code_mode_owner) {
            return None;
        }
        if observation.disposition == AuthoritativeWaitDisposition::Terminal
            && !observation.result.adapter.is_dependency()
        {
            if !state.all_outcomes_recorded()
                || state.outcomes.iter().any(|outcome| {
                    outcome.kind != SamplingToolOutcomeKind::Success
                        || outcome.canonical_artifact_required
                        || outcome.background_process_id.is_some()
                })
            {
                return None;
            }
        }
        Some(observation.clone())
    }

    pub(super) fn suppressed_blocked_wait(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .suppressed_blocked_wait
    }

    pub(crate) fn reconciled_only_plan_status(&self, revision: &str) -> bool {
        let state = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let [first, rest @ ..] = state.outcomes.as_slice() else {
            return false;
        };
        if state.registered_count != 1
            || state.explicit_completion.is_some()
            || state.outcomes.iter().any(|outcome| {
                outcome.kind != SamplingToolOutcomeKind::Success
                    || outcome.background_process_id.is_some()
                    || outcome.canonical_artifact_required
            })
        {
            return false;
        }
        let is_update = |outcome: &SamplingToolOutcome| {
            !outcome.review_gap && outcome.plan.is_some()
                && outcome.plan_status_revision.as_deref() == Some(revision)
        };
        match rest {
            [] => state.code_mode_nested_tool_count == 0
                && !first.nested_in_code_mode
                && is_update(first),
            [second] if state.direct_code_mode_exec_count == 1 && state.code_mode_nested_tool_count == 1 => {
                let (nested, wrapper) = if first.nested_in_code_mode { (first, second) } else { (second, first) };
                nested.nested_in_code_mode
                    && !wrapper.nested_in_code_mode
                    && wrapper.quiet_code_mode_result
                    && wrapper.ordinal != nested.ordinal
                    && nested.code_mode_cell_id.as_ref()
                        .and_then(|cell| state.code_mode_cell_owners.get(cell)) == Some(&wrapper.ordinal)
                    && is_update(nested)
            }
            _ => false,
        }
    }

    pub(crate) fn has_native_completion_candidate(&self) -> bool {
        self.explicit_completion().is_some()
            || self.artifact_handoff_completion().is_some()
            || self.authoritative_wait_observation().is_some_and(|observation| {
                observation.disposition == AuthoritativeWaitDisposition::Terminal
                    && observation.result.surfaceable_message.is_some()
            })
    }

    pub(super) fn artifact_handoff_completion(&self) -> Option<AuthoritativeWaitOwnerResult> {
        let state = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let (ordinal, message) = state.artifact_handoff_completion.as_ref()?;
        let [outcome] = state.outcomes.as_slice() else {
            return None;
        };
        // The native handoff is terminal only when it has no sibling or
        // nested action in the sample that could require interpretation.
        if state.registered_count != 1 || state.code_mode_nested_tool_count != 0
            || outcome.ordinal != *ordinal
            || outcome.kind != SamplingToolOutcomeKind::Success
            || outcome.nested_in_code_mode || outcome.background_process_id.is_some()
        {
            return None;
        }
        let source_call_id = state.call_for_ordinal(*ordinal).cloned()?;
        Some(AuthoritativeWaitOwnerResult {
            source_call_id: Some(source_call_id),
            adapter: WaitOwnerAdapter::ArtifactHandoff,
            value: serde_json::from_str(message).ok()?,
            surfaceable_message: Some(message.clone()),
            surfaceable_text_tokens: None,
        })
    }

    /// Once sibling calls have drained, the answer must still describe the
    /// candidate admitted by the specific delivering exec or wait call.
    pub(crate) async fn settle_delivery_scope(
        &self,
        session: &crate::session::Session,
        turn: &crate::session::TurnContext,
        tracker: &crate::tools::context::SharedTurnDiffTracker,
    ) -> Option<crate::session::candidate_review::DeliveryScope> {
        let scope = {
            let state = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let delivery = state.explicit_completion.as_ref()?;
            if !delivery.delivery_verified || state.conflicting_explicit_completions {
                return None;
            }
            state.call_for_ordinal(delivery.ordinal)
                .and_then(|call| crate::session::candidate_review::DeliveryScope::take(turn, call))
        };
        if let Some(scope) = scope && scope.is_current(session, turn, tracker).await {
            return Some(scope);
        }
        self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner).explicit_completion = None;
        None
    }

    pub(crate) fn explicit_completion(&self) -> Option<AuthoritativeWaitOwnerResult> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let ExplicitCompletion {
            ordinal,
            message,
            text_tokens,
            delivery_verified,
        } = state.explicit_completion.as_ref()?;
        let admitted_cell = |outcome: &SamplingToolOutcome| {
            outcome.nested_in_code_mode
                && outcome
                    .code_mode_cell_id
                    .as_ref()
                    .and_then(|cell| state.code_mode_cell_owners.get(cell))
                    == Some(ordinal)
        };
        // A model-authored delivery intent is an explicit final response, not a
        // guess that an arbitrary successful tool completed the user's task.
        // Every registered sibling and nested call must be accounted for. A
        // yielded command is settled only by a later successful observation of
        // that same process; its original running receipt remains evidence.
        if state.conflicting_explicit_completions
            || !state.all_outcomes_recorded()
            || state.outcomes.iter().any(|outcome| {
                // Only this delivery's own cell rechecked its nested plan results
                // after settlement. A sibling gap is not cleared by tool success.
                if *delivery_verified && outcome.review_gap && !admitted_cell(outcome) {
                    return true;
                }
                let successful_terminal = outcome.kind == SamplingToolOutcomeKind::Success
                    && outcome.background_process_id.is_none();
                let consumed_process = outcome.kind == SamplingToolOutcomeKind::Yielded
                    && outcome.background_process_id.is_some_and(|process_id| {
                        state.outcomes.iter().any(|later| {
                            later.ordinal > outcome.ordinal
                                && later.observed_process_id == Some(process_id)
                                && later.kind == SamplingToolOutcomeKind::Success
                                && later.background_process_id.is_none()
                                && (!later.canonical_artifact_required || admitted_cell(later))
                        })
                    });
                // Reuse settles a nested lookup in this exact cell. Keep it
                // skipped for validation; it cannot settle a live process or
                // prove a fresh check.
                let settled_reuse = outcome.kind == SamplingToolOutcomeKind::Skipped
                    && outcome.compilation_evidence_reused
                    && outcome.background_process_id.is_none()
                    && admitted_cell(outcome);
                // Only the verified answer from this cell can use the cell
                // owner's exact-range recovery proof. Keep the original read
                // failure for accounting and other completion paths.
                let settled_read = *delivery_verified
                    && outcome.kind == SamplingToolOutcomeKind::Failure
                    && outcome.scoped_artifact_recovery
                    && outcome.background_process_id.is_none()
                    && admitted_cell(outcome);
                // The cell owner only verifies delivery once a later exact
                // same-incarnation collection discharged the passive wait.
                let settled_wait = *delivery_verified && outcome.scoped_wait_recovery
                    && matches!(outcome.kind, SamplingToolOutcomeKind::RecoverableCancellation
                        | SamplingToolOutcomeKind::Failure) && admitted_cell(outcome);
                (!successful_terminal && !consumed_process && !settled_reuse && !settled_read && !settled_wait)
                        // The cell owner admits nested evidence using recovered
                        // coverage, which survives empty-yield packet rollover.
                        || (outcome.canonical_artifact_required && !admitted_cell(outcome))
            })
            || state
                .outcomes
                .iter()
                .filter(|outcome| outcome.ordinal == *ordinal)
                .count()
                != 1
        {
            return None;
        }
        let adapter = if state.code_mode_call_ordinals.is_empty()
            && state.code_mode_cell_owners.is_empty()
        {
            WaitOwnerAdapter::AgentReceipt
        } else {
            WaitOwnerAdapter::CodeModeDelivery
        };
        Some(AuthoritativeWaitOwnerResult {
            source_call_id: state.call_for_ordinal(*ordinal).cloned(),
            adapter,
            value: serde_json::json!({"message": message}),
            surfaceable_message: Some(message.clone()),
            surfaceable_text_tokens: Some(*text_tokens),
        })
    }
}

pub(super) fn authoritative_wait_observation(
    expected_adapter: WaitOwnerAdapter,
    tool_name: &ToolName,
    payload: &ToolPayload,
    signal: Option<&Value>,
    result: Option<&Value>,
) -> Option<AuthoritativeWaitObservation> {
    let proof = signal?.get("authoritative_wait_owner_v1")?;
    if proof.get("adapter").and_then(Value::as_str) != Some(expected_adapter.as_str()) {
        return None;
    }
    let disposition = AuthoritativeWaitDisposition::from_proof(proof)?;
    let owner = proof.get("owner").and_then(Value::as_str)?.trim();
    let state_revision = proof.get("state_revision").and_then(Value::as_str)?.trim();
    let receipt_identity = proof
        .get("receipt_identity")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim();
    let surfaceable_message = (disposition == AuthoritativeWaitDisposition::Terminal)
        .then(|| {
            proof
                .get("surfaceable_message")
                .and_then(Value::as_str)
                .filter(|message| !message.trim().is_empty())
                .map(ToOwned::to_owned)
        })
        .flatten();
    if owner.is_empty() || state_revision.is_empty() {
        return None;
    }
    let action = canonical_tool_action(payload);
    let result = canonicalize_json(result?);
    let action_identity = format!(
        "{}\n{}",
        serde_json::to_string(tool_name).ok()?,
        action.identity_payload.as_deref()?,
    );
    let identity = serde_json::to_vec(&serde_json::json!({
        "adapter": expected_adapter.as_str(),
        "disposition": disposition,
        "owner": owner,
        "state_revision": state_revision,
        "action": canonical_tool_payload(&action),
        "receipt_identity": (disposition == AuthoritativeWaitDisposition::Terminal)
            .then_some(receipt_identity),
        "surfaceable_message": surfaceable_message,
    }))
    .ok()?;
    let assignment_ids = if expected_adapter == WaitOwnerAdapter::MultiAgentV2 {
        // Delivery deltas are cursor-relative, not the authoritative owner set.
        // A settled-owner observation may have no public deltas at all.
        let ids = proof.get("assignment_ids")?.as_array()?;
        if ids.is_empty() {
            return None;
        }
        ids.iter()
            .map(|id| id.as_str().map(ToOwned::to_owned))
            .collect::<Option<Vec<_>>>()?
    } else {
        result
            .get("typed_deltas")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|delta| delta.get("assignment_id").and_then(Value::as_str))
            .map(ToOwned::to_owned)
            .collect()
    };
    Some(AuthoritativeWaitObservation {
        disposition,
        identity: hex::encode(Sha256::digest(identity)),
        owner: owner.to_string(),
        state_revision: state_revision.to_string(),
        action_identity,
        result: AuthoritativeWaitOwnerResult {
            source_call_id: None,
            adapter: expected_adapter,
            value: result,
            surfaceable_message,
            surfaceable_text_tokens: None,
        },
        assignment_ids,
    })
}

/// Child progress that the agent wait owner delivered in `typed_deltas`. The
/// task store owns which observation kinds are meaningful progress: admission,
/// start and host-only diagnostics are lifecycle bookkeeping. Wake event IDs
/// let an explicit-cursor re-read of the same events stay non-novel.
pub(super) fn delivered_agent_progress(result: &Value) -> Vec<String> {
    result
        .get("typed_deltas")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|delta| {
            delta.get("reason").is_some_and(|reason| {
                codex_agent_task_store::ObservationKind::deserialize(reason)
                    .is_ok_and(codex_agent_task_store::ObservationKind::is_meaningful_progress)
            })
        })
        .filter_map(|delta| delta.get("event_id").and_then(Value::as_str))
        .map(|event_id| format!("agent_event:{event_id}"))
        .collect()
}

pub(super) struct ExplicitCompletion {
    pub(super) ordinal: u64,
    pub(super) message: String,
    pub(super) text_tokens: usize,
    pub(super) delivery_verified: bool,
}

impl SamplingRequestSignalCollector {
    pub(crate) fn completion_evidence_key(&self) -> Option<String> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let evidence = state
            .outcomes
            .iter()

            // Unrelated reads are not progress against a completion blocker.
            // The turn owner separately keys the actual candidate and revisions.
            .filter(|outcome| {
                state.validation_ordinals.contains(&outcome.ordinal)
            })
            .map(|outcome| {
                format!(
                    "{:?}:{:?}:{:?}:{}:{:?}",
                    outcome.kind,
                    outcome.source_evidence,
                    outcome.failure_fingerprint,
                    outcome.tests_executed,
                    state.evidence_items.get(&outcome.ordinal)
                )
            })
            .collect::<BTreeSet<_>>();
        (!evidence.is_empty())
            .then(|| hex::encode(Sha256::digest(format!("{evidence:?}").as_bytes())))
    }
}
