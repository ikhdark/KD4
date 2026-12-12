//! Bounded evidence attached to the existing terminal timing snapshot.
//! Facts are recorded at transport/result ownership boundaries. Semantic work
//! labels are explicit assertions, never inferred from a failed call or edit.
use super::*;
use serde_json::{Value, json};

const LIMIT: usize = 1024;
const QUOTA_LIMIT: usize = 128;

// Context changes (including a first sighting or rollover) are useful, but
// aren't comparable percentage transitions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum QuotaReadingPriority {
    Repeat,
    Context,
    PercentageTransition,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct QuotaReading {
    value: Arc<Value>,
    priority: QuotaReadingPriority,
    // Only the latest observation of a named bucket is a valid baseline. If
    // it's evicted, don't substitute an older retained row across the gap.
    bucket_tail: bool,
}

impl QuotaReadingPriority {
    fn compare(previous: &Value, current: &Value) -> Self {
        if previous["planType"] != current["planType"] {
            return Self::Context;
        }
        let mut priority = Self::Repeat;
        for name in ["primary", "secondary"] {
            let (before, after) = (&previous[name], &current[name]);
            if before == after {
                continue;
            }
            if before["window_minutes"].as_i64().is_some()
                && before["window_minutes"] == after["window_minutes"]
                && before["resets_at"].as_i64().is_some()
                && before["resets_at"] == after["resets_at"]
                && let (Some(before), Some(after)) = (
                    before["used_percent"].as_f64(),
                    after["used_percent"].as_f64(),
                )
                && before != after
            {
                return Self::PercentageTransition;
            }
            priority = Self::Context;
        }
        priority
    }
}

// These are caller assertions, including the referenced duplicate-work inputs.
// Prompt-context provenance and selector bookkeeping are not.
const REQUEST_ANNOTATION_FIELDS: &[&str] = &[
    "workKind", "revision", "unnecessary", "necessityEvidenceRef", "operationId",
    "duplicateOf", "modelTimeAttribution", "effectiveInputSha256", "workspaceStateSha256",
    "configurationSha256", "duplicateEvidenceRef",
];

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Capture {
    pub(super) app_server: super::app_server::Capture,
    pub(super) performance: super::performance::Capture,
    pub(super) operations: super::operations::Capture,
    enabled: bool,
    actual_quota_updates: u64,
    dropped_quota_transitions: u64,
    quota_updates: Vec<QuotaReading>,
    actual_attempts: u64,
    actual_logical_requests: u64,
    actual_outputs: u64,
    attempts: BTreeMap<String, Value>,
    outputs: BTreeMap<String, Value>,
    annotations: BTreeMap<String, Value>,
    next_annotation_ordering_gaps: u64,
    annotation_admission_conflicts: u64,
    dependency_annotations: BTreeMap<String, Value>,
    nested_dependencies: BTreeMap<String, Value>,
    nested_cell_parents: BTreeMap<String, ToolExecutionId>,
    nested_parent_joins: BTreeMap<String, Value>,
    actual_nested_parent_joins: u64,
    steering_notices: BTreeMap<&'static str, u32>,
    /// Per advice kind: next tool continuations that did, and did not, change
    /// in the way the notice asked for.
    steering_outcomes: BTreeMap<&'static str, [u32; 2]>,
    tool_relay_deliveries: BTreeMap<String, u64>,
    tool_handler_lifecycle_omissions: BTreeMap<String, u32>,
    causal_agents: Vec<Value>,
    dropped_causal_records: u64,
    recovery_evidence: Option<Value>,
    dropped_attempts: u64,
    dropped_outputs: u64,
    actual_nested_results: u64,
    nested_results: BTreeMap<String, Value>,
    dropped_nested_results: u64,
    actual_artifact_recoveries: u64,
    artifact_recoveries: BTreeMap<(String, u64), Value>,
    dropped_artifact_recoveries: u64,
    actual_context_retirements: u64,
    // Frozen snapshots share immutable rows; terminal serialization still includes every fact.
    context_retirements: BTreeMap<String, Arc<Value>>,
    dropped_context_retirements: u64,
    actual_input_prefixes: u64,
    input_prefixes: BTreeMap<String, Value>,
    dropped_input_prefixes: u64,
    output_exposures: BTreeMap<String, Value>,
    output_exposure_edges: usize,
    dropped_output_exposures: u64,
    final_candidates: BTreeMap<String, Value>,
    pub(super) request_owner_ends: BTreeMap<String, Value>,
    pub(super) request_owner_end_count: u64,
    tool_owner_ends: BTreeMap<String, Value>,
    tool_owner_end_count: u64,
}

fn digest(value: &impl serde::Serialize) -> Option<String> {
    serde_json::to_vec(value).ok().map(|bytes| hex::encode(Sha256::digest(bytes)))
}

fn text(value: Option<&Value>) -> bool {
    value.and_then(Value::as_str).is_some_and(|value| !value.trim().is_empty() && value.len() <= 256)
}

fn referenced_necessity_label(row: &Value) -> bool {
    row["unnecessary"].is_boolean() && text(row.get("necessity_evidence_ref"))
}

impl Capture {
    fn validate_annotation_capacity(&self, packet: &Value) -> Result<(), String> {
        for (collection, id_field, retained, error) in [
            ("requests", "samplingRequestId", &self.annotations, "request annotation retention is full"),
            ("dependencyNodes", "id", &self.dependency_annotations, "dependency annotation retention is full"),
        ] {
            let added = packet[collection].as_array().into_iter().flatten()
                .filter_map(|row| row[id_field].as_str())
                .filter(|id| !retained.contains_key(*id))
                .collect::<BTreeSet<_>>()
                .len();
            if retained.len() + added > LIMIT {
                return Err(error.into());
            }
        }
        Ok(())
    }

    fn output_exposure(&mut self, attempt: &str, count: usize, evidence: impl FnOnce() -> Value) {
        self.enabled = true;
        if self.output_exposures.contains_key(attempt) {
            return;
        }
        let edges = self.output_exposure_edges.saturating_add(count);
        if self.output_exposures.len() >= LIMIT || edges > 16_384 {
            self.dropped_output_exposures = self.dropped_output_exposures.saturating_add(1);
            return;
        }
        self.output_exposure_edges = edges;
        self.output_exposures.insert(attempt.to_owned(), evidence());
    }

    pub(super) fn tool_relay_delivery_ns(&mut self, execution: &ToolExecutionId, at_ns: u64) {
        if self.tool_relay_deliveries.len() < LIMIT {
            self.enabled = true;
            self.tool_relay_deliveries.entry(execution.0.clone()).or_insert(at_ns);
        }
    }

