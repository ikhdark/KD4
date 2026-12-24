use std::collections::BTreeSet;

use codex_protocol::protocol::TurnTimingProgressKind;
use serde::Serialize;
use serde_json::Value;

use super::AuthoritativeWaitResolution;
use super::ContinuationDisposition;
use super::SamplingRequestAnalysis;
use super::SamplingRequestBaselines;
use super::SamplingRequestSettledState;
use super::SamplingRequestSignalCollector;
use super::SamplingToolOutcomeKind;
use super::StructuredActionClass;
use super::TurnExecutionControl;
use super::tool_outcomes::CoverageSource;
use super::value_evidence_identity;

mod repeated_cycle;

// Cross-continuation convergence guard. These are triggers for one internal
// progress assessment or advisory, never a stop, cap or tool restriction:
// continued real progress always re-arms them.
/// Consecutive tool continuations without progress before the first assessment.
pub(super) const NO_PROGRESS_ASSESSMENT_THRESHOLD: u32 = 4;
/// Further no-progress continuations before a repeated assessment.
const NO_PROGRESS_ASSESSMENT_REARM: u32 = 8;
/// Source reads/searches since the last progress that also prompt an assessment
/// once at least two continuations made no progress.
const SOURCE_ACTIONS_WITHOUT_PROGRESS_BUDGET: u32 = 24;
/// Consecutive single reads of already delivered evidence before advice.
/// A productive batch re-arms it; new input is handled by accepted_context_input.
const SERIAL_SINGLE_ACTION_THRESHOLD: u32 = 3;
/// Consecutive wait-only continuations without new information before wait advice.
const UNPRODUCTIVE_WAIT_THRESHOLD: u32 = 2;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ConvergenceGuardKind {
    ProgressAssessment,
    BatchingAdvice,
    WaitAdvice,
}

impl ConvergenceGuardKind {
    /// The steering kind this notice is recorded under.
    pub(crate) fn steering_kind(self) -> &'static str {
        match self {
            Self::ProgressAssessment => "progress_assessment",
            Self::BatchingAdvice => "batching_advice",
            Self::WaitAdvice => "wait_advice",
        }
    }
}

/// What one settled continuation contributed, derived from existing signals.
#[derive(Clone, Copy, Debug, Default)]
struct ContinuationProgressObservation {
    progressed: bool,
    calls: usize,
    source_actions: usize,
    wait_only: bool,
    /// Only confirmed quiet process polls qualify for process-specific advice.
    quiet_process_wait: bool,
    /// A dependency wait or a result whose semantics the guard cannot classify.
    unclassified: bool,
    observation_only: bool,
    new_failure: bool,
    covered_source_read: bool,
}

enum SourceDelivery {
    Novel,
    Covered,
    Empty,
}

#[derive(Clone, Default, Eq, PartialEq, Serialize)]
pub(super) struct DeliveredSourceCoverage {
    #[serde(serialize_with = "serialize_coverage_ranges")]
    ranges: std::collections::BTreeMap<u64, u64>,
    query_proofs: BTreeSet<String>,
    #[serde(skip)]
    generation: u64,
}

fn serialize_coverage_ranges<S: serde::Serializer>(
    ranges: &std::collections::BTreeMap<u64, u64>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.collect_seq(ranges.iter())
}

impl DeliveredSourceCoverage {
    fn insert_range(&mut self, mut start: u64, mut end: u64) -> bool {
        if let Some((&previous_start, &previous_end)) = self.ranges.range(..=start).next_back()
            && start <= previous_end
        {
            if end <= previous_end {
                return false;
            }
            self.ranges.remove(&previous_start);
            start = previous_start;
        }
        while let Some((&next_start, &next_end)) = self.ranges.range(start..).next()
            && next_start <= end
        {
            end = end.max(next_end);
            self.ranges.remove(&next_start);
        }
        self.ranges.insert(start, end);
        true
    }

