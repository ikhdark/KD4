//! Accepted tool identities, closure accounting, lifecycle and duration records.

use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use ts_rs::TS;

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
#[ts(rename_all = "snake_case", export_to = "v2/")]
pub enum TurnTimingToolCallSource {
    #[default]
    Direct,
    CodeMode,
}

/// Opaque identity for one concrete execution of a tool call.
#[derive(
    Debug,
    Clone,
    Default,
    Deserialize,
    Serialize,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    JsonSchema,
    TS,
)]
#[serde(transparent)]
#[ts(type = "string")]
pub struct ToolExecutionId(pub String);

/// Payload-free identity for one accepted tool execution in the terminal
/// closure ledger.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct TurnTimingToolCallIdentity {
    pub call_id: String,
    pub execution_id: ToolExecutionId,
    #[serde(default)]
    pub source: TurnTimingToolCallSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub parent_call_id: Option<String>,
    #[serde(default)]
    pub sampling_generation_id: SamplingGenerationId,
}

/// Reconciliation summary for all accepted tool executions in a turn.
///
/// `complete` requires every accepted execution to have a timing record,
/// terminal outcome, and exactly-once persisted projection. Even with no
/// accepted calls, orphan or duplicate lifecycle records and ledger overflow
/// prevent completeness.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct TurnTimingToolClosure {
    /// False when a legacy record omitted the entire closure ledger. Its zero
    /// counts and incomplete verdict are unavailable evidence, not observations.
    #[serde(default = "closure_measurement_available")]
    pub measurement_available: bool,
    #[serde(default)]
    pub accepted_count: u32,
    #[serde(default)]
    pub timing_paired_count: u32,
    #[serde(default)]
    pub terminal_count: u32,
    #[serde(default)]
    pub persisted_count: u32,
    #[serde(default)]
    pub duplicate_call_id_count: u32,
    #[serde(default)]
    pub duplicate_acceptance_count: u32,
    #[serde(default)]
    pub duplicate_timing_count: u32,
    #[serde(default)]
    pub duplicate_persistence_count: u32,
    #[serde(default)]
    pub orphan_timing_count: u32,
    #[serde(default)]
    pub orphan_persistence_count: u32,
    #[serde(default)]
    pub overflow_count: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unresolved_calls: Vec<TurnTimingToolCallIdentity>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub orphan_calls: Vec<TurnTimingToolCallIdentity>,
    #[serde(default)]
    pub complete: bool,
}

impl Default for TurnTimingToolClosure {
    fn default() -> Self {
        Self {
            measurement_available: true,
            accepted_count: 0,
            timing_paired_count: 0,
            terminal_count: 0,
            persisted_count: 0,
            duplicate_call_id_count: 0,
            duplicate_acceptance_count: 0,
            duplicate_timing_count: 0,
            duplicate_persistence_count: 0,
            orphan_timing_count: 0,
            orphan_persistence_count: 0,
            overflow_count: 0,
            unresolved_calls: Vec::new(),
            orphan_calls: Vec::new(),
            complete: true,
        }
    }
}

fn closure_measurement_available() -> bool {
    true
}

impl TurnTimingToolClosure {
    /// A reported complete ledger is usable only when its supporting counts
    /// and lifecycle records agree. An unmeasured ledger is never evidence.
    pub fn has_complete_coverage(&self) -> bool {
        self.complete && self.measurement_available && self.accepted_calls_covered()
    }

    fn accepted_calls_covered(&self) -> bool {
        self.timing_paired_count == self.accepted_count
            && self.terminal_count == self.accepted_count
            && self.persisted_count == self.accepted_count
            && self.duplicate_call_id_count == 0
            && self.duplicate_acceptance_count == 0
            && self.duplicate_timing_count == 0
            && self.duplicate_persistence_count == 0
            && self.orphan_timing_count == 0
            && self.orphan_persistence_count == 0
            && self.overflow_count == 0
            && self.unresolved_calls.is_empty()
            && self.orphan_calls.is_empty()
    }

    pub(super) fn deserialize_ledger<'de, D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let ledger = Self::deserialize(deserializer)?;
        if !ledger.complete {
            return Ok(ledger);
        }
        if !ledger.measurement_available {
            return Err(serde::de::Error::custom(
                "an unmeasured tool closure cannot be complete",
            ));
        }
        if !ledger.accepted_calls_covered() {
            return Err(serde::de::Error::custom(
                "complete tool closure requires full accepted-call coverage and no ledger errors",
            ));
        }
        Ok(ledger)
    }

    pub(super) fn unmeasured() -> Self {
        Self {
            measurement_available: false,
            complete: false,
            ..Self::default()
        }
    }
}


