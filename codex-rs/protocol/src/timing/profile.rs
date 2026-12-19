//! Terminal turn profile, evidence schemas and wire compatibility rules.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use ts_rs::TS;

use crate::models::MessagePhase;
use crate::protocol::TurnCompletionAssessment;
use crate::protocol::TurnExecutionStopCause;
use crate::protocol::TurnFinalAnswer;

mod requests;
mod tools;

pub use requests::{
    DeterministicContinuationClass, DeterministicContinuationHostAction, TurnTimingAttemptKind,
    TurnTimingAttemptKindCounts, TurnTimingDeterministicContinuationReceipt,
    TurnTimingDiagnosticLatencyAggregate, TurnTimingDiagnosticTokenAggregate,
    TurnTimingGenerationDisposition, TurnTimingGenerationDispositionCounts,
    TurnTimingGenerationPurpose, TurnTimingGenerationPurposeAggregate,
    TurnTimingGenerationPurposeCounts, TurnTimingGenerationReason,
    TurnTimingGenerationReasonCounts, TurnTimingModelRequest, TurnTimingProgressKind,
    TurnTimingProviderTokenUsage, TurnTimingRequestDiagnosticsStatus,
    TurnTimingRequestTokenCategories, TurnTimingTokenCategoryBasis,
};
pub use tools::{
    NextSampleBlockReason, SamplingGenerationId, ToolExecutionId, ToolLifecycleBoundary,
    ToolLifecycleContext, ToolLifecycleTimerWait, ToolLifecycleWakeReason, TurnTimingToolCall,
    TurnTimingToolCallIdentity, TurnTimingToolCallSource, TurnTimingToolClosure,
    TurnTimingToolDurationsNs, TurnTimingToolLifecycleEvent,
};

// Schema views constrain the stable evidence boundary, while native and offline
// producers can continue adding producer-specific extension records.
#[allow(dead_code)]
#[derive(JsonSchema)]
#[serde(untagged)]
enum TurnTimingMeasurementEvidenceSchema {
    Versioned(TurnTimingMeasurementEvidenceV1Schema),
    // Older archive-only profiles were emitted without an envelope version.
    Archive(TurnTimingLegacyArchiveEvidenceSchema),
    ProcessWait(TurnTimingLegacyProcessWaitEvidenceSchema),
}

#[allow(dead_code)]
#[derive(JsonSchema)]
#[serde(rename_all = "camelCase")]
struct TurnTimingMeasurementEvidenceV1Schema {
    #[schemars(range(min = 1, max = 1))]
    schema_version: u16,
    causal_identity: Option<TurnTimingEvidenceIdentitySchema>,
    requests: Option<TurnTimingEvidenceInventorySchema<TurnTimingEvidenceRequestSchema>>,
    outputs: Option<TurnTimingEvidenceInventorySchema<BTreeMap<String, serde_json::Value>>>,
    budget_decisions: Option<TurnTimingEvidenceInventorySchema<BTreeMap<String, serde_json::Value>>>,
    tool_timing_overflow: Option<BTreeMap<String, serde_json::Value>>,
    process_wait_attribution: Option<BTreeMap<String, serde_json::Value>>,
}

#[allow(dead_code)]
#[derive(JsonSchema)]
#[serde(rename_all = "camelCase")]
struct TurnTimingLegacyArchiveEvidenceSchema {
    schema_version: Option<()>,
    tool_timing_overflow: BTreeMap<String, serde_json::Value>,
}

#[allow(dead_code)]
#[derive(JsonSchema)]
#[serde(rename_all = "camelCase")]
struct TurnTimingLegacyProcessWaitEvidenceSchema {
    schema_version: Option<()>,
    process_wait_attribution: BTreeMap<String, serde_json::Value>,
}

#[allow(dead_code)]
#[derive(JsonSchema)]
struct TurnTimingEvidenceIdentitySchema {
    #[schemars(length(min = 1))]
    session: String,
    #[schemars(length(min = 1))]
    turn: String,
}

