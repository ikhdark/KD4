use std::path::Path;
use std::time::Duration;

use tokio_util::sync::CancellationToken;
use crate::FunctionCallError;
use crate::session::turn_context::TurnContext;
use crate::tools::command_output_artifact::replace_raw_output_artifact;
use crate::tools::context::ExecCommandToolOutput;
use codex_command_analysis::command_search::missing_rg_path_advisory_with_cancellation;
use codex_command_analysis::command_shape::powershell_script_failure_advisory;
use crate::unified_exec::UnifiedExecError;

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
        response.repair_notice = Some(match response.repair_notice.take() {
            Some(repair_notice) => format!("{repair_notice}\n\n{advisory}"),
            None => advisory.to_string(),
        });
    }
}

/// Lists only host directories, so the caller passes a native local cwd.
pub(in super::super) async fn attach_missing_rg_path_advisory(
    response: &mut ExecCommandToolOutput,
    cwd: &Path,
    turn: &TurnContext,
) {
    // Raw command output is untrusted: an apparent rg error can name any host
    // path. Match read_file's policy before probing for diagnostic suggestions.
    if !turn
        .file_system_sandbox_policy()
        .has_full_disk_read_access()
    {
        return;
    }
    const RG_ERROR: &[u8] = b"rg: ";
    if response.process_id.is_some()
        || response
            .repair_notice
            .as_deref()
            .is_some_and(|notice| {
                notice.contains("rg_missing_path") || notice.contains("rg_literal_glob_path")
            })
        || !response
            .raw_output
            .windows(RG_ERROR.len())
            .any(|window| window == RG_ERROR)
    {
        return;
    }
    let output = String::from_utf8_lossy(&response.raw_output).into_owned();
    let cwd = cwd.to_path_buf();
    let cancellation = CancellationToken::new();
    let _cancel_on_drop = cancellation.clone().drop_guard();
    let Ok(Ok(Some(advisory))) = tokio::time::timeout(
        Duration::from_millis(25),
        crate::tools::run_blocking_command_analysis(move || {
            missing_rg_path_advisory_with_cancellation(&output, &cwd, cancellation)
        }),
    )
    .await
    else {
        return;
    };
    response.repair_notice = Some(match response.repair_notice.take() {
        Some(repair_notice) => format!("{repair_notice}\n\n{advisory}"),
        None => advisory,
    });
}

pub(in super::super) async fn attach_hidden_rg_directory_advisory(
    response: &mut ExecCommandToolOutput,
    cwd: &Path,
    turn: &TurnContext,
    workspace: &crate::git_workspace::GitWorkspaceCache,
) {
    // Both exec_command and write_stdin use host-side directory/Git queries.
    if !turn
        .file_system_sandbox_policy()
        .has_full_disk_read_access()
        || !response.search_no_match_is_success()
    {
        return;
    }
    let Some(script) = response.hook_command.clone() else {
        return;
    };
    let directory = cwd.to_path_buf();
    let cancellation = CancellationToken::new();
    let _cancel_on_drop = cancellation.clone().drop_guard();
    let Ok(Some(visible)) = tokio::time::timeout(Duration::from_millis(25), async {
        let candidates = crate::tools::run_blocking_command_analysis(move || {
            codex_command_analysis::command_search::skipped_hidden_rg_directories_with_cancellation(
                &script, &directory, cancellation,
            )
        })
        .await
        .ok()?;
            if candidates.is_empty() {
                return None;
            }
            workspace.resolve_workspace_root(cwd).await.ok()??;
            Some(
                candidates
                    .into_iter()
                    .map(|path| path.display().to_string())
                    .collect::<Vec<_>>(),
            )
        })
        .await
    else {
        return;
    };
    if visible.is_empty() {
        return;
    }
    let advisory = format!(
        "rg_hidden_directories: no matches in the searched scope; without --hidden, rg skips hidden directories. Non-ignored candidates (bounded directory scan, not exhaustive):\n{}\nUse --hidden when these paths belong to the requested search scope.",
        visible.join("\n")
    );
    response.repair_notice = Some(match response.repair_notice.take() {
        Some(previous) => format!("{previous}\n\n{advisory}"),
        None => advisory,
    });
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