    fn merge(&mut self, other: &Self) -> bool {
        let mut novel = false;
        for (&start, &end) in &other.ranges {
            novel |= self.insert_range(start, end);
        }
        for proof in &other.query_proofs {
            if !self.query_proofs.contains(proof) {
                self.query_proofs.insert(proof.clone());
                novel = true;
            }
        }
        if novel {
            self.generation = self.generation.saturating_add(1);
        }
        novel
    }
}

#[derive(Debug, Default, Eq, PartialEq)]
pub(crate) struct SamplingConvergenceDecision {
    pub(crate) continuation: ContinuationDisposition,
    pub(crate) directive: Option<String>,
    pub(crate) proven_loop_activated: bool,
    pub(crate) authoritative_wait: Option<AuthoritativeWaitResolution>,
    /// Set when the directive comes from the cross-continuation progress guard.
    pub(crate) guard: Option<ConvergenceGuardKind>,
}

impl TurnExecutionControl {
    /// Classify novelty for generation telemetry and convergence evidence.
    /// New call IDs, replayed results, and repeated validation/failure evidence
    /// must not be reported as progress just because an observation occurred.
    pub(crate) fn observe_progress(
        &mut self,
        baselines: &SamplingRequestBaselines,
        signals: &SamplingRequestSignalCollector,
        settled: &SamplingRequestSettledState,
        rework_only: bool,
    ) -> (Vec<TurnTimingProgressKind>, bool) {
        let state = signals
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut process_progress = state.observed_successful_process_monitor();
        let wait_calls_only = state.is_wait_only();
        let mut progress = Vec::new();
        if baselines.has_patch_effect(settled) {
            progress.push(TurnTimingProgressKind::WorkspaceMutation);
        }
        let calls = state.effective_call_count();
        let tool_free_exec = calls == 0 && state.direct_code_mode_exec_count != 0;
        let mut visible_projection = false;
        let mut covered_source_read = false;
        let wrappers = state.wrapper_ordinals();
        let nested_views = state.nested_source_views();
        for outcome in &state.outcomes {

            if outcome.failure_diagnosis_reused
                || wrappers.contains(&outcome.ordinal)
                || outcome.kind == SamplingToolOutcomeKind::Skipped
            {
                continue;
            }
            if outcome.kind == SamplingToolOutcomeKind::Yielded {
                // A yielded observation is not a completed source result.
                continue;
            }
            // An empty successful projection has status but no source. Do not
            // fingerprint the script itself as progress or reset the assessment.
            if tool_free_exec
                && outcome.kind == SamplingToolOutcomeKind::Success
                && let Some(items) = outcome.source_evidence.as_ref()
                    .and_then(|evidence| evidence["content_items"].as_array())
            {
                if !super::has_visible_projection(items) {
                    continue;
                }
                visible_projection = true;
            }
            // Reordering a group or changing its pending siblings isn't progress.
            for identity in &outcome.settled_process_wait {
                if self.budget_progress_evidence.insert(format!("process_wait:{identity}")) {
                    process_progress = true;
                    self.evidence_fingerprint.take();
                }
            }
            if let Some(view) = nested_views.get(&outcome.ordinal) {
                // A display proves only the visible observation, not that the
                // acquired file ranges were delivered through this wrapper.
                if let Some(view) = view {
                    if self.budget_progress_evidence.insert(format!("source_view:{view}")) {
                        progress.push(TurnTimingProgressKind::NewSourceEvidence);
                        self.evidence_fingerprint.take();
                    } else {
                        covered_source_read = true;
                    }
                }
                continue;
            }
            if let Some(delivery) = outcome.source_evidence.as_ref().and_then(|evidence| {
                self.observe_delivered_coverage(
                    evidence,
                    outcome.source_artifact_id.as_deref(),
                    outcome.validation_mutation_revision.unwrap_or(baselines.mutation_revision),
                )
            }) {
                match delivery {
                    SourceDelivery::Novel => progress.push(TurnTimingProgressKind::NewSourceEvidence),
                    SourceDelivery::Covered => {
                        covered_source_read |= outcome.kind == SamplingToolOutcomeKind::Success;
                    }
                    SourceDelivery::Empty => {}
                }
                if !outcome.is_failure_evidence() {
                    continue;
                }
            }
            if outcome.is_failure_evidence() && outcome.failure_repeats_unchanged_attempt {
                // An equivalent call against unchanged state, not new failure
                // information, even though its instance identity is new.
                continue;
            }
            let evidence = if outcome.is_failure_evidence() {
                outcome.failure_fingerprint.clone()
            } else {
                outcome
                    .source_evidence
                    .as_ref()
                    .and_then(value_evidence_identity)
                    .or_else(|| {
                        state
                            .validation_ordinals
                            .contains(&outcome.ordinal)
                            .then(|| state.evidence_items.get(&outcome.ordinal).cloned())
                            .flatten()
                    })
            };
            if let Some(evidence) = evidence {
                // Producer-scoped coverage is independent of execution/presentation.
                // Unscoped legacy evidence remains bound to its semantic action:
                // a command marker alone cannot establish common provenance.
                let evidence = if outcome.is_failure_evidence() {
                    format!("failure:{evidence}")
                } else if !outcome.source_evidence.as_ref().is_some_and(|evidence| {
                    evidence.get("source").is_some()
                        && evidence.get("scope").is_some()
                        && evidence.get("identity").is_some()
                }) {
                    format!(
                        "source:{}:{evidence}",
                        state
                            .structured_actions
                            .get(&outcome.ordinal)
                            .map(|action| action.evidence_identity.as_str())
                            .unwrap_or_default()
                    )
                } else {
                    format!("content:{evidence}")
                };
                if self.budget_progress_evidence.insert(evidence) {
                    self.evidence_fingerprint.take();
                    if state.validation_ordinals.contains(&outcome.ordinal) {
                        progress.push(TurnTimingProgressKind::ValidationResult);
                    }
                    if outcome.is_failure_evidence() {
                        progress.push(TurnTimingProgressKind::FailureObservation);
                    } else if !state.validation_ordinals.contains(&outcome.ordinal) {
                        progress.push(TurnTimingProgressKind::NewSourceEvidence);
                    }
                }
            }
        }
        progress.sort_by_key(|kind| *kind as u8);
        progress.dedup();

        // Delivered child progress changes the evidence identity without claiming
        // that this coordinating thread acquired new source evidence itself.
        let mut agent_delivery_progress = false;
        for event in &state.agent_deliveries {
            agent_delivery_progress |= self.delivered_agent_events.insert(event.clone());
        }
        // A new persisted decision changes the available evidence, not the
        // plan, failure ledger or user-message revision. Never count a call ID.
        let mut decision_progress = false;
        for id in &state.accepted_decisions {
            decision_progress |= self.budget_progress_evidence.insert(format!("decision:{id}"));
        }
        if agent_delivery_progress || decision_progress {
            self.evidence_fingerprint.take();
        }

        // Cross-continuation accounting reuses the classification above plus
        // existing revisions; it neither hashes content nor builds a task graph.
        let source_actions = state
            .structured_actions
            .values()
            .filter(|action| {
                matches!(
                    action.class,
                    StructuredActionClass::BroadSource | StructuredActionClass::PreciseSource
                )
            })
            .count();
        let new_failure = state.outcomes.iter().any(|outcome| {
            outcome.is_failure_evidence()
                && !outcome.failure_diagnosis_reused
                && !outcome.failure_repeats_unchanged_attempt
        });
        let unwrapped = || {
            state
                .outcomes
                .iter()
                .filter(|outcome| !wrappers.contains(&outcome.ordinal))
        };
        // Keep wait telemetry, but don't exempt settled observations or
        // failures from the continuation budget.
        let wait_only = wait_calls_only && unwrapped().all(|outcome| {
            outcome.settled_process_wait.is_empty()
                && !outcome.is_failure_evidence()
                && (!state.dependency_wait_ordinals.contains(&outcome.ordinal)
                    || (!outcome.owner_wait_terminal && matches!(
                        outcome.kind, SamplingToolOutcomeKind::Success | SamplingToolOutcomeKind::Yielded
                    )))
        });
        let quiet_process_wait = wait_only
            && !process_progress
            && unwrapped().count() == calls
            && unwrapped().all(|outcome| {
                state.process_monitor_ordinals.contains(&outcome.ordinal)
                    && outcome.kind == SamplingToolOutcomeKind::Yielded
            });
        // As for the repeated-cycle owner, unknown semantics can neither prove
        // a repeat nor erase earlier observations, and a dependency wait is
        // not a no-progress attempt while its owner has not advanced. A wait
        // on an owner already terminal (new deliveries are progress above)
        // and a background process launch are known, classified results.
        let unclassified = nested_views.values().any(Option::is_none) || unwrapped().any(|outcome| {
            matches!(
                outcome.kind,
                SamplingToolOutcomeKind::Success
                    | SamplingToolOutcomeKind::Yielded
                    | SamplingToolOutcomeKind::Unknown
            ) && outcome.background_process_id.is_none()
                && if state.dependency_wait_ordinals.contains(&outcome.ordinal) {
                    !outcome.owner_wait_terminal
                } else {
                    outcome.source_evidence.is_none()
                        && outcome.plan.is_none()
                        && !state.validation_ordinals.contains(&outcome.ordinal)
                        && !state.process_monitor_ordinals.contains(&outcome.ordinal)
                }
        });
        // Local projections can deliver new observations without a nested
        // action. Require a single successful cell with actual visible output;
        // a cell invocation alone is not evidence of either progress or churn.
        let local_observation = visible_projection
            && state.direct_code_mode_exec_count == 1
            && progress.contains(&TurnTimingProgressKind::NewSourceEvidence);
        // A command can mutate without registering a structured edit.
        // Settling a process wait is progress, not an independent observation to batch.
        let observation_only = !wait_calls_only
            && !state.saw_mutation
            && !state.saw_coordination
            && settled.attributed_mutation_revision == baselines.attributed_mutation_revision
            && settled.command_mutation_intent_revision == baselines.command_mutation_intent_revision
            && (calls != 0 || local_observation);
        drop(state);
        if tool_free_exec {
            if !local_observation {
                self.serial_single_action_streak = 0;
            }
            self.tool_free_exec_streak = self.tool_free_exec_streak.saturating_add(1);
            if self.tool_free_exec_streak >= 3 {
                tracing::info!(
                    target: "codex_core::repeated_loop",
                    tool_free_exec_streak = self.tool_free_exec_streak,
                    "consecutive exec-only generations without nested calls"
                );
            }
        } else {
            self.tool_free_exec_streak = 0;
        }
        let independent_progress = agent_delivery_progress
            || decision_progress
            || process_progress
            || self.plan.as_ref().map(|plan| plan.progress_revision.as_str())
                != baselines.plan_progress_revision.as_deref()
            || self.input_revision != baselines.input_revision
            || settled.tool_exposure_revision != baselines.tool_exposure_revision;
        let progressed = independent_progress || !progress.is_empty();
        // Keep actual mutation telemetry and repeat-cycle authority intact.
        // Only the soft assessment discounts an uncorroborated repeat.
        let repeat_without_evidence = rework_only
            && !independent_progress
            && !new_failure
            && progress.as_slice() == [TurnTimingProgressKind::WorkspaceMutation]
            && settled.command_mutation_intent_revision == baselines.command_mutation_intent_revision;
        self.record_continuation_progress(ContinuationProgressObservation {
            progressed: progressed && !repeat_without_evidence,
            calls,
            source_actions,
            wait_only,
            quiet_process_wait,
            unclassified,
            observation_only,
            new_failure,
            covered_source_read,
        });
        (progress, progressed)
    }

