//! Defines the generation counters of a turn.

use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use ts_rs::TS;

use crate::protocol::TokenUsageCoverage;
use super::TurnTimingGenerationPurpose;

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct TurnTimingGenerationReasonCounts {
    pub initial: u32,
    pub tool_continuation: u32,
    pub compaction: u32,
    pub subagent: u32,
    pub other: u32,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct TurnTimingGenerationDispositionCounts {
    #[serde(default)]
    pub unknown: u32,
    #[serde(default)]
    pub decision_bearing: u32,
    #[serde(default)]
    pub deterministic: u32,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct TurnTimingGenerationPurposeCounts {
    pub initial_reasoning: u32,
    pub implementation_decision: u32,
    pub wait: u32,
    pub failure_diagnosis: u32,
    pub validation_interpretation: u32,
    pub repair: u32,
    pub coordination: u32,
    pub artifact_continuation: u32,
    pub compaction_recovery: u32,
    pub terminal_completion_reasoning: u32,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct TurnTimingGenerationPurposeAggregate {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub coverage: Option<TokenUsageCoverage>,
    /// Expected physical usage reports. Absent in legacy aggregates and when
    /// model request history is truncated; in that case token totals cover
    /// retained history only, not the whole turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub expected_usage_count: Option<u64>,
    /// Attributable reports observed. Totals are lower bounds unless equal to expected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub observed_usage_count: Option<u64>,
    pub purpose: TurnTimingGenerationPurpose,
    pub generations: u32,
    pub model_stream_wait_ns: u64,
    /// Sum of dispatch-to-first-actionable-output latency for requests where
    /// an actionable output was observed.
    #[serde(default)]
    pub decision_latency_ns: u64,
    #[serde(default)]
    pub decision_ready_requests: u32,
    pub tool_calls: u32,
    /// Sum of per-generation unioned tool-active durations. Parallel tools
    /// within one generation are not double-counted.
    #[serde(default)]
    pub tool_active_union_ns: u64,
    pub output_tokens: u64,
    pub reasoning_output_tokens: u64,
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub cached_input_tokens: u64,
    /// Provider remainder, not visible/final text. Completeness also requires
    /// TurnTiming.model_request_history_truncated == Some(false).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub output_excluding_reported_reasoning_tokens: Option<u64>,
    /// Deprecated compatibility remainder; never add it to the canonical field.
    #[serde(default)]
    pub visible_output_tokens: u64,
    #[serde(default)]
    pub total_tokens: u64,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct TurnTimingAttemptKindCounts {
    pub primary: u32,
    pub retry: u32,
}
