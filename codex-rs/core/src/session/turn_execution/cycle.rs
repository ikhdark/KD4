//! Classify deterministic request cycles and the purpose of a subsequent generation.

use std::sync::atomic::Ordering;

use codex_protocol::protocol::TurnTimingGenerationPurpose;
use serde_json::Value;
use sha2::Digest;
use sha2::Sha256;

use super::DeterministicCycle;
use super::DeterministicCycleKind;
use super::SamplingRequestBaselines;
use super::SamplingRequestSettledState;
use super::SamplingRequestSignalCollector;
use super::SamplingToolOutcome;
use super::SamplingToolOutcomeKind;
use super::StructuredActionClass;
use super::tool_outcomes::serialized_evidence_identity;

impl SamplingRequestSignalCollector {
    pub(super) fn deterministic_cycle(&self) -> Option<DeterministicCycle> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.registered_count == 0 {
            return Some(DeterministicCycle {
                key: "empty".to_string(),
                kind: DeterministicCycleKind::Empty,
                failure_only: false,
                failure_fingerprint: None,
                repeated_failure: None,
                failure_recovery: None,
            });
        }
        let wrappers = state.wrapper_ordinals();
        let expected_outcomes =
            state.registered_count + state.code_mode_nested_tool_count - wrappers.len();
        let outcomes = state
            .outcomes
            .iter()
            .filter(|outcome| !wrappers.contains(&outcome.ordinal))
            .collect::<Vec<_>>();
        let failures = outcomes
            .iter()
            .copied()
            .filter(|outcome| outcome.is_failure_evidence())
            .collect::<Vec<_>>();
        if !failures.is_empty() {
            let suppressible_failure = failures.iter().all(|outcome| outcome.failure_is_terminal);
            let failure_only = outcomes.len() == expected_outcomes
                && outcomes.iter().all(|outcome| outcome.is_failure_evidence());
            let nested_only = failures.iter().all(|outcome| outcome.nested_in_code_mode);
            let mut fingerprints = failures
                .iter()
                .map(|outcome| outcome.failure_fingerprint.as_deref())
                .collect::<Option<Vec<_>>>()?;
            fingerprints.sort_unstable();
            fingerprints.dedup();
            let failure_fingerprint = fingerprints.into_iter().collect::<Vec<_>>().join("|");
            // Nested diagnostics belong to the actual nested action, never the
            // surrounding script. A script can contain other effectful work,
            // so it must not become a failure-suppression target.
            let repeated_action_identity =
                if failures.len() == 1 && !failures[0].nested_in_code_mode {
                    state
                        .structured_actions
                        .get(&failures[0].ordinal)
                        .map(|action| action.identity.clone())
                } else {
                    None
                };
            let mut failure_action_bindings = failures
                .iter()
                .map(|outcome| {
                    let action_identity = state
                        .structured_actions
                        .get(&outcome.ordinal)
                        .map(|action| action.evidence_identity.clone())?;
                    let fingerprint = outcome.failure_fingerprint.as_deref()?.to_string();
                    Some((action_identity, fingerprint))
                })
                .collect::<Option<Vec<_>>>()?;
            failure_action_bindings.sort_unstable();
            let failure_action_identity = hex::encode(Sha256::digest(
                serde_json::to_vec(&failure_action_bindings).ok()?,
            ));
            let (kind, key_prefix) = if nested_only {
                (
                    DeterministicCycleKind::NestedToolFailure,
                    "NestedToolFailure",
                )
            } else {
                (DeterministicCycleKind::ToolFailure, "ToolFailure")
            };
            return Some(DeterministicCycle {
                key: format!("{key_prefix}:{failure_fingerprint}:{failure_action_identity}"),
                kind,
                failure_only,
                failure_fingerprint: Some(failure_fingerprint.clone()),
                failure_recovery: failures.iter().find_map(|outcome| outcome.failure_recovery.clone()),
                repeated_failure: if suppressible_failure {
                    repeated_action_identity
                        .map(|action_identity| (action_identity, failure_fingerprint))
                } else {
                    None
                },
            });
        }
        // Successful process and dependency waits can remain byte-for-byte
        // unchanged until their owner advances. They are not failed or
        // no-progress reasoning attempts. Actual wait/poll errors were handled
        // by the failure branch above and remain eligible for deduplication.
        if !outcomes.is_empty()
            && outcomes
                .iter()
                .all(|outcome| state.process_monitor_ordinals.contains(&outcome.ordinal)
                    || state.dependency_wait_ordinals.contains(&outcome.ordinal))
        {
            return None;
        }
        if outcomes.len() != expected_outcomes
            || !outcomes
                .iter()
                .all(|outcome| outcome.kind == SamplingToolOutcomeKind::Success)
        {
            return None;
        }

