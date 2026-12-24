mod action_identity;
mod code_mode_signals;
mod completion;
mod control;
mod convergence;
mod cycle;
mod dispatch;
mod obligations;
mod response_settlement;
mod tool_outcomes;

use action_identity::canonical_tool_action;
use action_identity::tool_name_matches;
use action_identity::validation_status_from_arguments;
use tool_outcomes::bounded_validation_detail;
use tool_outcomes::serialized_evidence_identity;
use tool_outcomes::validation_command_label;
use tool_outcomes::value_evidence_identity;

pub(crate) use convergence::ConvergenceGuardKind;
pub(crate) use convergence::SamplingConvergenceDecision;
pub(crate) use obligations::check_exact_read_plan_closure;
pub(crate) use obligations::load_plan_validation_receipt;
pub(crate) use obligations::observe_plan_validation;
pub(crate) use obligations::record_complete_obligation_read;
pub(crate) use obligations::record_missing_prerequisite_read;
pub(crate) use obligations::report_blocked_prerequisite;
pub(crate) use obligations::verify_plan_validation_receipt;

use convergence::DeliveredSourceCoverage;

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::AtomicU64;

use codex_protocol::plan_tool::UpdatePlanArgs;
use codex_protocol::protocol::TurnTimingDeterministicContinuationReceipt;
use codex_protocol::protocol::TurnTimingGenerationPurpose;
use codex_tools::ToolName;
use codex_tools::ToolOutputOutcomeContext;
use codex_tools::ToolOutputSkipDisposition;
use codex_tools::ToolPayload;
use serde::Serialize;
use serde_json::Value;
use sha2::Digest;
use sha2::Sha256;

use crate::tool_history::SourceDependencyV1;
use crate::tools::context::ToolDispatchSettlement;
use crate::turn_timing::TurnTimingState;

/// Most paths one completion message names; the rest are counted.
const MAX_LISTED_COMPLETION_PATHS: usize = 10;

/// Joins at most ten paths and counts the rest, so a large change set cannot
/// flood a completion message.
pub(crate) fn bounded_path_list(paths: &[String]) -> String {
    let listed = paths
        .iter()
        .take(MAX_LISTED_COMPLETION_PATHS)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    match paths.len().saturating_sub(MAX_LISTED_COMPLETION_PATHS) {
        0 => listed,
        more => format!("{listed}, and {more} more"),
    }
}



#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum ContinuationDisposition {
    #[default]
    ModelRequired,
    TerminalCompletionRequired,
    SurfaceExistingResult,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct GenerationRequestDisposition {
    pub(crate) purpose: Option<TurnTimingGenerationPurpose>,
    pub(crate) relevant_state_fingerprint: String,
    pub(crate) failure_fingerprint: Option<String>,
    pub(crate) terminal_completion_only: bool,
}

impl GenerationRequestDisposition {
    pub(super) fn repair(
        execution: &TurnExecutionControl,
        mutation_revision: u64,
        tool_exposure_revision: u64,
    ) -> Self {
        Self {
            purpose: Some(TurnTimingGenerationPurpose::Repair),
            relevant_state_fingerprint: execution
                .baselines_with_tool_exposure_revision(mutation_revision, tool_exposure_revision)
                .relevant_state_fingerprint(),
            failure_fingerprint: None,
            terminal_completion_only: false,
        }
    }

    pub(crate) fn require_terminal_completion(mut self) -> Self {
        self.purpose = Some(TurnTimingGenerationPurpose::TerminalCompletionReasoning);
        self.terminal_completion_only = true;
        self
    }

}


#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct SamplingRequestBaselines {
    mutation_revision: u64,
    attributed_mutation_revision: u64,
    command_mutation_intent_revision: u64,
    plan_revision: u64,
    plan_progress_revision: Option<String>,
    input_revision: u64,
    instruction_revision: u64,
    tool_exposure_revision: u64,
    evidence_fingerprint: String,
}

