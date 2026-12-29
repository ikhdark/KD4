//! Owns which workspace sources a call payload observes.

use crate::FunctionCallError;
use crate::session::step_context::StepContext;
use crate::tools::context::ToolPayload;
use crate::tools::router::ToolCall;
use crate::tools::router::ToolRouter;

/// What a call observes, and how its command may hold the workspace lease.
pub(crate) type WorkspaceAdmission = (
    crate::tool_history::WorkspaceCallClassification,
    codex_command_analysis::command_mutation::CommandWorkspaceAccess,
);

/// Native dependency expansion may read Cargo/configuration files. Use only the
/// frozen ready workspace.
pub(crate) fn native_workspace_analysis_cwd(
    step: &StepContext,
    payload: &ToolPayload,
) -> Option<codex_utils_absolute_path::AbsolutePathBuf> {
    let ToolPayload::Function { arguments } = payload else {
        return None;
    };
    if !serde_json::from_str::<serde_json::Value>(arguments).ok()?.is_object() {
        return None;
    }
    step.environments.primary().map(|environment| environment.native_cwd().clone())
}

/// The analysis above never certifies a freeform payload, so an owner-declared
/// native footprint could only take the global exclusive gate. Require the same
/// ready workspace before probing repository markers for it. This admits root
/// discovery only: every endpoint must still be proven by `NativeFootprint`,
/// or admission stays exclusive.
pub(in crate::tools::parallel) fn native_footprint_custody(step: &StepContext, payload: &ToolPayload) -> bool {
    matches!(payload, ToolPayload::Custom { .. })
        && step.environments.primary().is_some()
}

pub(in crate::tools::parallel) async fn classify_workspace_call_at_admission(
    tool_identity: String,
    payload: ToolPayload,
    step: &StepContext,
) -> Result<WorkspaceAdmission, tokio::task::JoinError> {
    classify_workspace_call_at_admission_with_scope(tool_identity, payload, step, true).await
}

pub(in crate::tools::parallel) async fn classify_workspace_call_at_admission_with_scope(
    tool_identity: String,
    payload: ToolPayload,
    step: &StepContext,
    expand_native: bool,
) -> Result<WorkspaceAdmission, tokio::task::JoinError> {
    let native_cwd = native_workspace_analysis_cwd(step, &payload);
    crate::tool_history::classify_workspace_tool_call_at_admission(
        tool_identity,
        payload,
        native_cwd.as_ref().unwrap_or(&step.turn.config.cwd).to_path_buf(),
        expand_native && native_cwd.is_some(),
    ).await
}

pub(in crate::tools::parallel) fn refreshes_native_command_dependencies(tool: &str) -> bool {
    tool == "exec_command"
}

/// Resolve native file dependencies using the same ready environment as the
/// handler. Starting or unavailable environments have no host-watcher proof.
pub(in crate::tools::parallel) async fn native_file_classification(
    original: crate::tool_history::WorkspaceCallClassification,
    tool_identity: &str,
    payload: &ToolPayload,
    step: &StepContext,
    reused_admission_hint: bool,
) -> Result<crate::tool_history::WorkspaceCallClassification, FunctionCallError> {
    if !codex_code_mode::is_workspace_read_name(tool_identity)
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
    if !codex_code_mode::is_workspace_read_name(tool_identity) {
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

pub(in crate::tools::parallel) async fn executed_workspace_classification(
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

/// Process bytes can predate admission. Passive polls keep their result and
/// handle, but neither dispatch owner registers them as a fresh workspace read.
pub(in crate::tools::parallel) fn is_passive_workspace_poll(router: &ToolRouter, call: &ToolCall) -> bool {
    router.semantic_tool_name(&call.tool_name) == codex_tools::ToolName::plain("write_stdin")
        && router.permits_shared_workspace_observation(call)
}
