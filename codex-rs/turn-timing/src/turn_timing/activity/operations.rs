//! Project the retained request and relay rows under the live timeline's clock and lock.

use super::TurnTimingStateInner;
use super::super::protocol_snapshot::{public_ms, public_ns};
use codex_protocol::timing::live::{LiveModelRequest, LiveToolCall, LiveTurnOperations};

impl TurnTimingStateInner {
    pub(super) fn live_operations(&self, tail_ns: u64) -> LiveTurnOperations {
        // Saturation in this observation must not change the final profile.
        let mut saturation = 0;
        let model_requests = self.model_requests.iter().enumerate().map(|(index, row)| {
            let latest = index + 1 == self.model_requests.len();
            // add_unions has only charged stream wait through the last event.
            let wait = if latest && self.activity.model_stream_wait > 0 {
                row.model_stream_wait_ns.saturating_add(u128::from(tail_ns))
            } else {
                row.model_stream_wait_ns
            };
            LiveModelRequest {
                generation_index: row.generation_index,
                generation_reason: row.generation_reason,
                generation_purpose: row.generation_purpose,
                attempt_kind: row.attempt_kind,
                sampling_request_id: row.sampling_request_id.clone(),
                physical_attempt_ids: row.physical_attempt_ids.clone(),
                request_diagnostics_status: Some(row.request_diagnostics_status),
                stream_delivery_by_attempt: row.stream_delivery_by_attempt.clone(),
                response_queue_timing_by_attempt: row.response_queue_timing_by_attempt.clone(),
                token_usage_by_attempt: row.token_usage_by_attempt.iter()
                    .map(|(id, usage)| (id.clone(), usage.receipt.clone())).collect(),
                token_usage_physical_attempt_id: row.token_usage_physical_attempt_id.clone(),
                token_usage: row.token_usage.clone(),
                model_emitted_tool_call_count: row.model_emitted_tool_call_count,
                dispatch_ms: row.dispatch_ns.map(|ns| public_ms(ns, &mut saturation)),
                first_model_output_ms: row.first_model_output_ns.map(|ns| public_ms(ns, &mut saturation)),
                first_actionable_output_ms: row.first_actionable_output_ns.map(|ns| public_ms(ns, &mut saturation)),
                completed_ms: row.completed_ns.map(|ns| public_ms(ns, &mut saturation)),
                model_stream_wait_ns: public_ns(wait, &mut saturation),
                decision_latency_ns: row.decision_latency_ns().map(|ns| public_ns(ns, &mut saturation)),
                in_flight: latest && self.activity.provider_request_dispatched
                    && row.dispatch_ns.is_some() && row.completed_ns.is_none(),
            }
        }).collect();
        let tool_calls = self.tool_calls.iter().map(|row| LiveToolCall {
            call_id: row.call_id.clone(),
            tool_name: row.tool_name.clone(),
            parent_call_id: row.parent_call_id.clone(),
            parent_cell_id: row.parent_cell_id.clone(),
            generation_index: row.generation_index,
            outcome: row.outcome.clone(),
            accepted_at_ms: row.accepted_at_ms,
            delivered_at_ms: row.delivered_at_ms,
            output_collected_at_ms: row.output_collected_at_ms,
            parallel_gate_wait_ms: row.parallel_gate_wait_ms,
            handler_duration_ms: row.handler_duration_ms,
            process_spawned_at_ms: row.process_spawned_at_ms,
            process_exited_at_ms: row.process_exited_at_ms,
        }).collect();
        LiveTurnOperations {
            model_requests,
            tool_calls,
            model_request_history_truncated: self.model_request_history_truncated,
            tool_call_timing_overflow: self.tool_call_timing_overflow,
            generations_by_purpose: self.counters.generations_by_purpose.clone(),
            performance_observations: self.measurements.performance.live_transport(),
        }
    }
}