    pub(super) fn tool_handler_lifecycle_omissions(&mut self, execution: &ToolExecutionId, count: u32) {
        if count == 0 {
            return;
        }
        self.enabled = true;
        // Called only for retained timings. Repeated lifecycle snapshots may
        // race relay completion; do not replace a later count with an older one.
        self.tool_handler_lifecycle_omissions.entry(execution.0.clone())
            .and_modify(|retained| *retained = (*retained).max(count))
            .or_insert(count);
    }

    pub(super) fn input_prefix(&mut self, attempt: &str, evidence: Value) {
        self.enabled = true;
        if self.input_prefixes.contains_key(attempt) { return; }
        self.actual_input_prefixes = self.actual_input_prefixes.saturating_add(1);
        if self.input_prefixes.len() >= LIMIT {
            self.dropped_input_prefixes = self.dropped_input_prefixes.saturating_add(1);
            return;
        }
        self.input_prefixes.insert(attempt.to_owned(), evidence);
    }

    pub(super) fn provider_quota_windows(
        &mut self,
        elapsed_ms: u64,
        snapshot: &codex_protocol::protocol::RateLimitSnapshot,
    ) {
        if snapshot.primary.is_none() && snapshot.secondary.is_none() {
            return;
        }
        self.enabled = true;
        self.actual_quota_updates = self.actual_quota_updates.saturating_add(1);
        let limit_id = snapshot.limit_id.as_deref().filter(|id| !id.is_empty() && id.len() <= 128);
        let value = Arc::new(json!({
            "atMs": elapsed_ms,
            "limitId": limit_id,
            "primary": snapshot.primary,
            "secondary": snapshot.secondary,
            "planType": snapshot.plan_type,
        }));
        let priority = if let Some(id) = limit_id
            && let Some(previous) = self
                .quota_updates
                .iter_mut()
                .rev()
                .find(|row| row.bucket_tail && row.value["limitId"].as_str() == Some(id))
        {
            previous.bucket_tail = false;
            QuotaReadingPriority::compare(&previous.value, &value)
        } else {
            QuotaReadingPriority::Context
        };

        if self.quota_updates.len() == QUOTA_LIMIT {
            // Keep the first and newest observations. Evict repeats before
            // context or percentage changes, preserving bucket baselines and
            // earlier rows when priorities tie.
            let (index, row) = self.quota_updates
                .iter()
                .enumerate()
                .skip(1)
                .rev()
                .min_by_key(|(_, row)| (row.priority, row.bucket_tail))
                .expect("a full quota inventory has an interior row");
            if row.priority == QuotaReadingPriority::PercentageTransition {
                self.dropped_quota_transitions = self.dropped_quota_transitions.saturating_add(1);
            }
            self.quota_updates.remove(index);
        }
        self.quota_updates.push(QuotaReading {
            value,
            priority,
            bucket_tail: limit_id.is_some(),
        });
    }

    pub(super) fn logical_request(&mut self) -> u64 {
        self.enabled = true;
        self.actual_logical_requests = self.actual_logical_requests.saturating_add(1);
        self.actual_logical_requests
    }

    /// Returns false when the canonical measurement inventory has no slot.
    pub(super) fn dispatch(
        &mut self,
        request: &str,
        attempt: &str,
        elapsed_ns: u128,
        retry: bool,
    ) -> bool {
        let at_ms = u128_to_u64_ms(elapsed_ns);
        self.enabled = true;
        self.actual_attempts = self.actual_attempts.saturating_add(1);
        if self.annotations.get("next").is_some_and(|row| row["afterRequestId"].as_str() != Some(request))
            && let Some(mut annotation) = self.annotations.remove("next") {
            if annotation["workKind"] != "rework"
                || annotation["revision"]["implementedAtMs"].as_u64().is_some_and(|milestone| milestone <= at_ms)
            {
                annotation["samplingRequestId"] = json!(request);
                if let Some(fields) = annotation.as_object_mut() { fields.remove("afterRequestId"); }
                // Removing the pending storage key frees the slot before transfer.
                self.annotations.insert(request.to_owned(), annotation);
            } else {
                // This is the actual target, not a later retry or request.
                self.next_annotation_ordering_gaps = self.next_annotation_ordering_gaps.saturating_add(1);
            }
        }
        if self.attempts.len() >= LIMIT {
            self.dropped_attempts = self.dropped_attempts.saturating_add(1);
            return false;
        }
        self.attempts.insert(attempt.to_owned(), json!({
            "request_id":request, "attempt_id":attempt, "parent_request_id":null,
            "start_time":elapsed_ns as f64 / 1e9, "first_token_time":null,
            "end_time":null, "outcome":null, "retention_status":"incomplete",
            "recovery_reason":if retry { Some("native_model_retry") } else { None },
            "recovery_induced":retry,
            "recovery_event_id":if retry { Some(format!("retry:{attempt}")) } else { None },
            "recovery_evidence_ref":if retry { Some(format!("native:dispatch:{attempt}")) } else { None }
        }));
        true
    }

    pub(super) fn attempt_may_have_spilled(&self, attempt: &str) -> bool {
        self.dropped_attempts != 0 && !self.attempts.contains_key(attempt)
    }

    pub(super) fn finish(&mut self, attempt: &str, elapsed_ns: u128, outcome: &str, progress: bool, usage: Option<&TokenUsage>) {
        // A request owner can outlive the physical attempt, for example during
        // retry backoff. Its later drop cannot revise an observed terminal row.
        if let Some(row) = self.attempts.get_mut(attempt)
            && row["outcome"].is_null()
        {
            row["end_time"] = json!(elapsed_ns as f64 / 1e9);
            row["outcome"] = json!(outcome);
            row["native_actionable_output_observed"] = json!(progress);
            row["retention_status"] = json!("complete");
            if let Some(usage) = usage {
                Self::fill_attempt_usage(row, usage);
            }
        }
    }

    pub(super) fn record_attempt_usage(
        &mut self, request: &str, attempt: &str, usage: &TokenUsage,
    ) {
        let Some(row) = self.attempts.get_mut(attempt) else { return; };
        if row["request_id"].as_str() == Some(request) {
            Self::fill_attempt_usage(row, usage);
        }
    }

    fn fill_attempt_usage(row: &mut Value, usage: &TokenUsage) {
        for (field, observed) in [
            ("input_tokens", usage.known_input()),
            ("cached_tokens", usage.known_cached_input()),
            ("output_tokens", usage.known_output()),
            ("reasoning_tokens", usage.known_reasoning_output()),
        ] {
            if row[field].is_null() {
                row[field] = json!(observed);
            }
        }
        if row["output_tokens"].as_u64() == Some(0) {
            row["no_output"] = json!(true);
        }
    }

    pub(super) fn first_token(&mut self, request: &str, attempt: &str, elapsed_ns: u128) {
        if let Some(row) = self.attempts.get_mut(attempt)
            && row["request_id"].as_str() == Some(request)
        {
            let seconds = elapsed_ns as f64 / 1e9;
            if row["no_output"] != true
                && row["start_time"].as_f64().is_some_and(|start| start <= seconds)
                && row["first_token_time"].as_f64().is_none_or(|first| seconds < first)
            {
                row["first_token_time"] = json!(seconds);
            }
        }
    }

