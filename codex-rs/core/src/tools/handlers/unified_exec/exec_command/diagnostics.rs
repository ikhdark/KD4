use crate::FunctionCallError;
use crate::tools::command_output_artifact::replace_raw_output_artifact;
use crate::tools::context::ExecCommandToolOutput;
use codex_command_analysis::command_shape::CommandInvocation;
use codex_command_analysis::command_shape::powershell_script_failure_advisory;
use crate::unified_exec::UnifiedExecError;

pub(super) fn analysis_failure(stage: &str, error: impl std::fmt::Display) -> FunctionCallError {
    super::command_not_started(format!("command {stage} worker failed: {error}"))
}

pub(super) fn attach_command_failure_advisory(
    response: &mut ExecCommandToolOutput,
    invocation: &CommandInvocation,
) {
    if response.process_id.is_some() {
        return;
    }

    let advisory = match invocation {
        CommandInvocation::Argv { program, args } => match response.exit_code {
            Some(1) if std::path::Path::new(program)
                .file_stem()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.eq_ignore_ascii_case("rustc")) =>
            {
                let output = String::from_utf8_lossy(&response.raw_output);
                if output.lines().any(|line| line.starts_with("error[E0514]:")) {
                    Some(
                        "Rust compiler mismatch: compare rustc -Vv in the Cargo workspace and the launch directory. Use the same installed toolchain as the producer (rustc +<toolchain>); do not clean shared artifacts.",
                    )
                } else if output.lines().any(|line| line.starts_with("error[E0463]:"))
                    && args.iter().any(|arg| arg.starts_with("--extern") || arg.starts_with('@'))
                {
                    Some(
                        "Check --extern and any @response file against the same Cargo build. Use matching crate artifacts and include transitive dependency directories (-Ldependency), including proc-macro DLLs. A top-level rlib alone may not resolve.",
                    )
                } else {
                    None
                }
            }
            Some(128) if args.iter().any(|arg| arg.starts_with("-L")) => {
                let argv = invocation.to_direct_argv().unwrap_or_default();
                let log = codex_shell_command::is_dangerous_command::find_git_subcommand(
                    &argv, &["log"],
                );
                log.and_then(|_| {
                    String::from_utf8_lossy(&response.raw_output)
                        .lines()
                        .find_map(git_line_history_advisory)
                })
            }
            _ => None,
        },
        CommandInvocation::Script(_) | CommandInvocation::PowerShellScript(_) => {
            powershell_script_failure_advisory(
                true,
                response.exit_code,
                invocation.is_powershell_script(),
                &String::from_utf8_lossy(&response.raw_output),
            )
        }
    };
    if let Some(advisory) = advisory {
        super::super::append_notice(&mut response.repair_notice, "\n\n", advisory);
    }
}

fn git_line_history_advisory(line: &str) -> Option<&'static str> {
    let reason = line.strip_prefix("fatal: ")?;
    if reason.starts_with("file ") && reason.contains(" has only ") {
        Some(
            "git log -L uses line numbers at the starting commit (default HEAD), not the working tree. In the same checkout, map the requested range with git diff --no-ext-diff --no-textconv -U0 <commit> -- <path>. Use the old hunk coordinates for replacements; added lines have no prior history. Do not clamp to EOF.",
        )
    } else if reason.starts_with("There is no path ") && reason.ends_with(" in the commit") {
        Some(
            "git log -L needs a path present in the starting commit (default HEAD). Verify the checkout and path. For moved or split code, use git grep -n -F -e <symbol> <commit> -- <scope> to find the predecessor. Use only verified committed paths and lines.",
        )
    } else if reason.starts_with("-L parameter ") && reason.ends_with(": No match") {
        Some(
            "git log -L searches the starting commit (default HEAD), not local edits. Locate the intended code with git grep -n -F -e <literal> <commit> -- <path> and use its verified numeric range instead of guessing another regex.",
        )
    } else if reason.starts_with("-L argument not 'start,end:file' or ':funcname:file':") {
        Some(
            "git log -L does not accept $ as the end line or /regex/+offset as the start. Locate the lines in the starting commit (default HEAD) with git grep -n -F -e <literal> <commit> -- <path>. Pass the verified numeric range and path as one argument after -L (start,end:path).",
        )
    } else {
        None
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
