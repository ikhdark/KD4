//! Owns re-proving a read-only command just before launch.

use std::collections::HashMap;
use std::path::Path;

use codex_protocol::config_types::WindowsSandboxLevel;
use codex_protocol::protocol::AskForApproval;

use codex_protocol::models::SandboxPermissions;
use crate::tools::sandboxing::ExecApprovalRequirement;
use crate::tools::sandboxing::ToolCtx;
use crate::tools::sandboxing::ToolError;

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