#[allow(dead_code)]
#[derive(JsonSchema)]
#[serde(rename_all = "camelCase")]
struct TurnTimingEvidenceInventorySchema<T> {
    complete: bool,
    actual_count: u64,
    rows: Vec<T>,
}

#[allow(dead_code)]
#[derive(JsonSchema)]
#[serde(rename_all = "camelCase")]
struct TurnTimingEvidenceRequestSchema {
    #[schemars(length(min = 1))]
    sampling_request_id: String,
}

#[allow(dead_code)]
#[derive(JsonSchema)]
#[serde(rename_all = "camelCase")]
struct TurnTimingPerformanceObservationsSchema {
    #[schemars(range(min = 1, max = 1))]
    schema_version: u16,
    #[schemars(length(min = 1))]
    clock_domain_id: Option<String>,
    #[schemars(range(min = 0))]
    observed_through_ms: f64,
    connections: Vec<BTreeMap<String, serde_json::Value>>,
    transport_phases: Vec<BTreeMap<String, serde_json::Value>>,
    resources: Vec<BTreeMap<String, serde_json::Value>>,
    capture: TurnTimingPerformanceCaptureSchema,
}

#[allow(dead_code)]
#[derive(JsonSchema)]
#[serde(rename_all = "camelCase")]
struct TurnTimingPerformanceCaptureSchema {
    complete: bool,
    dropped_connections: u64,
    dropped_transport_phases: u64,
    resource_sample_available: bool,
}

#[allow(dead_code)]
#[derive(JsonSchema)]
struct TurnTimingRecoveryTelemetrySchema {
    #[schemars(range(min = 1, max = 1))]
    schema_version: u16,
    #[schemars(length(min = 1))]
    scope_id: String,
    #[schemars(length(min = 1))]
    clock_id: Option<String>,
    scope_complete: bool,
    actual_request_count: u64,
    counter_saturated: bool,
    attempts: Vec<TurnTimingRecoveryAttemptSchema>,
    events_complete: bool,
    events: Vec<BTreeMap<String, serde_json::Value>>,
}

#[allow(dead_code)]
#[derive(JsonSchema)]
struct TurnTimingRecoveryAttemptSchema {
    #[schemars(length(min = 1))]
    request_id: String,
    #[schemars(length(min = 1))]
    attempt_id: String,
    #[schemars(range(min = 0))]
    start_time: f64,
    input_tokens: Option<u64>,
    cached_tokens: Option<u64>,
    output_tokens: Option<u64>,
    reasoning_tokens: Option<u64>,
}

