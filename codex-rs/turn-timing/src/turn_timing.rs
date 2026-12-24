//! `snapshot` clones live state for checkpoints and freezes it at completion.
//! `protocol_snapshot` projects either snapshot onto the wire.
//! `profile_types` holds the native profile and counters. `legacy` tracks the
//! separate sampling phases used by analytics' `TurnProfile`.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU32;
use std::time::Duration;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use tokio::sync::Notify;

use codex_protocol::protocol::TokenUsage;
use codex_protocol::protocol::ToolExecutionId;
use codex_protocol::protocol::TurnTimingAttemptKind;
use codex_protocol::protocol::TurnTimingDeterministicContinuationReceipt;
use codex_protocol::protocol::TurnTimingGenerationDisposition;
use codex_protocol::protocol::TurnTimingGenerationPurpose;
use codex_protocol::protocol::TurnTimingGenerationReason;
use codex_protocol::protocol::TurnTimingProgressKind;
use codex_protocol::protocol::TurnTimingProviderTokenUsage;
use codex_protocol::protocol::TurnTimingRequestDiagnosticsStatus;
use codex_protocol::protocol::TurnTimingRequestTokenCategories;
use codex_protocol::protocol::TurnTimingToolCall;
use codex_protocol::protocol::TurnTimingToolCallSource;
use sha2::Digest;
use sha2::Sha256;

use crate::tool_dispatch_trace::ToolDispatchTimingSnapshot;

mod accounting;
mod activity;
mod app_server;
mod blocking;
mod dependency;
mod detail_archive;
mod generation;
mod guards;
mod labels;
mod legacy;
mod measurements;
mod milestones;
mod model_dispatch;
mod operations;
mod performance;
mod profile_types;
mod protocol_snapshot;
mod request_diagnostics;
mod response_events;
pub mod retries;
mod sampling;
mod snapshot;
mod tools;
mod wall_clock;

use accounting::{CreditBalanceWindow, ModelUsageReceipts};
use detail_archive::{ArchiveEvent, ArchiveProducer};
use generation::UndispatchedGeneration;
pub use labels::{
    CausalAgentKind, NativeOperationKind, NativeOperationOutcome, NestedParentGap, ResponseQueueStage,
    ToolDispatchOutcome,
};
use legacy::LegacyProfileState;
pub use measurements::BudgetDecision;
pub use measurements::ModelRequestOwnerGuard;
pub use measurements::structural_observer_for_source;
use milestones::FinalContentObservations;
pub use profile_types::{
    ConvergenceGuardNotice, ExclusiveTiming, LocalTiming, ModelAttemptGenerationMetadata,
    TimingCounters, TimingMilestones, TimingUnions, TurnTimingProfile, TurnTimingSnapshot,
};
use request_diagnostics::CanonicalInputSection;
pub use response_events::response_event_records_actionable_output;
pub use response_events::response_event_records_model_content;
pub use response_events::response_event_records_model_output;
pub use response_events::response_event_records_visible_output;
use sampling::LiveTurnPhase;
use snapshot::CheckpointedEntries;
pub use snapshot::{attach_wall_clock_profile, retain_turn_timing_details};
use tools::closure::ToolClosureLedger;
use tools::output::ProjectionTiming;
pub use tools::{ToolCallTimingLineage, tool_counts_as_useful_first_action};

