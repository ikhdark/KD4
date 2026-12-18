use std::sync::Arc;
use std::sync::Mutex;
use crate::FunctionCallError;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
use crate::session::turn_context::TurnContext;
use crate::tools::context::ToolPayload;
use crate::tools::router::ToolCall;
use crate::tools::router::ToolCallSource;
use crate::tools::router::ToolRouter;
use codex_protocol::models::ResponseInputItem;
use codex_protocol::models::ResponseItem;

use super::ToolCallRuntime;
use super::workspace_gate::acquire_non_cohort_workspace_gate;
use super::workspace_gate::WorkspaceGateGuard;

/// Native dependency expansion may read Cargo/configuration files. Use only the
/// frozen selected executor whose filesystem and complete read policy authorize
/// host-native reads; matching path syntax alone does not prove local custody.
pub(crate) fn native_workspace_analysis_cwd(
    step: &StepContext,
    payload: &ToolPayload,
) -> Option<codex_utils_absolute_path::AbsolutePathBuf> {
    if !step.turn.file_system_sandbox_policy().has_full_disk_read_access() {
        return None;
    }
    let ToolPayload::Function { arguments } = payload else {
        return None;
    };
    let arguments = serde_json::from_str::<serde_json::Value>(arguments).ok()?;
    let arguments = arguments.as_object()?;
    if arguments.contains_key("environment_id") {
        // Stale selectors are rejected by the native decoder. Do not inspect
        // a workspace on behalf of an invalid native request.
        return None;
    }
    let environment = step.environments.primary()?;
    environment.environment.get_filesystem().uses_host_native_paths()
        .then(|| environment.native_cwd().clone())
}

/// A freeform payload cannot name an executor, so the analysis above never
/// certifies it and an owner-declared native footprint could only take the
/// global exclusive gate. The frozen primary executor owns such a call; require
/// the same host-native filesystem and complete read policy before probing
/// repository markers for it. This admits root discovery only: every endpoint
/// must still be proven by `NativeAdditions`, or admission stays exclusive.
pub(super) fn native_footprint_custody(step: &StepContext, payload: &ToolPayload) -> bool {
    matches!(payload, ToolPayload::Custom { .. })
        && step.turn.file_system_sandbox_policy().has_full_disk_read_access()
        && step.environments.primary().is_some_and(|environment| {
            environment.environment.get_filesystem().uses_host_native_paths()
        })
}

pub(super) async fn classify_workspace_call_at_admission(
    tool_identity: String,
    payload: ToolPayload,
    step: &StepContext,
) -> Result<(crate::tool_history::WorkspaceCallClassification, bool), tokio::task::JoinError> {
    classify_workspace_call_at_admission_with_scope(tool_identity, payload, step, true).await
}

pub(super) async fn classify_workspace_call_at_admission_with_scope(
    tool_identity: String,
    payload: ToolPayload,
    step: &StepContext,
    expand_native: bool,
) -> Result<(crate::tool_history::WorkspaceCallClassification, bool), tokio::task::JoinError> {
    let native_cwd = native_workspace_analysis_cwd(step, &payload);
    crate::tool_history::classify_workspace_tool_call_at_admission(
        tool_identity,
        payload,
        native_cwd.as_ref().unwrap_or(&step.turn.config.cwd).to_path_buf(),
        expand_native && native_cwd.is_some(),
    ).await
}

pub(super) fn refreshes_native_command_dependencies(tool: &str) -> bool {
    tool == "exec_command"
}