    /// Updates the cross-continuation streaks. Real progress re-arms the
    /// assessment; a tool-free continuation is a protocol signal, not a cycle.
    fn record_continuation_progress(&mut self, observation: ContinuationProgressObservation) {
        if observation.calls == 0 && !observation.progressed {
            return;
        }
        // A local projection can answer a pending notice, but its call count
        // alone cannot show that the model repeated a read.
        if (observation.calls != 0
            || (observation.observation_only
                && self.guard_notice_pending == Some(ConvergenceGuardKind::BatchingAdvice)))
            && let Some(kind) = self.guard_notice_pending.take()
        {
            let changed = match kind {
                ConvergenceGuardKind::ProgressAssessment => observation.progressed,
                ConvergenceGuardKind::BatchingAdvice => observation.calls > 1,
                ConvergenceGuardKind::WaitAdvice => !observation.quiet_process_wait,
            };
            self.guard_notice_outcome = Some((kind, changed));
        }
        if observation.progressed {
            self.reset_assessment(NO_PROGRESS_ASSESSMENT_THRESHOLD);
            self.unproductive_wait_streak = 0;
        } else if observation.wait_only {
            self.unproductive_wait_streak = if observation.quiet_process_wait {
                self.unproductive_wait_streak.saturating_add(1)
            } else {
                0
            };
        } else {
            self.unproductive_wait_streak = 0;
            // An unclassified result is neither a repeat nor progress: it does
            // not advance the streak, but its classified siblings' source
            // actions and the continuation itself still count, so a mixed loop
            // reaches the source budget or the longer bound below.
            if !observation.unclassified {
                self.no_progress_streak = self.no_progress_streak.saturating_add(1);
            }
            self.continuations_without_progress =
                self.continuations_without_progress.saturating_add(1);
            self.source_actions_since_progress = self.source_actions_since_progress.saturating_add(
                u32::try_from(observation.source_actions).unwrap_or(u32::MAX),
            );
        }
        // Novel reads can depend on one another. Only count a proven reread,
        // without changing progress accounting or the assessment above.
        let eligible = observation.observation_only
            && !observation.wait_only
            && !observation.new_failure;
        if eligible && observation.progressed && observation.calls > 1 {
            self.serial_single_action_streak = 0;
            self.batching_advice_issued = false;
        } else if eligible
            && !observation.progressed
            && observation.calls == 1
            && observation.source_actions == 1
            && observation.covered_source_read
        {
            self.serial_single_action_streak = self.serial_single_action_streak.saturating_add(1);
        } else {
            self.serial_single_action_streak = 0;
        }
    }

