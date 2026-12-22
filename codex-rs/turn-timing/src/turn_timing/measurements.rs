//! Bounded evidence attached to the existing terminal timing snapshot.
//! Facts are recorded at transport/result ownership boundaries. Semantic work
//! labels are explicit assertions, never inferred from a failed call or edit.
use super::*;
use super::labels::{AttemptRetention, RecoveryOutcome, WorkKind};
use codex_protocol::timing::ModelAttemptOutcome;
use serde_json::{Value, json};

mod annotations;
mod budgets;
pub use budgets::BudgetDecision;
mod runtime;
mod snapshot;
mod structural;
pub use structural::structural_observer_for_source;

const LIMIT: usize = 1024;
const QUOTA_LIMIT: usize = 128;
const LOGICAL_CONTEXT_BASIS: &str = "full_logical_prompt_v2_with_text_controls_before_transport_delta";

#[derive(Clone, Copy, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum FinalRequestStatus {
    NoAcceptedMessage,
    Accepted,
    Unavailable,
}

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
    budgets: budgets::Inventory,
    structural: structural::Inventory,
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

fn text(value: Option<&Value>) -> bool {
    value.and_then(Value::as_str).is_some_and(|value| !value.trim().is_empty() && value.len() <= 256)
}

impl Capture {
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
                .unwrap_or_else(|| unreachable!("a full quota inventory has an interior row"));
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
            if annotation["workKind"] != WorkKind::Rework.as_str()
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
            "end_time":null, "outcome":null, "retention_status":AttemptRetention::Incomplete.as_str(),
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

    pub(super) fn finish(&mut self, attempt: &str, elapsed_ns: u128, outcome: ModelAttemptOutcome, progress: bool, usage: Option<&TokenUsage>) {
        // A request owner can outlive the physical attempt, for example during
        // retry backoff. Its later drop cannot revise an observed terminal row.
        if let Some(row) = self.attempts.get_mut(attempt)
            && row["outcome"].is_null()
        {
            row["end_time"] = json!(elapsed_ns as f64 / 1e9);
            row["outcome"] = json!(outcome.as_str());
            row["native_actionable_output_observed"] = json!(progress);
            row["retention_status"] = json!(AttemptRetention::Complete.as_str());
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
        let Some(message) = message else { return json!({"status":FinalRequestStatus::NoAcceptedMessage}); };
        let state = self.state();
        match state.measurements.final_candidates.get(&message.completion_attempt_id)
            .filter(|row| row["itemId"].as_str() == Some(message.item_id.as_str())) {
            Some(row) => { let mut row = row.clone(); row["status"] = json!(FinalRequestStatus::Accepted); row },
            None => json!({"status":FinalRequestStatus::Unavailable, "reason":"originating_request_not_recorded"}),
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

    pub fn record_model_context_sha256_for_request(
        &self,
        sampling_request_id: &str,
        physical_attempt_id: &str,
        hash: String,
    ) {
        let mut state = self.state();
        let Some(request) = state.model_requests.iter_mut().rev().find(|request| {
            request.has_attempt(sampling_request_id, physical_attempt_id)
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
                    "sampling_request_id": sampling_request_id,
                    "physical_attempt_id": physical_attempt_id,
                    "logical_context_sha256": hash,
                    "basis": LOGICAL_CONTEXT_BASIS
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
                json!({"sampling_request_id":identity, "logical_context_sha256":hash, "basis":LOGICAL_CONTEXT_BASIS}));
        }
    }

    pub fn record_model_attempt_outcome(&self, attempt: &str, outcome: &str, progress: bool, usage: Option<&TokenUsage>) {
        let Some(outcome) = ModelAttemptOutcome::from_wire(outcome) else { return; };
        let observed = self.clock.sample().time.monotonic_ns;
        let mut archive = ArchiveProducer::default();
        let mut state = self.state();
        let Some(elapsed_ns) = state.event_offset_ns(observed) else { return; };
        // The transport can finish (including failure or cancellation) before
        // core drains the response queue. Stop model activity at this physical
        // attempt's endpoint, not on a later consumer poll or next dispatch.
        if state.active_provider_attempt.as_ref().is_some_and(|(_, id)| id == attempt) {
            state.end_provider_activity(observed);
        }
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
                physical_attempt_id: attempt.to_owned(), at_ms, outcome: outcome.as_str(),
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
                "outcome": outcome.as_str(),
                "native_actionable_output_observed": progress,
                "usage": usage.map(TurnTimingProviderTokenUsage::from),
            }));
        }
    }
}

