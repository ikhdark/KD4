//! Model request diagnostics, continuation identities and generation accounting.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use ts_rs::TS;

use crate::protocol::TokenUsage;
use crate::protocol::TokenUsageCoverage;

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

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
#[ts(rename_all = "snake_case", export_to = "v2/")]
pub enum DeterministicContinuationClass {
    #[default]
    UnchangedWait,
    ArtifactRange,
    AgentEventWait,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
#[ts(rename_all = "snake_case", export_to = "v2/")]
pub enum DeterministicContinuationHostAction {
    #[default]
    AwaitStateChange,
    DrainArtifactRanges,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, JsonSchema, TS)]
#[schemars(rename_all = "camelCase")]
#[ts(rename_all = "camelCase", export_to = "v2/")]
pub struct TurnTimingDeterministicContinuationReceipt {
    pub class: DeterministicContinuationClass,
    pub resource_identity_hash: String,
    pub state_revision: String,
    pub host_action: DeterministicContinuationHostAction,
    pub wire_identity: String,
    /// Internal proof of the owner-specific action bounds. The owning
    /// subsystem retains the exact typed bounds; telemetry identity carries
    /// only this redacted hash. It is intentionally absent from every wire,
    /// schema, and generated TypeScript representation.
    #[schemars(skip)]
    #[ts(skip)]
    pub action_bounds_hash: String,
    pub suppressed_continuation_count: u32,
}

impl TurnTimingDeterministicContinuationReceipt {
    pub fn new(
        class: DeterministicContinuationClass,
        resource_identity_hash: String,
        state_revision: String,
        host_action: DeterministicContinuationHostAction,
        action_bounds_hash: String,
        suppressed_continuation_count: u32,
    ) -> Self {
        let wire_identity = derive_continuation_wire_identity(
            class,
            &resource_identity_hash,
            &state_revision,
            host_action,
        );
        Self {
            class,
            resource_identity_hash,
            state_revision,
            host_action,
            wire_identity,
            action_bounds_hash,
            suppressed_continuation_count,
        }
    }

    pub fn wire_identity(&self) -> String {
        self.expected_wire_identity()
    }

    pub fn runtime_identity(&self) -> Option<String> {
        if self.action_bounds_hash.is_empty() {
            return None;
        }
        Some(format!(
            "{}|bounds:{}:{}",
            self.expected_wire_identity(),
            self.action_bounds_hash.len(),
            self.action_bounds_hash,
        ))
    }

    fn expected_wire_identity(&self) -> String {
        derive_continuation_wire_identity(
            self.class,
            &self.resource_identity_hash,
            &self.state_revision,
            self.host_action,
        )
    }
}

fn derive_continuation_wire_identity(
    class: DeterministicContinuationClass,
    resource_identity_hash: &str,
    state_revision: &str,
    host_action: DeterministicContinuationHostAction,
) -> String {
    fn class_name(class: DeterministicContinuationClass) -> &'static str {
        match class {
            DeterministicContinuationClass::UnchangedWait => "unchanged_wait",
            DeterministicContinuationClass::ArtifactRange => "artifact_range",
            DeterministicContinuationClass::AgentEventWait => "agent_event_wait",
        }
    }
    fn action_name(action: DeterministicContinuationHostAction) -> &'static str {
        match action {
            DeterministicContinuationHostAction::AwaitStateChange => "await_state_change",
            DeterministicContinuationHostAction::DrainArtifactRanges => "drain_artifact_ranges",
        }
    }
    format!(
        "v1|{}|{}:{}|{}:{}|{}",
        class_name(class),
        resource_identity_hash.len(),
        resource_identity_hash,
        state_revision.len(),
        state_revision,
        action_name(host_action),
    )
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DeterministicContinuationReceiptRef<'a> {
    class: DeterministicContinuationClass,
    resource_identity_hash: &'a str,
    state_revision: &'a str,
    host_action: DeterministicContinuationHostAction,
    wire_identity: String,
    suppressed_continuation_count: u32,
}

impl Serialize for TurnTimingDeterministicContinuationReceipt {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let expected = self.expected_wire_identity();
        DeterministicContinuationReceiptRef {
            class: self.class,
            resource_identity_hash: &self.resource_identity_hash,
            state_revision: &self.state_revision,
            host_action: self.host_action,
            wire_identity: expected,
            suppressed_continuation_count: self.suppressed_continuation_count,
        }
        .serialize(serializer)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeterministicContinuationReceiptOwned {
    class: DeterministicContinuationClass,
    resource_identity_hash: String,
    state_revision: String,
    host_action: DeterministicContinuationHostAction,
    #[serde(default)]
    wire_identity: Option<String>,
    suppressed_continuation_count: u32,
}

impl<'de> Deserialize<'de> for TurnTimingDeterministicContinuationReceipt {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let wire = DeterministicContinuationReceiptOwned::deserialize(deserializer)?;
        let expected = derive_continuation_wire_identity(
            wire.class,
            &wire.resource_identity_hash,
            &wire.state_revision,
            wire.host_action,
        );
        if let Some(serialized) = wire.wire_identity
            && serialized != expected
        {
            return Err(serde::de::Error::custom(
                "deterministic continuation wireIdentity does not match its canonical public fields",
            ));
        }
        Ok(Self {
            class: wire.class,
            resource_identity_hash: wire.resource_identity_hash,
            state_revision: wire.state_revision,
            host_action: wire.host_action,
            wire_identity: expected,
            action_bounds_hash: String::new(),
            suppressed_continuation_count: wire.suppressed_continuation_count,
        })
    }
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