    pub(super) fn output(&mut self, execution: &str, row: Value) {
        self.enabled = true;
        // This is called once by the result-return owner, before retention.
        // Repeated identities are not a second successful observation.
        self.actual_outputs = self.actual_outputs.saturating_add(1);
        if !row.is_object() || self.outputs.len() >= LIMIT || self.outputs.contains_key(execution) {
            self.dropped_outputs = self.dropped_outputs.saturating_add(1);
            return;
        }
        self.outputs.insert(execution.to_owned(), row);
    }

    /// Exit of an accepted tool's dispatch owner (its timing guard), including
    /// cancelled/interrupted work. Not delivery, release or tool success.
    pub(super) fn tool_owner_end(&mut self, execution: &str, accepted_ms: Option<u64>,
                                 owner_end_ms: Option<u64>, outcome: Option<&str>, delivered: bool) {
        self.enabled = true;
        self.tool_owner_end_count = self.tool_owner_end_count.saturating_add(1);
        // A repeated identity stays ambiguous: the count no longer matches the rows.
        if self.tool_owner_ends.len() >= LIMIT || self.tool_owner_ends.contains_key(execution) { return; }
        self.tool_owner_ends.insert(execution.to_owned(), json!({
            "executionId":execution, "acceptedMs":accepted_ms, "ownerEndMs":owner_end_ms,
            "outcome":outcome, "deliveredAtOwnerExit":delivered,
            "basis":"tool_dispatch_owner_exit"}));
    }

