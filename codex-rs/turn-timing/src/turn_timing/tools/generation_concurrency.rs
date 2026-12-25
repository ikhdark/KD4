//! Counts model-issued calls held concurrently by the owning generation.

use crate::turn_timing::TurnTimingState;

impl TurnTimingState {
    /// Records a direct tool call emitted by the model. Nested code-mode calls
    /// remain in the legacy aggregate but do not inflate this source-side
    /// serialization diagnostic.
    pub fn record_model_emitted_tool_call(&self) {
        let mut state = self.state();
        let sample = self.clock.sample();
        state.advance(sample.time.monotonic_ns);
        if let Some(request) = state.current_generation_owner_mut() {
            request.model_emitted_tool_call_count =
                request.model_emitted_tool_call_count.saturating_add(1);
        }
    }

    /// Records executor gate admission and the exact peak number of direct
    /// model-issued calls held concurrently for the owning generation.
    pub fn record_model_tool_gate_admitted(&self) {
        let mut state = self.state();
        let sample = self.clock.sample();
        state.advance(sample.time.monotonic_ns);
        if let Some(request) = state.current_generation_owner_mut() {
            request.executor_admitted_tool_call_count =
                request.executor_admitted_tool_call_count.saturating_add(1);
            request.executor_active_tool_call_count =
                request.executor_active_tool_call_count.saturating_add(1);
            request.executor_max_concurrent_tool_calls = request
                .executor_max_concurrent_tool_calls
                .max(request.executor_active_tool_call_count);
        }
    }

    pub fn record_model_tool_gate_released(&self) {
        let mut state = self.state();
        let sample = self.clock.sample();
        state.advance(sample.time.monotonic_ns);
        if let Some(request) = state.current_generation_owner_mut() {
            request.executor_active_tool_call_count =
                request.executor_active_tool_call_count.saturating_sub(1);
        }
    }
}
