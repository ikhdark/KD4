//! Content-free operation timings for a live turn, separate from the terminal profile.

use crate::protocol::{TurnTimingAttemptKind, TurnTimingGenerationPurpose, TurnTimingGenerationReason};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct LiveTurnOperations {
    pub model_requests: Vec<LiveModelRequest>,
    pub tool_calls: Vec<LiveToolCall>,
    pub model_request_history_truncated: bool,
    pub tool_call_timing_overflow: u32,
    pub generations_by_purpose: crate::protocol::TurnTimingGenerationPurposeCounts,
    /// Only retained transport phases, connector intervals and their coverage.
    #[ts(type = "unknown")]
    pub performance_observations: serde_json::Value,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct LiveModelRequest {
    pub generation_index: u32,
    pub generation_reason: TurnTimingGenerationReason,
    pub generation_purpose: Option<TurnTimingGenerationPurpose>,
    pub attempt_kind: TurnTimingAttemptKind,
    pub sampling_request_id: Option<String>,
    pub physical_attempt_ids: Vec<String>,
    pub model_emitted_tool_call_count: u32,
    #[ts(type = "number | null")]
    pub dispatch_ms: Option<u64>,
    #[ts(type = "number | null")]
    pub first_model_output_ms: Option<u64>,
    #[ts(type = "number | null")]
    pub first_actionable_output_ms: Option<u64>,
    #[ts(type = "number | null")]
    pub completed_ms: Option<u64>,
    #[ts(type = "number")]
    pub model_stream_wait_ns: u64,
    #[ts(type = "number | null")]
    pub decision_latency_ns: Option<u64>,
    /// Still dispatched at this observation. Not a synthetic completion.
    pub in_flight: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct LiveToolCall {
    pub call_id: String,
    pub tool_name: String,
    pub parent_call_id: Option<String>,
    pub parent_cell_id: Option<String>,
    pub generation_index: Option<u32>,
    pub outcome: Option<String>,
    #[ts(type = "number | null")]
    pub accepted_at_ms: Option<u64>,
    #[ts(type = "number | null")]
    pub delivered_at_ms: Option<u64>,
    #[ts(type = "number | null")]
    pub output_collected_at_ms: Option<u64>,
    #[ts(type = "number | null")]
    pub parallel_gate_wait_ms: Option<u64>,
    #[ts(type = "number | null")]
    pub handler_duration_ms: Option<u64>,
    #[ts(type = "number | null")]
    pub process_spawned_at_ms: Option<u64>,
    #[ts(type = "number | null")]
    pub process_exited_at_ms: Option<u64>,
}