    /// A guard notice reached the model; its effect is read off the next tool
    /// continuation. A later notice replaces one the model never acted on.
    pub(crate) fn guard_notice_delivered(&mut self, kind: ConvergenceGuardKind) {
        self.guard_notice_pending = Some(kind);
    }

    /// The observed effect of the latest delivered guard notice, taken once.
    pub(crate) fn take_guard_notice_outcome(&mut self) -> Option<(ConvergenceGuardKind, bool)> {
        self.guard_notice_outcome.take()
    }

    /// Count from the last assessment or real progress. Carrying an old
    /// continuation count forward could re-trigger after one large batch,
    /// or delay the classified threshold by every earlier unknown result.
    pub(super) fn reset_assessment(&mut self, threshold: u32) {
        self.no_progress_streak = 0;
        self.continuations_without_progress = 0;
        self.source_actions_since_progress = 0;
        self.next_assessment_at = threshold;
    }

    /// At most one internal notice per continuation, only when one is due.
    fn take_guard_directive(&mut self) -> Option<(ConvergenceGuardKind, String)> {
        if !self.wait_advice_issued && self.unproductive_wait_streak >= UNPRODUCTIVE_WAIT_THRESHOLD {
            self.wait_advice_issued = true;
            return Some((
                ConvergenceGuardKind::WaitAdvice,
                format!(
                    "Wait advice: the last {} continuations only polled a running process and received no new output or state change. Keep the same owner. In Code Mode use await_command for terminal collection, not to return on new output. For the next output or exit use manage_process/interact with empty chars and wait_for_output:true when available; otherwise use a longer owner wait. Act sooner only if independent work remains.",
                    self.unproductive_wait_streak
                ),
            ));
        }
        let budget_reached = self.continuations_without_progress >= 2
            && self.source_actions_since_progress >= SOURCE_ACTIONS_WITHOUT_PROGRESS_BUDGET;
        // Unclassified continuations do not advance the streak; they still
        // bound the assessment, one re-arm interval later than classified ones.
        let unclassified_bound_reached = self.continuations_without_progress
            >= self.next_assessment_at.saturating_add(NO_PROGRESS_ASSESSMENT_REARM);
        if self.no_progress_streak >= self.next_assessment_at
            || budget_reached
            || unclassified_bound_reached
        {
            let since_assessment = self.continuations_without_progress;
            let sources = self.source_actions_since_progress;
            self.reset_assessment(NO_PROGRESS_ASSESSMENT_REARM);
            return Some((
                ConvergenceGuardKind::ProgressAssessment,
                format!(
                    "Progress assessment: no new source evidence, independent workspace progress, validation result, failure, process output or plan change was confirmed across {since_assessment} counted tool continuations ({sources} source reads or searches). Unclassified results may still be useful. Do not repeat equivalent observations or widen the search. From the evidence already retained, take the next decisive step: edit, validate or finish; batch every remaining read or check whose target is already known into one response; or name the exact unresolved dependency and the observation that would resolve it. This is an internal checkpoint, not a limit: genuinely new evidence or a changed strategy may continue."
                ),
            ));
        }
        if !self.batching_advice_issued
            && self.serial_single_action_streak >= SERIAL_SINGLE_ACTION_THRESHOLD
        {
            self.batching_advice_issued = true;
            return Some((
                ConvergenceGuardKind::BatchingAdvice,
                format!(
                    concat!(
                        "Batching advice: the last {} single reads returned previously delivered evidence. ",
                        "Reuse retained views (show_source on stored rows) where current. ",
                        "Group independent reads of sibling branches, callers and consumers with known targets ",
                        "in one response (one cell) when results fit. Finish the investigation before editing. ",
                        "Keep dependent steps separate and serialize work sharing a build target.",
                    ),
                    self.serial_single_action_streak
                ),
            ));
        }
        None
    }