/// Resolve native file dependencies using the same ready environment as the
/// handler. Starting or unavailable environments have no host-watcher proof.
pub(super) async fn native_file_classification(
    original: crate::tool_history::WorkspaceCallClassification,
    tool_identity: &str,
    payload: &ToolPayload,
    step: &StepContext,
    reused_admission_hint: bool,
) -> Result<crate::tool_history::WorkspaceCallClassification, FunctionCallError> {
    if !matches!(tool_identity, "read_file" | "list_files")
        && !refreshes_native_command_dependencies(tool_identity)
    {
        return Ok(original);
    }
    let Some(cwd) = native_workspace_analysis_cwd(step, payload) else {
        let mut conservative = original;
        conservative.source_dependencies.clear();
        conservative.source_scope_complete = false;
        return Ok(conservative);
    };
    if !matches!(tool_identity, "read_file" | "list_files") {
        if !reused_admission_hint {
            // Already analyzed on the blocking lane for this invocation.
            return Ok(original);
        }
        // A streamed direct call can wait between analysis and dispatch.
        // Preserve its dependency refresh without blocking the async worker.
        let tool_identity = tool_identity.to_string();
        let payload = payload.clone();
        return codex_command_analysis::run_blocking_command_analysis(move || {
            crate::tool_history::classify_workspace_tool_call(
                &tool_identity,
                &payload,
                cwd.as_path(),
                true,
            )
        })
        .await
        .map_err(|error| {
            FunctionCallError::Fatal(format!("workspace dependency refresh failed: {error}"))
        });
    }
    Ok(original)
}

pub(super) fn workspace_tool_call_classifications_for_dispatch(
    source: &ToolCallSource,
    tool_identity: &str,
    payload: &ToolPayload,
    step: &StepContext,
    admission_hint: Option<crate::tool_history::WorkspaceCallClassification>,
) -> (
    crate::tool_history::WorkspaceCallClassification,
    Option<crate::tool_history::WorkspaceCallClassification>,
) {
    let admission = admission_hint.unwrap_or_else(|| {
        let native_cwd = native_workspace_analysis_cwd(step, payload);
        crate::tool_history::classify_workspace_tool_call(
            tool_identity, payload,
            native_cwd.as_ref().unwrap_or(&step.turn.config.cwd).as_path(),
            native_cwd.is_some(),
        )
    });
    let inner_evidence = (!matches!(source, ToolCallSource::Direct)).then(|| admission.clone());
    (admission, inner_evidence)
}

pub(super) fn workspace_evidence_baseline_is_compatible(
    original: &crate::tool_history::WorkspaceCallClassification,
    executed: &crate::tool_history::WorkspaceCallClassification,
) -> bool {
    original == executed
}

pub(super) async fn executed_workspace_classification(
    original: &crate::tool_history::WorkspaceCallClassification,
    tool_identity: &str,
    executed_payload: Option<&ToolPayload>,
    step: &StepContext,
) -> Result<crate::tool_history::WorkspaceCallClassification, FunctionCallError> {
    let Some(payload) = executed_payload else {
        return Ok(original.clone());
    };
    let (classification, _) = classify_workspace_call_at_admission(
        tool_identity.to_string(),
        payload.clone(),
        step,
    )
    .await
    .map_err(|error| FunctionCallError::Fatal(format!("executed payload analysis failed: {error}")))?;
    native_file_classification(classification, tool_identity, payload, step, false).await
}

/// Records baseline admission without claiming a Git/source snapshot.
/// Presence remains distinct from no baseline for dependency selection.
#[derive(Clone)]
pub(crate) struct WorkspaceEvidenceBaseline;

pub(super) fn is_passive_workspace_poll(router: &ToolRouter, call: &ToolCall) -> bool {
    router.semantic_tool_name(&call.tool_name) == codex_tools::ToolName::plain("write_stdin")
        && router.permits_shared_workspace_observation(call)
}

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

struct WorkspaceEvidenceObservation<'a> {
    response: &'a ResponseInputItem,
    captured_current: bool,
    source_scope_complete: bool,
    source_dependencies: std::collections::BTreeSet<crate::tool_history::SourceDependencyV1>,
    workspace_gate_guard: Option<WorkspaceGateGuard>,
}

fn workspace_evidence_source_dependencies(
    baseline: Option<&WorkspaceEvidenceBaseline>,
    source_dependencies_override: Option<
        &std::collections::BTreeSet<crate::tool_history::SourceDependencyV1>,
    >,
    classification: &crate::tool_history::WorkspaceCallClassification,
) -> std::collections::BTreeSet<crate::tool_history::SourceDependencyV1> {
    source_dependencies_override.cloned().unwrap_or_else(|| {
        baseline.map_or_else(
            || classification.source_dependencies.clone(),
            |_| Default::default(),
        )
    })
}

