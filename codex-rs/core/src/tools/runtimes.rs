/*
Module: runtimes

Concrete ToolRuntime implementations for specific tools. Each runtime stays
small and focused and reuses the orchestrator for approvals and sandbox selection.
*/
use crate::sandboxing::SandboxPermissions;
use crate::tools::sandboxing::ExecApprovalRequirement;
use crate::tools::sandboxing::ToolCtx;
use crate::tools::sandboxing::ToolError;


use codex_protocol::config_types::WindowsSandboxLevel;
use codex_protocol::protocol::AskForApproval;
use codex_sandboxing::SandboxCommand;
use codex_shell_command::powershell::ProvenPowershellDirectArgv;
use codex_shell_command::powershell::extract_powershell_command;
use codex_shell_command::powershell::prefix_powershell_script_with_utf8;
use codex_shell_command::powershell::preserve_powershell_native_exit_code;
use codex_shell_command::powershell::prove_noprofile_powershell_command_as_direct_argv;
use codex_utils_path_uri::PathUri;
use std::collections::HashMap;
use std::path::Path;

pub(crate) mod apply_patch;
pub(crate) mod unified_exec;

/// Readonly admission is not a reusable executable-resolution receipt. Re-prove
/// for every sandbox attempt against the launch environment, and pin a
/// direct utility's path without changing its policy/approval identity.
pub(crate) async fn recheck_readonly_command_before_launch(
    command: &[String],
    shell_wrapper_is_owned: bool,
    cwd: Option<&Path>,
    env: &HashMap<String, String>,
    sandbox_permissions: SandboxPermissions,
    requirement: &ExecApprovalRequirement,
    ctx: &ToolCtx,
) -> Result<Option<Vec<String>>, ToolError> {
    let profile = crate::tools::sandboxing::command_permission_profile(&ctx.turn);
    let managed_without_backend =
        crate::exec_policy::profile_has_managed_filesystem_restrictions(&profile);
    let heuristic_readonly = matches!(
        requirement,
        ExecApprovalRequirement::Skip { bypass_sandbox: false, .. }
    ) && (ctx.turn.approval_policy.value() == AskForApproval::UnlessTrusted
        || managed_without_backend);
    if !heuristic_readonly {
        return Ok(None);
    }
    let cwd = cwd.ok_or_else(|| {
        ToolError::Rejected(
            "Readonly executable provenance is unavailable for this execution environment.".into(),
        )
    })?.to_path_buf();
    // Reuse the policy owner so explicitly allowed segments remain allowed;
    // only unmatched readonly segments need provenance. Never replace an
    // explicit authorization with a blanket whole-script safelist check.
    let request = crate::exec_policy::ExecApprovalRequest {
        command,
        command_for_safety: None,
        execution_context: Some((&cwd, env)),
        approval_policy: ctx.turn.approval_policy.value(),
        permission_profile: profile,
        windows_sandbox_level: WindowsSandboxLevel::Disabled,
        sandbox_permissions,
        prefix_rule: None,
    };
    let policy = &ctx.session.services.exec_policy;
    let refreshed = if shell_wrapper_is_owned {
        policy.create_exec_approval_requirement_for_command(request).await
    } else {
        policy.create_exec_approval_requirement_for_direct_argv(request).await
    };
    match refreshed {
        ExecApprovalRequirement::Skip { bypass_sandbox, .. } => {
            if shell_wrapper_is_owned || bypass_sandbox {
                return Ok(None);
            }
        }
        _ => return Err(ToolError::Rejected(
            "Readonly executable provenance changed before launch; the requested command was not started.".into(),
        )),
    }
    let command = command.to_vec();
    let env = env.clone();
    let (safe, pinned) = crate::tools::run_blocking_command_analysis(move || {
        if shell_wrapper_is_owned {
            (
                codex_shell_command::is_safe_command::is_known_safe_command_in_state(
                    &command, &cwd, &env,
                ),
                None,
            )
        } else {
            let pinned = codex_shell_command::is_safe_command::proven_safe_direct_argv_in_state(
                &command, &cwd, &env,
            );
            (pinned.is_some(), pinned)
        }
    })
    .await
    .map_err(|error| {
        ToolError::Rejected(format!("Readonly executable provenance recheck failed: {error}"))
    })?;
    if !safe {
        return Err(ToolError::Rejected(
            "Readonly executable provenance changed or could not be proven before launch; the requested command was not started.".into(),
        ));
    }
    Ok(pinned)
}

pub(crate) async fn prove_noprofile_powershell_direct_argv_async(
    command: &[String],
    cwd: &Path,
    env: &HashMap<String, String>,
) -> Option<ProvenPowershellDirectArgv> {
    let command = command.to_vec();
    let cwd = cwd.to_path_buf();
    let env = env.clone();
    crate::tools::run_blocking_command_analysis(move || {
        prove_noprofile_powershell_command_as_direct_argv(&command, &cwd, &env)
    })
    .await
    .ok()
    .flatten()
}

pub(crate) struct ShellCommandPreparation<'a> {
    pub(crate) command: &'a [String],
    pub(crate) command_for_approval: &'a [String],
    pub(crate) env: &'a HashMap<String, String>,
    pub(crate) approved_powershell_direct_argv: Option<&'a Vec<String>>,
    pub(crate) proof_cwd: Option<&'a Path>,
}

/// Prepares the shared PowerShell handoff used by direct shell and unified exec launches.
pub(crate) async fn prepare_shell_command(input: ShellCommandPreparation<'_>) -> Vec<String> {
    let command = input.command;
    if extract_powershell_command(command).is_none() {
        return command.to_vec();
    }

    let proof_command = input.command_for_approval;
    let approved_direct_command = if let (Some(approved), Some(cwd)) =
        (input.approved_powershell_direct_argv, input.proof_cwd)
    {
        prove_noprofile_powershell_direct_argv_async(proof_command, cwd, input.env)
            .await
            .and_then(|proof| proof.into_command_for_state(proof_command, cwd, input.env))
            .is_some_and(|direct| &direct == approved)
    } else {
        false
    };
    if approved_direct_command {
        return command.to_vec();
    }
    let command = prefix_powershell_script_with_utf8(command);
    // Preserve native status when either inspectable source matches the
    // script suffix prepared for launch.
    [input.command_for_approval, input.command]
        .into_iter()
        .filter_map(|candidate| extract_powershell_command(candidate).map(|(_, script)| script))
        .find_map(|script| preserve_powershell_native_exit_code(&command, script))
        .unwrap_or(command)
}

/// Shared helper to construct sandbox transform inputs from a tokenized command line and selected
/// working directory. Validates that at least a program is present.
pub(crate) fn build_sandbox_command(
    command: &[String],
    cwd: PathUri,
    env: &HashMap<String, String>,
) -> Result<SandboxCommand, ToolError> {
    let (program, args) = command
        .split_first()
        .ok_or_else(|| ToolError::Rejected(crate::exec::EMPTY_COMMAND.to_string()))?;
    Ok(SandboxCommand {
        program: program.clone().into(),
        args: args.to_vec(),
        cwd,
        env: env.clone(),
    })
}