    /// Native file snapshots and their retained artifacts share delivered bytes,
    /// not freshness. A new source hash or path always starts independent coverage.
    fn observe_delivered_coverage(
        &mut self,
        evidence: &Value,
        artifact_id: Option<&str>,
        _mutation_revision: u64,
    ) -> Option<SourceDelivery> {
        let source = CoverageSource::from_evidence(evidence)?;
        let identity = evidence.get("identity")?;
        let sha256 = identity["sha256"].as_str()?;
        let scope = evidence.get("scope")?;
        let ranges = identity["ranges"]
            .as_array()?
            .iter()
            .map(|range| {
                let range = range.as_array()?;
                if range.len() != 2 {
                    return None;
                }
                let start = range[0].as_u64()?;
                let end = range[1].as_u64()?;
                (start <= end).then_some((start, end))
            })
            .collect::<Option<Vec<_>>>()?;
        let values = identity["values"].as_array()?;
        let key = value_evidence_identity(&serde_json::json!([source.as_str(), scope, sha256]))?;
        let mut delivered = DeliveredSourceCoverage {
            query_proofs: values.iter().filter_map(value_evidence_identity).collect(),
            ..DeliveredSourceCoverage::default()
        };
        for (start, end) in ranges {
            delivered.insert_range(start, end);
        }
        let previous = self.delivered_coverage.remove(&key);
        let mut current_changed = previous.is_none();
        let mut current = previous.unwrap_or_default();
        let before_generation = current.generation;
        let mut fingerprint_changed = false;
        if source == CoverageSource::Artifact
            && let Some(sources) = self.artifact_source_coverage.get_mut(&key)
        {
            for (source, imported) in sources {
                if let Some(coverage) = self.delivered_coverage.get_mut(source) {
                    // Import changes by other readers, but never rescan unchanged
                    // history merely because another recovery page arrived.
                    if *imported != coverage.generation || *imported == u64::MAX {
                        current_changed |= current.merge(coverage);
                    }
                    // Exact retained bytes update coverage, not source freshness.
                    fingerprint_changed |= coverage.merge(&delivered);
                    *imported = coverage.generation;
                }
            }
        }
        let novel = current.merge(&delivered);
        current_changed |= novel;
        fingerprint_changed |= current_changed && !self.artifact_source_coverage.contains_key(&key);
        if source == CoverageSource::ReadFile
            && let Some(id) = artifact_id
        {
            let artifact_key =
                value_evidence_identity(&serde_json::json!([CoverageSource::Artifact.as_str(), id, sha256]))?;
            // An existing standalone artifact ceases to be fingerprinted when
            // it becomes an alias for the first time.
            fingerprint_changed |= self.delivered_coverage.contains_key(&artifact_key)
                && !self.artifact_source_coverage.contains_key(&artifact_key);
            let imports = self.artifact_source_coverage.entry(artifact_key.clone()).or_default();
            let artifact = self.delivered_coverage.entry(artifact_key).or_default();
            if imports.get(&key) == Some(&before_generation) && before_generation < u64::MAX {
                artifact.merge(&delivered);
            } else {
                artifact.merge(&current);
            }
            imports.insert(key.clone(), current.generation);
        }
        // Coverage fingerprints deliberately exclude alias-only observations and import generations.
        if fingerprint_changed {
            self.evidence_fingerprint.take();
        }
        self.delivered_coverage.insert(key, current);
        Some(if novel {
            SourceDelivery::Novel
        } else if delivered.ranges.is_empty() && delivered.query_proofs.is_empty() {
            SourceDelivery::Empty
        } else {
            SourceDelivery::Covered
        })
    }