/// Opaque identity for the sampling generation that emitted a tool call.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq, Hash, JsonSchema, TS)]
#[serde(transparent)]
#[ts(type = "string")]
pub struct SamplingGenerationId(pub String);

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
#[ts(rename_all = "snake_case")]
pub enum ToolLifecycleBoundary {
    #[default]
    RequestCreated,
    ResourceResolutionStart,
    ResourceResolutionEnd,
    DiffTrackerWaitStart,
    DiffTrackerWaitEnd,
    WorkspaceGateWaitStart,
    WorkspaceGateWaitEnd,
    EvidenceTrackerWaitStart,
    EvidenceTrackerWaitEnd,
    Admitted,
    HandlerStart,
    ProcessSpawn,
    ProcessExit,
    HandlerReturn,
    RelayEnqueue,
    RelayDelivery,
    NextModelSampleStart,
}

// Zero lifecycle counters are omitted from serialized timing; a missing counter
// deserializes as zero, so older records and readers stay compatible.
fn is_default<T: Default + PartialEq>(value: &T) -> bool {
    *value == T::default()
}

/// Queue and waiter state captured at a lifecycle boundary.
#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(rename_all = "camelCase")]
pub struct ToolLifecycleContext {
    #[serde(default, skip_serializing_if = "is_default")]
    pub relay_queue_depth: u32,
    #[serde(default, skip_serializing_if = "is_default")]
    pub parallel_gate_waiter_count: u32,
    #[serde(default, skip_serializing_if = "is_default")]
    pub sampling_gate_waiter_count: u32,
    #[serde(default, skip_serializing_if = "is_default")]
    pub process_output_waiter_count: u32,
    #[serde(default, skip_serializing_if = "is_default")]
    pub active_tool_count: u32,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
#[ts(rename_all = "snake_case")]
pub enum NextSampleBlockReason {
    WaitingForTool,
    WaitingForDelivery,
    WaitingForGate,
    WaitingForProcessCleanup,
    #[default]
    ReadyToSample,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
#[ts(rename_all = "snake_case")]
pub enum ToolLifecycleWakeReason {
    #[default]
    Completed,
    Timeout,
    Cancelled,
    Retry,
}

/// Attribution for a bounded or sticky lifecycle wait.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(rename_all = "camelCase")]
pub struct ToolLifecycleTimerWait {
    pub wait_kind: String,
    #[serde(default)]
    #[ts(type = "number | null")]
    pub requested_timeout_ms: Option<u64>,
    #[serde(default)]
    #[ts(type = "number | null")]
    pub effective_timeout_ms: Option<u64>,
    #[serde(default)]
    #[ts(type = "number | null")]
    pub deadline_at_ms: Option<u64>,
    #[serde(default)]
    pub wake_reason: ToolLifecycleWakeReason,
    #[serde(default)]
    pub sequence: u32,
}

/// Exact event-site timestamp from the turn's single monotonic clock.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(rename_all = "camelCase")]
pub struct TurnTimingToolLifecycleEvent {
    pub boundary: ToolLifecycleBoundary,
    pub at_ms: u64,
    #[serde(default)]
    pub context: ToolLifecycleContext,
    #[serde(default, skip_serializing_if = "is_default")]
    pub retry_count: u32,
    #[serde(default, skip_serializing_if = "is_default")]
    pub reentry_count: u32,
}

/// Native-precision durations, alongside legacy millisecond projections.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct TurnTimingToolDurationsNs {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub item_to_first_poll: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub parallel_gate_wait: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub authorization_state_coordination: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub first_poll_to_handler_entry: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub handler_duration: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub workspace_evidence_before: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub workspace_evidence_after: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub pre_tool_hook: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub post_tool_hook: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub output_projection: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub history_persistence: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub first_poll_to_output_collected: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub exec_request_to_spawn: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub exec_spawn_to_exit: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub exec_exit_to_delivery: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub exec_spawn_to_delivery: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub post_handler: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub total_duration: Option<u64>,
}

/// Relay and persistence lifecycle for one model-issued or nested tool call.
///
/// All `*_at_ms` values are monotonic offsets from turn start. A missing
/// boundary means the call ended before that boundary was observed. No tool
/// arguments, output, or paths are persisted; nested identifiers are opaque
/// correlation keys only.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct TurnTimingToolCall {
    pub call_id: String,
    #[serde(default)]
    pub duration_ns: TurnTimingToolDurationsNs,
    /// Non-coalescible timer-wait rows omitted from this tool's ledger.
    #[serde(default)]
    pub timer_waits_omitted_count: u32,
    /// Model-visible outer tool call that owns this nested call, when any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub parent_call_id: Option<String>,
    /// Runtime cell that issued this nested tool request, when any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub parent_cell_id: Option<String>,
    /// Code-mode's payload-free per-cell invocation id, when any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub runtime_tool_call_id: Option<String>,
    pub tool_name: String,
    #[serde(default)]
    pub source: TurnTimingToolCallSource,
    #[serde(default)]
    pub execution_id: ToolExecutionId,
    #[serde(default)]
    pub sampling_generation_id: SamplingGenerationId,
    /// Payload-free terminal classification reported by the tool runtime.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub outcome: Option<String>,
    #[serde(default)]
    #[ts(type = "number | null")]
    pub generation_index: Option<u32>,
    #[serde(default)]
    #[ts(type = "number | null")]
    pub accepted_at_ms: Option<u64>,
    #[serde(default)]
    #[ts(type = "number | null")]
    pub first_poll_at_ms: Option<u64>,
    #[serde(default)]
    #[ts(type = "number | null")]
    pub parallel_gate_admitted_at_ms: Option<u64>,
    #[serde(default)]
    #[ts(type = "number | null")]
    pub handler_entry_at_ms: Option<u64>,
    #[serde(default)]
    #[ts(type = "number | null")]
    pub handler_exit_at_ms: Option<u64>,
    /// The tool result has been collected into the host relay, before any
    /// post-handler evidence, projection, persistence, or delivery work.
    #[serde(default)]
    #[ts(type = "number | null")]
    pub output_collected_at_ms: Option<u64>,
    #[serde(default)]
    #[ts(type = "number | null")]
    pub process_spawned_at_ms: Option<u64>,
    #[serde(default)]
    #[ts(type = "number | null")]
    pub process_exited_at_ms: Option<u64>,
    /// Historical relay-completion boundary. This predates persistence timing
    /// and therefore does not prove that the output reached conversation
    /// history or the rollout recorder.
    #[serde(default)]
    #[ts(type = "number | null")]
    pub delivered_at_ms: Option<u64>,
    /// The direct tool output was committed to model-visible conversation
    /// history. Durable rollout persistence is tracked independently by the
    /// tool-closure ledger. Nested code-mode calls are represented by the outer
    /// direct tool output and leave this absent.
    #[serde(default)]
    #[ts(type = "number | null")]
    pub output_model_visible_at_ms: Option<u64>,
    /// The next model generation began after this result became model-visible.
    #[serde(default)]
    #[ts(type = "number | null")]
    pub model_resumed_at_ms: Option<u64>,
    /// Monotonic latency from the host proving that sampling is unblocked to
    /// the provider request reaching its transport dispatch boundary.
    #[serde(default)]
    #[ts(type = "number | null")]
    pub ready_to_sample_to_dispatch_ns: Option<u64>,
    #[serde(default)]
    #[ts(type = "number | null")]
    pub item_to_first_poll_ms: Option<u64>,
    #[serde(default)]
    #[ts(type = "number | null")]
    pub parallel_gate_wait_ms: Option<u64>,
    #[serde(default)]
    #[ts(type = "number | null")]
    pub authorization_state_coordination_ms: Option<u64>,
    #[serde(default)]
    #[ts(type = "number | null")]
    pub handler_duration_ms: Option<u64>,
    #[serde(default)]
    #[ts(type = "number | null")]
    pub workspace_evidence_before_ms: Option<u64>,
    /// Whether the pre-handler workspace identity came from the latest
    /// authoritative capture instead of running a fresh capture.
    #[serde(default)]
    #[ts(type = "boolean | null")]
    pub workspace_evidence_before_cache_hit: Option<bool>,
    /// Git dependencies that crossed the bounded capture deadline during a
    /// fresh pre-handler workspace capture.
    #[serde(default)]
    pub workspace_evidence_before_timed_out_git_dependencies: Vec<String>,
    #[serde(default)]
    #[ts(type = "number | null")]
    pub workspace_evidence_after_ms: Option<u64>,
    #[serde(default)]
    #[ts(type = "number | null")]
    pub pre_tool_hook_ms: Option<u64>,
    #[serde(default)]
    #[ts(type = "number | null")]
    pub post_tool_hook_ms: Option<u64>,
    #[serde(default)]
    #[ts(type = "number | null")]
    pub output_projection_ms: Option<u64>,
    #[serde(default)]
    #[ts(type = "number | null")]
    pub history_persistence_ms: Option<u64>,
    #[serde(default)]
    #[ts(type = "number | null")]
    pub post_handler_ms: Option<u64>,
    #[serde(default)]
    #[ts(type = "number | null")]
    pub total_duration_ms: Option<u64>,
    #[serde(default)]
    pub eager: bool,
    #[serde(default)]
    pub process_alive_at_delivery: bool,
    /// The exec handler reached its post-cleanup process-store observation.
    #[serde(default)]
    pub exec_cleanup_state_observed: bool,
    /// A retained running process is expected only when the response returned
    /// a background process identifier for a later `manage_process/interact` call.
    #[serde(default)]
    pub background_process_expected: bool,
    /// The process manager still retained this call after foreground cleanup.
    #[serde(default)]
    pub running_process_after_cleanup: bool,
    /// Exact event-site lifecycle records. Older timestamp fields remain as
    /// compatibility projections of these boundaries.
    #[serde(default)]
    pub lifecycle_events: Vec<TurnTimingToolLifecycleEvent>,
    #[serde(default)]
    pub timer_waits: Vec<ToolLifecycleTimerWait>,
    #[serde(default)]
    pub retry_count: u32,
    #[serde(default)]
    pub reentry_count: u32,
    #[serde(default)]
    pub next_sample_block_reason: NextSampleBlockReason,
}
