//! Owns the endpoint of the future that drives one model request.

use serde_json::json;

use super::super::*;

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
        // A scope can return before transport dispatch. Neither that exit
        // nor a scope spanning multiple requests identifies a local endpoint.
        state.measurements.enabled = true;
        let closure = state.model_requests.last()
            .filter(|request| Some(request.generation_index) == generation
                && request.logical_request_sequence.checked_sub(1) == Some(prior_request_sequence)
                && request.logical_request_sequence == state.measurements.actual_logical_requests
                && request.dispatch_ns.is_some() && request.dispatched_attempt_count != 0
                && request.sampling_request_id.as_deref().is_some_and(|id| !id.is_empty()))
            .and_then(|request| Some((request.sampling_request_id.clone()?, json!({
                "samplingRequestId":request.sampling_request_id,
                "physicalAttemptIds":request.physical_attempt_ids,
                "dispatchMs":request.dispatch_ns.map(u128_to_u64_ms), "ownerEndMs":end_ms,
                "providerCompleted":request.completed_ns.is_some(),
                "basis":"sampling_future_scope_exit"}))));
        if let Some((id, closure)) = closure {
            state.measurements.request_owner_ends.record(id.clone(), closure.clone());
            drop(state);
            self.observe_runtime("model_owner_finished", &id, closure);
        } else {
            let unbound = &mut state.measurements.unbound_request_owners;
            *unbound = unbound.saturating_add(1);
            drop(state);
            self.observe_runtime("model_owner_unidentified", "", json!({"generation":generation}));
        }
    }
}
