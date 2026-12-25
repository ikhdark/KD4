//! Owns the workspace evidence of a direct call, from its dispatch slots to its registration.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Instant;

use codex_protocol::error::CodexErr;
use codex_protocol::models::ResponseInputItem;

use crate::tool_history::SourceDependencyV1;
use crate::tool_history::WorkspaceCallClassification;
use crate::tools::context::SharedTurnDiffTracker;
use crate::tools::context::ToolDispatchState;
use crate::tools::context::ToolPayload;
use crate::tools::parallel::direct_settlement::ReturnedDirectCall;
use crate::tools::parallel::workspace_classification::WorkspaceAdmission;
use crate::tools::parallel::workspace_classification::executed_workspace_classification;
use crate::tools::parallel::workspace_evidence::DirectWorkspaceClassifications;
use crate::tools::parallel::workspace_evidence::ToolCallWorkspaceEvidenceContext;
use crate::tools::parallel::workspace_evidence::WorkspaceEvidenceAfterCall;
use crate::tools::parallel::workspace_evidence::WorkspaceEvidenceBaseline;
use crate::tools::parallel::workspace_evidence::WorkspaceEvidenceBaselineSlot;
use crate::tools::parallel::workspace_evidence::workspace_evidence_baseline_is_compatible;
use crate::tools::parallel::workspace_gate::WorkspaceGateGuard;

/// Where the dispatch leaves what the outer response path registers.
pub(super) struct DirectEvidenceSlots {
    workspace_evidence_baseline_slot: Option<WorkspaceEvidenceBaselineSlot>,
    history_gate_slot: Option<Arc<Mutex<Option<WorkspaceGateGuard>>>>,
    direct_workspace_classifications: Option<DirectWorkspaceClassifications>,
}

impl DirectEvidenceSlots {
    pub(super) fn open(
        observes_workspace: bool,
        pre_tool_use_hook_may_run: bool,
        passive_poll: bool,
        command_dependencies_at_dispatch: bool,
    ) -> Self {
        // The dispatch lane fills this slot only after it owns the
        // repository lease. The outer direct-call path then retains
        // evidence registration without observing a pre-admission state.
        let workspace_evidence_baseline_slot = (observes_workspace || pre_tool_use_hook_may_run).then(|| {
            Arc::new(Mutex::new(None))
        });
        let history_gate_slot = (observes_workspace && !passive_poll)
            .then(|| Arc::new(Mutex::new(None)));
        let direct_workspace_classifications =
            command_dependencies_at_dispatch.then(|| Arc::new(Mutex::new(None)));
        Self {
            workspace_evidence_baseline_slot,
            history_gate_slot,
            direct_workspace_classifications,
        }
    }

    pub(super) fn context(
        &self,
        workspace_admission_hint: WorkspaceAdmission,
        dispatch_state: &Arc<ToolDispatchState>,
    ) -> ToolCallWorkspaceEvidenceContext {
        ToolCallWorkspaceEvidenceContext {
            workspace_admission_hint: Some(workspace_admission_hint),
            direct_workspace_classifications: self.direct_workspace_classifications.clone(),
            baseline_slot: self.workspace_evidence_baseline_slot.clone(),
            history_gate_slot: self.history_gate_slot.clone(),
            admitted_revision: None,
            dispatch_state: Some(Arc::clone(dispatch_state)),
        }
    }

    pub(super) fn collect(self, workspace_call_classification: WorkspaceCallClassification) -> DirectEvidence {
        let observes_workspace = workspace_call_classification.observes_workspace;
        let (workspace_call_classification, rewritten_classification) =
            self.direct_workspace_classifications
                .and_then(|slot| {
                    slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take()
                })
                .unwrap_or((workspace_call_classification, None));
        let history_gate = self.history_gate_slot.and_then(|slot| {
            slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take()
        });
        let captured_workspace_baseline = self.workspace_evidence_baseline_slot.and_then(|slot| {
            let mut slot = slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            slot.take()
        });
        let (workspace_revision_before, mutation_revision_before) =
            captured_workspace_baseline.unzip();
        DirectEvidence {
            observes_workspace,
            workspace_call_classification,
            rewritten_classification,
            history_gate,
            workspace_revision_before,
            mutation_revision_before,
            mutation_advanced: false,
        }
    }
}

/// What the dispatch left behind. The lease ends with this value, or when it is registered.
pub(super) struct DirectEvidence {
    /// As classified before the dispatch, which may have classified the call again.
    observes_workspace: bool,
    workspace_call_classification: WorkspaceCallClassification,
    rewritten_classification: Option<WorkspaceCallClassification>,
    history_gate: Option<WorkspaceGateGuard>,
    workspace_revision_before: Option<WorkspaceEvidenceBaseline>,
    pub(super) mutation_revision_before: Option<u64>,
    mutation_advanced: bool,
}

impl DirectEvidence {
    pub(super) async fn observe_mutation(&mut self, mutation_tracker: &SharedTurnDiffTracker, fatal: bool) {
        self.mutation_advanced = match (fatal, self.mutation_revision_before) {
            (true, _) | (_, None) => false,
            (false, Some(before)) => crate::tools::tool_dispatch_trace::observe_resource_wait(
                "resource:diff_tracker",
                mutation_tracker.lock(),
            ).await.current_mutation_revision() > before,
        };
    }
}

