//! Content-free operation timings for a live turn, separate from the terminal profile.

use std::collections::BTreeMap;

use crate::protocol::{
    TurnTimingAttemptKind, TurnTimingGenerationPurpose, TurnTimingGenerationReason,
    TurnTimingProviderTokenUsage, TurnTimingRequestDiagnosticsStatus,
};
use crate::timing::ResponseQueueTiming;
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
    /// Older live snapshots omitted this status; absence is not pending.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub request_diagnostics_status: Option<TurnTimingRequestDiagnosticsStatus>,
    /// Content-free delivery summaries for retained attempts that published one.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub stream_delivery_by_attempt: BTreeMap<String, String>,
    /// Physical attempt, then host queue stage. Missing stages are unknown.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub response_queue_timing_by_attempt: BTreeMap<String, BTreeMap<String, ResponseQueueTiming>>,
    /// Provider receipts by retained physical attempt. Missing receipts are unknown.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub token_usage_by_attempt: BTreeMap<String, TurnTimingProviderTokenUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub token_usage_physical_attempt_id: Option<String>,
    /// One compatibility receipt, never an additional contribution to the attempt map.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub token_usage: Option<TurnTimingProviderTokenUsage>,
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
