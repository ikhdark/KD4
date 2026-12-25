//! Classifying what a settled request contributed and giving repeated-cycle decisions precedence over advice.

use codex_protocol::protocol::TurnTimingProgressKind;

use super::AuthoritativeWaitResolution;
use super::ContinuationDisposition;
use super::SamplingRequestAnalysis;
use super::SamplingRequestBaselines;
use super::SamplingRequestSettledState;
use super::SamplingRequestSignalCollector;
use super::SamplingToolOutcomeKind;
use super::StructuredActionClass;
use super::TurnExecutionControl;
use super::value_evidence_identity;
pub(crate) use progress_guard::ConvergenceGuardKind;
pub(super) use progress_guard::NO_PROGRESS_ASSESSMENT_THRESHOLD;
pub(super) use source_coverage::DeliveredSourceCoverage;
use progress_guard::ContinuationProgressObservation;
use progress_guard::NO_PROGRESS_ASSESSMENT_REARM;
use source_coverage::SourceDelivery;

mod progress_guard;
mod repeated_cycle;
mod source_coverage;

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