    pub(super) fn snapshot(&self, requests: &[TurnTimingModelRequest], duration_ns: u128,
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
                row["contextBasis"] = json!(if direct_context { "full_logical_prompt_v1" }
                    else { "full_logical_prompt_section_hashes_v1" });
                if let Some((prior, before)) = &previous {
                    if prior.completed_ms.zip(request.dispatch_ms).is_some_and(|(end, start)| end <= start) {
                        row["contextChange"] = if before == &context { Value::Null } else { json!({
                            "previousRequestId":prior.sampling_request_id, "beforeSha256":before,
                            "afterSha256":context, "reason":"logical_prompt_components_changed",
                            "evidenceRef":format!("native:prompt_section_sha256:{id}")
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
                if attempt["outcome"] == "success" {
                    if attempt["native_actionable_output_observed"] == true {
                        event["outcome"] = json!("progress_restored");
                        event["progress_evidence_ref"] = json!(format!("native:actionable_output:{}", attempt["attempt_id"].as_str().unwrap_or_default()));
                    } else {
                        event["outcome"] = json!("no_progress");
                    }
                } else if attempt["outcome"] == "failed" || attempt["outcome"] == "cancelled" {
                    event["outcome"] = json!("failed");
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
                        "outcome":if decision["phase"] == "not_executed" { Some("no_progress") } else { None },
                        "evidence_ref":format!("native:retry-decision:{}", decision["decision_id"]),
                        "backoff_ns":backoff_ns
                    }));
                }
            }
        }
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
                    {
                        if let (Some(target), Some(source)) = (event.as_object_mut(), label.as_object()) {
                            for key in ["outcome","progress_evidence_ref","necessity","unnecessary","necessity_evidence_ref",
                                        "operation_id","duplicate_of"] {
                                if let Some(value) = source.get(key) { target.insert(key.to_owned(), value.clone()); }
                            }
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
        let necessity_complete = self.recovery_evidence.as_ref()
            .is_none_or(|evidence| evidence["necessity_complete"] != false)
            && recovery["scope_complete"] == true
            && recovery["counter_saturated"] == false
            && recovery["events_complete"] == true
            && recovery["attempts"].as_array().is_some_and(|rows| {
                rows.len() as u64 == self.actual_attempts
                    && rows.iter().all(referenced_necessity_label)
            })
            && recovery["events"].as_array().is_some_and(|rows| rows.iter().all(referenced_necessity_label));
        recovery["necessity_complete"] = json!(necessity_complete);
        if recovery["attempts"].as_array().is_some_and(|rows| rows.iter()
            .all(|row| row["model_time_attribution"]["complete"] == true)) {
            recovery["model_time_attribution_complete"] = json!(true);
        }
        (Some(json!({
            "schemaVersion":1,
            "dependencyNodes":self.dependency_annotations.values().collect::<Vec<_>>(),
            "nestedDependencies":{"complete":self.dropped_causal_records == 0,
                "rows":self.nested_dependencies.values().map(|row| {
                    let mut row = row.clone();
                    if let Some(parent) = row["cellId"].as_str().and_then(|id| self.nested_cell_parents.get(id)) {
                        row["parentExecutionId"] = json!(parent.0);
                    }
                    row
                }).collect::<Vec<_>>()},
            "nestedParentJoins":{"schemaVersion":1,
                "complete":self.nested_parent_joins.len() as u64 == self.actual_nested_parent_joins,
                "actualCount":self.actual_nested_parent_joins,
                "rows":self.nested_parent_joins.values().map(|row| {
                    let mut row = row.clone();
                    if let Some(parent) = row["cellId"].as_str().and_then(|id| self.nested_cell_parents.get(id)) {
                        row["parentExecutionId"] = json!(parent.0);
                    }
                    row
                }).collect::<Vec<_>>()},
            "steeringNotices":{"byKind":self.steering_notices,
                "nextToolContinuation":self.steering_outcomes.iter().map(|(kind, [changed, unchanged])| {
                    (*kind, json!({"changed":changed, "unchanged":unchanged}))
                }).collect::<BTreeMap<_, _>>()},
            "toolRelayDeliveries":{"basis":"relay_delivery_turn_monotonic_ns",
                "byExecutionId":self.tool_relay_deliveries},
            "toolHandlerLifecycleOmissions":{"byExecutionId": self.tool_handler_lifecycle_omissions},
            "causalAgents":{"complete":self.dropped_causal_records == 0,
                "rows":self.causal_agents},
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

/// Logical sampling-future ownership, not HTTP headers or provider completion.
#[must_use]
pub struct ModelRequestOwnerGuard {
    timing: Arc<TurnTimingState>,
    generation: Option<u32>,
    prior_request_sequence: u64,
}

impl Drop for ModelRequestOwnerGuard {
    fn drop(&mut self) {
        self.timing.record_sampling_future_end(self.generation, self.prior_request_sequence);
    }
}

impl TurnTimingState {
    pub fn begin_model_request_owner(self: &Arc<Self>) -> ModelRequestOwnerGuard {
        let state = self.state();
        ModelRequestOwnerGuard {
            timing: Arc::clone(self),
            generation: state.current_generation_index,
            prior_request_sequence: state.measurements.actual_logical_requests,
        }
    }

    fn record_sampling_future_end(&self, generation: Option<u32>, prior_request_sequence: u64) {
        let sample = self.clock.sample();
        let mut state = self.state();
        let end_ms = state
            .event_offset_ns(sample.time.monotonic_ns)
            .map(u128_to_u64_ms);
        state.measurements.request_owner_end_count = state.measurements.request_owner_end_count.saturating_add(1);
        let closure = state.model_requests.last()
            .filter(|request| Some(request.generation_index) == generation
                && request.logical_request_sequence.checked_sub(1) == Some(prior_request_sequence))
            .and_then(|request| Some((request.sampling_request_id.clone()?, json!({
                "samplingRequestId":request.sampling_request_id,
                "physicalAttemptIds":request.physical_attempt_ids,
                "dispatchMs":request.dispatch_ns.map(u128_to_u64_ms), "ownerEndMs":end_ms,
                "providerCompleted":request.completed_ns.is_some(),
                "basis":"sampling_future_scope_exit"}))));
        if let Some((id, closure)) = closure {
            if state.measurements.request_owner_ends.len() < LIMIT {
                state.measurements.request_owner_ends.insert(id.clone(), closure.clone());
            }
            drop(state);
            self.observe_runtime("model_owner_finished", &id, closure);
        } else {
            drop(state);
            self.observe_runtime("model_owner_unidentified", "", json!({"generation":generation}));
        }
    }

    /// Binds a new cell to the native execution that started it. A later
    /// observation or reused model call ID must never replace that owner.
    pub fn record_nested_cell_parent(&self, cell: &str, parent: ToolExecutionId) {
        let mut state = self.state();
        if state.completed_snapshot.is_some() { return; }
        let capture = &mut state.measurements;
        if capture.nested_cell_parents.len() >= LIMIT || capture.nested_cell_parents.contains_key(cell) {
            capture.dropped_causal_records = capture.dropped_causal_records.saturating_add(1);
            return;
        }
        capture.nested_cell_parents.insert(cell.to_owned(), parent);
    }

    /// Runtime-owned async provenance, independent of model arguments or text.
    pub fn record_nested_dependencies(&self, cell: &str, call: &str, parent: Option<&str>,
                                      predecessors: Option<Vec<String>>) {
        let mut state = self.state();
        if state.completed_snapshot.is_some() { return; }
        let capture = &mut state.measurements;
        capture.enabled = true;
        let key = format!("{cell}:{call}");
        if capture.nested_dependencies.len() >= LIMIT || capture.nested_dependencies.contains_key(&key) {
            capture.dropped_causal_records = capture.dropped_causal_records.saturating_add(1);
            return;
        }
        let predecessors = predecessors.filter(|rows| rows.len() <= 128
            && rows.iter().all(|id| !id.is_empty() && id.len() <= 256));
        capture.nested_dependencies.insert(key, json!({"cellId":cell, "runtimeCallId":call,
            "parentCallId":parent, "predecessors":predecessors}));
    }

    pub fn record_nested_result_release(&self, cell: &str, call: &str) {
        let mut state = self.state();
        if state.completed_snapshot.is_some() { return; }
        let at = state.elapsed_since_start(self.clock.sample().time.monotonic_ns);
        if let Some(row) = state.measurements.nested_dependencies.get_mut(&format!("{cell}:{call}")) {
            row["releasedAtMs"] = json!(at.map(u128_to_u64_ms).unwrap_or(0));
            row["releasedAtNs"] = json!(at.and_then(|at| u64::try_from(at).ok()));
        }
    }

    /// Harness-authored steering delivered this turn, counted per kind.
    pub fn record_steering_notice(&self, kind: &'static str) {
        let mut state = self.state();
        if state.completed_snapshot.is_some() { return; }
        let count = state.measurements.steering_notices.entry(kind).or_default();
        *count = count.saturating_add(1);
    }

    /// What the first tool continuation after a delivered advice notice did:
    /// `changed` is the notice's own criterion, decided by its owner. A notice
    /// the turn ended on has no row, so delivered minus both counts is those.
    pub fn record_steering_outcome(&self, kind: &'static str, changed: bool) {
        let mut state = self.state();
        if state.completed_snapshot.is_some() { return; }
        let counts = state.measurements.steering_outcomes.entry(kind).or_default();
        let count = &mut counts[usize::from(!changed)];
        *count = count.saturating_add(1);
    }

    /// Recorded when a nested result is delivered to the suspended in-process
    /// module: one row per result, with the span the module waited for it.
    pub fn record_nested_parent_join(
        &self,
        cell: &str,
        runtime_call: &str,
        suspended_at: std::time::Instant,
        resumed_at: std::time::Instant,
    ) {
        let Some(suspended) = codex_protocol::timing::process_monotonic_ns_at(suspended_at) else {
            return;
        };
        let Some(resumed) = codex_protocol::timing::process_monotonic_ns_at(resumed_at) else {
            return;
        };
        if suspended >= resumed {
            return;
        }
        let mut state = self.state();
        if state.completed_snapshot.is_some() {
            return;
        }
        let Some(origin) = state.started_sample.map(|sample| sample.time.monotonic_ns) else {
            return;
        };
        let (Some(start), Some(end)) = (suspended.checked_sub(origin), resumed.checked_sub(origin)) else {
            return;
        };
        let (Ok(start), Ok(end)) = (u64::try_from(start), u64::try_from(end)) else {
            return;
        };
        let capture = &mut state.measurements;
        capture.enabled = true;
        capture.actual_nested_parent_joins = capture.actual_nested_parent_joins.saturating_add(1);
        let key = format!("{cell}:{runtime_call}");
        if capture.nested_parent_joins.len() >= LIMIT || capture.nested_parent_joins.contains_key(&key) {
            return;
        }
        capture.nested_parent_joins.insert(key, json!({
            "basis":"runtime_resumed_by_nested_result",
            "cellId":cell, "runtimeCallId":runtime_call,
            "suspendedAtNs":start, "resumedAtNs":end,
        }));
    }

    /// The spawn/wait owner supplies the actual child identity and execution.
    /// `at_ms` is captured before launch for forks, at observed settlement for joins.
    pub fn record_causal_agent(&self, kind: &str, child: &str, execution: &str, at_ms: u64) {
        let mut state = self.state();
        if state.completed_snapshot.is_some() { return; }
        let capture = &mut state.measurements;
        capture.enabled = true;
        if capture.causal_agents.len() >= LIMIT || !matches!(kind, "spawn" | "join") {
            capture.dropped_causal_records = capture.dropped_causal_records.saturating_add(1);
            return;
        }
        capture.causal_agents.push(json!({"kind":kind, "childSession":child,
            "executionId":execution, "atMs":at_ms}));
    }

    pub fn observe_runtime(&self, kind: &str, operation: &str, data: Value) {
        if !codex_protocol::timing::observations::enabled() { return; }
        if let Some(scope) = self.observation_scope.get() {
            let _ = codex_protocol::timing::observations::record(kind, "", scope, operation, data);
        }
    }

    fn bound_runtime_observation_scope(&self) -> Option<&str> {
        if self.runtime_observation_bound.load(std::sync::atomic::Ordering::Acquire) {
            self.observation_scope.get().map(String::as_str)
        } else {
            None
        }
    }

    pub fn runtime_async_observations_enabled(&self) -> bool {
        self.bound_runtime_observation_scope().is_some()
            && codex_protocol::timing::observations::runtime_async_enabled()
    }

    pub fn observe_runtime_queued(&self, kind: &str, operation: &str, data: Value) {
        if let Some(scope) = self.bound_runtime_observation_scope() {
            let _ = codex_protocol::timing::observations::enqueue_runtime(
                kind, "", scope, operation, data,
            );
        }
    }

    /// Use the existing scope identity without waiting for a timing-state owner.
    /// Terminal publication and its timeout never enter the synchronous journal.
    pub fn observe_core_terminal(
        &self,
        turn: &str,
        outcome: codex_protocol::timing::observations::CoreTerminalOutcome,
        persist: bool,
    ) {
        if let Some(scope) = self.observation_scope.get() {
            codex_protocol::timing::observations::record_core_terminal(scope, turn, outcome, persist);
        }
    }

    pub fn observe_agent_joined(
        &self,
        operation: &str,
        join: codex_protocol::timing::observations::AgentJoinObservation,
    ) {
        if let Some(scope) = self.observation_scope.get() {
            codex_protocol::timing::observations::record_agent_joined(scope, operation, join);
        }
    }

    pub fn bind_runtime_observations(&self, thread: &str, turn: &str) {
        if !codex_protocol::timing::observations::enabled() { return; }
        let state = self.state();
        let scope = self.observation_scope.get();
        let origin = state.started_sample.map(|sample| sample.time.monotonic_ns);
        drop(state);
        let terminal_journal = if codex_protocol::timing::observations::prepare_terminal_lane() {
            "expected"
        } else {
            "unavailable"
        };
        let runtime_async_journal =
            if codex_protocol::timing::observations::prepare_runtime_async_lane() {
                "expected"
            } else {
                "unavailable"
            };
        let _ = codex_protocol::timing::observations::record(
            "scope_bound", thread, turn, scope.map_or("", String::as_str),
            json!({"origin_ns":origin, "terminal_journal":terminal_journal,
                "runtime_async_journal":runtime_async_journal}));
        if scope.is_some() {
            self.runtime_observation_bound.store(true, std::sync::atomic::Ordering::Release);
        }
    }

    /// Bind the output at its originating completion owner, before later
    /// completion hooks/steering can accept or discard it. Never pick the last
    /// request at terminal publication as a substitute for this association.
    pub fn record_final_candidate(&self, completion: &str, item: &str) {
        let Some(identity) = self.latest_model_dispatch_identity() else { return; };
        let mut state = self.state();
        if state.measurements.final_candidates.len() < LIMIT {
            state.measurements.final_candidates.insert(completion.into(), json!({
                "completionAttemptId":completion, "itemId":item,
                "samplingRequestId":identity.sampling_request_id,
                "physicalAttemptId":identity.physical_attempt_id,
                "basis":"native_originating_completion_owner_v1"}));
        }
    }

    pub fn accepted_final_request(&self, message: Option<&codex_protocol::protocol::AcceptedFinalMessage>) -> Value {
        let Some(message) = message else { return json!({"status":"no_accepted_message"}); };
        let state = self.state();
        match state.measurements.final_candidates.get(&message.completion_attempt_id)
            .filter(|row| row["itemId"].as_str() == Some(message.item_id.as_str())) {
            Some(row) => { let mut row = row.clone(); row["status"] = json!("accepted"); row },
            None => json!({"status":"unavailable", "reason":"originating_request_not_recorded"}),
        }
    }

    pub fn record_model_output_exposures(&self, request: &str, attempt: &str, outputs: Vec<Value>, complete: bool) {
        let count = outputs.len();
        let evidence = json!({
            "request_id": request, "attempt_id": attempt, "outputs": outputs, "complete": complete,
            "basis": "effective_logical_input_for_dispatched_attempt_v1",
        });
        let mut state = self.state();
        if let Some(snapshot) = state.completed_snapshot.as_mut() {
            snapshot.profile.measurements.output_exposure(attempt, count, || evidence.clone());
        }
        state.measurements.output_exposure(attempt, count, || evidence);
    }

    pub fn record_context_retirement(&self, event: &str, started: std::time::Instant, facts: Value) {
        let mut state = self.state();
        if state.completed_snapshot.is_some() { return; }
        let start_ns = codex_protocol::timing::process_monotonic_ns_at(started)
            .filter(|_| self.clock.domain_id() == Some(codex_protocol::timing::process_clock_domain_id()))
            .and_then(|at| at.checked_sub(state.started_sample?.time.monotonic_ns));
        let end_ms = state.started_sample.and_then(|start| self.clock.sample().time.monotonic_ns
            .checked_sub(start.time.monotonic_ns)).map(u128_to_u64_ms);
        let preceding = start_ns.and_then(|at| state.model_requests.iter().rev()
            .find(|request| request.dispatch_ns.is_some_and(|dispatch| dispatch <= at)))
            .and_then(|request| request.sampling_request_id.clone());
        let capture = &mut state.measurements;
        capture.enabled = true;
        capture.actual_context_retirements = capture.actual_context_retirements.saturating_add(1);
        if capture.context_retirements.len() >= LIMIT || capture.context_retirements.contains_key(event) {
            capture.dropped_context_retirements = capture.dropped_context_retirements.saturating_add(1);
            return;
        }
        capture.context_retirements.insert(event.to_owned(), Arc::new(json!({
            "event_id":event, "after_request_id":preceding,
            "start_ms":start_ns.map(u128_to_u64_ms), "end_ms":end_ms,
            "clock_id":self.clock.domain_id(), "facts":facts,
        })));
    }

    /// Reuse the byte count from the actual nested-result serializer. This is
    /// not canonical artifact size, caller-visible text, or provider tokens.
    pub fn record_native_nested_result(&self, call: &str, cell: &str, runtime_call: &str,
                                       parent: Option<&str>, bytes: usize) {
        let mut state = self.state();
        if state.completed_snapshot.is_some() { return; }
        let capture = &mut state.measurements;
        capture.enabled = true;
        capture.actual_nested_results = capture.actual_nested_results.saturating_add(1);
        if bytes == 0 || capture.nested_results.len() >= LIMIT || capture.nested_results.contains_key(call) {
            capture.dropped_nested_results = capture.dropped_nested_results.saturating_add(1);
            return;
        }
        capture.nested_results.insert(call.to_owned(), json!({
            "callId":call, "parentCallId":parent, "parentCellId":cell,
            "runtimeToolCallId":runtime_call, "rawToolResultBytes":bytes,
            "byteAccounting":"native_nested_result_json_v1",
            "evidenceRef":format!("native:nested-result:{call}")
        }));
    }

    /// The owner supplies an observed Instant, not a duration subtracted from a
    /// later timestamp. A foreign/pre-turn clock observation stays unavailable.
    pub fn record_artifact_recovery(
        &self,
        call: &str,
        started: std::time::Instant,
        ended: std::time::Instant,
        facts: Value,
    ) {
        let mut state = self.state();
        if state.completed_snapshot.is_some() { return; }
        let elapsed_at = |instant| {
            let start = state.started_sample?;
            (self.clock.domain_id() == Some(codex_protocol::timing::process_clock_domain_id()))
                .then(|| codex_protocol::timing::process_monotonic_ns_at(instant))
                .flatten()?
                .checked_sub(start.time.monotonic_ns)
        };
        let start_ns = elapsed_at(started);
        let end_ms = (ended >= started).then(|| elapsed_at(ended)).flatten().map(u128_to_u64_ms);
        let preceding = start_ns.and_then(|at| state.model_requests.iter().rev()
            .find(|request| request.dispatch_ns.is_some_and(|dispatch| dispatch <= at)))
            .and_then(|request| request.sampling_request_id.clone());
        let capture = &mut state.measurements;
        capture.enabled = true;
        capture.actual_artifact_recoveries = capture.actual_artifact_recoveries.saturating_add(1);
        if capture.artifact_recoveries.len() >= LIMIT {
            capture.dropped_artifact_recoveries = capture.dropped_artifact_recoveries.saturating_add(1);
            return;
        }
        // A later generation can reuse a provider wire call ID. This owner
        // records one row per handler attempt, rather than a deduplicated call.
        let mut key = (call.to_owned(), 0);
        let mut event_id = format!("artifact:{call}");
        if capture.artifact_recoveries.contains_key(&key) {
            key.1 = capture.actual_artifact_recoveries;
            event_id = format!("artifact-attempt:{}:{call}", key.1);
        }
        capture.artifact_recoveries.insert(key, json!({
            "event_id":event_id, "call_id":call,
            "after_request_id":preceding,
            "mechanism":"artifact_retrieval", "start_ms":start_ns.map(u128_to_u64_ms), "end_ms":end_ms,
            "clock_id":self.clock.domain_id(), "facts":facts,
            "evidence_ref":format!("native:artifact-recovery:{call}")
        }));
        drop(state);
        if codex_protocol::timing::observations::enabled() {
            self.observe_runtime("recovery_artifact_attempt", call, json!({
                "started_ms":start_ns.map(u128_to_u64_ms), "ended_ms":end_ms,
                "basis":"read_tool_output_owner_includes_failed_and_abandoned_attempts"}));
        }
    }

    pub fn record_model_context_sha256_for_request(
        &self,
        sampling_request_id: &str,
        physical_attempt_id: &str,
        hash: String,
    ) {
        let mut state = self.state();
        let Some(request) = state.model_requests.iter_mut().rev().find(|request| {
            request.sampling_request_id.as_deref() == Some(sampling_request_id)
                && request
                    .physical_attempt_ids
                    .iter()
                    .any(|id| id == physical_attempt_id)
        }) else {
            return;
        };
        if request.logical_context_sha256.as_ref() == Some(&hash) {
            return;
        }
        request.logical_context_sha256 = Some(hash.clone());
        state.refresh_completed_request_diagnostics(sampling_request_id);
        drop(state);
        if self.runtime_async_observations_enabled() {
            self.observe_runtime_queued(
                "model_logical_identity",
                sampling_request_id,
                json!({
                    "physical_attempt_id": physical_attempt_id,
                    "logical_context_sha256": hash,
                    "basis": "full_logical_prompt_v2_with_text_controls_before_transport_delta"
                }),
            );
        }
    }

    pub fn record_model_context_sha256(&self, hash: String) {
        let mut state = self.state();
        let generation = state.current_generation_index;
        let request = state.model_requests.last_mut()
            .filter(|request| Some(request.generation_index) == generation);
        let identity = if let Some(request) = request {
            request.logical_context_sha256 = Some(hash.clone());
            request.sampling_request_id.clone()
        } else { None };
        drop(state);
        if self.runtime_async_observations_enabled() {
            self.observe_runtime_queued("model_logical_identity", identity.as_deref().unwrap_or_default(),
                json!({"logical_context_sha256":hash, "basis":"full_logical_prompt_v2_with_text_controls_before_transport_delta"}));
        }
    }

    /// Validate the optional annotations before the plan owner performs effects.
    pub fn validate_measurement_annotations(&self, packet: &Value) -> Result<Value, String> {
        if serde_json::to_vec(packet).map_err(|error| error.to_string())?.len() > 32 * 1024 {
            return Err("measurement annotations exceed 32 KiB".into());
        }
        let object = packet.as_object().ok_or("measurements must be an object")?;
        if object.keys().any(|key| !matches!(key.as_str(), "requests" | "recovery" | "dependencyNodes")) {
            return Err("measurements accepts only requests, recovery and dependencyNodes".into());
        }
        let state = self.state();
        let mut resolved = packet.clone();
        if let Some(rows) = packet.get("dependencyNodes") {
            let rows = rows.as_array().filter(|rows| rows.len() <= 128)
                .ok_or("dependencyNodes must contain at most 128 annotations")?;
            let known = state.model_requests.iter().map(|request| format!("generation-{}", request.generation_index))
                .chain(state.tool_calls.iter().map(|call| call.execution_id.0.clone())).collect::<BTreeSet<_>>();
            let mut seen = BTreeSet::new();
            for row in rows {
                let fields = row.as_object().ok_or("dependency node annotation must be an object")?;
                if fields.keys().any(|key| !matches!(key.as_str(), "id" | "repeatOf" | "workIdentity"
                    | "inputIdentity" | "necessity" | "necessityEvidence" | "evidenceRef")) {
                    return Err("unsupported dependency node annotation field".into());
                }
                let id = row["id"].as_str().filter(|id| known.contains(*id)).ok_or("dependency node is not retained in this turn")?;
                if !seen.insert(id) || !text(row.get("evidenceRef")) {
                    return Err("dependency labels require unique native IDs and evidenceRef".into());
                }
                for field in ["workIdentity", "inputIdentity"] {
                    if let Some(value) = row.get(field) {
                        let hash = value.as_str().unwrap_or_default();
                        if hash.len() != 64 || !hash.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)) {
                            return Err("dependency work/input identities must be lowercase SHA256".into());
                        }
                    }
                }
                if let Some(repeat) = row.get("repeatOf") {
                    if !repeat.as_str().is_some_and(|prior| prior != id && known.contains(prior))
                        || !row["workIdentity"].is_string() || !row["inputIdentity"].is_string() {
                        return Err("repeatOf requires a distinct retained native node and work/input identities".into());
                    }
                }
                if let Some(necessity) = row.get("necessity") {
                    if !matches!(necessity.as_str(), Some("required" | "unnecessary" | "unknown")) {
                        return Err("necessity must be required, unnecessary or unknown".into());
                    }
                    if necessity != "unknown" && !row["necessityEvidence"].as_array().is_some_and(|refs|
                        !refs.is_empty() && refs.len() <= 16 && refs.iter().all(|value| text(Some(value)))) {
                        return Err("necessity assessments require 1..16 evidence references".into());
                    }
                }
            }
        }
        if let Some(rows) = resolved.get_mut("requests") {
            let rows = rows.as_array_mut().filter(|rows| rows.len() <= 128)
                .ok_or("measurements.requests must contain at most 128 annotations")?;
            let mut seen = BTreeSet::new();
            for row in rows {
                let fields = row.as_object().ok_or("request annotation must be an object")?;
                if fields.keys().any(|key| key != "samplingRequestId"
                    && !REQUEST_ANNOTATION_FIELDS.contains(&key.as_str()))
                {
                    return Err("unsupported request annotation field".into());
                }
                let id = row.get("samplingRequestId").and_then(Value::as_str).ok_or("samplingRequestId is required")?;
                let next = id == "next";
                let id = if id == "current" || next {
                    state.model_requests.last().and_then(|request| request.sampling_request_id.as_deref())
                } else { Some(id) }.ok_or("current sampling request is unavailable")?.to_owned();
                let request = state.model_requests.iter().find(|request| request.sampling_request_id.as_deref() == Some(&id))
                    .ok_or("measurement request is not retained in this turn")?;
                if !seen.insert(if next { "next".to_owned() } else { id.clone() }) {
                    return Err("duplicate measurement request identity".into());
                }
                if let Some(kind) = row.get("workKind")
                    && !matches!(kind.as_str(), Some("implementation" | "rework" | "other")) {
                    return Err("workKind must be implementation, rework or other".into());
                }
                if row.get("workKind").and_then(Value::as_str) == Some("rework") {
                    let revision = row.get("revision").ok_or("rework requires revision evidence")?;
                    let hash = revision.get("artifactSha256").and_then(Value::as_str).unwrap_or_default();
                    let at = revision.get("implementedAtMs").and_then(Value::as_u64);
                    // A deferred annotation has no dispatch time yet. Require
                    // an already-observed milestone, then check the actual
                    // target's dispatch when consuming the "next" selector.
                    let upper_bound = if next {
                        state.elapsed_since_start(self.clock.sample().time.monotonic_ns)
                    } else {
                        request.dispatch_ns
                    };
                    if hash.len() != 64 || !hash.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
                        || !text(revision.get("evidenceRef")) || !at.zip(upper_bound)
                            .is_some_and(|(at, bound)| u128::from(at) * NANOS_PER_MILLISECOND <= bound) {
                        return Err(if next {
                            "rework for next requires an implemented artifact SHA256, referenced attribution and an already-observed implementation milestone"
                        } else {
                            "rework requires an implemented artifact SHA256, referenced attribution and a pre-dispatch implementation milestone"
                        }.into());
                    }
                }
                if let Some(unnecessary) = row.get("unnecessary") {
                    if !unnecessary.is_boolean() || !text(row.get("necessityEvidenceRef")) {
                        return Err("necessity labels require a boolean and necessityEvidenceRef".into());
                    }
                }
                if let Some(attribution) = row.get("modelTimeAttribution") {
                    let fields = attribution.as_object().ok_or("modelTimeAttribution must be an object")?;
                    if fields.get("requestSpan").is_some_and(|span| !span.is_object() && !span.is_null()) {
                        return Err("modelTimeAttribution.requestSpan must be an object or null".into());
                    }
                }
                row["samplingRequestId"] = json!(if next { "next" } else { &id });
                if next { row["afterRequestId"] = json!(id); }
            }
        }
        if let Some(recovery) = resolved.get("recovery") {
            if !recovery.is_object() { return Err("measurements.recovery must be an object".into()); }
            if recovery.get("necessity_complete").is_some_and(|value| !value.is_boolean()) {
                return Err("recovery.necessity_complete must be a boolean".into());
            }
            if let Some(events) = recovery.get("events") {
                let events = events.as_array().filter(|events| events.len() <= 128)
                    .ok_or("recovery.events must contain at most 128 labels")?;
                if events.iter().any(|event| !text(event.get("event_id"))) {
                    return Err("recovery event labels require an event_id".into());
                }
                let mut known = state.measurements.attempts.values()
                    .filter(|attempt| attempt["recovery_induced"] == true)
                    .filter_map(|attempt| attempt["recovery_event_id"].as_str().map(str::to_owned))
                    .collect::<BTreeSet<_>>();
                let decisions = state.retry_decisions.measurement_snapshot(
                    state.started_sample.map(|sample| sample.time.monotonic_ns));
                if let Some(decisions) = decisions["rows"].as_array() {
                    for decision in decisions {
                        let bound = decision["executed_physical_attempt_id"].as_str()
                            .is_some_and(|id| known.contains(&format!("retry:{id}")));
                        if !bound { known.insert(format!("retry-decision:{}", decision["decision_id"])); }
                    }
                }
                let mut unique = BTreeSet::new();
                for event in events {
                    let id = event["event_id"].as_str().unwrap_or_default();
                    if !known.contains(id) || !unique.insert(id) {
                        return Err("recovery labels require unique retained native event IDs".into());
                    }
                    if event.get("unnecessary").is_some_and(|label| !label.is_boolean())
                        || ((event.get("unnecessary").is_some()
                            || event.get("necessity").is_some_and(|label| !label.is_null() && label != "unknown"))
                            && !text(event.get("necessity_evidence_ref")))
                    {
                        return Err("recovery necessity labels require a boolean unnecessary assessment when supplied and necessity_evidence_ref".into());
                    }
                    if event["outcome"] == "progress_restored" && !text(event.get("progress_evidence_ref")) {
                        return Err("restored progress requires progress_evidence_ref".into());
                    }
                }
            }
        }
        state.measurements.validate_annotation_capacity(&resolved)?;
        Ok(resolved)
    }

    /// Recheck stateful admission under PlanStore's publication gate. Values
    /// such as "current" were already resolved on initial tool entry.
    pub fn validate_measurement_annotation_capacity(&self, packet: &Value) -> Result<(), String> {
        self.state().measurements.validate_annotation_capacity(packet)
    }

    pub fn record_measurement_annotations(&self, packet: Value) {
        let mut state = self.state();
        state.measurements.enabled = true;
        if state.measurements.validate_annotation_capacity(&packet).is_err() {
            // Publication can await I/O after validation. If a deferred slot
            // moved in the meantime, keep the old annotations and expose loss.
            state.measurements.annotation_admission_conflicts =
                state.measurements.annotation_admission_conflicts.saturating_add(1);
            return;
        }
        if let Some(rows) = packet.get("dependencyNodes").and_then(Value::as_array) {
            for row in rows {
                if let Some(id) = row["id"].as_str() {
                    state.measurements.dependency_annotations.insert(id.to_owned(), row.clone());
                }
            }
        }
        if let Some(rows) = packet.get("requests").and_then(Value::as_array) {
            for row in rows {
                if let Some(id) = row.get("samplingRequestId").and_then(Value::as_str) {
                    state.measurements.annotations.insert(id.to_owned(), row.clone());
                }
            }
        }
        if let Some(recovery) = packet.get("recovery") {
            state.measurements.recovery_evidence = Some(recovery.clone());
        }
    }

    pub fn record_model_attempt_outcome(&self, attempt: &str, outcome: &str, progress: bool, usage: Option<&TokenUsage>) {
        let outcome = match outcome {
            "success" => "success",
            "failed" => "failed",
            "cancelled" => "cancelled",
            _ => return,
        };
        let observed = self.clock.sample().time.monotonic_ns;
        let mut archive = ArchiveProducer::default();
        let mut state = self.state();
        let Some(elapsed_ns) = state.event_offset_ns(observed) else { return; };
        let at_ms = u128_to_u64_ms(elapsed_ns);
        let may_have_spilled = state.measurements.attempt_may_have_spilled(attempt);
        let late = if state.completed_snapshot.is_some() {
            let row = state.measurements.attempts.get(attempt);
            (may_have_spilled || row.is_some_and(|row| row["outcome"].is_null())).then(|| {
                row.and_then(|row| row["request_id"].as_str()).map(str::to_owned)
            })
        } else { None };
        state.measurements.finish(attempt, elapsed_ns, outcome, progress, usage);
        if let Some(snapshot) = state.completed_snapshot.as_mut()
            && elapsed_ns <= snapshot.profile.inclusive_duration_ns
        {
            snapshot.profile.measurements.finish(attempt, elapsed_ns, outcome, progress, usage);
        }
        if may_have_spilled && state.completed_snapshot.is_none() {
            state.archive_model_record(&mut archive, || ArchiveEvent::ModelAttemptOutcome {
                physical_attempt_id: attempt.to_owned(), at_ms, outcome,
                native_actionable_output_observed: progress, usage: usage.cloned(),
            });
        }
        drop(state);
        // A completed snapshot may already be serialized and its spill lane
        // sealed. Keep the first missing outcome in the linked process journal,
        // without reopening the turn or attributing it to the current request.
        if let Some(sampling_request_id) = late
            && self.runtime_async_observations_enabled()
        {
            self.observe_runtime_queued("late_model_attempt_outcome", attempt, json!({
                "sampling_request_id": sampling_request_id,
                "physical_attempt_id": attempt,
                "observed_offset_ns": u64::try_from(elapsed_ns).ok(),
                "outcome": outcome,
                "native_actionable_output_observed": progress,
                "usage": usage.map(TurnTimingProviderTokenUsage::from),
            }));
        }
    }

    pub fn record_tool_output_measurement(&self, call_id: &str, execution_id: &str, row: Value) {
        let mut state = self.state();
        state.measurements.app_server.result(execution_id, self.clock.sample().time.monotonic_ns);
        if state.completed_snapshot.is_some() { return; }
        if row.is_null() {
            state.measurements.output(execution_id, row);
            return;
        }
        let mut row = row;
        row["outputId"] = json!(execution_id);
        row["executionId"] = json!(execution_id);
        row["callId"] = json!(call_id);
        row["ordinal"] = json!(0);
        state.measurements.output(execution_id, row);
    }
}

#[cfg(test)]
#[test]
fn terminal_observation_survives_prebind_timing_lock() {
    use codex_protocol::timing::observations;
    use std::fs;
    use std::time::{Duration, Instant};

    // The journal and writer are process singletons. Keep the regression's
    // journal in its own process and never alter the test runner's environment.
    const CHILD: &str = "CODEX_TEST_TERMINAL_SCOPE_JOURNAL";
    let Some(directory) = std::env::var_os(CHILD) else {
        let directory = std::env::temp_dir().join(format!("codex-terminal-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&directory).unwrap();
        let (_, module) = module_path!().split_once("::").unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &format!("{module}::terminal_observation_survives_prebind_timing_lock")])
            .env(CHILD, &directory)
            .env("CODEX_RUNTIME_OBSERVATIONS", "1")
            .env("CODEX_RUNTIME_OBSERVATIONS_DIR", &directory)
            .status()
            .unwrap();
        let mut retained_terminal = false;
        for entry in fs::read_dir(&directory).unwrap() {
            let entry = entry.unwrap();
            retained_terminal |= entry.file_name().to_string_lossy().ends_with("-terminal.jsonl");
            fs::remove_file(entry.path()).unwrap();
        }
        fs::remove_dir(&directory).unwrap();
        assert!(status.success() && retained_terminal, "terminal journal child did not pass");
        return;
    };
    let directory = std::path::PathBuf::from(directory);
    assert!(observations::prepare_terminal_lane());
    let timing = TurnTimingState::default();
    timing.mark_turn_started();
    assert!(!timing.runtime_async_observations_enabled());
    // The pre-bind path must use the same scope as the later binding even
    // when it cannot acquire the timing mutex.
    {
        let _state = timing.state();
        timing.observe_core_terminal("before-bind", observations::CoreTerminalOutcome::Success, true);
    }
    timing.bind_runtime_observations("thread", "turn");
    assert!(timing.runtime_async_observations_enabled());
    timing.observe_core_terminal("after-bind", observations::CoreTerminalOutcome::Success, true);

    let expires = Instant::now() + Duration::from_secs(5);
    loop {
        let terminal_rows: Vec<Value> = fs::read_dir(&directory).unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.to_string_lossy().ends_with("-terminal.jsonl"))
            .flat_map(|path| {
                fs::read_to_string(path).unwrap().split_inclusive('\n')
                    .filter(|line| line.ends_with('\n'))
                    .map(|line| serde_json::from_str(line).unwrap())
                    .collect::<Vec<Value>>()
            })
            .collect();
        assert!(!terminal_rows.iter().any(|row| row["kind"] == "capture_overflow"));
        if let [before, after] = terminal_rows.as_slice() {
            assert_eq!(before["kind"], "core_terminal");
            assert_eq!(after["kind"], "core_terminal");
            assert_eq!(before["operation_id"], "before-bind");
            assert_eq!(after["operation_id"], "after-bind");
            assert_eq!(before["turn_id"], after["turn_id"]);
            assert!(before["turn_id"].as_str().is_some_and(|scope| !scope.is_empty()));
            break;
        }
        assert!(Instant::now() < expires, "terminal rows not retained: {terminal_rows:?}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