/// Immutable wall-clock profile captured at the core terminal boundary.
///
/// `exclusive` is the canonical elapsed-time partition. Values in `unions`
/// and `local` may overlap and must not be added to that partition.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct TurnTiming {
    /// Scheduling cause, not an acceptance verdict. Absent on older records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub stop_cause: Option<TurnExecutionStopCause>,
    /// Bounded occurrence intervals in a named process clock domain. Missing
    /// evidence must not be reconstructed from scalar totals or wall epochs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub activity_timeline: Option<crate::timing::TurnTimingTimeline>,
    /// Native causal envelopes. A partial graph retains reasons, not a claimed
    /// critical path; streaming forks and descendants need independent coverage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub dependency_graph: Option<crate::timing::TurnTimingDependencyGraph>,
    /// Accepted answer identity frozen after completion hooks and pending-input
    /// admission. Some with no message explicitly means no accepted answer;
    /// absence is legacy unknown. This is not the last visible/partial message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub final_answer: Option<TurnFinalAnswer>,
    /// Completion diagnostics captured at the terminal boundary. These are
    /// independent of execution status and timing validity; empty diagnostics
    /// are not proof that the user's entire task was verified.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub completion_assessment: Option<TurnCompletionAssessment>,
    /// Observed starting minus ending account credit balance, not an isolated
    /// invoice: concurrent turns, replenishments, or delayed reports may affect it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub credit_delta: Option<String>,
    /// Versioned identity-backed output/context evidence and explicit request
    /// classifications. Absence is legacy unknown, never a measured zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<TurnTimingMeasurementEvidenceSchema>")]
    #[ts(optional, type = "unknown")]
    pub measurement_evidence: Option<serde_json::Value>,
    /// Versioned physical-attempt capture and referenced recovery attribution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<TurnTimingRecoveryTelemetrySchema>")]
    #[ts(optional, type = "unknown")]
    pub recovery_telemetry: Option<serde_json::Value>,
    /// Same-clock native transport/connection observations and current-process
    /// resource accounting. Missing endpoints remain unknown. The process turn
    /// order under `execution` does not certify matched workloads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<TurnTimingPerformanceObservationsSchema>")]
    #[ts(optional, type = "unknown")]
    pub performance_observations: Option<serde_json::Value>,
    pub schema_version: u16,
    pub profile_valid: bool,
    pub classification_complete: bool,
    #[serde(default)]
    #[ts(type = "number | null")]
    pub started_at_unix_ms: Option<i64>,
    #[serde(default)]
    #[ts(type = "number | null")]
    pub completed_at_unix_ms: Option<i64>,
    pub inclusive_duration_ns: u64,
    pub inclusive_duration_ms: u64,
    /// Inclusive duration minus only the interactive-only wait partition.
    pub machine_duration_ns: u64,
    pub machine_duration_ms: u64,
    pub exclusive: TurnTimingExclusive,
    pub unions: TurnTimingUnions,
    pub local: TurnTimingLocal,
    pub milestones: TurnTimingMilestones,
    pub counters: TurnTimingCounters,
    /// Per-sampling-request milestones, ordered by request. Times are offsets
    /// from turn start and are diagnostic only; they are not additive buckets.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub model_requests: Vec<TurnTimingModelRequest>,
    /// True qualifies all history-derived purpose, failure, wait-signature and
    /// nonprogress aggregates as retained-tail lower bounds. None is legacy unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub model_request_history_truncated: Option<bool>,
    /// Frozen-core duration excludes subsequent detail export and event enqueue;
    /// it is not a client-delivery or terminal-publication latency measurement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub terminal_publication_duration_excluded: Option<bool>,
    /// Bounded per-call relay timings captured at delivery. Offsets are from
    /// turn start; phase durations are diagnostics and are not additive with
    /// the canonical `exclusive` partition.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<TurnTimingToolCall>,
    /// Optional full per-call lifecycle detail in the thread's tool-output
    /// artifact store. Subject to that store's retention policy; aggregate
    /// timings and per-call summary fields remain usable without the artifact.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub tool_call_details_artifact_id: Option<String>,
    #[serde(default)]
    pub tool_call_timing_overflow: u32,
    /// Exact accepted-call closure ledger. A terminal event is publishable only
    /// when every accepted direct and nested execution has timing, a terminal
    /// outcome, and exactly one persisted projection.
    #[serde(
        default = "TurnTimingToolClosure::unmeasured",
        deserialize_with = "TurnTimingToolClosure::deserialize_ledger"
    )]
    pub tool_closure: TurnTimingToolClosure,
    /// Provider usage observed on generations with no recorded progress kinds
    /// and unchanged relevant state. A changed next action alone is not progress
    /// under this predicate; useful inference or diagnosis may still occur.
    /// Final-answer publication is excluded. This observational diagnostic is
    /// neither measured avoidable savings nor authority to stop a turn.
    #[serde(default)]
    pub observational_nonprogress_tokens: TurnTimingDiagnosticTokenAggregate,
    /// Latency observed on the same no-recorded-progress, unchanged-state
    /// generations as `observational_nonprogress_tokens`. Model-stream wait
    /// remains a model-side wall-clock measurement; `decision_latency_ns`
    /// narrows that to dispatch-to-first-actionable-output where observable.
    #[serde(default)]
    pub observational_nonprogress_latency: TurnTimingDiagnosticLatencyAggregate,
    /// Bounded, aggregated host-managed continuation receipts. Resource
    /// identities are hashes; raw paths and payloads are never included.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deterministic_continuation_receipts: Vec<TurnTimingDeterministicContinuationReceipt>,
    #[serde(default)]
    pub deterministic_continuation_receipt_overflow: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub pre_first_model_output: Option<TurnTimingPreFirstModelOutput>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct TurnTimingPreFirstModelOutput {
    pub captured_at_ns: u64,
    pub first_request_dispatch_ready_ns: u64,
    pub client_critical_path_ns: u64,
    pub attributed_client_union_ns: u64,
    pub unattributed_pre_output_ns: u64,
    pub history_snapshot_ns: u64,
    pub normalization_ns: u64,
    pub prompt_construction_ns: u64,
    pub request_transformation_ns: u64,
    pub serialization_ns: u64,
    pub transport_readiness_ns: u64,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct TurnTimingExclusive {
    pub model_only_ns: u64,
    pub tool_only_ns: u64,
    pub model_plus_tool_ns: u64,
    pub interactive_only_wait_ns: u64,
    pub interactive_plus_machine_ns: u64,
    pub retry_only_ns: u64,
    pub orchestration_ns: u64,
    pub standalone_work_ns: u64,
    pub finalization_ns: u64,
    pub unclassified_ns: u64,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct TurnTimingUnions {
    pub model_active_union_ns: u64,
    pub model_active_union_ms: u64,
    pub model_request_wait_union_ns: u64,
    pub model_stream_wait_union_ns: u64,
    pub model_stream_processing_union_ns: u64,
    pub tool_active_union_ns: u64,
    pub tool_active_union_ms: u64,
    pub interactive_wait_union_ns: u64,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct TurnTimingLocal {
    pub preparation_union_ns: u64,
    /// Inclusive planning union, including any nested compaction.
    pub planning_union_ns: u64,
    /// Planning union with nested compaction overlap removed.
    #[serde(default)]
    pub planning_exclusive_union_ns: u64,
    /// Time simultaneously attributed to planning and compaction.
    #[serde(default)]
    pub planning_compaction_overlap_union_ns: u64,
    pub compaction_union_ns: u64,
    pub persistence_union_ns: u64,
    pub serialization_union_ns: u64,
    pub router_build_union_ns: u64,
    pub startup_prewarm_wait_union_ns: u64,
    pub executor_readiness_wait_union_ns: u64,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct TurnTimingMilestones {
    /// Worker entry after the task-installation barrier, from turn start.
    /// Absent is unknown; it must not be reconstructed from wall timestamps.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    #[ts(type = "number")]
    pub turn_worker_started_ms: Option<u64>,
    /// First ordinary request-preparation entry before any provider dispatch.
    /// The preceding span includes initial turn setup, not provider work.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    #[ts(type = "number")]
    pub first_request_preparation_started_ms: Option<u64>,
    /// Time from turn start until the first user input begins durable recording.
    #[serde(default)]
    #[ts(type = "number | null")]
    pub user_input_recorded_ms: Option<u64>,
    /// Time from turn start until the first tool call is accepted for dispatch.
    #[serde(default)]
    #[ts(type = "number | null")]
    pub first_tool_accepted_ms: Option<u64>,
    /// Time from turn start until the first tool call passes the parallel gate.
    #[serde(default)]
    #[ts(type = "number | null")]
    pub first_tool_gate_admitted_ms: Option<u64>,
    /// Time from turn start until the first authorized tool handler is entered.
    #[serde(default)]
    #[ts(type = "number | null")]
    pub first_tool_handler_entry_ms: Option<u64>,
    /// Time from turn start until the first domain-work tool is accepted for dispatch.
    #[serde(default)]
    #[ts(type = "number | null")]
    pub first_useful_tool_accepted_ms: Option<u64>,
    /// Time from turn start until the first domain-work tool passes the parallel gate.
    #[serde(default)]
    #[ts(type = "number | null")]
    pub first_useful_tool_gate_admitted_ms: Option<u64>,
    /// Time from turn start until the first authorized domain-work tool handler is entered.
    #[serde(default)]
    #[ts(type = "number | null")]
    pub first_useful_action_ms: Option<u64>,
    /// Time from turn start until the first domain-work tool completes successfully.
    #[serde(default)]
    #[ts(type = "number | null")]
    pub first_successful_useful_action_ms: Option<u64>,
    /// Time from turn start until the first authorized control/plumbing tool handler is entered.
    #[serde(default)]
    #[ts(type = "number | null")]
    pub first_infrastructure_action_ms: Option<u64>,
    /// Time from turn start until the first authorized tool-schema discovery handler is entered.
    #[serde(default)]
    #[ts(type = "number | null")]
    pub first_tool_discovery_action_ms: Option<u64>,
    /// Time from turn start until the first authorized domain-work handler is entered.
    #[serde(default)]
    #[ts(type = "number | null")]
    pub first_domain_action_ms: Option<u64>,
    /// Time from turn start until the first domain-work tool completes successfully.
    #[serde(default)]
    #[ts(type = "number | null")]
    pub first_successful_domain_action_ms: Option<u64>,
    #[serde(default)]
    #[ts(type = "number | null")]
    pub first_model_output_ms: Option<u64>,
    #[serde(default)]
    #[ts(type = "number | null")]
    pub first_actionable_output_ms: Option<u64>,
    #[serde(default)]
    #[ts(type = "number | null")]
    pub first_visible_output_ms: Option<u64>,
    #[serde(default)]
    #[ts(type = "number | null")]
    pub first_agent_message_ms: Option<u64>,
    /// First nonempty assistant text accepted by the post-filter host queue;
    /// reasoning, completed messages and native paint are separate milestones.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    #[ts(type = "number")]
    pub first_assistant_text_ms: Option<u64>,
    /// Item identity when supplied by the published event.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub first_assistant_text_item_id: Option<String>,
    /// Phase when supplied by the published event; absent is unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub first_assistant_text_phase: Option<MessagePhase>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct TurnTimingCounters {
    /// Logical workflow generations. `model_request_count` remains the
    /// authoritative physical transport-attempt aggregate in timing schema 34+:
    /// each identity is counted once at transport entry, including internal auth
    /// retries. This does not prove provider receipt. Older schemas may count
    /// only the first dispatch/readiness in a sampling row.
    #[serde(default)]
    pub logical_generation_count: u32,
    #[serde(default)]
    pub generations_by_reason: TurnTimingGenerationReasonCounts,
    #[serde(default)]
    pub generations_by_purpose: TurnTimingGenerationPurposeCounts,
    #[serde(default)]
    pub generations_by_disposition: TurnTimingGenerationDispositionCounts,
    /// Authoritative number of model boundaries suppressed by accepted
    /// deterministic-continuation receipts. A receipt whose
    /// `suppressed_continuation_count` is N contributes N, not one. Invalid,
    /// rejected, and zero-count receipts contribute nothing. This counter is
    /// independent of `generations_by_disposition`.
    #[serde(default)]
    pub suppressed_deterministic_continuation_count: u32,
    /// Residual deterministic generation requests proved by turn execution.
    /// Null means production execution control does not measure this counter.
    #[serde(default)]
    pub residual_deterministic_generation_count: Option<u32>,
    /// Continuations drained and recorded by their code-mode owner.
    #[serde(default)]
    pub owner_drained_continuation_count: u32,
    /// Validation commands that executed.
    #[serde(default)]
    pub executed_validation_count: u32,
    /// Total wall-clock nanoseconds spent in validation commands that executed.
    #[serde(default)]
    pub executed_validation_duration_ns: u64,
    /// Ready startup prewarms observed by the first model request.
    #[serde(default)]
    pub ready_startup_prewarm_count: u32,
    /// Bounded to the stable purpose enum's cardinality.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub purpose_aggregates: Vec<TurnTimingGenerationPurposeAggregate>,
    #[serde(default)]
    pub same_purpose_continuation_count: u32,
    #[serde(default)]
    /// Wait generations sharing coarse revisions; this does not establish that
    /// the wait action, cursor, or owner state repeated.
    pub wait_generations_with_same_revision_count: u32,
    #[serde(default)]
    pub planning_generation_count: u32,
    #[serde(default)]
    pub plan_revision_generation_count: u32,
    #[serde(default)]
    pub planning_fixed_point_iteration_count: u32,
    #[serde(default)]
    pub planning_invalidation_count: u32,
    #[serde(default)]
    pub planning_semantic_effect_count: u32,
    #[serde(default)]
    pub planning_failure_count: u32,
    #[serde(default)]
    pub failure_signature_count: u32,
    #[serde(default)]
    pub failure_diagnosis_count: u32,
    #[serde(default)]
    pub attempts_by_kind: TurnTimingAttemptKindCounts,
    /// Bounded detail loss; diagnostics derived from request rows cover only
    /// retained detail when either eviction counter is nonzero.
    #[serde(default)]
    pub model_request_detail_eviction_count: u32,
    #[serde(default)]
    pub physical_attempt_detail_eviction_count: u32,
    pub model_request_count: u32,
    /// Unique physical same-transport retries, not plans.
    pub model_retry_count: u32,
    pub tool_call_count: u32,
    pub approval_wait_count: u32,
    pub permission_wait_count: u32,
    pub user_input_wait_count: u32,
    pub mcp_elicitation_wait_count: u32,
    #[serde(default)]
    pub wait_only_generation_count: u32,
    #[serde(default)]
    pub internally_drained_wait_count: u32,
    #[serde(default)]
    pub no_progress_directive_count: u32,
    #[serde(default)]
    pub proven_loop_activation_count: u32,
    /// Cross-continuation guard notices; each is also a no-progress directive.
    #[serde(default)]
    pub progress_assessment_count: u32,
    #[serde(default)]
    pub batching_advice_count: u32,
    #[serde(default)]
    pub wait_advice_count: u32,
    #[serde(default)]
    pub tool_router_reuse_count: u32,
    #[serde(default)]
    pub tool_router_rebuild_count: u32,
    #[serde(default)]
    pub projection_source_dependencies_reuse_count: u32,
    #[serde(default)]
    pub projection_source_dependencies_fallback_count: u32,
    #[serde(default)]
    pub tool_output_truncation_count: u32,
    #[serde(default)]
    pub tool_output_projected_token_count: u64,
    #[serde(default)]
    pub tool_output_artifact_reread_count: u32,
    #[serde(default)]
    pub tool_output_canonical_byte_count: u64,
    #[serde(default)]
    pub tool_output_canonical_token_count: u64,
    #[serde(default)]
    pub tool_output_model_byte_count: u64,
    #[serde(default)]
    pub tool_output_model_token_count: u64,
    #[serde(default)]
    pub tool_output_artifact_creation_count: u32,
    #[serde(default)]
    pub tool_output_artifact_reuse_count: u32,
    #[serde(default)]
    pub tool_output_projection_truncation_count: u32,
    #[serde(default)]
    pub tool_output_omitted_section_count: u64,
    #[serde(default)]
    pub tool_output_recovery_call_count: u32,
    /// Recovery transactions performed inside code-mode cells, without a
    /// separate provider tool-result generation.
    #[serde(default)]
    pub tool_output_in_cell_recovery_call_count: u32,
    #[serde(default)]
    pub tool_output_recovery_retruncation_count: u32,
    /// Tool-result generations immediately following an observed
    /// direct `read_tool_output` recovery transaction. In-cell reads are
    /// counted separately. This is independent of
    /// whether the recovered projection was truncated again.
    #[serde(default)]
    pub attributable_recovery_generation_count: u32,
    /// Tool-result generations immediately following provider-visible output
    /// that actually omitted or truncated canonical tool information.
    /// Temporal succession only: this does not establish an extra generation
    /// caused by truncation.
    #[serde(default, rename = "continuationAfterTruncationCount")]
    pub truncation_induced_continuation_count: u32,
    pub invalid_transition_count: u32,
    pub clock_regression_count: u32,
    pub saturation_count: u32,
}
