//! Registering workspace evidence from a settled call, with its baseline marker.

use std::sync::Arc;
use std::sync::Mutex;
use std::time::Instant;
use crate::FunctionCallError;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use codex_protocol::models::ResponseInputItem;
use codex_protocol::models::ResponseItem;

use super::ToolCallRuntime;
use super::workspace_gate::acquire_non_cohort_workspace_gate;
use super::workspace_gate::WorkspaceGateGuard;
use crate::tools::context::ToolDispatchState;
use crate::tools::parallel::dispatch_input::SettledDispatchInput;
use crate::tools::parallel::dispatch_task::DispatchTask;
use crate::tools::parallel::workspace_classification::WorkspaceAdmission;
use crate::tools::parallel::workspace_classification::executed_workspace_classification;
use crate::tools::registry::AnyToolResult;

pub(super) fn workspace_evidence_baseline_is_compatible(
    original: &crate::tool_history::WorkspaceCallClassification,
    executed: &crate::tool_history::WorkspaceCallClassification,
) -> bool {
    original == executed
}

/// Records baseline admission without claiming a Git/source snapshot.
/// Presence remains distinct from no baseline for dependency selection.
#[derive(Clone)]
pub(crate) struct WorkspaceEvidenceBaseline;

pub(crate) type WorkspaceEvidenceBaselineSlot =
    Arc<Mutex<Option<(WorkspaceEvidenceBaseline, u64)>>>;

pub(super) struct WorkspaceEvidenceAfterCall<'a> {
    pub(super) response: &'a ResponseInputItem,
    pub(super) captured_current: bool,
    pub(super) baseline: Option<WorkspaceEvidenceBaseline>,
    pub(super) source_dependencies_override:
        Option<std::collections::BTreeSet<crate::tool_history::SourceDependencyV1>>,
    pub(super) classification: &'a crate::tool_history::WorkspaceCallClassification,
    pub(super) workspace_gate_guard: Option<WorkspaceGateGuard>,
}

impl ToolCallRuntime {
    pub(super) async fn register_workspace_evidence_for_response(
        &self,
        mut input: WorkspaceEvidenceAfterCall<'_>,
        mutation_advanced: bool,
    ) {
        if !input.classification.observes_workspace {
            return;
        }
        // Preserve admission ordering without a compatible baseline or after
        // an instrumented mutation.
        if input.workspace_gate_guard.is_none() && (input.baseline.is_none() || mutation_advanced) {
            input.workspace_gate_guard = Some(
                WorkspaceGateGuard::Shared {
                    _guard: acquire_non_cohort_workspace_gate(
                        Arc::clone(&self.parallel_execution).read_owned(),
                        &self.step_context.turn.turn_timing_state,
                        &self.global_gate_holders,
                    ).await,
                }
                .attributed(&self.global_gate_holders, true),
            );
        }
        Self::register_workspace_evidence_after_call(
            &self.session,
            &self.step_context.turn,
            input,
        ).await;
    }

    pub(super) async fn register_workspace_evidence_after_call(
        session: &Session,
        turn: &TurnContext,
        input: WorkspaceEvidenceAfterCall<'_>,
    ) {
        let WorkspaceEvidenceAfterCall {
            response,
            captured_current,
            baseline,
            source_dependencies_override,
            classification,
            workspace_gate_guard,
        } = input;
        if !classification.observes_workspace {
            return;
        }
        // With a compatible admission baseline only the projected dependencies
        // are authoritative. An explicit empty set remains unknown, not a fallback.
        let source_dependencies = source_dependencies_override.unwrap_or_else(|| {
            baseline.map_or_else(|| classification.source_dependencies.clone(), |_| Default::default())
        });
        let workspace_gate_guard =
            workspace_gate_guard.map(WorkspaceGateGuard::downgrade_for_observation);
        // Record only already-acquired, scoped source output. Do not revive
        // command freshness tracking or perform another source read.
        if source_dependencies.is_empty() {
            return;
        }
        let response = session.prepare_workspace_evidence_item(
            &ResponseItem::from(response.clone()),
            turn.model_info.truncation_policy.into(),
        ).await;
        if let Some(observation) = crate::tool_history::WorkspaceEvidenceObservation::from_response_item_with_freshness(
            None, &response, source_dependencies, captured_current,
        ) {
            session.register_workspace_evidence(
                observation.with_source_scope_complete(classification.source_scope_complete),
                workspace_gate_guard,
            ).await;
        }
    }
}

