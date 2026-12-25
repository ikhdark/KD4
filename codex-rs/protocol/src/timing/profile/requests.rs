//! Model request diagnostics, continuation identities and generation accounting.

mod continuation_receipt;
mod generation_counts;

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use ts_rs::TS;

use crate::protocol::TokenUsage;
use crate::protocol::TokenUsageCoverage;
pub use continuation_receipt::DeterministicContinuationClass;
pub use continuation_receipt::DeterministicContinuationHostAction;
pub use continuation_receipt::TurnTimingDeterministicContinuationReceipt;
pub use generation_counts::TurnTimingAttemptKindCounts;
pub use generation_counts::TurnTimingGenerationDispositionCounts;
pub use generation_counts::TurnTimingGenerationPurposeAggregate;
pub use generation_counts::TurnTimingGenerationPurposeCounts;
pub use generation_counts::TurnTimingGenerationReasonCounts;

/// Semantic basis used by request token-category accounting.
///
/// Categories describe the complete logical prompt presented to the model.
/// They do not describe only websocket deltas, newly allocated client memory,
/// uncached provider input, or reconciliation residuals.
#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
#[ts(rename_all = "snake_case", export_to = "v2/")]
pub enum TurnTimingTokenCategoryBasis {
    #[default]
    FullLogicalPrompt,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct TurnTimingRequestTokenCategories {
    /// Exact content hashes from prompt provenance, not the state fingerprint.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub prompt_section_sha256: BTreeMap<String, String>,
    #[serde(default)]
    pub accounting_basis: TurnTimingTokenCategoryBasis,
    #[serde(default)]
    pub base_instructions: u64,
    #[serde(default)]
    pub tool_schemas: u64,
    #[serde(default)]
    pub conversation_history: u64,
    /// Serialized tool-result bytes in this request's full logical input,
    /// including retained results. Subset of conversation_history; not transport bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub tool_output_serialized_bytes: Option<u64>,
    /// Native tool-result token estimate for this request's full logical input,
    /// including retained results. Subset of conversation_history; not provider usage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub tool_output_tokens_estimate: Option<u64>,
    #[serde(default)]
    pub current_input: u64,
    #[serde(default)]
    pub repository_context: u64,
    #[serde(default)]
    pub other_injected_context: u64,
    /// Sum of the mutually exclusive category estimates above.
    #[serde(default)]
    pub logical_total: u64,
    /// One-pass local estimate over the complete serialized logical prompt.
    #[serde(default)]
    pub local_input_estimate: u64,
    /// `local_input_estimate - logical_total`. This exposes estimator and JSON
    /// envelope effects instead of silently assigning them to a category.
    #[serde(default)]
    pub local_reconciliation_residual: i64,
    /// Provider-reported full input tokens, when usage was returned.
    #[serde(default)]
    #[ts(type = "number | null")]
    pub provider_input_tokens: Option<u64>,
    /// `provider_input_tokens - logical_total`, when provider usage exists.
    #[serde(default)]
    #[ts(type = "number | null")]
    pub provider_reconciliation_residual: Option<i64>,
    /// Overlapping diagnostic: logical tokens in categories whose exact hash
    /// matched the preceding request. This is not added to `logical_total`.
    #[serde(default)]
    pub repeated_unchanged_context: u64,
    /// Fixed-prefix categories whose exact hash differed from the preceding
    /// request. Non-empty explains why fixed-prefix reuse was ineligible.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fixed_prefix_changed_categories: Vec<String>,
    /// Input items the preceding request sent, from this request's own
    /// comparison. Absent on the first request of a comparison chain, which has
    /// no predecessor to diverge from.
    ///
    /// A whole-history digest changes on every request by design, so it cannot
    /// distinguish appending from rewriting. These three fields can: with
    /// `history_prefix_items_reused == history_items_previous` the request only
    /// appended, and a smaller `history_first_divergent_index` locates where the
    /// prefix was rewritten or truncated instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub history_items_previous: Option<u32>,
    /// Leading input items identical to the preceding request's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub history_prefix_items_reused: Option<u32>,
    /// First input index whose digest differs from the preceding request's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub history_first_divergent_index: Option<u32>,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS, strum_macros::IntoStaticStr)]
#[strum(serialize_all = "snake_case")]
#[serde(rename_all = "snake_case")]
#[ts(rename_all = "snake_case", export_to = "v2/")]
pub enum TurnTimingRequestDiagnosticsStatus {
    #[default]
    Pending,
    Complete,
    Unavailable,
}

impl TurnTimingRequestDiagnosticsStatus {
    pub fn as_str(self) -> &'static str {
        self.into()
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct TurnTimingModelRequest {
    /// SHA256 of the full logical instructions/input/tools, before transport
    /// delta normalization, independently of optional heavy diagnostics.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub logical_context_sha256: Option<String>,
    /// Versioned content-free JSON delivery summaries by retained physical
    /// attempt. Chunks are decoded deltas, not individual provider tokens.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub stream_delivery_by_attempt: BTreeMap<String, String>,
    /// Host queue observations by physical attempt, then api_to_mapper or
    /// mapper_to_turn stage. Missing stages are unknown, not zero. Queue sums
    /// overlap provider work and each other; never subtract them from model wait
    /// to invent provider computation time.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub response_queue_timing_by_attempt:
        BTreeMap<String, BTreeMap<String, crate::timing::ResponseQueueTiming>>,
    /// Named setup-phase union durations in nanoseconds, frozen at dispatch.
    /// Measured from request preparation (or attempt start for retries), not
    /// cumulative across the turn. Phases can overlap and must not be summed.
    /// Empty for older records or attempts that never dispatched.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub setup_phase_ns: BTreeMap<String, u64>,
    /// SHA-256 of the exact serialized transport body for each dispatched
    /// physical attempt. Includes retry bodies and websocket deltas.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub request_sha256_by_attempt: BTreeMap<String, String>,
    /// Hashes of serialized top-level transport fields, captured at dispatch
    /// even when optional prompt/token diagnostics have not finished.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub request_section_sha256_by_attempt: BTreeMap<String, BTreeMap<String, String>>,
    /// Provider response IDs retained so offline replay preserves websocket
    /// continuation requests rather than inventing new response identities.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub response_id_by_attempt: BTreeMap<String, String>,
    /// Zero-based logical generation owning this physical provider attempt.
    #[serde(default)]
    pub generation_index: u32,
    #[serde(default)]
    pub generation_reason: TurnTimingGenerationReason,
    /// Stable workflow purpose for the logical generation. Physical retries
    /// inherit this value from their owning generation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub generation_purpose: Option<TurnTimingGenerationPurpose>,
    #[serde(default)]
    pub disposition: TurnTimingGenerationDisposition,
    /// A redacted hash of only the structured state relevant to this request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub relevant_state_fingerprint: Option<String>,
    /// Stable identity shared by every physical provider attempt for this
    /// logical request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub sampling_request_id: Option<String>,
    /// Physical provider attempts observed for this logical request, including
    /// same-transport retries.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub physical_attempt_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub progress_kinds: Vec<TurnTimingProgressKind>,
    /// False only after the next completed continuation is observed choosing
    /// the same complete ordered tool actions (names and arguments). True may
    /// cover an unknown or unobserved next action; absence is also unknown.
    /// This is not a completion test.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub next_structured_action_changed: Option<bool>,
    #[serde(default)]
    pub unchanged_relevant_state: bool,
    #[serde(default)]
    pub attempt_kind: TurnTimingAttemptKind,
    pub is_continuation: bool,
    /// Directly observed model-stream wait for this physical attempt.
    #[serde(default)]
    pub model_stream_wait_ns: u64,
    /// Dispatch-to-first-actionable-output latency. This excludes reasoning
    /// deltas and partial tool arguments; missing actionable output stays null.
    #[serde(default)]
    #[ts(type = "number | null")]
    pub decision_latency_ns: Option<u64>,
    /// Unique tool calls accepted for this generation, including unpolled calls.
    /// Timing schemas <=32 counted calls at executor polling instead.
    #[serde(default)]
    pub tool_call_count: u32,
    /// Tool calls parsed from completed model output before relay persistence
    /// or executor polling. Recorded on the generation's primary attempt.
    #[serde(default)]
    pub model_emitted_tool_call_count: u32,
    /// Direct model-issued calls that acquired the executor admission gate.
    #[serde(default)]
    pub executor_admitted_tool_call_count: u32,
    /// Peak direct model-issued calls holding executor admission concurrently.
    #[serde(default)]
    pub executor_max_concurrent_tool_calls: u32,
    /// Unioned tool-active duration attributed to this generation. Parallel
    /// tool calls are counted once per wall-clock interval.
    #[serde(default)]
    pub tool_active_union_ns: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub reasoning_output_tokens: u64,
    /// Provider-reported receipts keyed by retained physical attempt ID.
    /// A missing key is unknown, not zero. Sum this map only with appropriate
    /// receipt and attempt-retention coverage; never add the compatibility
    /// receipt below.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub token_usage_by_attempt: BTreeMap<String, TurnTimingProviderTokenUsage>,
    /// Owner of the compatibility `tokenUsage` receipt when observed.
    /// Absent for legacy or unattributed usage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub token_usage_physical_attempt_id: Option<String>,
    /// Compatibility view of one receipt, never a logical-request total.
    /// For attributed usage, this is the last retained attempt in dispatch
    /// order with a receipt and duplicates its entry in `tokenUsageByAttempt`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub token_usage: Option<TurnTimingProviderTokenUsage>,
    /// Full logical prompt accounting and section hashes. No prompt text,
    /// repository paths, or tool arguments are persisted here.
    #[serde(default)]
    pub request_token_categories: Option<TurnTimingRequestTokenCategories>,
    /// Optional diagnostics can finish after the turn. Late diagnostic records
    /// use sampling_request_id and physical_attempt_id to update this row.
    #[serde(default)]
    pub request_diagnostics_status: TurnTimingRequestDiagnosticsStatus,
    /// Whether this logical request exactly matched the preceding stable
    /// prompt prefix under the same prompt-cache identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub fixed_prefix_reuse_eligible: Option<bool>,
    /// Stable SHA-256 fingerprint of the prompt cache key sent to the provider.
    /// The raw key is intentionally not persisted in timing diagnostics.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub prompt_cache_key_fingerprint: Option<String>,
    #[serde(default)]
    #[ts(type = "number | null")]
    pub dispatch_ms: Option<u64>,
    #[serde(default)]
    #[ts(type = "number | null")]
    pub first_model_output_ms: Option<u64>,
    #[serde(default)]
    #[ts(type = "number | null")]
    pub first_actionable_output_ms: Option<u64>,
    #[serde(default)]
    #[ts(type = "number | null")]
    pub completed_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
#[ts(rename_all = "snake_case", export_to = "v2/")]
pub enum TurnTimingGenerationDisposition {
    #[default]
    Unknown,
    DecisionBearing,
    Deterministic,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
#[ts(rename_all = "snake_case", export_to = "v2/")]
pub enum TurnTimingGenerationPurpose {
    #[default]
    #[serde(rename = "initial")]
    #[ts(rename = "initial")]
    InitialReasoning,
    #[serde(rename = "implementation")]
    #[ts(rename = "implementation")]
    ImplementationDecision,
    Wait,
    FailureDiagnosis,
    ValidationInterpretation,
    Repair,
    #[serde(rename = "agent_coordination")]
    #[ts(rename = "agent_coordination")]
    Coordination,
    #[serde(rename = "tool_result_interpretation")]
    #[ts(rename = "tool_result_interpretation")]
    ArtifactContinuation,
    CompactionRecovery,
    #[serde(rename = "terminal")]
    #[ts(rename = "terminal")]
    TerminalCompletionReasoning,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct TurnTimingProviderTokenUsage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub coverage: Option<TokenUsageCoverage>,
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    /// Provider output minus explicitly reported reasoning, not visible text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub output_excluding_reported_reasoning_tokens: Option<u64>,
    /// Deprecated compatibility remainder. Not a final-answer text count;
    /// consult coverage and the canonical optional field before interpreting it.
    pub visible_output_tokens: u64,
    pub reasoning_tokens: u64,
    pub total_tokens: u64,
}

impl From<&TokenUsage> for TurnTimingProviderTokenUsage {
    fn from(usage: &TokenUsage) -> Self {
        let output_tokens = u64::try_from(usage.output_tokens.max(0)).unwrap_or(u64::MAX);
        let reasoning_tokens =
            u64::try_from(usage.reasoning_output_tokens.max(0)).unwrap_or(u64::MAX);
        Self {
            coverage: usage.coverage,
            output_excluding_reported_reasoning_tokens: usage
                .known_visible_output()
                .and_then(|tokens| u64::try_from(tokens).ok()),
            input_tokens: u64::try_from(usage.input_tokens.max(0)).unwrap_or(u64::MAX),
            cached_input_tokens: u64::try_from(usage.cached_input_tokens.max(0))
                .unwrap_or(u64::MAX),
            visible_output_tokens: output_tokens.saturating_sub(reasoning_tokens),
            reasoning_tokens,
            total_tokens: u64::try_from(usage.total_tokens.max(0)).unwrap_or(u64::MAX),
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct TurnTimingDiagnosticTokenAggregate {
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
    pub logical_generations: u32,
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    /// Same provider remainder as the per-request canonical field. Retained
    /// window only when TurnTiming.model_request_history_truncated is true.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub output_excluding_reported_reasoning_tokens: Option<u64>,
    /// Deprecated compatibility remainder; never add it to the canonical field.
    pub visible_output_tokens: u64,
    pub reasoning_tokens: u64,
    pub total_tokens: u64,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct TurnTimingDiagnosticLatencyAggregate {
    pub logical_generations: u32,
    pub physical_attempts: u32,
    pub model_stream_wait_ns: u64,
    pub decision_ready_attempts: u32,
    pub decision_latency_ns: u64,
    pub tool_calls: u32,
    pub tool_active_union_ns: u64,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
#[ts(rename_all = "snake_case", export_to = "v2/")]
pub enum TurnTimingProgressKind {
    WorkspaceMutation,
    ValidationResult,
    FailureObservation,
    NewSourceEvidence,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
#[ts(rename_all = "snake_case", export_to = "v2/")]
pub enum TurnTimingGenerationReason {
    Initial,
    ToolContinuation,
    Compaction,
    Subagent,
    #[default]
    Other,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
#[ts(rename_all = "snake_case", export_to = "v2/")]
pub enum TurnTimingAttemptKind {
    #[default]
    Primary,
    Retry,
}