impl ToolCallRuntime {
    pub(super) async fn register_passive_poll_evidence(
        session: &Session,
        turn: &TurnContext,
        response: &ResponseInputItem,
        _baseline: Option<WorkspaceEvidenceBaseline>,
    ) -> bool {
        // Process bytes have no proven workspace observation interval. A live
        // writer can change files without a terminal mutation revision, and a
        // completed process can return bytes produced before admission. Never
        // refresh or batch-reassociate these bytes with a post-call identity.
        // History records unknown freshness without suppressing the result or handle.
        Self::register_workspace_evidence_observation(
            session,
            turn,
            WorkspaceEvidenceObservation {
                response,
                captured_current: false,
                source_scope_complete: false,
                source_dependencies: Default::default(),
                workspace_gate_guard: None,
            },
        )
        .await;
        false
    }

    pub(super) async fn register_workspace_evidence_for_response(
        &self,
        response: &ResponseInputItem,
        baseline: Option<WorkspaceEvidenceBaseline>,
        (mutation_advanced, captured_current): (bool, bool),
        history_gate: Option<WorkspaceGateGuard>,
        source_dependencies_override: Option<
            std::collections::BTreeSet<crate::tool_history::SourceDependencyV1>,
        >,
        classification: &crate::tool_history::WorkspaceCallClassification,
    ) -> bool {
        if !classification.observes_workspace {
            return false;
        }
        // Preserve admission ordering without a compatible baseline or after
        // an instrumented mutation.
        let gate_guard = if history_gate.is_some() {
            history_gate
        } else if baseline.is_none() || mutation_advanced {
            Some(
                WorkspaceGateGuard::Shared {
                    _guard: acquire_non_cohort_workspace_gate(
                        Arc::clone(&self.parallel_execution).read_owned(),
                        &self.step_context.turn.turn_timing_state,
                        &self.global_gate_holders,
                    ).await,
                }
                .attributed(&self.global_gate_holders, true),
            )
        } else {
            None
        };
        Self::register_workspace_evidence_after_call(
            self.session.as_ref(),
            self.step_context.turn.as_ref(),
            WorkspaceEvidenceAfterCall {
                response,
                captured_current,
                baseline,
                source_dependencies_override,
                classification,
                workspace_gate_guard: gate_guard,
            },
        )
        .await
    }

    pub(super) async fn register_workspace_evidence_after_call(
        session: &Session,
        turn: &TurnContext,
        input: WorkspaceEvidenceAfterCall<'_>,
    ) -> bool {
        let WorkspaceEvidenceAfterCall {
            response,
            captured_current,
            baseline,
            source_dependencies_override,
            classification,
            workspace_gate_guard,
        } = input;
        if !classification.observes_workspace {
            return false;
        }
        let source_dependencies = workspace_evidence_source_dependencies(
            baseline.as_ref(),
            source_dependencies_override.as_ref(),
            classification,
        );
        let workspace_gate_guard =
            workspace_gate_guard.map(WorkspaceGateGuard::downgrade_for_observation);
        Self::register_workspace_evidence_observation(
            session,
            turn,
            WorkspaceEvidenceObservation {
                response,
                captured_current,
                source_scope_complete: classification.source_scope_complete,
                source_dependencies,
                workspace_gate_guard,
            },
        )
        .await;
        false
    }

    async fn register_workspace_evidence_observation(
        session: &Session,
        turn: &TurnContext,
        input: WorkspaceEvidenceObservation<'_>,
    ) {
        // Record only already-acquired, scoped source output. Do not revive
        // command freshness tracking or perform another source read.
        if input.source_dependencies.is_empty() {
            return;
        }
        let response = session.prepare_workspace_evidence_item(
            &ResponseItem::from(input.response.clone()),
            turn.model_info.truncation_policy.into(),
        ).await;
        if let Some(observation) = crate::tool_history::WorkspaceEvidenceObservation::from_response_item_with_freshness(
            None, &response, input.source_dependencies, input.captured_current,
        ) {
            session.register_workspace_evidence(
                observation.with_source_scope_complete(input.source_scope_complete),
                input.workspace_gate_guard,
            ).await;
        }
    }
}