impl DispatchTask {
    /// A nested call registers here. A direct call hands its lease to the outer
    /// response owner. The caller's guard is emptied at the point of release.
    pub(super) async fn settle_workspace_evidence(
        &self,
        input: &SettledDispatchInput,
        result: &mut Result<AnyToolResult, FunctionCallError>,
        evidence_revision_before: Option<WorkspaceEvidenceBaseline>,
        passive_poll: bool,
        gate_guard: &mut Option<WorkspaceGateGuard>,
        history_gate_slot: Option<Arc<Mutex<Option<WorkspaceGateGuard>>>>,
    ) -> Result<(), FunctionCallError> {
        let Self { runtime: ToolCallRuntime { session, step_context, .. }, timing, model_issued, .. } = self;
        let turn = &step_context.turn;
        let SettledDispatchInput {
            evidence_call,
            admission_tool_name,
            workspace_admission_classification,
            ..
        } = input;
        // Direct responses register in the outer owner. Both paths project
        // dependencies only from the final, possibly rewritten invocation.
        let workspace_call_classification =
            (!model_issued).then_some(workspace_admission_classification);
        let evidence_classification = match workspace_call_classification {
            Some(classification) => Some(
                executed_workspace_classification(
                    classification,
                    admission_tool_name.name.as_str(),
                    result
                        .as_ref()
                        .ok()
                        .map(|result| &result.payload)
                        .filter(|payload| *payload != &evidence_call.payload),
                    step_context,
                )
                .await?,
            ),
            None => None,
        };
        if let (Some(classification), Ok(result)) =
            (evidence_classification.as_ref(), result.as_mut())
        {
            result.source_dependencies = classification.observes_workspace.then(|| {
                result
                    .projected_source_dependencies()
                    .cloned()
                    .unwrap_or_else(|| classification.source_dependencies.clone())
            });
        }
        let source_dependencies_override = result
            .as_ref()
            .ok()
            .and_then(|result| result.projected_source_dependencies().cloned());
        let captured_current = result.as_ref().is_ok_and(|result| !result.workspace_source_invalidated);
        let evidence_revision_before = evidence_revision_before.filter(|_| {
            workspace_call_classification
                .zip(evidence_classification.as_ref())
                .is_some_and(|(original, executed)| {
                    workspace_evidence_baseline_is_compatible(original, executed)
                })
        });
        if self.dispatch_state.handler_started()
            && let Some(classification) = evidence_classification
                .as_ref()
                .filter(|classification| classification.observes_workspace)
        {
            // Direct calls register in their outer response owner, and
            // non-workspace calls have no evidence consumer at all.
            let evidence_response = match result.as_ref() {
                Ok(result) => Some(result.response()),
                Err(FunctionCallError::Fatal(_)) => None,
                Err(err) => Some(ToolCallRuntime::failure_response_for_message(
                    evidence_call,
                    err.to_string(),
                )),
            };
            let Some(response) = evidence_response.as_ref() else {
                drop(gate_guard.take());
                return Ok(());
            };
            let evidence_capture_started = Instant::now();
            if !passive_poll {
                ToolCallRuntime::register_workspace_evidence_after_call(
                    session.as_ref(),
                    turn.as_ref(),
                    WorkspaceEvidenceAfterCall {
                        response,
                        captured_current,
                        baseline: evidence_revision_before,
                        source_dependencies_override,
                        classification,
                        workspace_gate_guard: gate_guard.take(),
                    },
                )
                .await;
            }
            timing.record_workspace_evidence_after(evidence_capture_started.elapsed());
        } else {
            if let Some(slot) = history_gate_slot {
                *slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = gate_guard.take();
            } else {
                drop(gate_guard.take());
            }
        }
        Ok(())
    }
}

pub(super) type DirectWorkspaceClassifications = Arc<Mutex<Option<(
    crate::tool_history::WorkspaceCallClassification,
    Option<crate::tool_history::WorkspaceCallClassification>,
)>>>;

#[derive(Default)]
pub(super) struct ToolCallWorkspaceEvidenceContext {
    pub(super) workspace_admission_hint: Option<WorkspaceAdmission>,
    pub(super) direct_workspace_classifications: Option<DirectWorkspaceClassifications>,
    pub(super) baseline_slot: Option<WorkspaceEvidenceBaselineSlot>,
    pub(super) history_gate_slot: Option<Arc<Mutex<Option<WorkspaceGateGuard>>>>,
    pub(super) admitted_revision: Option<Arc<Mutex<Option<u64>>>>,
    pub(super) dispatch_state: Option<Arc<ToolDispatchState>>,
}
