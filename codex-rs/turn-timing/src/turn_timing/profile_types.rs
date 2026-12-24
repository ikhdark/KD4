use codex_protocol::protocol::TurnTimingAttemptKindCounts;
use codex_protocol::protocol::TurnTimingDeterministicContinuationReceipt;
use codex_protocol::protocol::TurnTimingGenerationDisposition;
use codex_protocol::protocol::TurnTimingGenerationDispositionCounts;
use codex_protocol::protocol::TurnTimingGenerationPurpose;
use codex_protocol::protocol::TurnTimingGenerationPurposeCounts;
use codex_protocol::protocol::TurnTimingGenerationReasonCounts;
use codex_protocol::protocol::TurnTimingToolCall;
use codex_protocol::protocol::TurnTimingToolClosure;

use crate::TurnProfile;
use super::{ModelRequestTiming, PreFirstModelOutputTiming, measurements};

#[derive(Clone, Debug)]
pub struct TurnTimingSnapshot {
    pub activity_timeline: codex_protocol::timing::TurnTimingTimeline,
    pub credit_delta: Option<String>,
    pub started_at_unix_ms: Option<i64>,
    pub completed_at_unix_ms: Option<i64>,
    pub completed_at_unix_secs: Option<i64>,
    pub duration_ms: Option<i64>,
    pub time_to_first_token_ms: Option<i64>,
    pub legacy_profile: TurnProfile,
    pub profile: TurnTimingProfile,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelAttemptGenerationMetadata {
    pub generation_index: u32,
    pub generation_purpose: Option<TurnTimingGenerationPurpose>,
    pub disposition: TurnTimingGenerationDisposition,
    pub relevant_state_fingerprint: Option<String>,
}

impl ModelAttemptGenerationMetadata {
    pub fn purpose_label(&self) -> Option<&'static str> {
        self.generation_purpose.map(|purpose| match purpose {
            TurnTimingGenerationPurpose::InitialReasoning => "initial",
            TurnTimingGenerationPurpose::ImplementationDecision => "implementation",
            TurnTimingGenerationPurpose::Wait => "wait",
            TurnTimingGenerationPurpose::FailureDiagnosis => "failure_diagnosis",
            TurnTimingGenerationPurpose::ValidationInterpretation => "validation_interpretation",
            TurnTimingGenerationPurpose::Repair => "repair",
            TurnTimingGenerationPurpose::Coordination => "agent_coordination",
            TurnTimingGenerationPurpose::ArtifactContinuation => "tool_result_interpretation",
            TurnTimingGenerationPurpose::CompactionRecovery => "compaction_recovery",
            TurnTimingGenerationPurpose::TerminalCompletionReasoning => "terminal",
        })
    }

