//! Project retained observations into terminal measurement and recovery evidence.

use std::collections::BTreeMap;

use codex_protocol::protocol::{TurnTimingModelRequest, TurnTimingRequestDiagnosticsStatus};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{Capture, REQUEST_ANNOTATION_FIELDS, text};
use super::{AttemptRetention, ModelAttemptOutcome, RecoveryOutcome};
use crate::turn_timing::labels::RetryPhase;

fn digest(value: &impl serde::Serialize) -> Option<String> {
    serde_json::to_vec(value).ok().map(|bytes| hex::encode(Sha256::digest(bytes)))
}

fn referenced_necessity_label(row: &Value) -> bool {
    row["unnecessary"].is_boolean() && text(row.get("necessity_evidence_ref"))
}

impl Capture {
    pub(in crate::turn_timing) fn snapshot(&self, requests: &[TurnTimingModelRequest], duration_ns: u128,
                          clock: Option<&str>, scope: &str, retries: &Value) -> (Option<Value>, Option<Value>) {
        if !self.enabled { return (None, None); }
        let mut annotations = Vec::new();
        let direct_context = requests.iter().any(|request| request.logical_context_sha256.is_some());
        let mut previous: Option<(&TurnTimingModelRequest, String)> = None;
        for request in requests {
            let Some(id) = &request.sampling_request_id else { continue; };
            let mut row = json!({"samplingRequestId":id});
            if let Some(annotation) = self.annotations.get(id) {
                for &field in REQUEST_ANNOTATION_FIELDS {
                    if let Some(value) = annotation.get(field) {
                        row[field] = value.clone();
                    }
                }
            }
            // These are full logical-prompt provenance hashes, never WS delta
            // hashes or token-volume guesses. Ordinary history growth counts.
            let context = if direct_context { request.logical_context_sha256.clone() } else {
                request.request_token_categories.as_ref()
                .filter(|_| request.request_diagnostics_status == TurnTimingRequestDiagnosticsStatus::Complete)
                .filter(|categories| !categories.prompt_section_sha256.is_empty())
                .and_then(|categories| digest(&categories.prompt_section_sha256))
            };
            if let Some(context) = context {
                row["contextSha256"] = json!(context);
                row["contextBasis"] = json!(if direct_context { super::LOGICAL_CONTEXT_BASIS }
                    else { "full_logical_prompt_section_hashes_v1" });
                if let Some((prior, before)) = &previous {
                    if prior.completed_ms.zip(request.dispatch_ms).is_some_and(|(end, start)| end <= start) {
                        row["contextChange"] = if before == &context { Value::Null } else { json!({
                            "previousRequestId":prior.sampling_request_id, "beforeSha256":before,
                            "afterSha256":context, "reason":"logical_prompt_components_changed",
                            "evidenceRef":if direct_context { format!("native:logical_context_sha256:{id}") }
                                else { format!("native:prompt_section_sha256:{id}") }
                        }) };
                    }
                } else if annotations.is_empty() {
                    row["contextChange"] = Value::Null;
                }
                previous = Some((request, context));
            } else {
                previous = None;
            }
            annotations.push(row);
        }
        let mut attempts = self.attempts.values().cloned().collect::<Vec<_>>();
        // IDs index observations, not their order. Use the native turn clock
        // for both inventories, including decisions without a matching retry.
        let by_start = |a: &Value, b: &Value| a["start_time"].as_f64()
            .partial_cmp(&b["start_time"].as_f64()).unwrap_or(std::cmp::Ordering::Equal);
        attempts.sort_by(by_start);
        let mut events = Vec::new();
        let mut physical_retry_events = BTreeMap::new();
        for attempt in &mut attempts {
            if let Some(first) = attempt["first_token_time"].as_f64() {
                if attempt["no_output"] == true
                    || !attempt["end_time"].as_f64().is_some_and(|end| first <= end)
                {
                    attempt["first_token_time"] = Value::Null;
                } else {
                    attempt["first_token_basis"] = json!("provider_identified_output_tokens_at_client");
                }
            }
            if let Some(annotation) = attempt["request_id"].as_str().and_then(|id| self.annotations.get(id)) {
                for (from, to) in [("unnecessary","unnecessary"),("necessityEvidenceRef","necessity_evidence_ref"),
                                  ("operationId","operation_id"),("duplicateOf","duplicate_of"),
                                  ("modelTimeAttribution","model_time_attribution")] {
                    if let Some(value) = annotation.get(from) { attempt[to] = value.clone(); }
                }
                if let Some(mut packet) = annotation.get("modelTimeAttribution").cloned()
                    && let Some(fields) = packet.as_object_mut()
                    && let Some(segment) = fields.get("requestSpan")
                {
                    let segment_fields = match segment {
                        Value::Object(fields) => Some(fields.clone()),
                        Value::Null => Some(serde_json::Map::new()),
                        _ => None,
                    };
                    if let Some(mut segment) = segment_fields {
                        segment.insert("start_time".into(), attempt["start_time"].clone());
                        segment.insert("end_time".into(), attempt["end_time"].clone());
                        fields.remove("requestSpan");
                        fields.insert("segments".into(), Value::Array(vec![Value::Object(segment)]));
                        attempt["model_time_attribution"] = packet;
                    }
                }
            }
            if attempt["recovery_induced"] == true {
                let mut event = json!({
                    "event_id":attempt["recovery_event_id"], "mechanism":"retry",
                    "recovery_reason":"native_model_retry", "start_time":attempt["start_time"],
                    "end_time":attempt["end_time"], "outcome":null,
                    "evidence_ref":attempt["recovery_evidence_ref"]
                });
                // Operational recovery success: a completed retry produced
                // actionable output. This is not reviewed task correctness.
                match attempt["outcome"].as_str().and_then(ModelAttemptOutcome::from_wire) {
                    Some(ModelAttemptOutcome::Success) if attempt["native_actionable_output_observed"] == true => {
                        event["outcome"] = json!(RecoveryOutcome::ProgressRestored.as_str());
                        event["progress_evidence_ref"] = json!(format!("native:actionable_output:{}", attempt["attempt_id"].as_str().unwrap_or_default()));
                    }
                    Some(ModelAttemptOutcome::Success) => event["outcome"] = json!(RecoveryOutcome::NoProgress),
                    Some(ModelAttemptOutcome::Failed | ModelAttemptOutcome::Cancelled) => {
                        event["outcome"] = json!(RecoveryOutcome::Failed);
                    }
                    None => {}
                }
                if let Some(attempt_id) = attempt["attempt_id"].as_str() {
                    physical_retry_events.entry(attempt_id.to_owned())
                        .and_modify(|index| *index = None)
                        .or_insert(Some(events.len()));
                }
                events.push(event);
            }
        }
        if let Some(decisions) = retries.get("rows").and_then(Value::as_array) {
            for decision in decisions {
                // Total backoff is durable on the decision, but without wait
                // boundaries we cannot split a nonzero pre-turn decision's wait.
                let backoff_ns = if decision["starts_before_turn"] == true
                    && decision["actual_backoff_ns"].as_u64() != Some(0)
                {
                    Value::Null
                } else {
                    decision["actual_backoff_ns"].clone()
                };
                let target = decision["executed_physical_attempt_id"].as_str();
                let matching = target.and_then(|target| physical_retry_events.get(target).copied().flatten())
                    .and_then(|index| events.get_mut(index));
                if let Some(event) = matching {
                    event["start_time"] = decision["start_time"].clone();
                    event["recovery_reason"] = decision["trigger"].clone();
                    event["setup_end_time"] = decision["end_time"].clone();
                    event["backoff_ns"] = backoff_ns;
                } else {
                    events.push(json!({
                        "event_id":format!("retry-decision:{}", decision["decision_id"]),
                        "mechanism":"retry", "recovery_reason":decision["trigger"],
                        "start_time":decision["start_time"], "end_time":decision["end_time"],
                        "outcome":(decision["phase"].as_str().and_then(RetryPhase::from_wire) == Some(RetryPhase::NotExecuted))
                            .then_some(RecoveryOutcome::NoProgress),
                        "evidence_ref":format!("native:retry-decision:{}", decision["decision_id"]),
                        "backoff_ns":backoff_ns
                    }));
                }
            }
        }
        events.sort_by(by_start);
        // Retry decisions and attempts share the same turn clock. Do not
        // truncate the enclosing scope before projecting their exact offsets.
        let mut recovery = json!({
            "schema_version":1, "scope_id":scope, "clock_id":clock,
            "start_time":0, "end_time":duration_ns as f64 / 1e9,
            "scope_complete":self.dropped_attempts == 0,
            "actual_request_count":self.actual_attempts,
            "counter_basis":"independent_physical_attempt_counter",
            "counter_saturated":self.actual_attempts == u64::MAX,
            "counter_evidence_ref":"native:unique_physical_transport_entry",
            "attempts":attempts, "events_complete":self.dropped_attempts == 0 && retries["complete"] == true, "events":events,
            "event_inventory_scope":"physical_model_transport_retries",
            "network_complete":false, "network_events":[], "necessity_complete":false,
            "nativeCapture":{"droppedAttempts":self.dropped_attempts,
                "retryDecisions":retries,
                "eventScope":"physical_model_retry_activity; other recovery mechanisms and causal delay require referenced evidence"}
        });
        if let Some(evidence) = &self.recovery_evidence {
            if let Some(labels) = evidence.get("events").and_then(Value::as_array)
                && let Some(events) = recovery["events"].as_array_mut()
            {
                let mut event_indices = BTreeMap::new();
                for (index, event) in events.iter().enumerate() {
                    if let Some(id) = event["event_id"].as_str() {
                        event_indices.entry(id.to_owned())
                            .and_modify(|index| *index = None)
                            .or_insert(Some(index));
                    }
                }
                for label in labels {
                    if let Some(event) = label["event_id"].as_str()
                        .and_then(|id| event_indices.get(id).copied().flatten())
                        .and_then(|index| events.get_mut(index))
                        && let (Some(target), Some(source)) = (event.as_object_mut(), label.as_object())
                    {
                        for key in ["outcome","progress_evidence_ref","necessity","unnecessary","necessity_evidence_ref",
                                    "operation_id","duplicate_of"] {
                            if let Some(value) = source.get(key) { target.insert(key.to_owned(), value.clone()); }
                        }
                    }
                }
            }
            for key in ["critical_path", "model_time_attribution_complete",
                        "model_time_components_complete"] {
                if let Some(value) = evidence.get(key) { recovery[key] = value.clone(); }
            }
        }
        // A caller's completeness assertion cannot substitute for native
        // inventory coverage or a reference on each explicit assessment.
        let attempt_inventory_complete = recovery["scope_complete"] == true
            && recovery["counter_saturated"] == false
            && recovery["attempts"].as_array().is_some_and(|rows| rows.len() as u64 == self.actual_attempts);
        let necessity_complete = self.recovery_evidence.as_ref()
            .is_none_or(|evidence| evidence["necessity_complete"] != false)
            && attempt_inventory_complete
            && recovery["events_complete"] == true
            && recovery["attempts"].as_array().is_some_and(|rows| rows.iter().all(referenced_necessity_label))
            && recovery["events"].as_array().is_some_and(|rows| rows.iter().all(referenced_necessity_label));
        recovery["necessity_complete"] = json!(necessity_complete);
        // A vacuous or truncated retained set cannot establish turn-wide attribution.
        let attribution_complete = attempt_inventory_complete
            && self.actual_attempts != 0
            && recovery["attempts"].as_array().is_some_and(|rows| rows.iter().all(|row| {
                row["retention_status"] == AttemptRetention::Complete.as_str() && row["model_time_attribution"]["complete"] == true
            }));
        if attribution_complete && recovery["model_time_attribution_complete"] != false {
            recovery["model_time_attribution_complete"] = json!(true);
        } else {
            for key in ["model_time_attribution_complete", "model_time_components_complete"] {
                if recovery[key] == true {
                    recovery[key] = json!(false);
                }
            }
        }
        let with_parent = |row: &Value| {
            let mut row = row.clone();
            if let Some(parent) = row["cellId"].as_str().and_then(|id| self.nested_cell_parents.get(id)) {
                row["parentExecutionId"] = json!(parent.0);
            }
            row
        };
        (Some(json!({
            "schemaVersion":1,
            "dependencyNodes":self.dependency_annotations.values().collect::<Vec<_>>(),
            "nestedDependencies":{"complete":self.dropped_causal_records == 0,
                "rows":self.nested_dependencies.values().map(with_parent).collect::<Vec<_>>()},
            "nestedParentJoins":{"schemaVersion":1,
                "complete":self.nested_parent_joins.len() as u64 == self.actual_nested_parent_joins,
                "actualCount":self.actual_nested_parent_joins,
                "rows":self.nested_parent_joins.values().map(with_parent).collect::<Vec<_>>()},
            "steeringNotices":{"byKind":self.steering_notices,
                "nextToolContinuation":self.steering_outcomes.iter().map(|(kind, [changed, unchanged])| {
                    (*kind, json!({"changed":changed, "unchanged":unchanged}))
                }).collect::<BTreeMap<_, _>>()},
            "toolRelayDeliveries":{"basis":"relay_delivery_turn_monotonic_ns",
                "byExecutionId":self.tool_relay_deliveries},
            "toolHandlerLifecycleOmissions":{"byExecutionId": self.tool_handler_lifecycle_omissions},
            "causalAgents":{"complete":self.dropped_causal_records == 0,
                "rows":self.causal_agents},
            "budgetDecisions": self.budgets.snapshot(),
            "providerQuotaWindows": {"schemaVersion":1,
                "complete":self.quota_updates.len() as u64 == self.actual_quota_updates,
                "actualCount":self.actual_quota_updates,
                "droppedTransitionCount":self.dropped_quota_transitions,
                "rows":self.quota_updates.iter().map(|row| row.value.as_ref()).collect::<Vec<_>>()},
            "requests":{"complete":annotations.len() as u64 == self.actual_logical_requests,
                        "actualCount":self.actual_logical_requests, "rows":annotations,
                        "nextAnnotationOrderingGaps":self.next_annotation_ordering_gaps,
                        "annotationAdmissionConflicts":self.annotation_admission_conflicts},
            "outputs":{"complete":self.dropped_outputs == 0, "actualCount":self.actual_outputs,
                       "rows":self.outputs.values().collect::<Vec<_>>()},
            "nestedResults":{"complete":self.dropped_nested_results == 0 && self.actual_nested_results != u64::MAX,
                "actualCount":self.actual_nested_results,
                "rows":self.nested_results.values().collect::<Vec<_>>(),
                "scope":"settled_native_code_mode_results_before_script_and_outer_display_projection"},
            "requestOwnerClosures":{"schemaVersion":1,
                "complete":self.request_owner_ends.len() as u64 == self.request_owner_end_count,
                "actualCount":self.request_owner_end_count,
                "rows":self.request_owner_ends.values().collect::<Vec<_>>()},
            "toolOwnerClosures":{"schemaVersion":1,
                "complete":self.tool_owner_ends.len() as u64 == self.tool_owner_end_count,
                "actualCount":self.tool_owner_end_count,
                "rows":self.tool_owner_ends.values().collect::<Vec<_>>(),
                "scope":"accepted tool dispatch owner exits; not delivery, release or tool success"},
            "artifactRecoveries":{"complete":self.dropped_artifact_recoveries == 0 && self.actual_artifact_recoveries != u64::MAX,
                "actualCount":self.actual_artifact_recoveries,
                "rows":self.artifact_recoveries.values().collect::<Vec<_>>(),
                "scope":"read_tool_output_attempts; audit_only excluded; not exhaustive recovery"},
            "contextRetirements":{"complete":self.dropped_context_retirements == 0 && self.actual_context_retirements != u64::MAX,
                "actualCount":self.actual_context_retirements,
                "rows":self.context_retirements.values().collect::<Vec<_>>(),
                "scope":"runtime pressure/proactive selection; explicit phase checkpoints and compaction are separate owners"},
            "requestInputPrefixes":{"complete":self.dropped_input_prefixes == 0 && self.actual_input_prefixes != u64::MAX,
                "actualCount":self.actual_input_prefixes,
                "rows":self.input_prefixes.values().collect::<Vec<_>>(),
                "scope":"optional actual transport input comparison; websocket deltas are not full logical prompts"},
            "requestOutputExposures":{"complete":self.dropped_output_exposures == 0,
                "rows":self.output_exposures.values().collect::<Vec<_>>(),
                "droppedRequests":self.dropped_output_exposures,
                "scope":"optional effective logical input of dispatched attempts; missing rows are unknown"},
            "capture":{"scope":"tool_runtime_results_before_caller_display", "droppedOutputs":self.dropped_outputs,
                "semanticLabels":"explicit_referenced_assertions_not_automatic_waste_verdicts"}
        })), Some(recovery))
    }
}