    /// Repeated-cycle and owner decisions keep precedence. Otherwise a due
    /// progress-guard notice asks the next generation for a decision; it never
    /// suppresses the continuation, restricts tools or ends the turn.
    pub(crate) fn evaluate_convergence_with_analysis(
        &mut self,
        baselines: &SamplingRequestBaselines,
        analysis: &SamplingRequestAnalysis<'_>,
        settled: &SamplingRequestSettledState,
    ) -> SamplingConvergenceDecision {
        let mut decision = self.evaluate_repeated_cycle_with_analysis(baselines, analysis, settled);
        if decision.directive.is_some() {
            if decision.proven_loop_activated {
                // The repeated-cycle notice is this epoch's assessment.
                self.reset_assessment(NO_PROGRESS_ASSESSMENT_REARM);
            }
            return decision;
        }
        // Owner-held validation and authoritative waits are not churn.
        if !self.pending_validation_processes.is_empty()
            || decision.continuation != ContinuationDisposition::ModelRequired
            || decision.authoritative_wait.is_some()
        {
            return decision;
        }
        if let Some((kind, text)) = self.take_guard_directive() {
            decision.directive = Some(text);
            decision.guard = Some(kind);
        }
        decision
    }

    pub(super) fn reset_convergence(&mut self) {
        self.recent_cycles.clear();
        self.last_state_revision = None;
        self.directive_issued = false;
        self.issued_directives.clear();
    }
}