fn dispatch_revision_key(mutation: u64, plan: u64, input: u64, tool_exposure: u64) -> String {
    format!("mutation={mutation};plan={plan};input={input};tool_exposure={tool_exposure}")
}

impl SamplingRequestBaselines {
    pub(crate) fn set_attributed_mutation_revision(&mut self, revision: u64) {
        self.attributed_mutation_revision = revision;
    }

    pub(crate) fn has_patch_effect(&self, settled: &SamplingRequestSettledState) -> bool {
        self.attributed_mutation_revision != settled.attributed_mutation_revision
    }

    pub(crate) fn set_command_mutation_intent_revision(&mut self, revision: u64) {
        self.command_mutation_intent_revision = revision;
    }

    pub(crate) fn same_draft_scope(&self, other: &Self) -> bool {
        self.mutation_revision == other.mutation_revision
            && self.attributed_mutation_revision == other.attributed_mutation_revision
            && self.command_mutation_intent_revision == other.command_mutation_intent_revision
            && self.input_revision == other.input_revision
            && self.instruction_revision == other.instruction_revision
            && self.tool_exposure_revision == other.tool_exposure_revision
    }

    fn revision_key(&self) -> String {
        dispatch_revision_key(
            self.mutation_revision,
            self.plan_revision,
            self.input_revision,
            self.tool_exposure_revision,
        )
    }

    pub(crate) fn relevant_state_fingerprint(&self) -> String {
        // Authority revisions govern admission; observed evidence governs the
        // next decision too. Do not confuse this semantic identity with an
        // exact provider-request digest.
        let state = format!(
            "v2;{};evidence={}",
            self.revision_key(),
            self.evidence_fingerprint,
        );
        hex::encode(Sha256::digest(state.as_bytes()))
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct SamplingRequestSettledState {
    pub(crate) mutation_revision: u64,
    pub(crate) attributed_mutation_revision: u64,
    pub(crate) command_mutation_intent_revision: u64,
    pub(crate) tool_exposure_revision: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SamplingToolOutcomeKind {
    Success,
    Yielded,
    Unknown,
    Failure,
    Blocked,
    Timeout,
    RecoverableCancellation,
    Skipped,
}

impl SamplingToolOutcomeKind {
    pub(crate) const fn from_control_success(success: bool) -> Self {
        if success { Self::Success } else { Self::Failure }
    }

    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Yielded => "yielded",
            Self::Unknown => "unknown",
            Self::Failure => "failure",
            Self::Blocked => "blocked",
            Self::Timeout => "timeout",
            Self::RecoverableCancellation => "recoverable_cancellation",
            Self::Skipped => "skipped",
        }
    }

    // Only the transport can certify a yield. An unrecognized signal is not
    // equivalent to an absent signal on a successful transport.
    pub(crate) fn from_signal(value: &str) -> Self {
        [
            Self::Blocked,
            Self::Timeout,
            Self::RecoverableCancellation,
            Self::Failure,
            Self::Skipped,
            Self::Success,
        ]
        .into_iter()
        .find(|kind| kind.as_str() == value)
        .unwrap_or(Self::Unknown)
    }
}

#[derive(Clone, Debug)]
struct SamplingToolOutcome {
    ordinal: u64,
    kind: SamplingToolOutcomeKind,
    skip_disposition: Option<ToolOutputSkipDisposition>,
    compilation_evidence_reused: bool,
    plan: Option<UpdatePlanArgs>,
    plan_status_revision: Option<String>,
    review_gap: bool,
    quiet_code_mode_result: bool,
    source_evidence: Option<Value>,
    source_artifact_id: Option<String>,
    failure_fingerprint: Option<String>,
    failure_recovery: Option<Value>,
    failure_is_terminal: bool,
    failure_diagnosis_reused: bool,
    /// Operation history proves an identical failure of the same operation
    /// and input against unchanged observed state; not new failure evidence.
    failure_repeats_unchanged_attempt: bool,
    canonical_artifact_required: bool,
    nested_in_code_mode: bool,
    scoped_artifact_recovery: bool,
    scoped_wait_recovery: bool,
    code_mode_cell_id: Option<String>,
    wraps_nested_terminal: bool,
    tests_executed: bool,
    validation_failure_excerpt: Option<String>,
    command_log_capture_incomplete: bool,
    process_observation_progress: bool,
    /// Per-handle observations from a settled group, never proof of collection.
    settled_process_wait: Vec<String>,
    validation_mutation_revision: Option<u64>,
    background_process_id: Option<u64>,
    observed_process_id: Option<u64>,
    collected_command_passed: Option<bool>,
    /// The authoritative wait owner reported its dependency already terminal.
    owner_wait_terminal: bool,
}

#[derive(Clone, Debug)]
struct PendingValidation {
    execution_order: (u64, u64),
    check: String,
    compilation_scope: Option<crate::validation::CompilationCheckScope>,
}

/// Bind validation settlement to a command owner's definitive collection, never
/// to successful status/event subscriptions, input acknowledgements or stale handles.
pub(crate) fn validation_scope_signal(
    tool_name: &ToolName,
    payload: &ToolPayload,
    signal: Option<Value>,
    _dependencies: Option<&BTreeSet<SourceDependencyV1>>,
    _default_cwd: &std::path::Path,
    _environment_id: &str,
) -> Option<Value> {
    if !tool_name_matches(tool_name, "write_stdin") {
        return signal;
    }
    let mut signal = signal?;
    // A collection may carry the original command's public validation
    // metadata, but cannot register a fresh launch (even across turns).
    if let Some(fields) = signal.as_object_mut() {
        fields.remove("command_validation");
    }
    if signal["collected_command_passed"].is_boolean()
        && let Some(process_id) = canonical_tool_action(payload).value["session_id"].as_u64()
    {
        signal["observed_process_id"] = serde_json::json!(process_id);
    }
    Some(signal)
}

// PascalCase serialization is part of the existing wait identity digest.
// The public signal uses lowercase labels instead.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub(crate) enum AuthoritativeWaitDisposition {
    Blocked,
    Terminal,
}