        let semantic_evidence_only = outcomes.iter().all(|outcome| {
            outcome.source_evidence.as_ref().is_some_and(|evidence| {
                evidence
                    .get("source")
                    .and_then(Value::as_str)
                    .is_some_and(|source| !source.is_empty())
                    && evidence.get("scope").is_some_and(|scope| !scope.is_null())
                    && evidence
                        .get("identity")
                        .is_some_and(|identity| !identity.is_null())
            })
        }) && !state.saw_validation
            && !state.saw_mutation
            && !state.saw_coordination;
        let ordered = outcomes
            .into_iter()
            .map(|outcome| {
                let action = state.structured_actions.get(&outcome.ordinal)?;
                if action.class == StructuredActionClass::InvalidArguments {
                    return None;
                }
                let evidence = state.evidence_items.get(&outcome.ordinal)?;
                Some((outcome.ordinal, action, evidence))
            })
            .collect::<Option<Vec<_>>>()?;
        let all_broad_source = ordered
            .iter()
            .all(|(_, action, _)| action.class == StructuredActionClass::BroadSource)
            && state.wait_call_count == 0
            && !state.saw_validation
            && !state.saw_mutation
            && !state.saw_coordination;
        let residual_tool_continuation = !state.deterministic_continuation_receipts.is_empty();
        let mut ordered = ordered;
        ordered.sort_by_key(|(ordinal, _, _)| *ordinal);
        let mut action_evidence = ordered
            .iter()
            .map(|(_, action, evidence)| format!("{}:{evidence}", action.evidence_identity))
            .collect::<Vec<_>>();
        // Reordering the same broad reads does not establish progress. Keep
        // each result bound to its action and preserve duplicate observations.
        // Other tool passes can contain operations whose order is meaningful.
        if all_broad_source {
            action_evidence.sort_unstable();
        }
        let action_evidence = action_evidence.join("|");
        let semantic_evidence = semantic_evidence_only.then(|| {
            let mut identities = ordered
                .iter()
                .map(|(_, _, evidence)| (*evidence).clone())
                .collect::<Vec<_>>();
            identities.sort_unstable();
            identities.join("|")
        });
        let kind = if all_broad_source || semantic_evidence_only {
            DeterministicCycleKind::BroadSourcePass
        } else if residual_tool_continuation {
            DeterministicCycleKind::ResidualToolContinuation
        } else {
            DeterministicCycleKind::StructuredToolPass
        };
        // Cell-lifetime wait receipt IDs remain in telemetry, not semantic
        // identity: a fresh wrapper must not hide identical nested outcomes.
        Some(DeterministicCycle {
            key: format!(
                "{kind:?}:{}",
                semantic_evidence.as_deref().unwrap_or(&action_evidence)
            ),
            kind,
            failure_only: false,
            failure_fingerprint: None,
            repeated_failure: None,
            failure_recovery: None,
        })
    }

    pub(crate) fn is_wait_only(&self) -> bool {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let calls = state
            .registered_count
            .saturating_sub(state.direct_code_mode_exec_count)
            .saturating_add(state.code_mode_nested_tool_count);
        calls > 0 && state.wait_call_count == calls
    }


    pub(crate) fn observed_successful_process_monitor(&self) -> bool {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let wrappers = state.wrapper_ordinals();
        let expected = state.registered_count + state.code_mode_nested_tool_count - wrappers.len();
        let outcomes = state
            .outcomes
            .iter()
            .filter(|outcome| !wrappers.contains(&outcome.ordinal))
            .collect::<Vec<_>>();
        expected > 0
            && outcomes.len() == expected
            && outcomes.iter().all(|outcome| {
                let eligible = state.process_monitor_ordinals.contains(&outcome.ordinal)
                    && matches!(
                        outcome.kind,
                        SamplingToolOutcomeKind::Success | SamplingToolOutcomeKind::Yielded
                    );
                eligible && outcome.process_observation_progress
            })
    }


    pub(super) fn generation_purpose(
        &self,
        baselines: &SamplingRequestBaselines,
        settled: &SamplingRequestSettledState,
        has_pending_input: bool,
        deterministic_protocol_fallback: bool,
    ) -> Option<TurnTimingGenerationPurpose> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let observed_failure = state
            .outcomes
            .iter()
            .any(SamplingToolOutcome::is_failure_evidence);
        let observed_new_failure = state
            .outcomes
            .iter()
            .any(|outcome| outcome.is_failure_evidence() && !outcome.failure_diagnosis_reused);
        // Mixed generations use the protocol's conservative precedence. The
        // initial/compaction cases are selected by the caller before this
        // post-tool classifier runs. Commands proven read-only at admission
        // still advance `mutation_revision` for invalidation, not this label.
        // Unknown shell effects also invalidate caches without labeling the
        // following request as implementation or repair.
        if has_pending_input {
            Some(TurnTimingGenerationPurpose::InitialReasoning)
        } else if state.saw_mutation
            || settled.attributed_mutation_revision > baselines.attributed_mutation_revision
            || settled.command_mutation_intent_revision > baselines.command_mutation_intent_revision
        {
            Some(if observed_failure {
                TurnTimingGenerationPurpose::Repair
            } else {
                TurnTimingGenerationPurpose::ImplementationDecision
            })
        } else if state.saw_validation {
            Some(if observed_new_failure {
                TurnTimingGenerationPurpose::FailureDiagnosis
            } else {
                TurnTimingGenerationPurpose::ValidationInterpretation
            })
        } else if state.saw_coordination {
            Some(TurnTimingGenerationPurpose::Coordination)
        } else if state.wait_call_count > 0
            && state.wait_call_count
                == state
                    .registered_count
                    .saturating_sub(state.direct_code_mode_exec_count)
                    .saturating_add(state.code_mode_nested_tool_count)
        {
            Some(TurnTimingGenerationPurpose::Wait)
        } else if observed_new_failure {
            Some(TurnTimingGenerationPurpose::FailureDiagnosis)
        } else if state.saw_artifact_read
            || state.saw_canonical_artifact_requirement
            || state
                .structured_actions
                .values()
                .any(|action| action.class == StructuredActionClass::BroadSource)
        {
            Some(TurnTimingGenerationPurpose::ArtifactContinuation)
        } else if state.registered_count > 0 {
            // Every successful tool result is new model-visible evidence even
            // when it does not fall into a more specific workflow class.
            Some(TurnTimingGenerationPurpose::ArtifactContinuation)
        } else if deterministic_protocol_fallback {
            Some(TurnTimingGenerationPurpose::TerminalCompletionReasoning)
        } else {
            None
        }
    }

    /// Cardinality is independent of fingerprint presence: a known empty list
    /// has a valid fingerprint, while an incomplete observation is unknown.
    pub(crate) fn has_no_structured_actions(&self) -> bool {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.next_ordinal.load(Ordering::Acquire) == 0 && state.structured_actions.is_empty()
    }

    /// Identity of ordered tool actions, independent of outcomes and call IDs.
    /// Missing identities are unknown, not proof of equal actions.
    pub(crate) fn structured_action_fingerprint(&self) -> Option<String> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.structured_actions.len()
            != usize::try_from(self.next_ordinal.load(Ordering::Acquire)).ok()?
        {
            return None;
        }
        // Malformed arguments keep an identity only for argument-error
        // diagnosis; they are not a comparable structured action.
        if state
            .structured_actions
            .values()
            .any(|action| action.class == StructuredActionClass::InvalidArguments)
        {
            return None;
        }
        serialized_evidence_identity(
            &state
                .structured_actions
                .values()
                .map(|action| action.identity.as_str())
                .collect::<Vec<_>>(),
        )
    }
}
