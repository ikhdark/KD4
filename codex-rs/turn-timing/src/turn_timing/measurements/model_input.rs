//! Owns evidence of what a model request carried as input.

use serde_json::Value;
use serde_json::json;

use super::Capture;
use super::LIMIT;
use super::super::*;

pub(super) const LOGICAL_CONTEXT_BASIS: &str = "full_logical_prompt_v2_with_text_controls_before_transport_delta";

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

    pub(in crate::turn_timing) fn input_prefix(&mut self, attempt: &str, evidence: Value) {
        self.enabled = true;
        if self.input_prefixes.contains_key(attempt) { return; }
        self.actual_input_prefixes = self.actual_input_prefixes.saturating_add(1);
        if self.input_prefixes.len() >= LIMIT {
            self.dropped_input_prefixes = self.dropped_input_prefixes.saturating_add(1);
            return;
        }
        self.input_prefixes.insert(attempt.to_owned(), evidence);
    }
}

impl TurnTimingState {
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
        let preceding = start_ns.and_then(|at| state.preceding_request_id(at)).map(str::to_owned);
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
}
