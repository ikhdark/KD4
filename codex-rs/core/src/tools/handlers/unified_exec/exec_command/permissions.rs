//! Owns the sandbox permissions one command is launched with.

use codex_protocol::models::AdditionalPermissionProfile;
use codex_protocol::request_permissions::UriAdditionalPermissionProfile;

use crate::FunctionCallError;
use crate::sandboxing::SandboxPermissions;
use crate::tools::handlers::allows_inline_sandbox_approval;
use crate::tools::handlers::apply_granted_turn_permissions_uri;
use crate::tools::handlers::command_argument_refusal;
use crate::tools::handlers::normalize_and_validate_additional_permissions_uri;
use crate::tools::handlers::EffectiveAdditionalPermissions;
use crate::unified_exec::UnifiedExecContext;

use super::request::LaunchSite;

pub(super) struct LaunchPermissions {
    pub(super) requested: SandboxPermissions,
    pub(super) effective: EffectiveAdditionalPermissions,
    pub(super) additional_permissions_uri: Option<UriAdditionalPermissionProfile>,
    pub(super) additional_permissions: Option<AdditionalPermissionProfile>,
}

pub(super) async fn resolve_permissions(
    context: &UnifiedExecContext,
    site: &LaunchSite,
    sandbox_permissions: SandboxPermissions,
    additional_permissions: Option<AdditionalPermissionProfile>,
) -> Result<LaunchPermissions, FunctionCallError> {
    let requested_additional_permissions = additional_permissions.clone();
    let effective_additional_permissions = apply_granted_turn_permissions_uri(
        context.session.as_ref(),
        site.turn_environment.environment.approval_scope_id(),
        &site.cwd,
        sandbox_permissions,
        additional_permissions,
    )
    .await;

    // Sticky turn permissions have already been approved, so they should
    // continue through the normal exec approval flow for the command.
    if effective_additional_permissions
        .sandbox_permissions
        .requests_sandbox_override()
        && !effective_additional_permissions.permissions_preapproved
        && !allows_inline_sandbox_approval(context.turn.approval_policy.value())
    {
        let approval_policy = context.turn.approval_policy.value();
        return Err(FunctionCallError::permission_denied_before_execution(
            format!(
                "approval policy is {approval_policy:?}; reject command — you cannot ask for escalated permissions if the approval policy is {approval_policy:?}"
            ),
            "approval_policy",
            "command_sandbox_override",
        ));
    }

    let implicit_grant = !sandbox_permissions.uses_additional_permissions()
        && !matches!(sandbox_permissions, SandboxPermissions::RequireEscalated)
        && requested_additional_permissions.is_none();
    let normalized_additional_permissions_uri = match if implicit_grant {
        Ok(effective_additional_permissions
            .additional_permissions_uri
            .clone())
    } else {
        normalize_and_validate_additional_permissions_uri(
            context.turn.approval_policy.value(),
            effective_additional_permissions.sandbox_permissions,
            effective_additional_permissions
                .additional_permissions_uri
                .clone(),
            effective_additional_permissions.permissions_preapproved,
        )
    } {
        Ok(normalized) => normalized,
        Err(err) => {
            return Err(err);
        }
    };
    let normalized_additional_permissions = normalized_additional_permissions_uri
        .clone()
        .map(codex_protocol::models::AdditionalPermissionProfile::try_from)
        .transpose()
        .map_err(|error| command_argument_refusal(error.to_string()))?;
    Ok(LaunchPermissions {
        requested: sandbox_permissions,
        effective: effective_additional_permissions,
        additional_permissions_uri: normalized_additional_permissions_uri,
        additional_permissions: normalized_additional_permissions,
    })
}
