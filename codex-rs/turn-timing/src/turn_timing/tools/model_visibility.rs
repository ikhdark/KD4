//! Owns the moment a direct tool output becomes input for the next model request.

use codex_protocol::protocol::ToolExecutionId;
use codex_protocol::protocol::TurnTimingToolCallSource;

use crate::turn_timing::ArchiveEvent;
use crate::turn_timing::ArchiveProducer;
use crate::turn_timing::TurnTimingState;
use crate::turn_timing::tools::MAX_TOOL_CALL_TIMINGS;
use crate::turn_timing::u128_to_u64_ms;

impl TurnTimingState {
    /// Records the point at which a direct tool result has been inserted into
    /// model-visible history. This is intentionally separate from durable
    /// rollout persistence.
    pub async fn record_tool_outputs_model_visible<'a>(
        &self,
        call_ids: impl Iterator<Item = &'a str> + Send,
    ) {
        // Keep the existing async observer interface, but diagnostic I/O must
        // not hold up the publication of the already-committed tool result.
        for call_id in call_ids {
            self.record_tool_output_model_visible(call_id);
        }
    }

    pub fn record_tool_result_executions_model_visible(&self, executions: &[ToolExecutionId]) {
        for id in executions {
            self.record_direct_output_model_visible(None, Some(id));
        }
    }

    pub fn record_tool_output_model_visible(&self, call_id: &str) {
        self.record_direct_output_model_visible(Some(call_id), None);
    }

    fn record_direct_output_model_visible(&self, call_id: Option<&str>, known_id: Option<&ToolExecutionId>) {
        let mut archive = ArchiveProducer::default();
        let mut state = self.state();
        let sample = self.clock.sample();
        state.advance(sample.time.monotonic_ns);
        if state.completed_snapshot.is_some() {
            state.invalid_transition();
            return;
        }
        let model_visible_at_ms = state
            .elapsed_since_start(sample.time.monotonic_ns)
            .map(u128_to_u64_ms);
        let generation = state.current_generation_id();
        let execution_id = if let Some(known_id) = known_id {
            if !state.tool_closure.entries.get(known_id)
                .is_some_and(|entry| entry.identity.source == TurnTimingToolCallSource::Direct)
            {
                return;
            }
            Some(known_id.clone())
        } else {
            call_id.and_then(|call_id| state.tool_closure.accepted_call(
                call_id, &generation, TurnTimingToolCallSource::Direct,
            )).map(|identity| identity.execution_id.clone())
        };
        let mut candidates = state.tool_calls.iter_mut().filter(|tool_call| {
            tool_call.source == TurnTimingToolCallSource::Direct
                && execution_id.as_ref().map_or_else(
                    || call_id == Some(tool_call.call_id.as_str())
                        && tool_call.sampling_generation_id == generation,
                    |id| &tool_call.execution_id == id,
                )
        });
        if let Some(tool_call) = candidates.next() {
            if candidates.next().is_none() && tool_call.output_model_visible_at_ms.is_none() {
                tool_call.output_model_visible_at_ms = model_visible_at_ms;
            }
        } else if execution_id.is_some() && state.tool_calls.len() >= MAX_TOOL_CALL_TIMINGS {
            // The capped row cannot carry this result's consumption edge.
            state.unrecorded_tool_result_consumptions =
                state.unrecorded_tool_result_consumptions.saturating_add(1);
            state.archive_record(&mut archive, false, || ArchiveEvent::ModelVisible { execution_id, at_ms: model_visible_at_ms });
        }
    }
}
