use crate::FunctionCallError;
use crate::tools::command_output_artifact::replace_raw_output_artifact;
use crate::tools::context::ExecCommandToolOutput;
use codex_command_analysis::command_shape::powershell_script_failure_advisory;
use crate::unified_exec::UnifiedExecError;

pub(super) fn analysis_failure(stage: &str, error: impl std::fmt::Display) -> FunctionCallError {
    super::command_not_started(format!("command {stage} worker failed: {error}"))
}

pub(in super::super) fn attach_powershell_failure_advisory(
    response: &mut ExecCommandToolOutput,
    shell_wrapper_is_owned: bool,
    is_powershell_script: bool,
) {
    if response.process_id.is_some() {
        return;
    }

    let advisory = {
        let output = String::from_utf8_lossy(&response.raw_output);
        powershell_script_failure_advisory(
            shell_wrapper_is_owned,
            response.exit_code,
            is_powershell_script,
            output.as_ref(),
        )
    };
    if let Some(advisory) = advisory {
        super::super::append_notice(&mut response.repair_notice, "\n\n", advisory);
    }
}

pub(in super::super) async fn finalize_sandbox_denial_artifact(
    pending_artifact: &crate::tools::command_output_artifact::RawOutputArtifact,
    preserved_artifact: Option<crate::tools::command_output_artifact::RawOutputArtifact>,
    fallback_output: &[u8],
) -> crate::tools::command_output_artifact::RawOutputArtifact {
    match preserved_artifact {
        Some(artifact) => artifact,
        None => replace_raw_output_artifact(pending_artifact, fallback_output).await,
    }
}

pub(super) fn exec_command_error_output(
    command_for_display: &str,
    error: &UnifiedExecError,
    repair: &str,
    no_process_registered: bool,
) -> Result<Box<dyn crate::tools::context::ToolOutput>, FunctionCallError> {
    // Lead with the reason and bound the echoed command: a long script echoed
    // first pushed the reason past the nested-result bound, so the model saw
    // only the command it had just written.
    const COMMAND_PREVIEW_CHARS: usize = 200;
    let command = if command_for_display.chars().count() > COMMAND_PREVIEW_CHARS {
        let preview = command_for_display
            .chars()
            .take(COMMAND_PREVIEW_CHARS)
            .collect::<String>();
        format!("`{preview}...` ({} bytes)", command_for_display.len())
    } else {
        format!("`{command_for_display}`")
    };
    let message = format!("exec_command failed: {error}{repair}\ncommand: {command}");
    use codex_protocol::tool_failure::ToolFailure;
    use codex_protocol::tool_failure::ToolFailureCode;
    let failure = match error {
        UnifiedExecError::ApprovalRefused(failure) => failure.as_ref().clone(),
        UnifiedExecError::StaleValidationRoot(_) if no_process_registered => {
            // The command never reached spawn. Budget/checkpoint housekeeping
            // has its own effects; do not promise rollback or authorize replay.
            use codex_protocol::tool_failure::ToolDispatchState;
            use codex_protocol::tool_failure::ToolExecutionState;
            let mut failure = ToolFailure::new(ToolFailureCode::StaleInput, message);
            failure.execution_state = ToolExecutionState::NotStarted;
            failure.dispatch_state = Some(ToolDispatchState::NotAdmitted);
            failure.details = Some(serde_json::json!({"handler_refusal": "stale_validation_root"}));
            failure.safe_next_actions = vec![
                "Report this check as unperformed. Only the active root can reconcile the missing validation against current inputs.".into(),
            ];
            failure
        }
        UnifiedExecError::LaunchInputRefused { kind, .. } if no_process_registered => {
            ToolFailure::handler_refusal(ToolFailureCode::InvalidInput, message, kind)
        }
        UnifiedExecError::CreateProcess {
            refusal: Some(std::io::ErrorKind::PermissionDenied),
            ..
        } if no_process_registered => {
            return Err(FunctionCallError::permission_denied_before_execution(
                message, "operating_system", "local_process_launch",
            ));
        }
        UnifiedExecError::CreateProcess {
            refusal: Some(std::io::ErrorKind::NotFound),
            ..
        } if no_process_registered => {
            ToolFailure::handler_refusal(ToolFailureCode::InvalidInput, message, "launch_not_found")
        }
        UnifiedExecError::CreateProcess { refusal: Some(_), .. } if no_process_registered => {
            ToolFailure::no_effects(ToolFailureCode::RetryableFailure, message)
        }
        // PTY setup, OS creation, and post-spawn handoff share the untyped
        // error path. No registered handle does not prove that nothing ran.
        UnifiedExecError::CreateProcess { .. } => {
            ToolFailure::new(ToolFailureCode::UncertainEffects, message)
        }
        UnifiedExecError::MissingCommandLine | UnifiedExecError::ForeignPath { .. } => {
            ToolFailure::no_effects(ToolFailureCode::InvalidInput, message)
        }
        UnifiedExecError::ProcessCapacity { .. } if no_process_registered => {
            return Err(super::command_not_started(message));
        }
        // The process owner cancelled before its launch boundary; nothing ran.
        UnifiedExecError::CancelledBeforeLaunch if no_process_registered => {
            ToolFailure::no_effects(ToolFailureCode::Cancelled, message)
        }
        // Only the orchestrator's approval stage denies, before the launch attempt.
        UnifiedExecError::PermissionDenied { .. } if no_process_registered => {
            ToolFailure::no_effects(ToolFailureCode::PermissionDenied, message)
        }
        UnifiedExecError::SandboxDenied { .. } | UnifiedExecError::PermissionDenied { .. } => {
            ToolFailure::new(ToolFailureCode::PermissionDenied, message)
        }
        _ => ToolFailure::new(ToolFailureCode::UncertainEffects, message),
    };
    Err(FunctionCallError::structured(failure))
}
