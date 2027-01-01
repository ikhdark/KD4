//! The per-request signal state with its collector, and the TurnExecutionControl record that the children advance.

mod action_identity;
mod baselines;
mod code_mode_signals;
mod completion;
mod control;
mod convergence;
mod cycle;
mod dispatch;
mod generation_request;
mod plan_debt;
mod response_settlement;
mod stop_assessment;
mod tool_outcomes;
mod turn_checks;
mod validation_settlement;
mod wait_owner;

use tool_outcomes::serialized_evidence_identity;
use tool_outcomes::value_evidence_identity;

pub(crate) use convergence::ConvergenceGuardKind;
pub(crate) use convergence::SamplingConvergenceDecision;

use convergence::DeliveredSourceCoverage;

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::AtomicU64;

use codex_command_analysis::checks::CommandChecks;
use codex_tools::ToolName;
use serde_json::Value;

use crate::tool_history::SourceDependencyV1;
pub(crate) use baselines::SamplingRequestBaselines;
pub(crate) use baselines::SamplingRequestSettledState;
pub(crate) use code_mode_signals::CodeModeToolResult;
pub(crate) use code_mode_signals::PendingOwnerDrainedContinuation;
pub(crate) use crate::bounded_path_list::bounded_path_list;
pub(crate) use cycle::SamplingRequestAnalysis;
pub(crate) use dispatch::SamplingToolCallRegistration;
pub(crate) use generation_request::ContinuationDisposition;
pub(crate) use generation_request::GenerationRequestDisposition;
pub(crate) use stop_assessment::warn_unverified_completion;
pub(crate) use tool_outcomes::SamplingToolOutcomeKind;
pub(crate) use tool_outcomes::collection_signal;
pub(crate) use wait_owner::AuthoritativeWaitDisposition;
pub(crate) use wait_owner::AuthoritativeWaitOwnerResult;
pub(crate) use wait_owner::AuthoritativeWaitResolution;
pub(crate) use wait_owner::BlockedWaitGuard;
pub(crate) use wait_owner::WaitOwnerAdapter;
use action_identity::StructuredActionClass;
use action_identity::StructuredActionIdentity;
use baselines::dispatch_revision_key;
use completion::ExplicitCompletion;
use cycle::DeterministicCycleKind;
use dispatch::BlockedWaitGate;
use dispatch::DeterministicDispatchLedger;
use dispatch::RepeatedFailureGate;
use tool_outcomes::SamplingToolOutcome;
use turn_checks::TurnChecks;
use validation_settlement::RunningCommand;
use wait_owner::AuthoritativeWaitObservation;

#[derive(Default)]
struct SamplingRequestSignalState {
    runtime_semantics: HashMap<ToolName, crate::tools::registry::ToolSemanticCapabilities>,
    outcomes: Vec<SamplingToolOutcome>,
    settled: bool,
    structured_actions: BTreeMap<u64, StructuredActionIdentity>,
    evidence_items: BTreeMap<u64, String>,
    /// Of the commands that were launched, as their own results tell.
    command_checks: BTreeMap<u64, CommandChecks>,
    suppressed_blocked_wait: bool,
    deterministic_continuation_receipts: BTreeSet<String>,
    registered_count: usize,
    wait_call_count: usize,
    process_monitor_ordinals: BTreeSet<u64>,
    dependency_wait_ordinals: BTreeSet<u64>,
    saw_artifact_read: bool,
    cell_output_starved: bool,
    saw_canonical_artifact_requirement: bool,
    saw_mutation: bool,
    saw_coordination: bool,
    direct_wait_agent_count: usize,
    direct_code_mode_exec_count: usize,
    explicit_completion: Option<ExplicitCompletion>,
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
    fn is_check(&self, ordinal: u64) -> bool {
        self.command_checks.get(&ordinal).is_some_and(CommandChecks::has_checks)
    }

    fn saw_check(&self) -> bool {
        self.command_checks.values().any(CommandChecks::has_checks)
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
                || self.is_check(outcome.ordinal)
                || !self.structured_actions.get(&outcome.ordinal).is_some_and(|action| action.class.reads_source())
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
    checks: TurnChecks,
    next_request: AtomicU64,
    /// By process. The owner of the processes never issues an ID twice.
    running_commands: BTreeMap<u64, RunningCommand>,
    /// What an earlier turn left running. The results still arrive here, but this turn does
    /// not wait for them.
    earlier_commands: BTreeMap<u64, RunningCommand>,
    late_commands: LateCommandResults,
    /// Consecutive tool continuations that added no progress kind, plan or
    /// input change, delivered child event or process output.
    no_progress_streak: u32,
    /// Tool continuations without observed progress, including those whose
    /// results the guard cannot classify (which do not advance the streak).
    continuations_without_progress: u32,
    source_actions_since_progress: u32,
    next_assessment_at: u32,
    /// Consecutive exec-only generations with no nested calls. Diagnostic only.
    tool_free_exec_streak: u32,
    /// Consecutive wait-only continuations that returned no new information.
    unproductive_wait_streak: u32,
    wait_advice_issued: bool,
    /// Steps that were blocked when the current instructions arrived, each with its revision then.
    inherited_blocks: BTreeSet<(String, u64)>,
    /// Tool rounds since the plan last changed.
    step_rounds: u32,
    /// Steps that a review notice already named.
    reviewed_steps: BTreeSet<String>,
    /// A delivered guard notice whose next tool continuation has not settled.
    guard_notice_pending: Option<ConvergenceGuardKind>,
    /// Whether that continuation changed as the notice asked, until recorded.
    guard_notice_outcome: Option<(ConvergenceGuardKind, bool)>,
}
