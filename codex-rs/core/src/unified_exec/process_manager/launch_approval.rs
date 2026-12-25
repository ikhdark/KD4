//! Owns which approval a unified exec command needs before launch.

use codex_protocol::config_types::WindowsSandboxLevel;

use crate::exec_policy::ExecApprovalRequest;
use crate::tools::runtimes::prove_noprofile_powershell_direct_argv_async;
use crate::tools::sandboxing::same_exec_authorization_envelope;
use crate::unified_exec::ExecCommandRequest;
use crate::unified_exec::UnifiedExecContext;

pub(super) async fn resolve_launch_approval(
    request: &mut ExecCommandRequest,
    context: &UnifiedExecContext,
    env: &std::collections::HashMap<String, String>,
) -> (
    crate::tools::sandboxing::ExecApprovalRequirement,
    Option<Vec<String>>,
) {
    let direct_argv_analysis = async {
        if request.shell_wrapper_is_owned {
            match request.normalization_cwd.as_ref() {
                Some(cwd) => {
                    prove_noprofile_powershell_direct_argv_async(
                        &request.command_for_safety,
                        cwd,
                        env,
                    )
                    .await
                }
                None => None,
            }
        } else {
            None
        }
    };

    let canonical_approval = async {
        let proven_direct_argv = direct_argv_analysis.await;
        let canonical_exec_approval_requirement =
            if let Some(proof) = proven_direct_argv.as_ref() {
                Some(
                    context
                        .session
                        .services
                        .exec_policy
                        .create_exec_approval_requirement_for_command(ExecApprovalRequest {
                            command: proof.command_for_policy(),
                            command_for_safety: None,
                            execution_context: request.normalization_cwd.as_deref().map(|cwd| (cwd, env)),
                            approval_policy: context.turn.approval_policy.value(),
                            permission_profile: crate::tools::sandboxing::command_permission_profile(&context.turn),
                            windows_sandbox_level: WindowsSandboxLevel::Disabled,
                            sandbox_permissions: if request.additional_permissions_preapproved {
                                codex_protocol::models::SandboxPermissions::UseDefault
                            } else {
                                request.sandbox_permissions
                            },
                            prefix_rule: None,
                        })
                        .await,
                )
            } else {
                None
            };
        (proven_direct_argv, canonical_exec_approval_requirement)
    };
    let exec_approval_request = ExecApprovalRequest {
        command: &request.command,
        command_for_safety: Some(&request.command_for_safety),
        execution_context: request.normalization_cwd.as_deref().map(|cwd| (cwd, env)),
        approval_policy: context.turn.approval_policy.value(),
        permission_profile: crate::tools::sandboxing::command_permission_profile(&context.turn),
        windows_sandbox_level: WindowsSandboxLevel::Disabled,
        sandbox_permissions: if request.additional_permissions_preapproved {
            codex_protocol::models::SandboxPermissions::UseDefault
        } else {
            request.sandbox_permissions
        },
        prefix_rule: request.prefix_rule.clone(),
    };
    let original_approval = async {
        if request.shell_wrapper_is_owned {
            context
                .session
                .services
                .exec_policy
                .create_exec_approval_requirement_for_command(exec_approval_request)
                .await
        } else {
            context
                .session
                .services
                .exec_policy
                .create_exec_approval_requirement_for_direct_argv(exec_approval_request)
                .await
        }
    };
    // The canonical policy still depends on the direct-argv proof. Only
    // the independent original command policy runs alongside that chain.
    let (
        (proven_direct_argv, canonical_exec_approval_requirement),
        mut exec_approval_requirement,
    ) = tokio::join!(canonical_approval, original_approval);

    // An argv safelist cannot prove a command trustworthy when its loader,
    // configuration or executable search path is supplied by the caller.
    if !context.env_overrides.is_empty()
        && context.turn.approval_policy.value()
            == codex_protocol::protocol::AskForApproval::UnlessTrusted
        && matches!(
            exec_approval_requirement,
            crate::tools::sandboxing::ExecApprovalRequirement::Skip { .. }
        )
    {
        exec_approval_requirement = crate::tools::sandboxing::ExecApprovalRequirement::NeedsApproval {
            reason: Some("Command-scoped environment overrides require approval under the untrusted-command policy.".into()),
            proposed_execpolicy_amendment: None,
        };
    }

    let approved_powershell_direct_argv = if let (Some(proof), Some(canonical_requirement)) =
        (proven_direct_argv, canonical_exec_approval_requirement)
        && same_exec_authorization_envelope(&exec_approval_requirement, &canonical_requirement)
        && let Some(cwd) = request.normalization_cwd.as_ref()
        && let Some(command) =
            proof.into_command_for_state(&request.command_for_safety, cwd, env)
    {
        Some(command)
    } else {
        None
    };
    (exec_approval_requirement, approved_powershell_direct_argv)
}