    pub fn disposition_label(&self) -> &'static str {
        match self.disposition {
            TurnTimingGenerationDisposition::Unknown => "unknown",
            TurnTimingGenerationDisposition::DecisionBearing => "decision_bearing",
            TurnTimingGenerationDisposition::Deterministic => "deterministic",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TurnTimingProfile {
    pub(super) measurements: measurements::Capture,
    pub(super) retry_measurements: serde_json::Value,
    pub schema_version: u16,
    pub started: bool,
    pub profile_valid: bool,
    pub classification_complete: bool,
    pub inclusive_duration_ns: u128,
    pub machine_duration_ns: u128,
    pub exclusive: ExclusiveTiming,
    pub unions: TimingUnions,
    /// Named local phases are union durations and may intentionally overlap.
    /// The exclusive ledger above remains the canonical wall-clock partition.
    pub local: LocalTiming,
    pub milestones: TimingMilestones,
    pub counters: TimingCounters,
    pub model_requests: Vec<ModelRequestTiming>,
    pub model_request_history_truncated: bool,
    pub tool_calls: Vec<TurnTimingToolCall>,
    pub tool_call_timing_overflow: u32,
    pub tool_closure: TurnTimingToolClosure,
    pub deterministic_continuation_receipts: Vec<TurnTimingDeterministicContinuationReceipt>,
    pub deterministic_continuation_receipt_overflow: u32,
    pub pre_first_model_output: Option<PreFirstModelOutputTiming>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExclusiveTiming {
    pub model_only_ns: u128,
    pub tool_only_ns: u128,
    pub model_tool_overlap_ns: u128,
    pub interactive_only_wait_ns: u128,
    pub interactive_machine_overlap_ns: u128,
    pub retry_only_ns: u128,
    pub orchestration_ns: u128,
    pub standalone_work_ns: u128,
    pub finalization_ns: u128,
    pub unclassified_ns: u128,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TimingUnions {
    pub model_active_ns: u128,
    pub model_request_wait_ns: u128,
    pub model_stream_wait_ns: u128,
    pub model_stream_processing_ns: u128,
    pub tool_active_ns: u128,
    pub interactive_wait_ns: u128,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LocalTiming {
    pub preparation_ns: u128,
    pub planning_ns: u128,
    pub planning_compaction_overlap_ns: u128,
    pub compaction_ns: u128,
    pub persistence_ns: u128,
    pub serialization_ns: u128,
    pub router_build_ns: u128,
    pub startup_prewarm_wait_ns: u128,
    pub executor_readiness_wait_ns: u128,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TimingMilestones {
    pub(super) turn_worker_started_ns: Option<u128>,
    pub(super) first_request_preparation_started_ns: Option<u128>,
    pub user_input_recorded_ns: Option<u128>,
    pub first_tool_accepted_ns: Option<u128>,
    pub first_tool_gate_admitted_ns: Option<u128>,
    pub first_tool_handler_entry_ns: Option<u128>,
    pub first_useful_tool_accepted_ns: Option<u128>,
    pub first_useful_tool_gate_admitted_ns: Option<u128>,
    pub first_useful_action_ns: Option<u128>,
    pub first_successful_useful_action_ns: Option<u128>,
    pub first_infrastructure_action_ns: Option<u128>,
    pub first_tool_discovery_action_ns: Option<u128>,
    pub first_domain_action_ns: Option<u128>,
    pub first_successful_domain_action_ns: Option<u128>,
    pub first_model_output_ns: Option<u128>,
    pub first_model_content_ns: Option<u128>,
    pub first_actionable_output_ns: Option<u128>,
    pub first_visible_output_ns: Option<u128>,
    pub first_agent_message_ns: Option<u128>,
    pub first_assistant_text_ns: Option<u128>,
    pub(super) first_assistant_text_item_id: Option<String>,
    pub(super) first_assistant_text_phase: Option<codex_protocol::models::MessagePhase>,
}

/// Kind of cross-continuation convergence notice delivered to the model.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ConvergenceGuardNotice {
    ProgressAssessment,
    BatchingAdvice,
    WaitAdvice,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TimingCounters {
    pub logical_generation_count: u32,
    pub generations_by_reason: TurnTimingGenerationReasonCounts,
    pub generations_by_purpose: TurnTimingGenerationPurposeCounts,
    pub generations_by_disposition: TurnTimingGenerationDispositionCounts,
    pub suppressed_deterministic_continuation_count: u32,
    pub residual_deterministic_generation_count: Option<u32>,
    pub owner_drained_continuation_count: u32,
    pub executed_validation_count: u32,
    pub executed_validation_duration_ns: u64,
    pub ready_startup_prewarm_count: u32,
    pub same_purpose_continuation_count: u32,
    pub planning_generation_count: u32,
    pub plan_revision_generation_count: u32,
    pub planning_fixed_point_iteration_count: u32,
    pub planning_invalidation_count: u32,
    pub planning_semantic_effect_count: u32,
    pub planning_failure_count: u32,
    pub attempts_by_kind: TurnTimingAttemptKindCounts,
    pub model_request_detail_eviction_count: u32,
    pub physical_attempt_detail_eviction_count: u32,
    pub model_request_count: u32,
    pub model_retry_count: u32,
    pub tool_call_count: u32,
    pub approval_wait_count: u32,
    pub permission_wait_count: u32,
    pub user_input_wait_count: u32,
    pub mcp_elicitation_wait_count: u32,
    pub wait_only_generation_count: u32,
    pub internally_drained_wait_count: u32,
    pub no_progress_directive_count: u32,
    pub proven_loop_activation_count: u32,
    pub progress_assessment_count: u32,
    pub batching_advice_count: u32,
    pub wait_advice_count: u32,
    pub tool_router_reuse_count: u32,
    pub tool_router_rebuild_count: u32,
    pub projection_source_dependencies_reuse_count: u32,
    pub projection_source_dependencies_fallback_count: u32,
    pub tool_output_truncation_count: u32,
    pub tool_output_projected_token_count: u64,
    pub tool_output_artifact_reread_count: u32,
    pub tool_output_canonical_byte_count: u64,
    pub tool_output_canonical_token_count: u64,
    pub tool_output_model_byte_count: u64,
    pub tool_output_model_token_count: u64,
    pub tool_output_artifact_creation_count: u32,
    pub tool_output_artifact_reuse_count: u32,
    pub tool_output_projection_truncation_count: u32,
    pub tool_output_omitted_section_count: u64,
    pub tool_output_recovery_call_count: u32,
    pub tool_output_in_cell_recovery_call_count: u32,
    pub tool_output_recovery_retruncation_count: u32,
    pub attributable_recovery_generation_count: u32,
    pub truncation_induced_continuation_count: u32,
    pub invalid_transition_count: u32,
    pub clock_regression_count: u32,
    pub saturation_count: u32,
}