impl AuthoritativeWaitDisposition {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Blocked => "blocked",
            Self::Terminal => "terminal",
        }
    }

    fn from_proof(proof: &Value) -> Option<Self> {
        let value = proof.get("disposition")?.as_str()?;
        [Self::Blocked, Self::Terminal]
            .into_iter()
            .find(|disposition| disposition.as_str() == value)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum WaitOwnerAdapter {
    MultiAgentV2,
    CodeModeCell,
    ArtifactHandoff,
    AgentReceipt,
    CodeModeDelivery,
}

impl WaitOwnerAdapter {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::MultiAgentV2 => "multi_agent_v2",
            Self::CodeModeCell => "code_mode_cell",
            Self::ArtifactHandoff => "artifact_handoff",
            Self::AgentReceipt => "agent_receipt",
            Self::CodeModeDelivery => "code_mode_delivery",
        }
    }

    fn is_dependency(self) -> bool {
        match self {
            Self::MultiAgentV2 | Self::CodeModeCell => true,
            Self::ArtifactHandoff | Self::AgentReceipt | Self::CodeModeDelivery => false,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct AuthoritativeWaitObservation {
    disposition: AuthoritativeWaitDisposition,
    identity: String,
    owner: String,
    state_revision: String,
    action_identity: String,
    result: AuthoritativeWaitOwnerResult,
    assignment_ids: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct AuthoritativeWaitOwnerResult {
    pub(crate) source_call_id: Option<String>,
    pub(crate) adapter: WaitOwnerAdapter,
    pub(crate) value: Value,
    pub(crate) surfaceable_message: Option<String>,
    // Set only by Code Mode's native media-aware delivery owner.
    pub(crate) surfaceable_text_tokens: Option<usize>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum AuthoritativeWaitResolution {
    Blocked(AuthoritativeWaitOwnerResult),
    Terminal(AuthoritativeWaitOwnerResult),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct BlockedWaitGuard {
    pub(crate) owner: String,
    pub(crate) state_revision: String,
    pub(crate) assignment_ids: Vec<String>,
}

#[derive(Clone, Debug)]
struct BlockedWaitGate {
    action_identity: String,
    guard: BlockedWaitGuard,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct SuppressedFailureGuard {
    pub(crate) failure_fingerprint: String,
}







#[derive(Clone, Debug)]
struct RepeatedFailureGate {
    state_revision: String,
    action_identity: String,
    failure_fingerprint: String,
    failure_recovery: Option<Value>,
}



#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum StructuredActionClass {
    BroadSource,
    PreciseSource,
    InvalidArguments,
    Other,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct StructuredActionIdentity {
    identity: String,
    evidence_identity: String,
    class: StructuredActionClass,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DeterministicCycleKind {
    Empty,
    ToolFailure,
    NestedToolFailure,
    ResidualToolContinuation,
    BroadSourcePass,
    StructuredToolPass,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct DeterministicCycle {
    key: String,
    kind: DeterministicCycleKind,
    failure_only: bool,
    failure_fingerprint: Option<String>,
    repeated_failure: Option<(String, String)>,
    failure_recovery: Option<Value>,
}

struct DeterministicDispatchLedger {
    blocked_wait_gate: Option<BlockedWaitGate>,
    repeated_failure_gate: Option<RepeatedFailureGate>,
    argument_syntax_failures: BTreeMap<String, String>,
    /// Settled failure call ID -> failure identity. A proven unchanged repeat
    /// takes its predecessor's identity, so a chain of repeats stays one cycle.
    failure_identities: BTreeMap<String, String>,
    /// Failures without an owner signature: (action, failure content, observed
    /// state at request start) -> first identity. History cannot prove these
    /// repeats because every command advances its observed-state revision.
    content_failure_identities: BTreeMap<String, String>,

    timing: Arc<TurnTimingState>,
}

impl DeterministicDispatchLedger {
    fn new(timing: Arc<TurnTimingState>) -> Self {
        Self {
            blocked_wait_gate: None,
            repeated_failure_gate: None,
            argument_syntax_failures: BTreeMap::new(),
            failure_identities: BTreeMap::new(),
            content_failure_identities: BTreeMap::new(),

            timing,
        }
    }
}

struct ExplicitCompletion {
    ordinal: u64,
    message: String,
    text_tokens: usize,
    delivery_verified: bool,
}

#[derive(Default)]
struct SamplingRequestSignalState {
    runtime_semantics: HashMap<ToolName, crate::tools::registry::ToolSemanticCapabilities>,
    outcomes: Vec<SamplingToolOutcome>,
    settled: bool,
    structured_actions: BTreeMap<u64, StructuredActionIdentity>,
    evidence_items: BTreeMap<u64, String>,





    validation_ordinals: BTreeSet<u64>,
    validation_check_identities: BTreeMap<u64, String>,
    compilation_check_scopes: BTreeMap<u64, crate::validation::CompilationCheckScope>,
    validation_check_descriptions: BTreeMap<u64, String>,
    validation_check_labels: BTreeMap<u64, String>,
    suppressed_blocked_wait: bool,
    deterministic_continuation_receipts: BTreeSet<String>,
    registered_count: usize,
    wait_call_count: usize,
    process_monitor_ordinals: BTreeSet<u64>,
    dependency_wait_ordinals: BTreeSet<u64>,
    saw_artifact_read: bool,
    cell_output_starved: bool,
    saw_canonical_artifact_requirement: bool,
    saw_validation: bool,
    saw_mutation: bool,
    saw_coordination: bool,
    direct_wait_agent_count: usize,
    direct_code_mode_exec_count: usize,
    explicit_completion: Option<ExplicitCompletion>,
    artifact_handoff_completion: Option<(u64, String)>,
    conflicting_explicit_completions: bool,
    code_mode_nested_tool_count: usize,
    code_mode_call_ordinals: BTreeMap<String, u64>,
    code_mode_cell_owners: BTreeMap<String, u64>,
    code_mode_source_dependencies: BTreeMap<String, BTreeSet<SourceDependencyV1>>,
    authoritative_wait_observations: Vec<AuthoritativeWaitObservation>,
    /// Wake-event identities of child progress the agent wait owner delivered.
    agent_deliveries: Vec<String>,
    accepted_decisions: BTreeSet<String>,
    call_ordinals: BTreeMap<String, u64>,
    calls_by_ordinal: BTreeMap<u64, BTreeSet<String>>,
}

impl SamplingRequestSignalState {
    fn record_validation_check(&mut self, ordinal: u64, tool_name: &ToolName, arguments: &Value) {
        // Freshness requests and display controls do not identify a different
        // check. Keep this separate from identities eligible for result replay.
        let mut arguments = arguments.clone();
        if let Some(arguments) = arguments.as_object_mut() {
            for key in [
                "force_fresh",
                "max_output_tokens",
                "yield_time_ms",
                "validation",
            ] {
                arguments.remove(key);
            }
        }
        if let Some(identity) = serialized_evidence_identity(&(tool_name, &arguments)) {
            self.validation_check_identities.insert(ordinal, identity);
        }
        self.validation_check_descriptions.insert(
            ordinal,
            bounded_validation_detail(&format!("{}: {arguments}", tool_name.name)),
        );
        self.validation_check_labels
            .insert(ordinal, tool_name.name.replace('_', " "));
    }

    fn observe_command_validation(&mut self, ordinal: u64, signal: Option<&Value>) {
        let Some(validation) = signal.and_then(|signal| signal.get("command_validation")) else {
            return;
        };
        if let Some(context) = validation.get("execution_context").filter(|context| {
            context["cwd"].is_string()
                && context["environment_id"].is_string()
                && context["environment_fingerprint"].is_string()
                && context["command"]
                    .as_array()
                    .is_some_and(|argv| !argv.is_empty())
        }) && let Some(identity) = serialized_evidence_identity(context)
        {
            self.validation_check_identities.insert(ordinal, identity);
            if let Some(mut scope) = validation.get("compilation_scope")
                .and_then(|scope| serde_json::from_value::<crate::validation::CompilationCheckScope>(scope.clone()).ok())
                .filter(|scope| !scope.identity.is_empty())
                && let Some(identity) = serialized_evidence_identity(&(
                    &context["cwd"], &context["environment_id"],
                    &context["environment_fingerprint"], &scope.identity,
                ))
            {
                scope.identity = identity;
                self.compilation_check_scopes.insert(ordinal, scope);
            }
            self.validation_check_descriptions.insert(
                ordinal,
                bounded_validation_detail(&format!("Execution: {context}")),
            );
            if let Some(label) = context["command"].as_array().and_then(|argv| validation_command_label(argv)) {
                self.validation_check_labels.insert(ordinal, label);
            }
        }
        if validation["validation"] == true {
            self.saw_validation = true;
            self.validation_ordinals.insert(ordinal);
        }
    }
    fn register_call_ordinal(&mut self, call_id: &str, ordinal: u64) {
        if let Some(previous) = self.call_ordinals.insert(call_id.to_owned(), ordinal)
            && previous != ordinal
            && let Some(calls) = self.calls_by_ordinal.get_mut(&previous)
        {
            calls.remove(call_id);
            if calls.is_empty() {
                self.calls_by_ordinal.remove(&previous);
            }
        }
        self.calls_by_ordinal.entry(ordinal).or_default().insert(call_id.to_owned());
    }

    fn call_for_ordinal(&self, ordinal: u64) -> Option<&String> {
        self.calls_by_ordinal.get(&ordinal).and_then(BTreeSet::first)
    }

    fn wrapper_ordinals(&self) -> BTreeSet<u64> {
        let eligible = self.outcomes.iter()
            .filter(|outcome| {
                matches!(outcome.kind, SamplingToolOutcomeKind::Success | SamplingToolOutcomeKind::Yielded)
                    || outcome.wraps_nested_terminal
            })
            .map(|outcome| outcome.ordinal)
            .collect::<BTreeSet<_>>();
        self.outcomes
            .iter()
            .filter_map(|outcome| outcome.code_mode_cell_id.as_ref())
            .filter_map(|cell| self.code_mode_cell_owners.get(cell))
            .copied()
            .filter(|ordinal| eligible.contains(ordinal))
            .collect()
    }

    /// Nested readers acquire bytes for the script, not the model. Bind each
    /// acquisition to its cell's post-fit display, excluding the volatile status
    /// (cell ID and timing). Missing display proof is not an empty observation.
    fn nested_source_views(&self) -> BTreeMap<u64, Option<String>> {
        let mut views = BTreeMap::new();
        if self.code_mode_nested_tool_count == 0 {
            return views;
        }
        let wrappers = self.outcomes.iter()
            .filter(|outcome| !outcome.nested_in_code_mode)
            .map(|outcome| (outcome.ordinal, outcome))
            .collect::<BTreeMap<_, _>>();
        let mut projections = BTreeMap::new();
        for outcome in &self.outcomes {
            if !outcome.nested_in_code_mode
                || outcome.kind != SamplingToolOutcomeKind::Success
                || self.validation_ordinals.contains(&outcome.ordinal)
                || !self.structured_actions.get(&outcome.ordinal).is_some_and(|action| {
                    matches!(action.class, StructuredActionClass::BroadSource | StructuredActionClass::PreciseSource)
                })
            {
                continue;
            }
            let observation = outcome.code_mode_cell_id.as_ref()
                .and_then(|cell| self.code_mode_cell_owners.get(cell))
                .and_then(|owner| {
                    let projection = projections.entry(*owner).or_insert_with(|| {
                        let wrapper = wrappers.get(owner)?;
                        if self.cell_output_starved || wrapper.kind != SamplingToolOutcomeKind::Success {
                            return None;
                        }
                        let evidence = wrapper.source_evidence.as_ref()?;
                        let items = evidence["content_items"].as_array()?;
                        if !evidence.get("output_loss")?.is_null() || !has_visible_projection(items) {
                            return None;
                        }
                        serialized_evidence_identity(items)
                    });
                    let acquired = self.evidence_items.get(&outcome.ordinal)?;
                    Some(format!("{acquired}:{}", projection.as_ref()?))
                });
            views.insert(outcome.ordinal, observation);
        }
        views
    }

    fn accumulate_code_mode_source_dependencies(
        &mut self,
        cell_id: &str,
        source_dependencies: Option<BTreeSet<SourceDependencyV1>>,
    ) {
        let Some(source_dependencies) = source_dependencies else {
            return;
        };
        match self
            .code_mode_source_dependencies
            .entry(cell_id.to_string())
        {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(source_dependencies);
            }
            std::collections::btree_map::Entry::Occupied(mut entry) => {
                let accumulated = entry.get_mut();
                if accumulated.is_empty() || source_dependencies.is_empty() {
                    // Empty means an observation could not be scoped. Preserve
                    // that fail-closed state for the whole cell.
                    accumulated.clear();
                } else {
                    accumulated.extend(source_dependencies);
                }
            }
        }
    }
}

fn has_visible_projection(items: &[Value]) -> bool {
    items.iter().any(|item| {
        item["type"] != "input_text"
            || item["text"].as_str().is_some_and(|text| !text.trim().is_empty())
    })
}

#[derive(Clone, Debug)]
pub(crate) struct PendingOwnerDrainedContinuation {
    pub(crate) preserved_content: Vec<Value>,
    pub(crate) receipt: TurnTimingDeterministicContinuationReceipt,
}

pub(crate) struct CodeModeToolResult<'a> {
    pub(crate) cell_id: &'a str,
    pub(crate) tool_name: &'a ToolName,
    pub(crate) payload: &'a ToolPayload,
    pub(crate) source_dependencies: Option<BTreeSet<SourceDependencyV1>>,
    pub(crate) outcome_context: ToolOutputOutcomeContext,
    pub(crate) signal: Option<&'a Value>,
    pub(crate) result: &'a Value,
    pub(crate) settlement: Option<&'a ToolDispatchSettlement>,
    pub(crate) canonical_artifact_required: bool,
    pub(crate) scoped_artifact_recovery: bool,
    pub(crate) scoped_wait_recovery: bool,
}

// A live cell can deliver a nested result after its request was settled.
// Keep the original ordinal and request-local classification until the next
// turn settlement. The state does not own this queue.
type LateCommandResults = Arc<Mutex<Vec<(u64, Arc<Mutex<SamplingRequestSignalState>>, usize)>>>;

#[derive(Clone, Default)]
pub(crate) struct SamplingRequestSignalCollector {
    next_ordinal: Arc<AtomicU64>,
    state: Arc<Mutex<SamplingRequestSignalState>>,
    late_commands: LateCommandResults,
    dispatch_ledger: Option<Arc<Mutex<DeterministicDispatchLedger>>>,
    request_state_revision: String,
    /// Attributed workspace, plan, input, instruction and tool exposure state
    /// this request observed; command execution alone does not advance it.
    observed_state: String,
    request_ordinal: u64,
}

pub(crate) struct SamplingToolCallRegistration {
    pub(crate) ordinal: u64,
    pub(crate) blocked_wait_guard: Option<BlockedWaitGuard>,
    pub(crate) suppressed_failure: Option<SuppressedFailureGuard>,

}

/// Shared only while consuming one settled request, never across tool execution.
pub(crate) struct SamplingRequestAnalysis<'a> {
    collector: &'a SamplingRequestSignalCollector,
    cycle: OnceLock<Option<DeterministicCycle>>,
}

impl SamplingRequestAnalysis<'_> {
    fn deterministic_cycle(&self) -> Option<&DeterministicCycle> {
        self.cycle
            .get_or_init(|| {
                let mut cycle = self.collector.deterministic_cycle()?;
                // A failure is evidence about its action, independent of what
                // else the enclosing script printed. Never hide such a repeat.
                match cycle.kind {
                    DeterministicCycleKind::ToolFailure
                    | DeterministicCycleKind::NestedToolFailure
                    | DeterministicCycleKind::Empty => return Some(cycle),
                    DeterministicCycleKind::BroadSourcePass
                    | DeterministicCycleKind::StructuredToolPass
                    | DeterministicCycleKind::ResidualToolContinuation => {}
                }
                let mut views = self.collector.state.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .nested_source_views()
                    .into_values()
                    .collect::<Option<Vec<_>>>()?;
                if !views.is_empty() {
                    // Keep source/view bindings and multiplicity across reordering.
                    views.sort_unstable();
                    cycle.key.push_str(":views:");
                    cycle.key.push_str(&serialized_evidence_identity(&views)?);
                }
                Some(cycle)
            })
            .as_ref()
    }
}

impl SamplingRequestSignalCollector {
    pub(crate) fn note_starved_cell_output(&self) {
        self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
            .cell_output_starved = true;
    }

    pub(crate) fn cell_output_starved(&self) -> bool {
        self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
            .cell_output_starved
    }

    pub(crate) fn analyze_settled_request(&self) -> SamplingRequestAnalysis<'_> {
        SamplingRequestAnalysis {
            collector: self,
            cycle: OnceLock::new(),
        }
    }

    pub(crate) fn register_runtime_semantics(
        &self,
        tool_name: &ToolName,
        semantics: crate::tools::registry::ToolSemanticCapabilities,
    ) {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .runtime_semantics
            .insert(tool_name.clone(), semantics);
    }

    fn runtime_semantics(
        &self,
        tool_name: &ToolName,
    ) -> crate::tools::registry::ToolSemanticCapabilities {
        if let Some(semantics) = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .runtime_semantics
            .get(tool_name)
            .copied()
        {
            return semantics;
        }
        // Standalone collectors may have no registered router. Production
        // always installs capabilities from the actual admitted runtime.
        crate::tools::registry::ToolSemanticCapabilities::default()
    }

    fn validation_semantics(
        semantics: crate::tools::registry::ToolSemanticCapabilities,
        arguments: &Value,
    ) -> bool {
        semantics.native_command
            && validation_status_from_arguments(
                &ToolName::plain(crate::tools::EXEC_COMMAND_TOOL_NAME),
                arguments,
            )
    }

    pub(crate) fn completion_evidence_key(&self) -> Option<String> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let evidence = state
            .outcomes
            .iter()

            // Unrelated reads are not progress against a completion blocker.
            // The turn owner separately keys the actual candidate and revisions.
            .filter(|outcome| {
                state.validation_ordinals.contains(&outcome.ordinal)
            })
            .map(|outcome| {
                format!(
                    "{:?}:{:?}:{:?}:{}:{:?}",
                    outcome.kind,
                    outcome.source_evidence,
                    outcome.failure_fingerprint,
                    outcome.tests_executed,
                    state.evidence_items.get(&outcome.ordinal)
                )
            })
            .collect::<BTreeSet<_>>();
        (!evidence.is_empty())
            .then(|| hex::encode(Sha256::digest(format!("{evidence:?}").as_bytes())))
    }
}

pub(crate) struct TurnExecutionControl {
    issued_directives: BTreeSet<String>,



    /// Delivered child event identities credited to this turn's evidence digest.
    /// Re-reading an event must not manufacture new evidence.
    delivered_agent_events: BTreeSet<String>,
    plan: Option<crate::plan_store::PlanExecutionSnapshot>,
    /// An inherited completed checklist is not a final-answer hint for new input.
    plan_updated_since_input: bool,
    plan_revision: u64,
    input_revision: u64,
    /// Passive cycle identity excludes reports, unlike completion/dispatch authority.
    instruction_revision: u64,
    dispatch_ledger: Arc<Mutex<DeterministicDispatchLedger>>,
    recent_cycles: VecDeque<String>,
    last_state_revision: Option<String>,
    directive_issued: bool,
    budget_progress_evidence: BTreeSet<String>,
    delivered_coverage: BTreeMap<String, DeliveredSourceCoverage>,
    /// Latest native snapshot per locator; avoid scanning every file on each read.
    evidence_fingerprint: OnceLock<String>,
    // Artifact identity -> source identity -> last imported coverage generation.
    artifact_source_coverage: BTreeMap<String, BTreeMap<String, u64>>,
    /// Last terminal result for each check, retained only within this turn.
    failed_validation_checks: BTreeSet<String>,
    validation_check_descriptions: BTreeMap<String, String>,
    validation_check_labels: BTreeMap<String, String>,
    validation_check_orders: BTreeMap<String, (u64, u64)>,
    compilation_check_scopes: BTreeMap<String, crate::validation::CompilationCheckScope>,
    successful_compilation_scopes: BTreeMap<crate::validation::CompilationCheckScope, (u64, u64)>,
    next_validation_request: AtomicU64,
    pending_validation_processes: BTreeMap<u64, PendingValidation>,
    pending_command_collections: BTreeMap<u64, bool>,
    late_commands: LateCommandResults,
    validation_log_capture_incomplete: bool,
    /// Consecutive tool continuations that added no progress kind, plan or
    /// input change, delivered child event or process output.
    no_progress_streak: u32,
    /// Tool continuations without observed progress, including those whose
    /// results the guard cannot classify (which do not advance the streak).
    continuations_without_progress: u32,
    source_actions_since_progress: u32,
    next_assessment_at: u32,
    /// Productive single observations, including local cells with no nested action.
    serial_single_action_streak: u32,
    /// Consecutive exec-only generations with no nested calls. Diagnostic only.
    tool_free_exec_streak: u32,
    batching_advice_issued: bool,
    /// Consecutive wait-only continuations that returned no new information.
    unproductive_wait_streak: u32,
    wait_advice_issued: bool,
    /// A delivered guard notice whose next tool continuation has not settled.
    guard_notice_pending: Option<ConvergenceGuardKind>,
    /// Whether that continuation changed as the notice asked, until recorded.
    guard_notice_outcome: Option<(ConvergenceGuardKind, bool)>,
}
