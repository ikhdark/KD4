//! Registering workspace evidence from a settled call, with its baseline marker.

use std::sync::Arc;
use std::sync::Mutex;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use codex_protocol::models::ResponseInputItem;
use codex_protocol::models::ResponseItem;

use super::ToolCallRuntime;
use super::workspace_gate::acquire_non_cohort_workspace_gate;
use super::workspace_gate::WorkspaceGateGuard;
use crate::tools::context::ToolDispatchState;
use crate::tools::parallel::workspace_classification::WorkspaceAdmission;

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

type DirectWorkspaceClassifications = Arc<Mutex<Option<(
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