const NANOS_PER_MILLISECOND: u128 = 1_000_000;
// Schema 37 counts retries/fallbacks only at unique physical transport entry.
// Schema 36 adds paired await suspensions and explicit dependency edges.
// Schema 35 separates host assistant-text publication from reasoning/completion
// and names continuation-after-truncation without a causal claim.
// Schema 34 counts identity-bound transport attempts, including same-row auth retries.
// Schema 33 records unique tool admission (not polling) and locally observed
// nonempty model content for TTFT. Schemas <=32 aliased TTFT to visible output.
// Schema 38 removes cross-transport fallback attempts and counters.
pub const TIMING_SCHEMA_VERSION: u16 = 38;
const MAX_DETERMINISTIC_CONTINUATION_RECEIPTS: usize = 64;
// These records are diagnostic histories, not the source of truth for the
// additive counters above. Retain a useful tail while keeping a long-running
// turn from accumulating identifiers and request metadata without bound.
const MAX_MODEL_REQUEST_TIMINGS: usize = 1_024;
const MAX_MODEL_REQUEST_PHYSICAL_ATTEMPT_IDS: usize = 64;
const MAX_MODEL_REQUEST_PROGRESS_KINDS: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContinuationCause {
    Compaction,
    ToolResult,
    ServerEndTurnFalse,
    PendingInput,
    StopHook,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TimeSample {
    pub monotonic_ns: u128,
    pub wall_unix_ms: i64,
}

#[derive(Clone, Copy, Debug)]
struct ClockSample {
    time: TimeSample,
}

#[derive(Debug, Default)]
struct SystemTurnClock;

impl SystemTurnClock {
    fn domain_id(&self) -> Option<&str> {
        Some(codex_protocol::timing::process_clock_domain_id())
    }
    fn sample(&self) -> ClockSample {
        ClockSample {
            time: TimeSample {
                monotonic_ns: codex_protocol::timing::process_monotonic_ns(),
                wall_unix_ms: now_unix_timestamp_ms(),
            },
        }
    }
}

const PROCESS_WAIT_ATTRIBUTION_SEALED: u32 = 1 << 31;

pub struct TurnTimingState {
    live_phase: StdMutex<LiveTurnPhase>,
    clock: SystemTurnClock,
    state: StdMutex<TurnTimingStateInner>,
    // The same immutable identity is used by every producer. Terminal events
    // must be able to use it even before runtime binding and under contention.
    observation_scope: OnceLock<String>,
    runtime_observation_bound: AtomicBool,
    // Immutable origin for observation on deadline-sensitive tool paths.
    tool_deadline_origin_ns: OnceLock<u128>,
    missed_process_wait_attributions: AtomicU32,
    relay_queue_depth: AtomicU32,
    parallel_gate_waiter_count: AtomicU32,
    sampling_gate_waiter_count: AtomicU32,
    process_output_waiter_count: AtomicU32,
    active_tool_count: AtomicU32,
    tool_closure_changed: Notify,
    /// Per-request, receipt, and activity-interval entries already written by
    /// an earlier sampling checkpoint of this turn. Checkpoints persist only new
    /// or changed entries, so their size no longer grows with every prior request.
    checkpointed_entries: StdMutex<CheckpointedEntries>,
    /// Essential per-physical-attempt receipts outlive optional detail eviction.
    /// The session accounting lock must be held when claiming a settlement.
    model_usage_receipts: StdMutex<ModelUsageReceipts>,
    projection_timing: StdMutex<ProjectionTiming>,
    projection_source_reuse: AtomicU32,
    projection_source_fallback: AtomicU32,
    canonical_input_section: StdMutex<Option<CanonicalInputSection>>,
}

impl Default for TurnTimingState {
    fn default() -> Self {
        Self::new(SystemTurnClock)
    }
}

impl std::fmt::Debug for TurnTimingState {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TurnTimingState")
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModelRequestTiming(Arc<ModelRequestTimingFields>);

impl std::ops::Deref for ModelRequestTiming {
    type Target = ModelRequestTimingFields;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for ModelRequestTiming {
    fn deref_mut(&mut self) -> &mut Self::Target {
        Arc::make_mut(&mut self.0)
    }
}

/// Immutable request detail shared with checkpoints until a callback changes it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModelRequestTimingFields {
    logical_context_sha256: Option<String>,
    stream_delivery_by_attempt: BTreeMap<String, String>,
    response_queue_timing_by_attempt:
        BTreeMap<String, BTreeMap<String, codex_protocol::timing::ResponseQueueTiming>>,
    setup_phases: Option<ClientCriticalPhaseTiming>,
    request_sha256_by_attempt: BTreeMap<String, String>,
    request_section_sha256_by_attempt: BTreeMap<String, BTreeMap<String, String>>,
    response_id_by_attempt: BTreeMap<String, String>,
    generation_index: u32,
    generation_reason: TurnTimingGenerationReason,
    generation_purpose: Option<TurnTimingGenerationPurpose>,
    disposition: TurnTimingGenerationDisposition,
    relevant_state_fingerprint: Option<String>,
    failure_fingerprint: Option<String>,
    sampling_request_id: Option<String>,
    logical_request_sequence: u64,
    estimator_model: Option<String>,
    /// Registered once; lower HTTP retries share this logical measurement.
    diagnostics_owner_attempt_id: Option<String>,
    physical_attempt_ids: Vec<String>,
    dispatched_attempt_ids: BTreeSet<String>,
    proven_unsent_attempt_ids: BTreeSet<String>,
    retry_source_response_created_ids: BTreeSet<String>,
    dispatched_attempt_count: u32,
    progress_kinds: Vec<TurnTimingProgressKind>,
    structured_action_fingerprint: Option<String>,
    next_structured_action_changed: bool,
    unchanged_relevant_state: bool,
    final_answer_emitted: bool,
    unphased_message_emitted: bool,
    attempt_kind: TurnTimingAttemptKind,
    generation_owner: bool,
    model_stream_wait_ns: u128,
    tool_active_union_ns: u128,
    tool_call_count: u32,
    model_emitted_tool_call_count: u32,
    executor_admitted_tool_call_count: u32,
    executor_max_concurrent_tool_calls: u32,
    executor_active_tool_call_count: u32,
    output_tokens: u64,
    reasoning_output_tokens: u64,
    token_usage: Option<TurnTimingProviderTokenUsage>,
    token_usage_physical_attempt_id: Option<String>,
    token_usage_by_attempt: BTreeMap<String, ModelAttemptUsage>,
    request_token_categories: Option<TurnTimingRequestTokenCategories>,
    request_diagnostics_status: TurnTimingRequestDiagnosticsStatus,
    fixed_prefix_reuse_eligible: Option<bool>,
    prompt_cache_key_fingerprint: Option<String>,
    dispatch_ns: Option<u128>,
    ready_to_dispatch_span_ns: Option<(String, u128, u128)>,
    first_model_output_ns: Option<u128>,
    first_actionable_output_ns: Option<u128>,
    completed_ns: Option<u128>,
    is_continuation: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ModelAttemptUsage {
    receipt: TurnTimingProviderTokenUsage,
    output_tokens: u64,
}

impl ModelRequestTiming {
    fn owns_generation(&self, index: u32) -> bool {
        self.generation_owner && self.generation_index == index
    }

    fn has_attempt(&self, request: &str, attempt: &str) -> bool {
        self.sampling_request_id.as_deref() == Some(request)
            && self.physical_attempt_ids.iter().any(|id| id == attempt)
    }

    fn owns_diagnostics(&self, request: &str, attempt: &str) -> bool {
        self.sampling_request_id.as_deref() == Some(request)
            && self.diagnostics_owner_attempt_id.as_deref() == Some(attempt)
    }

    fn is_retry_source(&self, generation: Option<u32>, source: &codex_api::ResponseAttemptIdentity) -> bool {
        Some(self.generation_index) == generation
            && self.sampling_request_id.as_deref() == Some(source.sampling_request_id.as_str())
            && self.dispatched_attempt_ids.contains(&source.physical_attempt_id)
    }

    fn aggregate_usage(&self) -> impl Iterator<Item = (&TurnTimingProviderTokenUsage, u64)> {
        let legacy = self.token_usage.as_ref().filter(|_| self.token_usage_by_attempt.is_empty())
            .map(|usage| (usage, self.output_tokens));
        legacy.into_iter().chain(self.dispatched_attempt_ids.iter().filter_map(|id| {
            self.token_usage_by_attempt.get(id).map(|usage| (&usage.receipt, usage.output_tokens))
        }))
    }

    fn usage_for_dispatched_attempt(&self, id: &str) -> Option<&TurnTimingProviderTokenUsage> {
        self.token_usage_by_attempt.get(id).map(|usage| &usage.receipt).or_else(|| {
            (self.token_usage_by_attempt.is_empty() && self.expected_usage_count() == 1
                && self.token_usage_physical_attempt_id.as_deref().is_none_or(|owner| owner == id))
                .then_some(self.token_usage.as_ref()).flatten()
        })
    }

    fn set_compatibility_token_usage(&mut self, usage: &TokenUsage) {
        self.output_tokens = u64::try_from(usage.output_tokens.max(0)).unwrap_or(u64::MAX);
        let receipt = TurnTimingProviderTokenUsage::from(usage);
        self.reasoning_output_tokens = receipt.reasoning_tokens;
        self.token_usage = Some(receipt);
    }

    fn physical_attempt_count(&self) -> usize {
        self.dispatched_attempt_count as usize
    }

    fn expected_usage_count(&self) -> usize {
        self.physical_attempt_count().saturating_sub(self.proven_unsent_attempt_ids.len())
    }

    fn usage_attempt_ids(&self) -> impl Iterator<Item = &String> {
        self.dispatched_attempt_ids.difference(&self.proven_unsent_attempt_ids)
    }

    fn decision_latency_ns(&self) -> Option<u128> {
        Some(
            self.first_actionable_output_ns?
                .saturating_sub(self.dispatch_ns?),
        )
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PreFirstModelOutputTiming {
    captured_at_ns: u128,
    first_request_dispatch_ready_ns: u128,
    client_critical_path_ns: u128,
    attributed_client_union_ns: u128,
    unattributed_pre_output_ns: u128,
    history_snapshot_ns: u128,
    normalization_ns: u128,
    prompt_construction_ns: u128,
    request_transformation_ns: u128,
    serialization_ns: u128,
    transport_readiness_ns: u128,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ClientCriticalPhaseTiming {
    preparation_ns: u128,
    router_build_ns: u128,
    executor_readiness_wait_ns: u128,
    startup_prewarm_wait_ns: u128,
    persistence_ns: u128,
    history_snapshot_ns: u128,
    normalization_ns: u128,
    prompt_construction_ns: u128,
    request_transformation_ns: u128,
    serialization_ns: u128,
    transport_readiness_ns: u128,
}

#[derive(Clone, Debug, Default)]
struct TurnTimingStateInner {
    measurements: measurements::Capture,
    retry_decisions: retries::RetryDecisionLedger,
    activity_timeline: codex_protocol::timing::TurnTimingTimeline,
    checkpoint_activity_prefix: usize,
    final_content: FinalContentObservations,
    credit_balance: CreditBalanceWindow,
    started_sample: Option<ClockSample>,
    last_monotonic_ns: Option<u128>,
    activity: ActiveSet,
    // Only live origins are retained. Elapsed unions are flushed to their
    // bounded request row on quiescence, or projected during a checkpoint.
    active_tool_origins: BTreeMap<u32, (u32, u128)>,
    exclusive: ExclusiveTiming,
    unions: TimingUnions,
    local: LocalTiming,
    milestones: TimingMilestones,
    counters: TimingCounters,
    model_requests: Vec<ModelRequestTiming>,
    model_request_history_truncated: bool,
    accounted_model_responses: u64,
    proven_unsent_model_requests: u64,
    // Accounting chronology must survive eviction of optional request details.
    latest_dispatched_usage_identity: Option<(String, String)>,
    prior_dispatched_usage_identity: Option<(String, String)>,
    // Provider lifecycle is independent of usage; unsent settlement can rewind usage.
    active_provider_attempt: Option<(String, String)>,
    // Exact dispatch admission for the current sampling request. Retire it when
    // a new request is admitted, not when optional physical details roll over.
    current_request_dispatched_ids: HashSet<String>,
    tool_calls: Vec<TurnTimingToolCall>,
    tool_call_timing_overflow: u32,
    detail_archive: Option<Arc<detail_archive::Archive>>,
    archive_sequence: u64,
    model_detail_archive: Option<Arc<detail_archive::Archive>>,
    model_archive_sequence: u64,
    /// Model-visible direct results without a (capped) detail row. The next
    /// dispatched request counts their consumes_tool_result edges as dropped.
    unrecorded_tool_result_consumptions: u64,
    tool_closure: ToolClosureLedger,
    queued_durable_tool_result_execution_ids: BTreeSet<ToolExecutionId>,
    tool_result_persistence_barrier_failed: bool,
    tool_call_acceptance_sealed: bool,
    background_tool_process_exits: BTreeMap<(String, ToolExecutionId), ToolDispatchTimingSnapshot>,
    current_generation_index: Option<u32>,
    current_generation_reason: TurnTimingGenerationReason,
    current_generation_purpose: Option<TurnTimingGenerationPurpose>,
    current_generation_disposition: TurnTimingGenerationDisposition,
    current_relevant_state_fingerprint: Option<String>,
    current_failure_fingerprint: Option<String>,
    next_attempt_kind: TurnTimingAttemptKind,
    legacy: LegacyProfileState,
    completed_snapshot: Option<TurnTimingSnapshot>,
    attributed_client_union_ns: u128,
    client_critical_phases: ClientCriticalPhaseTiming,
    pending_request_setup: Option<ClientCriticalPhaseTiming>,
    dispatch_ready_snapshot: Option<(u128, u128, ClientCriticalPhaseTiming)>,
    ready_to_sample_ns: Option<u128>,
    pre_first_model_output: Option<PreFirstModelOutputTiming>,
    tool_output_truncation_pending_continuation: bool,
    tool_output_recovery_read_pending_continuation: bool,
    deterministic_continuation_receipts:
        BTreeMap<String, TurnTimingDeterministicContinuationReceipt>,
    deterministic_continuation_receipt_overflow: u32,
    undispatched_generation: Option<UndispatchedGeneration>,
    /// The continuation cause consumed by a generation that was then undone.
    /// Its replacement is the same request retried and reuses the cause when
    /// the caller supplies none.
    undispatched_continuation_cause: Option<ContinuationCause>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ActiveSet {
    observed_processes: u32,
    model: u32,
    model_request_wait: u32,
    /// Mirrors active_provider_attempt across the request-to-stream handoff.
    provider_request_dispatched: bool,
    model_stream_wait: u32,
    model_stream_processing: u32,
    tool: u32,
    interactive: u32,
    retry: u32,
    standalone: u32,
    preparation: u32,
    planning: u32,
    history_snapshot: u32,
    normalization: u32,
    prompt_construction: u32,
    request_transformation: u32,
    compaction: u32,
    persistence: u32,
    serialization: u32,
    router_build: u32,
    startup_prewarm_wait: u32,
    executor_readiness_wait: u32,
    transport_readiness: u32,
    finalizing: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GuardKind {
    LegacySampling,
    LegacyToolBlocking,
    ModelRequestWait,
    ModelStreamWait,
    ModelStreamProcessing,
    ToolExecution(Option<u32>),
    InteractiveWait(InteractiveWaitKind),
    RetryBackoff,
    StandaloneWork,
    Local(TurnLocalPhase),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InteractiveWaitKind {
    Approval,
    Permission,
    UserInput,
    McpElicitation,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TurnLocalPhase {
    Preparation,
    Planning,
    HistorySnapshot,
    Normalization,
    PromptConstruction,
    RequestTransformation,
    Compaction,
    Persistence,
    Serialization,
    RouterBuild,
    StartupPrewarmWait,
    ExecutorReadinessWait,
    TransportReadiness,
}

#[must_use]
pub struct TurnTimingGuard {
    timing: Arc<TurnTimingState>,
    kind: GuardKind,
    active: bool,
}

/// Temporarily attributes a non-preparation phase outside the request-preparation lane.
/// Dropping the guard restores preparation only when it was active before the operation.
#[must_use]
pub struct TurnPreparationPhaseGuard<'a> {
    timing: Arc<TurnTimingState>,
    preparation: &'a mut Option<TurnTimingGuard>,
    phase: TurnLocalPhase,
    phase_guard: Option<TurnTimingGuard>,
    resume_preparation: bool,
}

impl TurnTimingState {
    fn new(clock: SystemTurnClock) -> Self {
        Self {
            live_phase: Default::default(),
            clock,
            state: StdMutex::new(TurnTimingStateInner::default()),
            observation_scope: OnceLock::new(),
            runtime_observation_bound: AtomicBool::new(false),
            tool_deadline_origin_ns: OnceLock::new(),
            missed_process_wait_attributions: AtomicU32::new(0),
            relay_queue_depth: AtomicU32::new(0),
            parallel_gate_waiter_count: AtomicU32::new(0),
            sampling_gate_waiter_count: AtomicU32::new(0),
            process_output_waiter_count: AtomicU32::new(0),
            active_tool_count: AtomicU32::new(0),
            tool_closure_changed: Notify::new(),
            checkpointed_entries: Default::default(),
            model_usage_receipts: Default::default(),
            projection_timing: Default::default(),
            projection_source_reuse: AtomicU32::new(0),
            projection_source_fallback: AtomicU32::new(0),
            canonical_input_section: Default::default(),
        }
    }

    /// Returns a millisecond offset from the turn's sole monotonic clock.
    pub fn monotonic_offset_ms(&self) -> u64 {
        let state = self.state();
        let sample = self.clock.sample();
        let now = if state.completed_snapshot.is_some() {
            state.last_monotonic_ns.unwrap_or(sample.time.monotonic_ns)
        } else {
            sample
                .time
                .monotonic_ns
                .max(state.last_monotonic_ns.unwrap_or(0))
        };
        state
            .started_sample
            .map(|start| now.saturating_sub(start.time.monotonic_ns))
            .map(u128_to_u64_ms)
            .unwrap_or(0)
    }

    /// Exact turn-clock offset for a native observation, unavailable after
    /// completion or if the clock would put it before the last timed event.
    pub(crate) fn monotonic_offset_ns(&self) -> Option<u64> {
        let state = self.state();
        if state.completed_snapshot.is_some() {
            return None;
        }
        let now = self.clock.sample().time.monotonic_ns;
        if state.last_monotonic_ns.is_some_and(|previous| now < previous) {
            return None;
        }
        state.elapsed_since_start(now).and_then(|elapsed| u64::try_from(elapsed).ok())
    }

    pub fn mark_turn_started(&self) -> i64 {
        let mut state = self.state();
        let sample = self.clock.sample();
        let first_start = state.started_sample.is_none();
        let started_at = state.start(sample);
        if let Some(start) = state.started_sample {
            let _ = self.tool_deadline_origin_ns.set(start.time.monotonic_ns);
        }
        state.activity_timeline.clock_domain_id = self.clock.domain_id().map(str::to_owned);
        if first_start {
            if codex_protocol::timing::observations::enabled() {
                self.observation_scope.get_or_init(|| uuid::Uuid::new_v4().to_string());
            }
            state.measurements.performance.start();
            state.measurements.app_server.start(sample.time.monotonic_ns, self.clock.domain_id());
        }
        started_at
    }

    pub fn mark_turn_worker_started(&self) {
        let mut state = self.state();
        let now = self.clock.sample().time.monotonic_ns;
        state.advance(now);
        if let Some(elapsed) = state.elapsed_since_start(now) {
            state
                .milestones
                .turn_worker_started_ns
                .get_or_insert(elapsed);
        }
    }

    pub async fn started_at_unix_secs(&self) -> Option<i64> {
        self.state()
            .started_sample
            .map(|sample| sample.time.wall_unix_ms / 1_000)
    }

    fn state(&self) -> std::sync::MutexGuard<'_, TurnTimingStateInner> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl TurnTimingStateInner {
    fn current_generation_owner_mut(&mut self) -> Option<&mut ModelRequestTiming> {
        let generation = self.current_generation_index?;
        self.model_requests.iter_mut().find(|request| request.owns_generation(generation))
    }

    fn start(&mut self, sample: ClockSample) -> i64 {
        if self.started_sample.is_some() || self.completed_snapshot.is_some() {
            self.invalid_transition();
            return self
                .started_sample
                .map(|started| started.time.wall_unix_ms)
                .or_else(|| {
                    self.completed_snapshot
                        .as_ref()
                        .and_then(|snapshot| snapshot.started_at_unix_ms)
                })
                .unwrap_or(sample.time.wall_unix_ms);
        }
        *self = Self {
            detail_archive: self.detail_archive.take(),
            archive_sequence: self.archive_sequence,
            model_detail_archive: self.model_detail_archive.take(),
            model_archive_sequence: self.model_archive_sequence,
            activity_timeline: codex_protocol::timing::TurnTimingTimeline {
                version: 1,
                blocking: Some(codex_protocol::timing::TurnTimingBlockingEvidence {
                    version: 1,
                    ..Default::default()
                }),
                started_at_ns: u64::try_from(sample.time.monotonic_ns).unwrap_or(u64::MAX),
                ..Default::default()
            },
            started_sample: Some(sample),
            last_monotonic_ns: Some(sample.time.monotonic_ns),
            legacy: LegacyProfileState::new(sample.time.monotonic_ns),
            ..Self::default()
        };
        sample.time.wall_unix_ms
    }

    /// Event sites may be sampled before acquiring state. Do not move their
    /// boundary to a later observation that acquired the state lock first.
    fn event_offset_ns(&self, observed_now_ns: u128) -> Option<u128> {
        observed_now_ns.checked_sub(self.started_sample?.time.monotonic_ns)
    }

    fn preceding_request_id(&self, offset_ns: u128) -> Option<&str> {
        self.model_requests.iter().rev()
            .find(|request| request.dispatch_ns.is_some_and(|start| start <= offset_ns))?
            .sampling_request_id.as_deref()
    }

    fn elapsed_since_start(&self, observed_now_ns: u128) -> Option<u128> {
        let started_ns = self.started_sample?.time.monotonic_ns;
        Some(
            self.last_monotonic_ns
                .unwrap_or(observed_now_ns)
                .max(observed_now_ns)
                .saturating_sub(started_ns),
        )
    }

    fn invalid_transition(&mut self) {
        self.counters.invalid_transition_count =
            self.counters.invalid_transition_count.saturating_add(1);
    }

    fn saturated(&mut self) {
        self.counters.saturation_count = self.counters.saturation_count.saturating_add(1);
    }
}

const GENERATION_PREFIX: &str = "generation-";
const PENDING_GENERATION: &str = "generation-pending";

fn generation_id(index: u32) -> String {
    format!("{GENERATION_PREFIX}{index}")
}

pub(crate) fn sampling_generation_index(id: &codex_protocol::protocol::SamplingGenerationId) -> Option<u32> {
    id.0.strip_prefix(GENERATION_PREFIX)?.parse().ok()
}

fn add_saturating(target: &mut u128, value: u128, saturation_count: &mut u32) {
    if target.checked_add(value).is_none() {
        *saturation_count = saturation_count.saturating_add(1);
    }
    *target = target.saturating_add(value);
}

fn duration_from_nanos(nanos: u128) -> Duration {
    Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX))
}

fn u128_to_u64_ms(nanos: u128) -> u64 {
    u64::try_from(nanos / NANOS_PER_MILLISECOND).unwrap_or(u64::MAX)
}

fn u128_to_i64_ms(nanos: u128) -> i64 {
    i64::try_from(nanos / NANOS_PER_MILLISECOND).unwrap_or(i64::MAX)
}

fn public_ns(nanos: u128, saturation_count: &mut u32) -> u64 {
    match u64::try_from(nanos) {
        Ok(nanos) => nanos,
        Err(_) => {
            *saturation_count = saturation_count.saturating_add(1);
            u64::MAX
        }
    }
}

fn public_ms(nanos: u128, saturation_count: &mut u32) -> u64 {
    public_ns(nanos / NANOS_PER_MILLISECOND, saturation_count)
}

pub fn now_unix_timestamp_ms() -> i64 {
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
}