/// Which sources the executed call read, and whether they are still current.
pub(super) struct ObservedSources {
    captured_current: bool,
    executed_workspace_call_classification: WorkspaceCallClassification,
    code_mode_exec: bool,
    source_dependencies_override: Option<BTreeSet<SourceDependencyV1>>,
}

impl ReturnedDirectCall<'_> {
    pub(super) async fn observed_sources(
        &mut self,
        executed_payload: &ToolPayload,
        projected_source_dependencies: Option<&BTreeSet<SourceDependencyV1>>,
        captured_current: bool,
        owner_key: Option<&str>,
    ) -> Result<ObservedSources, CodexErr> {
        let owner_tool_name = &self.call.tool_name;
        let signal_collector = &self.runtime.sampling_request_signals;
        let rewritten = Some(executed_payload)
            .filter(|payload| *payload != &self.call.payload);
        let executed_workspace_call_classification =
            if let Some(classification) = self.evidence.rewritten_classification.take().filter(|_| rewritten.is_some()) {
                classification
            } else {
                executed_workspace_classification(
                    &self.evidence.workspace_call_classification,
                    owner_tool_name.name.as_str(),
                    rewritten,
                    &self.runtime.step_context,
                ).await.map_err(|error| CodexErr::Fatal(error.to_string()))?
            };
        let code_mode_exec = crate::tools::code_mode::is_exec_tool_name(owner_tool_name);
        let source_dependencies_override = owner_key.and_then(|owner_key| {
            signal_collector.as_ref().and_then(|collector| {
                collector.code_mode_source_dependencies(owner_key)
            })
        })
        .or_else(|| {
            // A completed cell's nested observations are authoritative.
            // Generic projection of the carrier cannot distinguish
            // no repository reads from an unscoped repository read.
            if code_mode_exec && owner_key.is_some() && signal_collector.is_some() {
                None
            } else {
                projected_source_dependencies.cloned()
            }
        });
        Ok(ObservedSources {
            captured_current,
            executed_workspace_call_classification,
            code_mode_exec,
            source_dependencies_override,
        })
    }

    pub(super) async fn register_result_evidence(
        &mut self,
        response: &ResponseInputItem,
        sources: ObservedSources,
        handler_started: bool,
    ) {
        let ObservedSources {
            captured_current,
            executed_workspace_call_classification,
            code_mode_exec,
            source_dependencies_override,
        } = sources;
        let DirectEvidence {
            workspace_call_classification,
            workspace_revision_before,
            history_gate,
            mutation_advanced,
            ..
        } = &mut self.evidence;
        // Code-mode carriers capture their baseline after the handler.
        // Include that wait, not just the following registration, in
        // the post-handler workspace-evidence phase.
        let evidence_capture_started = Instant::now();
        let (workspace_revision_before, evidence_classification) =
            if code_mode_exec {
                match source_dependencies_override.as_ref() {
                    Some(source_dependencies) => {
                        let classification =
                            crate::tool_history::WorkspaceCallClassification {
                                observes_workspace: true,
                                // A union of paths carries no completeness proof:
                                // failed or unretained children can be absent from
                                // the nested ledger. Exact children stay independently current.
                                source_scope_complete: false,
                                workspace_cwd: self
                                    .runtime
                                    .step_context
                                    .turn
                                    .config
                                    .cwd
                                    .clone()
                                    .to_path_buf(),
                                source_dependencies: source_dependencies.clone(),
                            };
                        let baseline = WorkspaceEvidenceBaseline;
                        (Some(baseline), classification)
                    }
                    None => {
                        self.runtime
                            .session
                            .register_non_workspace_code_mode_call(
                                self.call.call_id.clone(),
                            )
                            .await;
                        (None, workspace_call_classification.clone())
                    }
                }
            } else {
                let workspace_revision_before = workspace_revision_before.take().filter(|_| {
                    workspace_evidence_baseline_is_compatible(
                        workspace_call_classification,
                        &executed_workspace_call_classification,
                    )
                });
                (
                    workspace_revision_before,
                    executed_workspace_call_classification,
                )
            };

        if handler_started && !self.passive_poll {
            self.runtime.register_workspace_evidence_for_response(
                WorkspaceEvidenceAfterCall {
                    response,
                    captured_current,
                    baseline: workspace_revision_before,
                    source_dependencies_override,
                    classification: &evidence_classification,
                    workspace_gate_guard: history_gate.take(),
                },
                *mutation_advanced,
            ).await;
        }
        if evidence_classification.observes_workspace {
            self.timing
                .record_workspace_evidence_after(evidence_capture_started.elapsed());
        }
    }

    pub(super) async fn register_error_evidence(&mut self, response: &ResponseInputItem, handler_started: bool) {
        let evidence_capture_started = Instant::now();
        if handler_started && !self.passive_poll {
            self.runtime.register_workspace_evidence_for_response(
                WorkspaceEvidenceAfterCall {
                    response,
                    captured_current: false,
                    baseline: self.evidence.workspace_revision_before.take(),
                    source_dependencies_override: None,
                    classification: &self.evidence.workspace_call_classification,
                    workspace_gate_guard: self.evidence.history_gate.take(),
                },
                self.evidence.mutation_advanced,
            ).await;
        }
        if self.evidence.observes_workspace {
            self.timing
                .record_workspace_evidence_after(evidence_capture_started.elapsed());
        }
    }
}
